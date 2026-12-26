//! Finishing a reconciliation by itself (Paykit spec 7.3; Dispatch spec 8.3, 12.4): a
//! restore whose checks all pass ends with no confirmation; one whose checks aren't done
//! waits, ending nothing. Nothing is asked of the user.

use std::sync::Arc;

use paykit_lib::AttemptId;
use paykit_sdk::rail::{Behaviour, RailOutcome};
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, Rail, ReconcileFinish,
    ReconcileReport, Refusal, RequestStatus, Resolution,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;

use crate::certificate::{list, renew};
use crate::common::{draft, request_from, store, World, ALICE_ORIGIN};
use crate::restore_hold::{backed_up_with_requests, restore_verdict};

/// `backup` restored for alice over `storage`, with no read yet.
pub(crate) async fn restore_on(
    w: &World,
    backup: &PaykitBackup,
    storage: Arc<dyn StateStore>,
) -> Paykit {
    Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// The report of `app`'s reconciliation, finished as a host finishes it ([`done`]).
pub(crate) async fn finished(app: &mut Paykit) -> ReconcileReport {
    done(finish_after_receives(app).await).expect("a reconciliation's report")
}

/// Finish `app` as a host does after each receive, until the answer isn't `Later`.
pub(crate) async fn finish_after_receives(app: &mut Paykit) -> ReconcileFinish {
    for _ in 0..8 {
        let finish = app.finish_reconcile().await.unwrap();
        if finish != ReconcileFinish::Later {
            return finish;
        }
        app.receive(None).await.unwrap();
    }
    panic!("the finish never got past Later");
}

/// The refusal a finish meets, as a host calls it after each receive, once the reads stop
/// ending its wait: it answered `Later` before, ended nothing and asked nothing.
pub(crate) async fn finish_refused(w: &World, app: &mut Paykit) -> Refusal {
    let mut waited = false;
    for _ in 0..8 {
        match app.finish_reconcile().await {
            Ok(ReconcileFinish::Later) => {
                waited = true;
                app.receive(None).await.unwrap();
                w.clock.advance_ms(1_000);
            }
            Ok(other) => panic!("{other:?}"),
            Err(error) => {
                assert!(waited, "refused before any read: {error:?}");
                assert!(app.app().reconcile_mode());
                return error
                    .refusal()
                    .cloned()
                    .unwrap_or_else(|| panic!("{error:?}"));
            }
        }
    }
    panic!("the finish never got past Later");
}

/// Finish `app` once what the reads lacked is there, as a host does that calls again after
/// each receive over a refusal for now: it ends the mode by itself.
pub(crate) async fn finish_after_refusals(w: &World, app: &mut Paykit) {
    for _ in 0..8 {
        app.receive(None).await.unwrap();
        w.clock.advance_ms(1_000);
        match app.finish_reconcile().await {
            Ok(ReconcileFinish::Done(_)) => {
                assert!(!app.app().reconcile_mode());
                return;
            }
            Ok(ReconcileFinish::Later) => {}
            Err(error) if matches!(error.refusal(), Some(Refusal::NotNow(_))) => {}
            other => panic!("{other:?}"),
        }
    }
    panic!("the finish never ended the mode");
}

/// The refusal while the shared records can't be listed.
pub(crate) fn not_listed() -> Refusal {
    Refusal::NotNow(paykit_sdk::NotNowReason::RecordsNotListed)
}

/// The report a `Done` carries, or a panic naming the answer.
pub(crate) fn done(finish: ReconcileFinish) -> Option<ReconcileReport> {
    match finish {
        ReconcileFinish::Done(report) => report,
        other => panic!("{other:?}"),
    }
}

/// How a restore leaves a payment handed off before it unresolved: with the backup taken
/// after the payment, so the journal holds it, or before; and with the method's history lost
/// with the device, or surviving the restore and showing the payment still running.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LeftOpen {
    pub(crate) journaled: bool,
    pub(crate) running: bool,
}

impl LeftOpen {
    pub(crate) const ALL: [Self; 4] = [
        Self::of(false, false),
        Self::of(false, true),
        Self::of(true, false),
        Self::of(true, true),
    ];

    pub(crate) const fn of(journaled: bool, running: bool) -> Self {
        Self { journaled, running }
    }

    /// A world whose method declares its history as this case needs it.
    pub(crate) fn world(self) -> World {
        let w = World::new();
        self.declare(&w);
        w
    }

    /// The method of `w` declares its history as this case needs it.
    pub(crate) fn declare(self, w: &World) {
        w.rail.set_declaration(
            paykit_sdk::RailDeclaration::new(
                paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
            )
            .with_idempotent(true)
            .with_history(true)
            .with_history_survives_restore(self.running),
        );
    }

    /// The device is lost: the payments of `attempts` stay as this case leaves them.
    pub(crate) fn lose(self, w: &World, attempts: &[AttemptId]) {
        if !self.running {
            for attempt in attempts {
                w.rail.forget_history(attempt);
            }
        }
    }
}

/// The time passes after which an open attempt of this app's is orphaned, so its user can say
/// they can't tell what became of it (Dispatch spec 10.2; Dispatch wire 6.8).
pub(crate) fn orphan_attempts(w: &World) {
    w.clock.advance_ms(4201 * 1000);
}

/// The attempt of a payment the method took and hasn't answered.
pub(crate) fn pending(result: paykit_sdk::Result<PayOutcome>) -> AttemptId {
    match result {
        Ok(PayOutcome::Pending { attempt_id, .. }) => attempt_id,
        other => panic!("{other:?}"),
    }
}

/// Whether `report` lists `attempt` as in doubt. The outcome of a payment still open doesn't
/// count: the host may have acknowledged it, and is then told of it no more.
pub(crate) fn reported(report: &ReconcileReport, attempt: AttemptId) -> bool {
    let mut doubtful = report.doubtful.iter();
    doubtful.any(|doubt| doubt.attempts.contains(&attempt))
}

