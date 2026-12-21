//! Finishing a reconciliation by itself (Paykit spec 7.3; Dispatch spec 8.3, 12.4): a
//! restore whose checks all pass ends with no confirmation; one whose checks aren't done
//! waits, ending nothing; one with something only the user can decide asks, ending nothing.

use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, Rail, ReconcileFinish,
    ReconcileNeeds, ReconcileReport, RequestStatus, Resolution,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};

use crate::common::{draft, request_from, store, World, ALICE_ORIGIN};
use crate::restore_hold::{backed_up_with_requests, restore_verdict};

/// `backup` restored for alice over `storage`, with no read yet.
async fn restore_on(w: &World, backup: &PaykitBackup, storage: Arc<dyn StateStore>) -> Paykit {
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

/// Finish `app` as a host does after each receive, until the answer isn't `Later`.
async fn finish_after_receives(app: &mut Paykit) -> ReconcileFinish {
    for _ in 0..8 {
        let finish = app.finish_reconcile().await.unwrap();
        if finish != ReconcileFinish::Later {
            return finish;
        }
        app.receive(None).await.unwrap();
    }
    panic!("the finish never got past Later");
}

/// The report a `Done` carries, or a panic naming the answer.
fn done(finish: ReconcileFinish) -> Option<ReconcileReport> {
    match finish {
        ReconcileFinish::Done(report) => report,
        other => panic!("{other:?}"),
    }
}

/// What `finish` asks the user, or a panic naming it.
fn needs(finish: ReconcileFinish) -> ReconcileNeeds {
    match finish {
        ReconcileFinish::NeedsUser(needs) => needs,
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
            other => panic!("{other:?}"),
        }
    }
    assert!(waited, "the first finish didn't wait for the listing");
    assert!(!app.app().reconcile_mode());
    assert_eq!(restore_verdict(&app).await, "clean");
}