/// The doubt a payment is refused with, for the user to confirm.
pub(crate) fn doubt_of(result: paykit_sdk::Result<PayOutcome>) -> paykit_sdk::PaymentDoubt {
    match result.unwrap_err().refusal() {
        Some(Refusal::MayBePaid {
            doubt: Some(doubt), ..
        }) => (**doubt).clone(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn test_finish_reconcile_clean_restore_ends_with_no_user_step() {
    // A restore the held cursor judges clean finishes by itself: reconcile mode ends with
    // no confirmation, the hold is lifted, and the restored request pays once.
    let w = World::new();
    let (_shop, [first, _], backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    assert!(app.app().reconcile_mode());
    done(finish_after_receives(&mut app).await);
    assert!(!app.app().reconcile_mode());
    assert_eq!(restore_verdict(&app).await, "clean");
    let view = app.request(&first).await.unwrap();
    assert_eq!(view.status, RequestStatus::Open);
    let paid = app
        .pay_request(&first, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_finish_reconcile_records_still_listing_waits_and_leaves_the_restore_open() {
    // A wallet whose records take more than one read to list: the finish waits while they
    // list, ends nothing and never counts the restore as not clean (Paykit spec 8.3); a
    // later finish ends the mode with the restore clean.
    let w = World::new();
    let scopes = AppScopes::new()
        .pay()
        .allowance_execute()
        .request()
        .manage_contacts()
        .build()
        .unwrap();
    let mut original = w
        .join_with(&w.alice, "wallet", scopes, PaykitConfig::default(), store())
        .await;
    for _ in 0..3 {
        original.receive(None).await.unwrap();
    }
    let backup = original.backup().await.unwrap();
    drop(original);
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let mut waited = false;
    for _ in 0..8 {
        match app.finish_reconcile().await.unwrap() {
            ReconcileFinish::Later => {
                waited = true;
                assert!(app.app().reconcile_mode());
                assert_ne!(restore_verdict(&app).await, "not_clean");
                app.receive(None).await.unwrap();
            }
            ReconcileFinish::Done(_) => break,
        }
    }
    assert!(waited, "the first finish didn't wait for the listing");
    assert!(!app.app().reconcile_mode());
    assert_eq!(restore_verdict(&app).await, "clean");
}

#[tokio::test]
async fn test_finish_reconcile_refused_renewal_is_refused_until_the_next_one() {
    // The signer renewed the app with a scope no protocol of it owns: the app keeps the
    // certificate it holds, and no read lists the records under it while `identity.json`
    // lists the other (Dispatch spec 3.2 step 3). The finish is refused for now, asking and
    // ending nothing; a renewal the app takes lets the reads go on, and it ends the mode by
    // itself.
    let w = World::new();
    let (_shop, _, backup, wallet, _) = backed_up_with_requests(&w).await;
    let mut app = restore_on(&w, &backup, store()).await;
    let held = app.app().cert().clone();
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let mut unowned = scopes.clone();
    unowned.scopes.push("unowned".into());
    let refused = renew(&w, wallet, &unowned, 1_000);
    list(&w, wallet, &held, &refused);
    assert_eq!(finish_refused(&w, &mut app).await, not_listed());
    assert_eq!(app.app().cert().hash(), held.hash());

    let taken = renew(&w, wallet, &scopes, 1_000);
    list(&w, wallet, &refused, &taken);
    crate::unrequested::store_bundle(&w, wallet, &taken);
    finish_after_refusals(&w, &mut app).await;
    assert_eq!(app.app().cert().hash(), taken.hash());
}

#[tokio::test]
async fn test_finish_reconcile_scope_key_not_stored_is_refused_until_the_signer_stores_it() {
    // The signer raised the data epoch and stored no key for the app yet: no read lists the
    // records before it does (Dispatch spec 3.5). The finish names the keys as what it waits
    // for, asking and ending nothing, and ends the mode by itself once they are stored.
    let w = World::new();
    let (_shop, _, backup, wallet, _) = backed_up_with_requests(&w).await;
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let mut app = restore_on(&w, &backup, store()).await;
    assert_eq!(
        finish_refused(&w, &mut app).await,
        Refusal::NotNow(paykit_sdk::NotNowReason::ScopeKeysAwaited)
    );
    crate::unrequested::store_bundle(&w, wallet, &app.app().cert().clone());
    finish_after_refusals(&w, &mut app).await;
}

#[tokio::test]
async fn test_finish_reconcile_feed_unread_past_a_late_key_waits() {
    // A `missed` item owes a listing whose scope key isn't stored yet: the read ends in the
    // middle of the feed, reporting no more to follow. Once the key comes the next read lists
    // the records and stops at its page budget, with items still unread. Neither read got to
    // the end of the feed, whatever an earlier one of the handle did, so the finish waits, and
    // ends the mode only once a read does (Dispatch spec 8.2, 8.3, 12.4).
    for reloaded in [false, true] {
        let w = World::new();
        let (mut shop, _, backup, wallet, _) = backed_up_with_requests(&w).await;
        let config = || {
            PaykitConfig::default().with_app(pubky_dispatch_client::app::AppConfig {
                page_size: 1,
                ..Default::default()
            })
        };
        let rail = || Arc::clone(&w.rail) as Arc<dyn Rail>;
        let storage = store();
        let env = w.env(&w.alice, Arc::clone(&storage));
        let mut app = Paykit::restore(env, config(), &backup, rail(), w.timer())
            .await
            .unwrap();
        for _ in 0..12 {
            let read = app.receive(None).await.unwrap();
            if !read.report.more && !app.app().listing_owed().await.unwrap() {
                break;
            }
        }
        assert!(app.app().reconcile_mode());

        w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
        let now = w.clock.now_ms();
        w.alice.dispatch().push_missed(1, now - 1_000, now);
        for amount in 1..=2 * pubky_dispatch_client::app::FEED_PAGES_PER_READ {
            let draft = draft(&amount.to_string(), w.clock.now_ms());
            request_from(&mut shop, w.alice_id(), draft).await;
        }
        if reloaded {
            drop(app);
            let env = w.env(&w.alice, Arc::clone(&storage));
            app = Paykit::load(env, config(), wallet, rail(), w.timer())
                .await
                .unwrap();
        }
        let mut stopped_short = false;
        for _ in 0..8 {
            let report = app.receive(None).await.unwrap().report;
            if !report.more {
                assert!(!report.stopped && report.held_cursor.is_some());
                stopped_short = app.app().listing_owed().await.unwrap();
                break;
            }
        }
        assert!(stopped_short, "{reloaded}: no read stopped at the listing");

        crate::unrequested::store_bundle(&w, wallet, &app.app().cert().clone());
        let mut waited = 0;
        while app.receive(None).await.unwrap().report.more {
            assert_eq!(
                app.finish_reconcile().await.unwrap(),
                ReconcileFinish::Later,
                "{reloaded}"
            );
            assert!(app.app().reconcile_mode());
            waited += 1;
            assert!(waited < 16, "the feed never ended");
        }
        assert!(waited > 0, "{reloaded}: one read got to the end");
        done(finish_after_receives(&mut app).await);
        assert!(!app.app().reconcile_mode());
    }
}

#[tokio::test]
async fn test_finish_reconcile_loss_followed_by_a_running_handle_waits_for_the_new_feed() {
    // A running wallet had read its feed to the end when its provider was lost, outside
    // reconcile mode or in a restore's, and follows the loss outside a receive, its evidence
    // uploaded and the records listed: none of its reads covered the new service's feed. The
    // finish and the judge of another protocol's end wait for one that does, and nothing goes
    // out before it (Dispatch spec 12.4, 12.6).
    for restored in [false, true] {
        let w = World::new();
        let mut app = if restored {
            let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
            restore_on(&w, &backup, store()).await
        } else {
            w.wallet("wallet").await
        };
        crate::common::finish_listing(&mut app).await;
        let read = app.receive(None).await.unwrap().report;
        assert!(!read.more && !read.stopped && read.held_cursor.is_some());
        assert_eq!(app.app().reconcile_mode(), restored);

        let _next = crate::provider_loss::declare_loss(&w);
        app.app_mut().refresh_identity().await.unwrap();
        app.app_mut().follow_provider().await.unwrap();
        while app.app_mut().list_collections().await.unwrap() {}
        let loss = app.app().recovery_info().await.unwrap().expect("the loss");
        assert!(
            loss.step > pubky_dispatch_client::app::RecoveryStep::Upload,
            "{loss:?}"
        );
        assert!(!app.app().listing_owed().await.unwrap());
        assert!(app.app().reconcile_mode());
        let requests = w.router.log().len();
        assert_eq!(
            app.finish_reconcile().await.unwrap(),
            ReconcileFinish::Later,
            "{restored}"
        );
        assert!(
            app.protocol_reconcile_held("other").await.unwrap(),
            "{restored}"
        );
        assert_eq!(w.router.log().len(), requests);
        assert!(app.app().reconcile_mode());
        done(finish_after_receives(&mut app).await);
        assert!(!app.app().reconcile_mode());
    }
}

#[tokio::test]
async fn test_finish_reconcile_unresolved_payment_ends_and_stays_held() {
    // A payment handed off and not resolved holds no end, made before the backup or after
    // it: the finish ends reconcile mode and reports it, and its obligation stays held on its
    // own row, "may be paid", until the user resolves it there (Dispatch spec 12.4 step 2.4;
    // Paykit spec 7.2, 7.3).
    for case in LeftOpen::ALL {
        for resolution in [Resolution::Done, Resolution::Unknown] {
            Box::pin(unresolved_payment_stays_held(case, resolution)).await;
        }
    }
}

/// What the payment method says of a payment a restore left open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookup {
    /// It still runs.
    Running,
    /// It can't tell for now, as while its node syncs.
    Unavailable,
    /// It refuses to look the payment up.
    Refused,
}

#[tokio::test]
async fn test_finish_reconcile_lists_an_open_payment_as_doubtful_until_it_ends() {
    // A payment the restore leaves open, made before the backup or after it, with a method
    // whose history survives a restore. Every report lists it as one that may be paid, also
    // once the host has acknowledged its open outcome and is told of that no more, until the
    // payment ends (Paykit spec 7.2, 7.3).
    for journaled in [true, false] {
        for lookup in [Lookup::Running, Lookup::Unavailable, Lookup::Refused] {
            Box::pin(lists_an_open_payment(journaled, lookup)).await;
        }
    }
}

/// `journaled`: the payment was made before the backup, whose journal holds it.
async fn lists_an_open_payment(journaled: bool, lookup: Lookup) {
    let case = format!("journaled {journaled}, {lookup:?}");
    let w = LeftOpen::of(journaled, true).world();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let before = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let open = wallet.pay_request(&request, PayOptions::default()).await;
    let attempt = pending(open.outcome);
    let after = wallet.backup().await.unwrap();
    drop(wallet);
    let silent = |silent: bool| match lookup {
        Lookup::Running => {}
        Lookup::Unavailable => w.rail.set_lookup_unavailable(&attempt, silent),
        Lookup::Refused => w.rail.set_lookup_refused(&attempt, silent),
    };
    silent(true);
    let backup = if journaled { after } else { before };
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let listed = |report: &ReconcileReport| -> Vec<AttemptId> {
        let doubtful = report.doubtful.iter();
        doubtful.flat_map(|doubt| doubt.attempts.clone()).collect()
    };
    let report = finished(&mut app).await;
    assert_eq!(listed(&report), [attempt], "{case}: {report:?}");

    let mut acknowledged = 0;
    for round in 0..2 {
        let resumed = app.resume_payments().await;
        assert_eq!(resumed.is_err(), lookup == Lookup::Refused, "{resumed:?}");
        for outcome in app.payment_outcomes().await.unwrap() {
            assert_eq!(outcome.attempt_id(), attempt, "{case}: {outcome:?}");
            app.acknowledge_payment_outcome(&outcome).await.unwrap();
            acknowledged += 1;
        }
        let report = app.reconcile().await.unwrap();
        assert!(report.resolved.is_empty(), "{case}, {round}: {report:?}");
        assert_eq!(listed(&report), [attempt], "{case}, {round}: {report:?}");
    }
    // The host is told once that it is open, where the method says so.
    assert!(acknowledged <= 1, "{case}: {acknowledged}");
    if lookup == Lookup::Running {
        assert_eq!(acknowledged, 1, "{case}");
    }

    silent(false);
    w.rail.settle(&attempt, true);
    app.resume_payments().await.unwrap();
    let report = app.reconcile().await.unwrap();
    assert!(report.doubtful.is_empty(), "{case}: {report:?}");
    let paid = app.request(&request).await.unwrap().status;
    assert_eq!(paid, RequestStatus::Paid, "{case}");
    assert_eq!(w.rail.pay_calls(&attempt), 1, "{case}");
}

#[tokio::test]
async fn test_finish_reconcile_payment_the_method_cannot_answer_for_holds_only_itself() {
    // Alice pays bob after her backup, and her phone is lost before the outcome is written.
    // On the new one the method can't yet say what became of that payment, as while its node
    // syncs. The restore ends all the same: that payment is shown as one that may be paid,
    // and another request is paid. A resume asks about it again, also after a reload, and
    // finishes it once the method answers (Paykit spec 7.2, 7.3; Dispatch spec 12.4).
    for paid in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let now = w.clock.now_ms();
        let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
        let other = request_from(&mut shop, w.alice_id(), draft("2", now)).await;
        wallet.receive(None).await.unwrap();
        let backup = wallet.backup().await.unwrap();
        w.rail.next(Behaviour::Hang);
        let open = wallet.pay_request(&request, PayOptions::default()).await;
        let attempt = pending(open.outcome);
        let id = wallet.app_id();
        drop(wallet);
        w.rail.set_lookup_unavailable(&attempt, true);
        let storage = store();
        let mut app = restore_on(&w, &backup, Arc::clone(&storage)).await;
        app.receive(None).await.unwrap();
        let report = finished(&mut app).await;
        assert!(reported(&report, attempt), "{report:?}");
        assert!(!app.app().reconcile_mode());

        let status = async |app: &Paykit| app.request(&request).await.unwrap().status;
        assert_eq!(status(&app).await, RequestStatus::MayBePaid);
        let again = app.pay_request(&request, PayOptions::default()).await;
        assert!(again.outcome.is_err(), "{again:?}");
        let paid_other = app.pay_request(&other, PayOptions::default()).await;
        assert!(
            matches!(paid_other.outcome, Ok(PayOutcome::Paid { .. })),
            "{paid_other:?}"
        );

        // Asked again at each resume, which tells nothing new meanwhile.
        for reload in [false, true] {
            if reload {
                drop(app);
                app = w
                    .load_on_clock(&w.alice, Arc::clone(&storage), id, Arc::clone(&w.clock))
                    .await;
                app.receive(None).await.unwrap();
            }
            let asked = w.rail.lookups_asked(&attempt);
            app.resume_payments().await.unwrap();
            assert!(w.rail.lookups_asked(&attempt) > asked, "reload {reload}");
            assert_eq!(status(&app).await, RequestStatus::MayBePaid);
        }
        w.rail.settle(&attempt, paid);
        w.rail.set_lookup_unavailable(&attempt, false);
        app.resume_payments().await.unwrap();
        let told = if paid {
            RequestStatus::Paid
        } else {
            RequestStatus::Open
        };
        assert_eq!(status(&app).await, told);
        assert_eq!(w.rail.all_pay_calls().len(), 2);
        assert_eq!(w.rail.pay_calls(&attempt), 1);
    }
}

/// The resume tells the method's refusal of one payment's lookup, which no later try passes.
async fn resume_tells_the_refusal(app: &mut Paykit) {
    let told = app.resume_payments().await;
    assert!(
        matches!(
            told,
            Err(paykit_sdk::PaykitError::Rail(
                paykit_sdk::RailError::Refused(_)
            ))
        ),
        "{told:?}"
    );
}

#[tokio::test]
async fn test_finish_reconcile_payment_the_method_refuses_to_look_up_holds_only_itself() {
    // As above, but the method refuses the lookup, at every try, of a payment the backup shows
    // open or of one made after it. The restore ends beside it and another request is paid,
    // while each resume tells the host the reason (Paykit spec 7.2, 7.3).
    for journaled in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let now = w.clock.now_ms();
        let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
        let other = request_from(&mut shop, w.alice_id(), draft("2", now)).await;
        wallet.receive(None).await.unwrap();
        let before = wallet.backup().await.unwrap();
        w.rail.next(Behaviour::Hang);
        let open = wallet.pay_request(&request, PayOptions::default()).await;
        let attempt = pending(open.outcome);
        let after = wallet.backup().await.unwrap();
        drop(wallet);
        w.rail.set_lookup_refused(&attempt, true);
        let backup = if journaled { after } else { before };
        let mut app = restore_on(&w, &backup, store()).await;
        app.receive(None).await.unwrap();
        let report = finished(&mut app).await;
        assert!(
            reported(&report, attempt),
            "journaled {journaled}: {report:?}"
        );
        assert!(!app.app().reconcile_mode());
        let paid = app.pay_request(&other, PayOptions::default()).await;
        assert!(
            matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
            "journaled {journaled}: {paid:?}"
        );
        let status = async |app: &Paykit| app.request(&request).await.unwrap().status;
        assert_eq!(status(&app).await, RequestStatus::MayBePaid);
        resume_tells_the_refusal(&mut app).await;
        // An explicit reconcile lists it too, with no error of its own.
        let again = app.reconcile().await.unwrap();
        assert!(reported(&again, attempt), "{again:?}");

        w.rail.settle(&attempt, true);
        w.rail.set_lookup_refused(&attempt, false);
        app.resume_payments().await.unwrap();
        assert_eq!(status(&app).await, RequestStatus::Paid);
        assert_eq!(w.rail.pay_calls(&attempt), 1);
        assert_eq!(w.rail.all_pay_calls().len(), 2);
    }
}

#[tokio::test]
async fn test_finish_reconcile_running_payment_after_the_backup_ends_at_a_later_resume() {
    // A payment made after the backup, which the method still reports running when the restore
    // ends. The host reads and resumes as at every start, with no other reconcile: once the payment
    // completes, its outcome is written and its proof reaches the shop; one that failed frees
    // its request (Paykit spec 7.2, 7.3).
    for paid in [true, false] {
        let w = LeftOpen::of(false, true).world();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let now = w.clock.now_ms();
        let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
        wallet.receive(None).await.unwrap();
        let backup = wallet.backup().await.unwrap();
        w.rail.next(Behaviour::Hang);
        let open = wallet.pay_request(&request, PayOptions::default()).await;
        let attempt = pending(open.outcome);
        let id = wallet.app_id();
        drop(wallet);
        let storage = store();
        let mut app = restore_on(&w, &backup, Arc::clone(&storage)).await;
        app.receive(None).await.unwrap();
        let report = finished(&mut app).await;
        assert!(reported(&report, attempt), "{report:?}");
        drop(app);

        let mut app = w
            .load_on_clock(&w.alice, Arc::clone(&storage), id, Arc::clone(&w.clock))
            .await;
        app.receive(None).await.unwrap();
        app.resume_payments().await.unwrap();
        let status = async |app: &Paykit| app.request(&request).await.unwrap().status;
        assert_eq!(status(&app).await, RequestStatus::MayBePaid);
        w.rail.settle(&attempt, paid);
        app.resume_payments().await.unwrap();
        app.flush().await.unwrap();
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        let sale = sales.iter().next().unwrap();
        if paid {
            assert_eq!(status(&app).await, RequestStatus::Paid);
            assert_eq!(sale.attempt_id, Some(attempt));
        } else {
            assert_eq!(status(&app).await, RequestStatus::Open);
            assert_eq!(sale.attempt_id, None);
        }
        assert_eq!(w.rail.all_pay_calls().len(), 1);
    }
}

/// How the call of a handoff ends that still ran when the restore ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallEnds {
    Paid,
    Failed,
    Refused,
}

#[tokio::test]
async fn test_finish_reconcile_running_call_holds_only_itself_until_its_answer() {
    // The method's call for a payment still runs while the wallet is restored, from a backup
    // taken before the payment or after it, and the method's history doesn't hold it yet. The
    // restore ends, every report lists that payment as one that may be paid, and another
    // request is paid meanwhile. The call's own answer then ends it once, at the next resume
    // and with no other reconcile, also where the history doesn't survive a restore (Paykit
    // spec 7.2, 7.3).
    for case in LeftOpen::ALL {
        // The method says that the call runs, or that the payment is pending too.
        for pending_told in [false, true] {
            for ends in [CallEnds::Paid, CallEnds::Failed, CallEnds::Refused] {
                Box::pin(call_outlives_a_restore(case, pending_told, ends)).await;
            }
        }
    }
}

async fn call_outlives_a_restore(case: LeftOpen, pending_told: bool, ends: CallEnds) {
    let named = format!("{case:?}, {pending_told}, {ends:?}");
    let w = case.world();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let now = w.clock.now_ms();
    let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
    let other = request_from(&mut shop, w.alice_id(), draft("2", now)).await;
    wallet.receive(None).await.unwrap();
    let before = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let open = wallet.pay_request(&request, PayOptions::default()).await;
    let attempt = pending(open.outcome);
    let after = wallet.backup().await.unwrap();
    drop(wallet);
    w.rail.settle(&attempt, true);
    let made = w.rail.payment(attempt).await.unwrap().unwrap();
    w.rail.forget_history(&attempt);
    w.rail.set_handoff_running(&attempt, true);
    if pending_told {
        w.rail.keep_handoff_answer(&attempt, RailOutcome::Pending);
    }

    let backup = if case.journaled { after } else { before };
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let report = finished(&mut app).await;
    assert!(reported(&report, attempt), "{named}: {report:?}");
    let paid = app.pay_request(&other, PayOptions::default()).await.outcome;
    assert!(
        matches!(paid, Ok(PayOutcome::Paid { .. })),
        "{named}: {paid:?}"
    );
    let ended = |outcomes: &[PayOutcome]| {
        let of_attempt = outcomes.iter().filter(|o| o.attempt_id() == attempt);
        of_attempt
            .filter(|o| !matches!(o, PayOutcome::Pending { .. } | PayOutcome::Uncertain { .. }))
            .cloned()
            .collect::<Vec<_>>()
    };
    for _ in 0..2 {
        let resumed = app.resume_payments().await.unwrap();
        assert!(ended(&resumed).is_empty(), "{named}: {resumed:?}");
        let again = app.pay_request(&request, PayOptions::default()).await;
        assert!(again.outcome.is_err(), "{named}: {again:?}");
        let report = app.reconcile().await.unwrap();
        assert!(reported(&report, attempt), "{named}: {report:?}");
    }

    w.rail.set_handoff_running(&attempt, false);
    match ends {
        CallEnds::Paid => w.rail.keep_handoff_answer(&attempt, made),
        CallEnds::Failed => w.rail.keep_handoff_answer(&attempt, RailOutcome::Failed),
        CallEnds::Refused => w.rail.keep_handoff_refusal(&attempt),
    }
    let resumed = app.resume_payments().await.unwrap();
    let paid = ends == CallEnds::Paid;
    assert!(
        matches!(
            (ended(&resumed).as_slice(), paid),
            ([PayOutcome::Paid { .. }], true) | ([PayOutcome::Failed { .. }], false)
        ),
        "{named}: {resumed:?}"
    );
    let told = app.payment_outcomes().await.unwrap();
    assert_eq!(ended(&told).len(), 1, "{named}: {told:?}");
    for outcome in &told {
        app.acknowledge_payment_outcome(outcome).await.unwrap();
    }
    let resumed = app.resume_payments().await.unwrap();
    assert!(ended(&resumed).is_empty(), "{named}: {resumed:?}");
    let report = app.reconcile().await.unwrap();
    assert!(report.doubtful.is_empty(), "{named}: {report:?}");
    assert_eq!(w.rail.pay_calls(&attempt), 1, "{named}");
    assert_eq!(w.rail.all_pay_calls().len(), 2, "{named}");

    app.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let sale = sales
        .iter()
        .find(|sale| sale.request_hash == Some(request.request_hash))
        .unwrap();
    assert_eq!(sale.attempt_id, paid.then_some(attempt), "{named}");
    let status = app.request(&request).await.unwrap().status;
    if paid {
        assert_eq!(status, RequestStatus::Paid, "{named}");
    } else {
        // Nothing was paid, so the request can be paid.
        assert_eq!(status, RequestStatus::Open, "{named}");
        let again = app.pay_request(&request, PayOptions::default()).await;
        assert!(
            matches!(again.outcome, Ok(PayOutcome::Paid { .. })),
            "{named}: {again:?}"
        );
    }
}

#[tokio::test]
async fn test_finish_reconcile_payment_with_no_answer_and_no_destination_stays_in_doubt() {
    // As above for a request with two endpoints: the records can't tell which one was paid, so
    // no entry can be made for the payment. It is shown as one that may be paid, the restore
    // ends, and the next reconcile asks about it again.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut two = draft("1", w.clock.now_ms());
    if let paykit_lib::bodies::RequestDestination::Endpoints(endpoints) = &mut two.destination {
        endpoints.insert(
            crate::common::endpoint("btc-bitcoin-p2wpkh"),
            paykit_lib::PaymentEndpointPayload::new("bc1qrequest").unwrap(),
        );
    }
    let request = request_from(&mut shop, w.alice_id(), two).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let open = wallet.pay_request(&request, PayOptions::default()).await;
    let attempt = pending(open.outcome);
    drop(wallet);
    w.rail.set_lookup_unavailable(&attempt, true);
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let report = finished(&mut app).await;
    assert!(reported(&report, attempt), "{report:?}");
    assert!(!app.app().reconcile_mode());
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    let asked = w.rail.lookups_asked(&attempt);
    let again = app.reconcile().await.unwrap();
    assert!(reported(&again, attempt), "{again:?}");
    assert!(w.rail.lookups_asked(&attempt) > asked);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

async fn unresolved_payment_stays_held(case: LeftOpen, resolution: Resolution) {
    let w = case.world();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let before = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let paid = wallet.pay_request(&request, PayOptions::default()).await;
    let attempt = pending(paid.outcome);
    let after = wallet.backup().await.unwrap();
    drop(wallet);
    case.lose(&w, &[attempt]);
    let backup = if case.journaled { after } else { before };
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let report = done(finish_after_receives(&mut app).await).expect("the report");
    assert!(reported(&report, attempt), "{case:?}: {report:?}");
    assert!(!app.app().reconcile_mode());
    if !case.journaled {
        // The held cursor was clean, though the backup lacks the payment: that verdict covers
        // the feed entries passed since, not the payments made (Dispatch spec 12.4).
        assert_eq!(restore_verdict(&app).await, "clean", "{case:?}");
    }

    // Held: the row says so, a resume repeats nothing, and no payment by hand goes, there
    // being no confirmation that passes an open attempt.
    let row = |view: paykit_sdk::RequestView| view.status;
    assert_eq!(
        row(app.request(&request).await.unwrap()),
        RequestStatus::MayBePaid,
        "{case:?}"
    );
    app.resume_payments().await.unwrap();
    let refused = app
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert!(
        matches!(
            refused.as_ref().unwrap_err().refusal(),
            Some(Refusal::PaymentInProgress)
        ),
        "{case:?}: {refused:?}"
    );
    // A reconcile lists it again, whenever the host asks.
    let again = app.reconcile().await.unwrap();
    assert!(reported(&again, attempt), "{case:?}: {again:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1, "{case:?}");

    // The user resolves it on its row, after the end.
    let key = paykit_lib::derive::request_obligation(
        app.app().naming_key(),
        &request.payee,
        &request.request_hash,
        0,
    );
    if resolution == Resolution::Unknown {
        orphan_attempts(&w);
        let refused = app
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        assert!(refused.is_err(), "{case:?}: {refused:?}");
    }
    app.resolve_attempt(&key, attempt, resolution, UserConfirmed::new())
        .await
        .unwrap();
    if resolution == Resolution::Done {
        assert_eq!(
            row(app.request(&request).await.unwrap()),
            RequestStatus::Paid
        );
        assert_eq!(w.rail.all_pay_calls().len(), 1, "{case:?}");
        return;
    }
    // Unknown leaves the obligation in doubt: only the user's confirmation of that doubt
    // passes it, for one payment.
    assert_eq!(
        row(app.request(&request).await.unwrap()),
        RequestStatus::MayBePaid
    );
    app.resume_payments().await.unwrap();
    let doubt = doubt_of(
        app.pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(doubt.unknown, vec![attempt], "{case:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1, "{case:?}");
    let confirmed = PayOptions::default().with_may_be_paid_confirmed(doubt);
    let paid = app.pay_request(&request, confirmed).await.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_ne!(paid.attempt_id(), attempt);
    assert_eq!(w.rail.pay_calls(&attempt), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 2, "{case:?}");
}

#[tokio::test]
async fn test_finish_reconcile_restored_attempt_no_claim_lists_ends_and_stays_held() {
    // The backup holds an attempt whose batch hadn't reached the Dispatch: no claim lists it,
    // which proves nothing, as the wallet may have paid it since. The finish ends, the row
    // reads "may be paid", and a payment by hand goes only over that doubt (Paykit spec 7.2,
    // 8.4).
    let w = LeftOpen::of(true, false).world();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    let unsent = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert!(!matches!(unsent, Ok(PayOutcome::Paid { .. })), "{unsent:?}");
    let attempt = wallet.payments().await.unwrap()[0].attempt_id;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let report = done(finish_after_receives(&mut app).await).expect("the report");
    assert!(reported(&report, attempt), "{report:?}");
    assert!(!app.app().reconcile_mode());
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    app.resume_payments().await.unwrap();
    let doubt = doubt_of(
        app.pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(doubt.restored, vec![attempt]);
    assert!(w.rail.all_pay_calls().is_empty());

    // The report lists it with its request, also once the host acknowledged its outcome,
    // until the user resolves it.
    for outcome in app.payment_outcomes().await.unwrap() {
        app.acknowledge_payment_outcome(&outcome).await.unwrap();
    }
    let report = app.reconcile().await.unwrap();
    assert!(report.resolved.is_empty(), "{report:?}");
    let [doubtful] = report.doubtful.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(doubtful.attempts, [attempt]);
    assert_eq!(doubtful.payee, Some(request.payee));
    assert_eq!(doubtful.request_hash, Some(request.request_hash));
    let (key, confirmed) = (doubtful.obligation, UserConfirmed::new());
    app.resolve_attempt(&key, attempt, Resolution::Failed, confirmed)
        .await
        .unwrap();
    let report = app.reconcile().await.unwrap();
    assert!(report.doubtful.is_empty(), "{report:?}");
    let status = app.request(&request).await.unwrap().status;
    assert_eq!(status, RequestStatus::Open);
}

#[tokio::test]
async fn test_finish_reconcile_restored_attempt_shows_before_the_other_wallets_payment() {
    // The wallet's restored attempt reached no claim, and the phone's payment of the same
    // request is open on it: the wallet's row reads "may be paid" until the user resolves
    // the restored attempt, and only then that the other wallet handles it (Paykit spec 7.2).
    let w = LeftOpen::of(true, false).world();
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    w.alice.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    let _ = wallet.pay_request(&request, PayOptions::default()).await;
    let attempt = wallet.payments().await.unwrap()[0].attempt_id;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    w.rail.next(Behaviour::Hang);
    pending(
        phone
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );

    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let report = done(finish_after_receives(&mut app).await).expect("the report");
    assert!(reported(&report, attempt), "{report:?}");
    let status = app.request(&request).await.unwrap().status;
    assert_eq!(status, RequestStatus::MayBePaid);
    let key = paykit_lib::derive::request_obligation(
        app.app().naming_key(),
        &request.payee,
        &request.request_hash,
        0,
    );
    app.resolve_attempt(&key, attempt, Resolution::Failed, UserConfirmed::new())
        .await
        .unwrap();
    let status = app.request(&request).await.unwrap().status;
    assert_eq!(status, RequestStatus::BeingHandledByOtherWallet);
}

#[tokio::test]
async fn test_finish_reconcile_clock_behind_the_restore_ends_not_clean() {
    // The device clock steps back between the restore and its first read: no read brings
    // the held cursor's verdict, so the finish ends the mode all the same, counting the
    // restore as not clean (Dispatch spec 12.4, "The held cursor"; Paykit spec 7.2).
    let w = World::new();
    let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
    let device = Arc::new(TestClock::new(w.clock.now_ms()));
    let mut env = w.env(&w.alice, store());
    env.clock = Arc::clone(&device) as Arc<dyn Clock>;
    let mut app = Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    device.set_ms(device.now_ms() - 60_000);
    app.receive(None).await.unwrap();
    done(finish_after_receives(&mut app).await);
    assert!(!app.app().reconcile_mode());
    assert_eq!(restore_verdict(&app).await, "not_clean");
}

#[tokio::test]
async fn test_finish_reconcile_asks_nothing_of_a_registration_since_the_backup() {
    // The original device registered a receive key after the backup: the restore takes that
    // registration as its own, so the finish ends the mode with no one asked (Dispatch spec
    // 12.4).
    let w = World::new();
    let mut original = w.wallet("wallet").await;
    original.receive(None).await.unwrap();
    let backup = original.backup().await.unwrap();
    assert!(original.app_mut().rotate().await.unwrap());
    drop(original);
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    done(finish_after_receives(&mut app).await);
    assert!(!app.app().reconcile_mode());
    app.app().may_attempt(false).unwrap();
}

#[tokio::test]
async fn test_finish_reconcile_before_the_end_of_the_feed_waits() {
    // Read one item a page, the restore's first reads leave more to follow: a later page may
    // still bring what the client judges the restore by, so the finish waits, whatever the
    // reads so far show, and ends the mode once a read reached the end (Dispatch spec 12.4).
    let w = World::new();
    let mut original = w.wallet("wallet").await;
    original.receive(None).await.unwrap();
    let backup = original.backup().await.unwrap();
    let mut shop = w.shop().await;
    for amount in 1..=2 * pubky_dispatch_client::app::FEED_PAGES_PER_READ {
        let draft = draft(&amount.to_string(), w.clock.now_ms());
        request_from(&mut shop, w.alice_id(), draft).await;
    }
    drop(original);
    let config = PaykitConfig::default().with_app(pubky_dispatch_client::app::AppConfig {
        page_size: 1,
        ..Default::default()
    });
    let mut app = Paykit::restore(
        w.env(&w.alice, store()),
        config,
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let mut waited = 0;
    while app.receive(None).await.unwrap().report.more {
        assert_eq!(
            app.finish_reconcile().await.unwrap(),
            ReconcileFinish::Later
        );
        assert!(app.app().reconcile_mode());
        waited += 1;
        assert!(waited < 16, "the feed never ended");
    }
    assert!(waited > 0, "the feed ended at the first page");
    done(finish_after_receives(&mut app).await);
    assert!(!app.app().reconcile_mode());
}

/// The record a wallet can't open, in [`restored_beside_a_record_awaiting_its_key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sealed {
    /// The payer record of the first request.
    Request,
    /// As [`Self::Request`], with a payment of it begun before the backup, whose outcome the
    /// method shows only after it.
    PaidBeforeBackup,
    /// As [`Self::PaidBeforeBackup`], with the payment begun after the backup.
    PaidAfterBackup,
    /// Bob's Private Payment List.
    PaymentList,
    /// The identity's block floor.
    BlockFloor,
}

/// Alice's wallet restored with bob's two requests, the record `sealed` names sealed by her
/// phone under a scope key the wallet doesn't hold, and nothing of hers read yet but the feed.
/// With `ended`, the user ended reconcile mode before the wallet reconciled, so its payer pass
/// is still owed (Paykit spec 7.3). The shop comes too, and the wallet's certificate.
async fn restored_beside_a_record_awaiting_its_key(
    w: &World,
    sealed: Sealed,
    ended: bool,
) -> (Paykit, Paykit, [paykit_sdk::RequestRef; 2]) {
    use crate::unrequested::{store_bundle, store_bundle_from};
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let other = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    let target = if sealed == Sealed::PaymentList {
        let apps = [wallet.app_id(), phone.app_id()];
        let version = crate::common::list_version(1, 1);
        w.list_to_alice(&mut shop, &apps, version).await;
        crate::local_state::lists_of(w, &shop.app_id())
    } else if sealed == Sealed::BlockFloor {
        crate::blocked_return::floor_record(w)
    } else {
        crate::outcome_record::payer_record(&first)
    };
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let mut backup = wallet.backup().await.unwrap();
    if matches!(sealed, Sealed::PaidBeforeBackup | Sealed::PaidAfterBackup) {
        w.rail.next(Behaviour::Hang);
        let pending = wallet.pay_request(&first, PayOptions::default()).await;
        let PayOutcome::Pending { attempt_id, .. } = pending.outcome.unwrap() else {
            panic!("the payment isn't open");
        };
        if sealed == Sealed::PaidBeforeBackup {
            backup = wallet.backup().await.unwrap();
        }
        w.rail.settle(&attempt_id, true);
    }
    let (wallet_app, cert) = (wallet.app_id(), wallet.app().cert().clone());
    drop(wallet);
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    store_bundle(w, phone.app_id(), &phone.app().cert().clone());
    for _ in 0..2 {
        phone.receive(None).await.unwrap();
    }
    let app = phone.app_mut();
    let value = if sealed == Sealed::BlockFloor {
        let floor = paykit_lib::records::BlockFloorRecord::new(w.clock.now_ms());
        floor.to_json().unwrap()
    } else {
        let held = app.read_record(&target).await.unwrap().unwrap();
        held.content.value().unwrap().to_vec()
    };
    let op = app
        .record_op(&target, Some(&value), Vec::new())
        .await
        .unwrap();
    app.submit_batch(pubky_dispatch_client::app::OpBatch::for_protocol("paykit").entry(op))
        .await
        .unwrap();
    w.alice.next_doc(|body| body.data_epoch += 1).unwrap();
    let newest = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    store_bundle_from(w, wallet_app, &cert, newest);
    let mut app = restore_on(w, &backup, store()).await;
    if ended {
        end_alone(&mut app).await;
    }
    for _ in 0..3 {
        app.receive(None).await.unwrap();
    }
    (app, shop, [first, other])
}

/// End Paykit's part of reconcile mode with no payer pass, as a finish stopped right after its
/// end leaves the wallet.
async fn end_alone(app: &mut Paykit) {
    for _ in 0..3 {
        app.receive(None).await.unwrap();
    }
    assert!(app.app_mut().end_reconcile_for("paykit").await.unwrap());
    assert!(!app.app().reconcile_mode());
}

/// A payment of `request` by hand, over what a restore asks the user to confirm.
async fn paid_by_hand(
    app: &mut Paykit,
    request: &paykit_sdk::RequestRef,
) -> paykit_sdk::Result<PayOutcome> {
    let options = crate::common::over_hold(app, request).await;
    app.pay_request(request, options).await.outcome
}

#[tokio::test]
async fn test_finish_reconcile_ends_beside_a_record_awaiting_its_key() {
    // A record sealed under a scope key the app doesn't hold may never open (Dispatch spec
    // 3.5). It holds its own payment alone: the finish ends by itself, in reconcile mode and
    // where only the payer pass is owed, another request is paid, and the sealed one is refused however
    // it is asked for, its money never moving twice (Paykit spec 7.3). A sealed block floor
    // holds automatic payments alone.
    for sealed in [
        Sealed::Request,
        Sealed::PaidBeforeBackup,
        Sealed::PaidAfterBackup,
        Sealed::PaymentList,
        Sealed::BlockFloor,
    ] {
        for ended in [false, true] {
            let w = World::new();
            let (mut app, _shop, [first, other]) =
                restored_beside_a_record_awaiting_its_key(&w, sealed, ended).await;
            let begun = w.rail.all_pay_calls().len();
            let report = done(finish_after_receives(&mut app).await);
            assert!(report.is_some(), "{sealed:?} {ended}");
            assert!(!app.app().reconcile_mode(), "{sealed:?}");

            let paid = paid_by_hand(&mut app, &other).await.unwrap();
            assert!(
                matches!(paid, PayOutcome::Paid { .. }),
                "{sealed:?}: {paid:?}"
            );
            if sealed == Sealed::BlockFloor {
                // Its key brings the floor. Until then a one-time request is paid by hand alone.
                assert!(app.request(&first).await.unwrap().manual_only);
                let paid = paid_by_hand(&mut app, &first).await.unwrap();
                assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
            } else if sealed != Sealed::PaymentList {
                for refused in [
                    app.pay_request(&first, PayOptions::default()).await.outcome,
                    paid_by_hand(&mut app, &first).await,
                ] {
                    let refused = refused.unwrap_err();
                    assert_eq!(
                        refused.refusal(),
                        Some(&Refusal::NotNow(paykit_sdk::NotNowReason::ValueAwaitsKey)),
                        "{sealed:?} {ended}"
                    );
                }
            }
            let paid = 1 + usize::from(sealed == Sealed::BlockFloor);
            assert_eq!(w.rail.all_pay_calls().len(), begun + paid, "{sealed:?}");

            // The key never comes: a later finish has nothing to do and sends nothing.
            let requests = w.router.log().len();
            assert_eq!(done(app.finish_reconcile().await.unwrap()), None);
            assert_eq!(w.router.log().len(), requests, "{sealed:?}");
        }
    }
}

#[tokio::test]
async fn test_finish_reconcile_reads_a_record_once_its_key_comes() {
    // A payment made after the backup shows only on its claim, and only the sealed record
    // leads there. The finish that ended without it runs again once the key is there: the
    // payment is reported, its proof goes to the payee, and nothing is paid again (Paykit
    // spec 7.2, 7.3).
    let w = World::new();
    let (mut app, mut shop, [first, _]) =
        restored_beside_a_record_awaiting_its_key(&w, Sealed::PaidAfterBackup, false).await;
    done(finish_after_receives(&mut app).await);
    let cert = app.app().cert().clone();
    crate::unrequested::store_bundle(&w, app.app_id(), &cert);
    for _ in 0..3 {
        app.receive(None).await.unwrap();
    }
    // Open now, before the finish looked: the claim itself refuses a second payment.
    let refused = paid_by_hand(&mut app, &first).await;
    assert!(refused.is_err(), "{refused:?}");

    let report = done(app.finish_reconcile().await.unwrap()).expect("a report");
    app.flush().await.unwrap();
    assert!(
        matches!(report.resolved.as_slice(), [PayOutcome::Paid { .. }]),
        "{report:?}"
    );
    assert!(report.doubtful.is_empty(), "{report:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    app.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let sale = sales
        .iter()
        .find(|sale| sale.request_hash == Some(first.request_hash));
    assert!(sale.is_some_and(|s| s.attempt_id.is_some()), "{sales:?}");
    assert_eq!(done(app.finish_reconcile().await.unwrap()), None);
}

#[tokio::test]
async fn test_finish_reconcile_after_each_receive_reports_a_payment_whose_key_comes_later() {
    // The host calls the finish after each receive, also once it answered `Done`, as the guide
    // says. While the key is missing such a call sends and writes nothing. The call after the
    // receive that brings the key reports the payment, and the ones after it do nothing again
    // (Paykit spec 7.2, 7.3).
    let w = World::new();
    let (mut app, mut shop, [first, _]) =
        restored_beside_a_record_awaiting_its_key(&w, Sealed::PaidAfterBackup, false).await;
    done(finish_after_receives(&mut app).await);
    for _ in 0..3 {
        app.receive(None).await.unwrap();
        let requests = w.router.log().len();
        assert_eq!(done(app.finish_reconcile().await.unwrap()), None);
        assert_eq!(w.router.log().len(), requests);
    }
    let cert = app.app().cert().clone();
    crate::unrequested::store_bundle(&w, app.app_id(), &cert);
    let mut reports = Vec::new();
    for _ in 0..4 {
        app.receive(None).await.unwrap();
        reports.extend(done(app.finish_reconcile().await.unwrap()));
        app.flush().await.unwrap();
    }
    assert!(
        matches!(reports.as_slice(), [report]
            if matches!(report.resolved.as_slice(), [PayOutcome::Paid { .. }])),
        "{reports:?}"
    );
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    let sale = sales
        .iter()
        .find(|sale| sale.request_hash == Some(first.request_hash));
    assert!(sale.is_some_and(|s| s.attempt_id.is_some()), "{sales:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_finish_reconcile_payer_pass_not_owed_without_the_pay_scope() {
    // The key of a sealed payer record came, so a payer pass is due for it, and the wallet was
    // renewed without `paykit_pay`, under which none runs. The finish has nothing to do, however
    // often it is called. Once the wallet has the scope back, the pass reports the payment the
    // record leads to, once (Paykit spec 7.3).
    let w = World::new();
    let (mut app, _shop, _) =
        restored_beside_a_record_awaiting_its_key(&w, Sealed::PaidAfterBackup, false).await;
    done(finish_after_receives(&mut app).await);
    crate::unrequested::store_bundle(&w, app.app_id(), &app.app().cert().clone());
    app.receive(None).await.unwrap();

    renewed_as(&w, &mut app, AppScopes::new().contacts()).await;
    let requests = w.router.log().len();
    for _ in 0..2 {
        assert_eq!(done(app.finish_reconcile().await.unwrap()), None);
    }
    assert_eq!(w.router.log().len(), requests);

    renewed_as(&w, &mut app, AppScopes::new().pay().manage_contacts()).await;
    let report = finished(&mut app).await;
    assert!(
        matches!(report.resolved.as_slice(), [PayOutcome::Paid { .. }]),
        "{report:?}"
    );
    assert_eq!(done(app.finish_reconcile().await.unwrap()), None);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The signer renews `app` with `scopes`, and the app runs under the new certificate.
async fn renewed_as(w: &World, app: &mut Paykit, scopes: AppScopes) {
    let held = app.app().cert().clone();
    let next = renew(w, app.app_id(), &scopes.build().unwrap(), 1_000);
    list(w, app.app_id(), &held, &next);
    crate::unrequested::store_bundle(w, app.app_id(), &next);
    crate::common::finish_listing(app).await;
    assert_eq!(app.app().cert().hash(), next.hash());
}

#[tokio::test]
async fn test_finish_reconcile_refusal_no_owed_read_explains_is_told() {
    // The restored wallet read its feed to the end and listed its records. A read its host then
    // began, as for a notification, and hasn't ended holds every request of the app: no read
    // the app owes ends that, so the finish tells the refusal, ending nothing. Once the host
    // ended its read, the finish ends the mode by itself.
    use pubky_dispatch_client::app::{AppError, Refusal as ClientRefusal};
    let w = World::new();
    let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restore_on(&w, &backup, store()).await;
    crate::common::finish_listing(&mut app).await;
    let read = app.app_mut().begin_display_read().await.unwrap();
    for _ in 0..2 {
        let refused = app.finish_reconcile().await;
        assert!(
            matches!(
                refused,
                Err(paykit_sdk::PaykitError::Client(AppError::Refused(
                    ClientRefusal::NotNow(_)
                )))
            ),
            "{refused:?}"
        );
        assert!(app.app().reconcile_mode());
    }

    let ended = read.receipt(None, w.clock.now_ms());
    assert!(app.app_mut().finish_display_read(&ended).await.unwrap());
    done(app.finish_reconcile().await.unwrap()).expect("a report");
    assert!(!app.app().reconcile_mode());
}

/// Alice's wallet restored over `storage` more than 30 days behind a checkpoint, so its
/// continuity can't be verified, and bob's request sent since (Dispatch spec 8.3).
async fn restored_with_continuity_unverified(
    w: &World,
    storage: Arc<dyn StateStore>,
) -> (Paykit, paykit_sdk::RequestRef) {
    use pubky_dispatch_client::testing::Retention;
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let mut phone = w
        .join(
            &w.alice,
            "phone",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
        )
        .await;
    w.alice.dispatch().set_retention(Some(Retention {
        checkpoint_behind: 3,
        ..Retention::default()
    }));
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    for n in 1..=5u8 {
        phone.app_mut().deny(&[n; 32]).await.unwrap();
    }
    phone.receive(None).await.unwrap();
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    phone.app_mut().deny(&[6u8; 32]).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let mut app = restore_on(w, &backup, storage).await;
    for _ in 0..4 {
        app.receive(None).await.unwrap();
    }
    assert!(app.app().chain_gap());
    (app, request)
}

#[tokio::test]
async fn test_finish_reconcile_ends_an_unverified_continuity() {
    // The finish ends reconcile mode and the unverified continuity with it, asking nothing,
    // and payments go (Dispatch spec 8.3).
    let w = World::new();
    let (mut app, request) = restored_with_continuity_unverified(&w, store()).await;
    assert!(app.app().reconcile_mode());
    let refused = paid_by_hand(&mut app, &request).await;
    assert!(refused.is_err(), "{refused:?}");
    finished(&mut app).await;
    assert!(!app.app().reconcile_mode());
    assert!(!app.app().chain_gap());
    let paid = paid_by_hand(&mut app, &request).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_finish_reconcile_stopped_at_any_write_is_finished_after_a_reload() {
    // The store fails before one of the finish's writes, or the app stops after one. Either
    // reconcile mode goes on and nothing is paid, or the mode is over: a finish after a reload
    // completes it, and the payment goes once (Paykit spec 7.3; Dispatch spec 8.3).
    let (loaded, ended) = finish_with(StoreFault::None).await;
    assert!(ended > loaded, "the finish wrote nothing");
    for n in loaded + 1..=ended {
        finish_with(StoreFault::FailBefore(n)).await;
        finish_with(StoreFault::StopAfter(n)).await;
    }
}

/// The finish of a restored wallet over a store with `fault`, then the wallet reopened and its
/// next payment. How many commits the store had seen once the wallet was loaded and had read,
/// and once the finish returned.
async fn finish_with(fault: StoreFault) -> (u64, u64) {
    let w = World::new();
    let storage = store();
    let (app, request) = restored_with_continuity_unverified(&w, Arc::clone(&storage)).await;
    let app_id = app.app_id();
    drop(app);
    let faulty = Arc::new(FaultStore::new(Arc::clone(&storage), fault));
    let on = Arc::clone(&faulty) as Arc<dyn StateStore>;
    let mut app = w
        .load_on_clock(&w.alice, on, app_id, Arc::clone(&w.clock))
        .await;
    app.receive(None).await.unwrap();
    let loaded = faulty.commits();
    let finish = app.finish_reconcile().await;
    assert_ne!(finish.ok(), Some(ReconcileFinish::Later), "{fault:?}");
    let ended = faulty.commits();
    drop(app);

    let mut app = w
        .load_on_clock(&w.alice, storage, app_id, Arc::clone(&w.clock))
        .await;
    if app.app().reconcile_mode() {
        let refused = paid_by_hand(&mut app, &request).await;
        assert!(refused.is_err(), "{fault:?}: {refused:?}");
    }
    done(finish_after_receives(&mut app).await);
    let paid = paid_by_hand(&mut app, &request).await.unwrap();
    assert!(
        matches!(paid, PayOutcome::Paid { .. }),
        "{fault:?}: {paid:?}"
    );
    assert_eq!(w.rail.all_executions().len(), 1, "{fault:?}");
    (loaded, ended)
}

#[tokio::test]
async fn test_finish_reconcile_after_the_end_alone_still_runs_the_payer_pass() {
    // Stopped right after reconcile mode ended: no payment goes until a finish ran the payer
    // pass and answered `Done` with its report (Paykit spec 7.3).
    let w = World::new();
    let (_shop, [first, _], backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restore_on(&w, &backup, store()).await;
    end_alone(&mut app).await;
    let refused = paid_by_hand(&mut app, &first).await.unwrap_err();
    assert!(crate::certificate::payer_pass_owed(&refused), "{refused:?}");
    let report = finished(&mut app).await;
    assert!(!report.payer_skipped, "{report:?}");
    assert_eq!(done(app.finish_reconcile().await.unwrap()), None);
    let paid = paid_by_hand(&mut app, &first).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_finish_reconcile_before_the_first_read_waits_and_does_nothing() {
    // Before the restore's first read, neither Paykit's finish nor the judge of another
    // protocol's end reads the feed or lists a record: each waits, with no request sent and
    // nothing written, however often it is called (Dispatch spec 12.4).
    let w = World::new();
    let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
    let faulty = Arc::new(FaultStore::new(store(), StoreFault::None));
    let mut app = restore_on(&w, &backup, Arc::clone(&faulty) as Arc<dyn StateStore>).await;
    let (requests, commits) = (w.router.log().len(), faulty.commits());
    for _ in 0..2 {
        assert_eq!(
            app.finish_reconcile().await.unwrap(),
            ReconcileFinish::Later
        );
        assert!(app.protocol_reconcile_held("other").await.unwrap());
    }
    assert_eq!(w.router.log().len(), requests);
    assert_eq!(faulty.commits(), commits);
    assert!(app.app().reconcile_mode());
    done(finish_after_receives(&mut app).await);
    assert!(!app.app().reconcile_mode());
}

#[tokio::test]
async fn test_finish_reconcile_removed_or_stopped_wallet_is_refused() {
    // No read ends the wait of an app removed from its identity, or of one whose provider
    // requires a recovery: the finish and the judge of another protocol's end tell the removal
    // or return the client's own refusal, never `Later` (Dispatch spec 12.2, 12.7).
    use pubky_dispatch_client::app::{AppError, Refusal as ClientRefusal};
    use pubky_dispatch_core::http::ErrorCode;
    for removed in [true, false] {
        let w = World::new();
        let (_shop, _requests, backup, wallet_id, _) = backed_up_with_requests(&w).await;
        if removed {
            let now = w.clock.now_ms();
            w.alice
                .next_doc(|body| {
                    body.apps.retain(|app| app.app_id != wallet_id);
                    body.removed.push(pubky_dispatch_core::records::RemovedApp {
                        app_id: wallet_id,
                        distrust_from: now,
                    });
                })
                .unwrap();
            w.clock.advance_ms(1_000);
        }
        let mut app = restore_on(&w, &backup, store()).await;
        if !removed {
            w.alice.dispatch().fail_next(Fault::Error {
                path: "/feed".into(),
                code: ErrorCode::RecoveryRequired,
                current: serde_json::json!({
                    "generation": app.app().own_identity().generation(),
                    "reason": "behind",
                    "permanent": false,
                }),
            });
        }
        let _ = app.receive(None).await;
        assert_eq!(app.app().recovery_required().is_some(), !removed);
        let refused = |error: paykit_sdk::PaykitError| match error {
            paykit_sdk::PaykitError::Refused(Refusal::AppRemoved) if removed => {}
            paykit_sdk::PaykitError::Client(AppError::Refused(
                ClientRefusal::RecoveryRequired { .. },
            )) if !removed => {}
            other => panic!("{removed}: {other:?}"),
        };
        for _ in 0..2 {
            refused(app.finish_reconcile().await.unwrap_err());
            refused(app.protocol_reconcile_held("other").await.unwrap_err());
        }
        assert!(app.app().reconcile_mode());
    }
}

#[tokio::test]
async fn test_finish_reconcile_stopped_wallet_with_nothing_to_finish_is_refused() {
    // The finish at every start and the judge of another protocol's end tell the host that
    // the wallet is stopped, also with nothing of a restore left to finish (Dispatch spec
    // 3.6).
    use pubky_dispatch_client::app::{AppError, Refusal as ClientRefusal};
    let w = World::new();
    let mut app = w.wallet("wallet").await;
    app.receive(None).await.unwrap();
    assert_eq!(done(app.finish_reconcile().await.unwrap()), None);
    let held = app.protocol_reconcile_held("other").await;
    assert!(!held.unwrap());
    app.app_mut()
        .raise_rollback("paykit", "test rollback")
        .await
        .unwrap();
    let stopped = |error: paykit_sdk::PaykitError| {
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Refused(ClientRefusal::Stopped))
        )
    };
    assert!(stopped(app.finish_reconcile().await.unwrap_err()));
    let held = app.protocol_reconcile_held("other").await;
    assert!(stopped(held.unwrap_err()));
}

#[tokio::test]
async fn test_finish_reconcile_evidence_upload_owed_waits_for_a_receive() {
    // A provider loss's evidence upload goes before every other write (Dispatch spec 12.6):
    // while it goes unanswered the finish waits, sending and ending nothing.
    for stays in [true, false] {
        let w = World::new();
        let (mut app, _) = crate::provider_loss::loss_interrupted_at_upload(
            &w,
            AppScopes::new().pay().manage_contacts(),
            stays,
        )
        .await;
        assert!(app.app().reconcile_mode());
        if stays {
            for _ in 0..2 {
                let requests = w.router.log().len();
                assert_eq!(
                    app.finish_reconcile().await.unwrap(),
                    ReconcileFinish::Later
                );
                assert_eq!(w.router.log().len(), requests);
                assert!(app.app().reconcile_mode());
                let _ = app.receive(None).await;
            }
        } else {
            // Once it went, the request open before the loss is in doubt of that loss, on its
            // own obligation: the finish ends and reports it (Paykit spec 7.3).
            let report = done(finish_after_receives(&mut app).await).expect("the report");
            assert_eq!(report.doubtful.len(), 1, "{report:?}");
            assert!(report.doubtful[0].before_loss.is_some());
            assert!(!app.app().reconcile_mode());
        }
    }
}

#[tokio::test]
async fn test_finish_reconcile_evidence_upload_owed_holds_another_protocols_end() {
    // An app that made its first read before the provider was lost: the judge of another
    // protocol's end sends nothing, and waits for the upload before it asks about anything of
    // that protocol's, such as a scope this app doesn't hold (Dispatch spec 12.6 step 3).
    let w = World::new();
    let mut app = w.wallet("wallet").await;
    app.app_mut().refresh_identity().await.unwrap();
    app.receive(None).await.unwrap();
    let next = crate::provider_loss::declare_loss(&w);
    next.fail_next(Fault::Unreachable {
        path: "/recovery/upload".into(),
        after: 0,
    });
    app.app_mut().refresh_identity().await.unwrap();
    let _ = app.receive(None).await;
    assert!(app.app().reconcile_mode());
    let requests = w.router.log().len();
    assert!(app.protocol_reconcile_held("other").await.unwrap());
    assert_eq!(w.router.log().len(), requests);
}

#[tokio::test]
async fn test_finish_reconcile_service_unreachable_is_an_error() {
    // A transport failure is the host's to retry, never a wait: it ends nothing.
    let w = World::new();
    let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restore_on(&w, &backup, store()).await;
    crate::common::finish_listing(&mut app).await;
    w.router.remove(ALICE_ORIGIN);
    assert!(app.finish_reconcile().await.is_err());
    assert!(app.app().reconcile_mode());
    w.router.add_dispatch(ALICE_ORIGIN, w.alice.dispatch());
    done(finish_after_receives(&mut app).await);
}

#[tokio::test]
async fn test_finish_reconcile_store_failure_is_an_error() {
    // A store failure is the host's to retry, never a wait: it ends nothing, and the next
    // finish ends the mode.
    let w = World::new();
    let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
    let faulty = Arc::new(FaultStore::new(store(), StoreFault::None));
    let mut app = restore_on(&w, &backup, Arc::clone(&faulty) as Arc<dyn StateStore>).await;
    crate::common::finish_listing(&mut app).await;
    faulty.fail_scan(b"p/paykit/j/", 0);
    assert!(app.finish_reconcile().await.is_err());
    assert!(app.app().reconcile_mode());
    done(finish_after_receives(&mut app).await);
    assert!(!app.app().reconcile_mode());
}

#[tokio::test]
async fn test_finish_reconcile_after_done_does_nothing() {
    // Outside reconcile mode, with no payer pass owed, the finish sends and writes nothing.
    let w = World::new();
    let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
    let faulty = Arc::new(FaultStore::new(store(), StoreFault::None));
    let mut app = restore_on(&w, &backup, Arc::clone(&faulty) as Arc<dyn StateStore>).await;
    app.receive(None).await.unwrap();
    done(finish_after_receives(&mut app).await);
    let (requests, commits) = (w.router.log().len(), faulty.commits());
    assert_eq!(done(app.finish_reconcile().await.unwrap()), None);
    assert_eq!(w.router.log().len(), requests);
    assert_eq!(faulty.commits(), commits);
}

#[tokio::test]
async fn test_finish_reconcile_payee_only_app_ends_with_no_user_step() {
    // An app without `paykit_pay` skips the payer pass, which asks its user nothing.
    let w = World::new();
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut app = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    app.receive(None).await.unwrap();
    assert!(app.reconcile().await.unwrap().payer_skipped);
    done(finish_after_receives(&mut app).await);
    assert!(!app.app().reconcile_mode());
}