#[tokio::test]
async fn test_finish_reconcile_doubtful_payment_ends_and_stays_held() {
    // An attempt made after the backup that the method's history can't decide holds no end:
    // the finish ends reconcile mode, its report lists the attempt, and the obligation stays
    // held on its own row, "may be paid", until the user resolves it there (Dispatch spec
    // 12.4 step 2.4; Paykit spec 7.3).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    drop(wallet);
    w.rail.forget_history(&attempt_id);
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let report = done(finish_after_receives(&mut app).await).expect("the report");
    assert_eq!(report.doubtful.len(), 1, "{report:?}");
    assert_eq!(report.doubtful[0].attempts, vec![attempt_id]);
    assert!(!app.app().reconcile_mode());
    stays_held(&w, &mut app, &request, attempt_id).await;
    // The user resolves it on its row, after the end.
    app.resolve_attempt(
        &report.doubtful[0].obligation,
        attempt_id,
        Resolution::Done,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        app.request(&request).await.unwrap().status,
        RequestStatus::Paid
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// After the end, `attempt` on `request` shows "may be paid", a resume repeats nothing and a
/// payment by hand is refused before anything is handed off.
async fn stays_held(
    w: &World,
    app: &mut Paykit,
    request: &paykit_sdk::RequestRef,
    attempt: paykit_lib::AttemptId,
) {
    assert_eq!(
        app.request(request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    let _ = app.resume_payments().await.unwrap();
    assert!(app
        .pay_request(request, PayOptions::default())
        .await
        .outcome
        .is_err());
    assert_eq!(w.rail.pay_calls(&attempt), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_finish_reconcile_open_payment_from_before_the_backup_ends_and_stays_held() {
    // A payment open at the backup that is still running at the method, whose history
    // survives a restore: the finish ends, reporting its outcome, and the payment stays held
    // on its row; nothing pays it again (Paykit spec 7.2).
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    let report = done(finish_after_receives(&mut app).await).expect("the report");
    assert!(
        report
            .resolved
            .iter()
            .any(|outcome| outcome.attempt_id() == attempt_id),
        "{report:?}"
    );
    assert!(!app.app().reconcile_mode());
    stays_held(&w, &mut app, &request, attempt_id).await;
}

#[tokio::test]
async fn test_finish_reconcile_clock_behind_the_restore_ends_not_clean() {
    // The device clock steps back between the restore and its first read: no read brings
    // the held cursor's verdict, so the finish ends as the confirmed end does, counting the
    // restore as not clean (Dispatch spec 12.4, "The held cursor"; Paykit spec 7.2).
    let w = World::new();
    let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restore_on(&w, &backup, store()).await;
    w.clock.set_ms(w.clock.now_ms() - 60_000);
    app.receive(None).await.unwrap();
    done(finish_after_receives(&mut app).await);
    assert!(!app.app().reconcile_mode());
    assert_eq!(restore_verdict(&app).await, "not_clean");
}

#[tokio::test]
async fn test_finish_reconcile_restore_question_needs_the_user() {
    // The original device registered a receive key after the backup: the question is the
    // user's, and the finish reconciles nothing before it is answered (Dispatch spec 12.4).
    let w = World::new();
    let mut original = w.wallet("wallet").await;
    original.receive(None).await.unwrap();
    let backup = original.backup().await.unwrap();
    assert!(original.app_mut().rotate().await.unwrap());
    drop(original);
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
    assert!(!app.app().restore_question().is_empty());
    let before = w.router.log().len();
    let asked = needs(app.finish_reconcile().await.unwrap());
    assert_eq!(asked.report, None);
    assert!(asked.restore_question);
    assert!(app.app().reconcile_mode());
    assert_eq!(w.router.log().len(), before, "the finish sent a request");
    app.app_mut()
        .confirm_restored_registrations(UserConfirmed::new())
        .await
        .unwrap();
    app.receive(None).await.unwrap();
    assert!(app.app().restore_question().is_empty());
    let finish = finish_after_receives(&mut app).await;
    assert!(
        !matches!(&finish, ReconcileFinish::NeedsUser(asked) if asked.restore_question),
        "{finish:?}"
    );
}

#[tokio::test]
async fn test_finish_reconcile_continuity_unverified_needs_the_user() {
    // More than 30 days behind a checkpoint the app continues unverified: only the user's
    // decision ends reconcile mode, which the finish never makes (Dispatch spec 8.3).
    use pubky_dispatch_client::testing::Retention;
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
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
    for n in 1..=5u8 {
        phone.app_mut().deny(&[n; 32]).await.unwrap();
    }
    phone.receive(None).await.unwrap();
    w.clock
        .advance_ms(31 * pubky_dispatch_core::records::DAY_MS);
    phone.app_mut().deny(&[6u8; 32]).await.unwrap();
    for _ in 0..4 {
        wallet.receive(None).await.unwrap();
        if wallet.app().chain_gap() {
            break;
        }
    }
    assert!(wallet.app().chain_gap());
    for _ in 0..2 {
        let asked = needs(finish_after_receives(&mut wallet).await);
        assert!(asked.continuity_unverified);
        assert!(!asked.restore_question);
        assert!(asked.report.is_some());
        assert!(wallet.app().reconcile_mode());
    }
    wallet.end_reconcile(UserConfirmed::new()).await.unwrap();
    assert!(!wallet.app().reconcile_mode());
    assert!(!wallet.app().chain_gap());
}

#[tokio::test]
async fn test_finish_reconcile_evidence_upload_unanswered_is_an_error() {
    // A provider loss's evidence upload goes before every other write (Dispatch spec 12.6):
    // while it goes unanswered the finish fails as the upload does and ends nothing.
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
                assert!(app.finish_reconcile().await.is_err());
                assert!(app.app().reconcile_mode());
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
async fn test_finish_reconcile_service_unreachable_is_an_error() {
    // A transport failure is the host's to retry, never a wait: it ends nothing.
    let w = World::new();
    let (_shop, _requests, backup, ..) = backed_up_with_requests(&w).await;
    let mut app = restore_on(&w, &backup, store()).await;
    app.receive(None).await.unwrap();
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
    let faulty = Arc::new(FaultStore::new(store(), Fault::None));
    let mut app = restore_on(&w, &backup, Arc::clone(&faulty) as Arc<dyn StateStore>).await;
    app.receive(None).await.unwrap();
    faulty.fail_put_once(b"");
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
    let faulty = Arc::new(FaultStore::new(store(), Fault::None));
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
