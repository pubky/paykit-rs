//! When a receive reads the Allowance ledger in full (Paykit spec 8.3, Outcomes in the
//! ledger): not while the copies held show that nothing would be copied and the resume still
//! asks the payment method whatever that read would, and always otherwise. The read before a
//! reservation is always a full one, so nothing a receive leaves unread lets a payment go.

use paykit_lib::allowances::EntryOutcome;
use paykit_lib::AttemptId;
use paykit_sdk::rail::{Behaviour, Rail};
use paykit_sdk::{
    HeldForUserReason, NotNowReason, PayOptions, PayOutcome, Paykit, Refusal, RequestRef,
    RequestStatus, Resolution, UserConfirmed,
};
use pubky_dispatch_client::app::{ClaimOp, ObligationDeadline};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::claims::{Basis, Outcome};
use pubky_dispatch_core::enc::b64;

use super::resume::{lifetime, offered, open_attempt, restored_from};
use super::{assert_pays_under, first_grant, only_ledger, pays_under, restored_on_a_new_device};
use crate::common::{draft, request_from, share_keys, World, HOUR_MS};

/// An attempt of `amount` under the Allowance at `key` whose handoff goes as `behaviour`, with
/// the request it pays.
async fn attempt(
    world: &World,
    payer: &mut Paykit,
    shop: &mut Paykit,
    key: &[u8; 32],
    behaviour: Behaviour,
    amount: &str,
) -> (AttemptId, RequestRef) {
    let request = Box::pin(request_from(
        shop,
        payer.identity(),
        draft(amount, world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    world.rail.next(behaviour);
    let paid = Box::pin(payer.pay_under_allowance(&request, key))
        .await
        .outcome
        .unwrap();
    world.clock.advance_ms(60_001);
    (paid.attempt_id(), request)
}

/// How often `app` reads its one ledger from the service in a receive, which every full read
/// of the ledger does. The claims the Dispatch client reads again by itself aren't counted.
async fn read_in_a_receive(world: &World, app: &mut Paykit) -> usize {
    let ledger = format!("/records/{}", b64(&ledger_key(app).await));
    let from = world.router.log().len();
    Box::pin(app.receive(None)).await.unwrap();
    world.router.log()[from..]
        .iter()
        .filter(|line| line.starts_with("GET ") && line.contains(&ledger))
        .count()
}

/// The key of the one ledger `app` holds.
pub(super) async fn ledger_key(app: &Paykit) -> [u8; 32] {
    let ledgers = app.app().records_of("paykit.allowance_ledgers").await;
    ledgers.unwrap()[0].key
}

/// The ledger's outcome of `attempt`, listed or compacted as `failed`.
pub(super) async fn outcome_of(app: &Paykit, attempt: &AttemptId) -> Option<EntryOutcome> {
    let ledger = only_ledger(app).await.0;
    let entry = ledger.entries.iter().find(|e| e.attempt_id == *attempt);
    entry.expect("the ledger lists the attempt").outcome
}

async fn status(app: &Paykit, request: &RequestRef) -> RequestStatus {
    app.request(request).await.unwrap().status
}

/// Whether the wallet's list of payments shows `attempt` paid by the method.
async fn shown_paid(app: &Paykit, attempt: &AttemptId) -> bool {
    let views = app.payments().await.unwrap();
    let view = views.iter().find(|view| view.attempt_id == *attempt);
    view.expect("the attempt is journaled").paid_by_method
}

/// `paid` was refused by the Allowance's lifetime limit.
fn assert_over_the_limit(paid: &paykit_sdk::PayResult) {
    let refusal = paid.outcome.as_ref().err().and_then(|e| e.refusal());
    let over = match refusal {
        Some(Refusal::NotAutomatic(reason)) => reason.contains("lifetime limit"),
        Some(Refusal::NotNow(NotNowReason::AllowanceLimit { limit })) => limit == "lifetime",
        _ => false,
    };
    assert!(over, "{paid:?}");
}

/// `paid` was refused because the executor holds itself until its user looks at it.
fn assert_held(paid: &paykit_sdk::PayResult) {
    assert!(
        matches!(
            paid.outcome.as_ref().err().and_then(|e| e.refusal()),
            Some(Refusal::HeldForUser(
                HeldForUserReason::AllowanceExecutionHeld(_)
            ))
        ),
        "{paid:?}"
    );
}

#[tokio::test]
async fn test_allowance_receive_leaves_attempts_the_copies_answer_for_unread() {
    // A payment the method refused, one it reported failed and one still in flight: a receive
    // reads no ledger for them and asks the method nothing, for a method that
    // answers own lookups and for one that gives the complete history, and the usage counted
    // before the next payment is unchanged.
    for complete in [false, true] {
        for behaviour in [Behaviour::Refuse, Behaviour::Fail, Behaviour::Hang] {
            let case = format!("{behaviour:?}, complete history: {complete}");
            let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
            let history = if complete { &payer } else { &shop };
            world.rail.set_history_payer(history.identity());
            Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "7")).await;
            world.clock.advance_ms(60_001);
            let in_flight = matches!(behaviour, Behaviour::Hang);
            let (id, _) =
                Box::pin(attempt(&world, &mut payer, &mut shop, &key, behaviour, "5")).await;
            let expected = (!in_flight).then_some(EntryOutcome::Failed);
            assert_eq!(outcome_of(&payer, &id).await, expected, "{case}");
            let asked = world.rail.lookups_asked(&id);
            for _ in 0..2 {
                assert_eq!(read_in_a_receive(&world, &mut payer).await, 0, "{case}");
            }
            assert_eq!(world.rail.lookups_asked(&id), asked, "{case}");
            let counted = if in_flight { "12" } else { "7" };
            assert_eq!(lifetime(&mut payer, &key).await, counted, "{case}");
        }
    }
}

/// `app` settles `attempt` of `obligation`, which the claim shows failed, on the payee's word
/// (Dispatch spec 10.2 row 3).
pub(crate) async fn settles(app: &mut Paykit, obligation: [u8; 32], attempt: AttemptId) {
    let claim = app.app_mut().read_claim(&obligation).await;
    let view = claim.unwrap().unwrap().view;
    let shown = view.attempt(&attempt.to_bytes()).unwrap().outcome;
    assert_eq!(shown, Outcome::Failed);
    let done = ClaimOp::done(
        obligation,
        view.step,
        attempt.to_bytes(),
        Basis::Evidence,
        Some([9; 32]),
    );
    app.app_mut()
        .write_claim(done.unwrap(), Vec::new(), ObligationDeadline::NotKnown)
        .await
        .unwrap();
}

/// A wallet whose ledger lists one failed attempt of 60, which a receive leaves unread, with
/// the attempt's obligation.
async fn one_failed() -> (World, Paykit, Paykit, [u8; 32], AttemptId, [u8; 32]) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(shop.identity());
    let (id, _) = Box::pin(attempt(
        &world,
        &mut payer,
        &mut shop,
        &key,
        Behaviour::Fail,
        "60",
    ))
    .await;
    let obligation = only_ledger(&payer).await.0.entries[0].obligation;
    assert_eq!(read_in_a_receive(&world, &mut payer).await, 0);
    (world, payer, shop, key, id, obligation)
}

#[tokio::test]
async fn test_allowance_receive_copies_a_late_done_the_kept_claim_shows() {
    // This app settled the failed attempt's claim and its ledger wasn't written: the next
    // receive copies the outcome.
    let (_world, mut payer, _shop, key, id, obligation) = Box::pin(one_failed()).await;
    Box::pin(settles(&mut payer, obligation, id)).await;
    assert_eq!(outcome_of(&payer, &id).await, Some(EntryOutcome::Failed));
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(outcome_of(&payer, &id).await, Some(EntryOutcome::Done));
    assert_eq!(lifetime(&mut payer, &key).await, "60");
}

#[tokio::test]
async fn test_allowance_receive_reads_again_after_a_conflict_over_an_outcome() {
    // The batch that copies the outcome is refused as a conflict: the receive writes nothing
    // over the ledger, and the next one reads it from the service and copies the outcome, once.
    let (world, mut payer, _shop, key, id, obligation) = Box::pin(one_failed()).await;
    Box::pin(settles(&mut payer, obligation, id)).await;
    world.alice.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code: pubky_dispatch_core::http::ErrorCode::Conflict,
        current: serde_json::Value::Null,
    });
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(outcome_of(&payer, &id).await, Some(EntryOutcome::Failed));
    assert!(read_in_a_receive(&world, &mut payer).await > 0);
    assert_eq!(outcome_of(&payer, &id).await, Some(EntryOutcome::Done));
    assert_eq!(lifetime(&mut payer, &key).await, "60");
    assert_eq!(read_in_a_receive(&world, &mut payer).await, 0);
}

#[tokio::test]
async fn test_allowance_receive_reads_a_compacted_failure_only_once_its_claim_changed() {
    // As above for a failure the ledger moved out of its entries.
    paykit_sdk::with_early_ledger_compaction(Box::pin(compacted_failure_settled())).await;
}

async fn compacted_failure_settled() {
    let (world, mut payer, mut shop, key, id, obligation) = Box::pin(one_failed()).await;
    world.clock.advance_ms(60_001);
    Box::pin(assert_pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
    let ledger = only_ledger(&payer).await.0;
    assert_eq!(ledger.failed.len(), 1);
    assert_eq!(ledger.failed[0].attempt_id, id);
    for _ in 0..2 {
        assert_eq!(read_in_a_receive(&world, &mut payer).await, 0);
    }
    Box::pin(settles(&mut payer, obligation, id)).await;
    Box::pin(payer.receive(None)).await.unwrap();
    assert!(only_ledger(&payer).await.0.failed.is_empty());
    assert_eq!(lifetime(&mut payer, &key).await, "61");
}

#[tokio::test]
async fn test_allowance_payment_counts_a_late_done_the_receive_failed_to_read() {
    // As above, but the receive can't reach the ledger, so it copies nothing. The read before
    // the next reservation takes the claim: 60 is spent of 100, and a payment of 50 doesn't go.
    let (world, mut payer, mut shop, key, id, obligation) = Box::pin(one_failed()).await;
    let request = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("50", world.clock.now_ms()),
    ))
    .await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(settles(&mut payer, obligation, id)).await;
    world.alice.dispatch().fail_next(Fault::Unreachable {
        path: format!("/records/{}", b64(&ledger_key(&payer).await)),
        after: 0,
    });
    Box::pin(payer.receive(None)).await.unwrap();
    assert_eq!(outcome_of(&payer, &id).await, Some(EntryOutcome::Failed));
    let before = world.rail.all_executions();
    let over = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    assert_over_the_limit(&over);
    assert_eq!(world.rail.all_executions(), before);
}

#[tokio::test]
async fn test_allowance_receive_reads_a_late_done_shown_only_as_a_stub() {
    // Another own app settles the claim, which is compacted at once: the feed shows only
    // stubs, and no signed `done` is held. The receive reads the ledger in full, which copies
    // nothing on the service's word alone, and no payment goes while that stands.
    let (world, mut payer, mut shop, key, id, obligation) = Box::pin(one_failed()).await;
    let scopes = paykit_sdk::AppScopes::new().allowance_execute();
    let mut phone = Box::pin(world.join(&world.alice, "phone", scopes.build().unwrap())).await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(settles(&mut phone, obligation, id)).await;
    assert!(read_in_a_receive(&world, &mut payer).await > 0);
    assert_eq!(outcome_of(&payer, &id).await, Some(EntryOutcome::Failed));
    let before = world.rail.all_executions();
    let held = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "1")).await;
    assert_held(&held);
    assert_eq!(world.rail.all_executions(), before);
}

/// What the method says of a failed payment later.
#[derive(Clone, Copy, Debug)]
enum Later {
    Paid,
    Pending,
}

#[tokio::test]
async fn test_allowance_payment_asks_the_method_what_the_receive_left_unasked() {
    // The method says now that a payment it reported failed was made, or is still running.
    // The receive asks it nothing; the read before the next reservation does, and counts the
    // 60: a payment of 50 under a limit of 100 doesn't go.
    for complete in [false, true] {
        for later in [Later::Paid, Later::Pending] {
            let case = format!("{later:?}, complete history: {complete}");
            let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
            let history = if complete { &payer } else { &shop };
            world.rail.set_history_payer(history.identity());
            let (id, _) = Box::pin(attempt(
                &world,
                &mut payer,
                &mut shop,
                &key,
                Behaviour::Fail,
                "60",
            ))
            .await;
            match later {
                Later::Paid => world.rail.complete_after_failure(&id),
                Later::Pending => {
                    world.rail.report_lookup_pending_after(&id, 0);
                    world.rail.report_history_pending(&id);
                }
            }
            let asked = world.rail.lookups_asked(&id);
            assert_eq!(read_in_a_receive(&world, &mut payer).await, 0, "{case}");
            assert_eq!(world.rail.lookups_asked(&id), asked, "{case}");
            let before = world.rail.all_executions();
            let over = Box::pin(pays_under(&world, &mut shop, &mut payer, &key, "50")).await;
            assert_over_the_limit(&over);
            assert_eq!(world.rail.all_executions(), before, "{case}");
        }
    }
}

#[tokio::test]
async fn test_allowance_late_paid_shows_at_the_resume_and_pays_nothing_twice_before() {
    // A payment reported failed was made after all, and only receives run: it stays shown
    // failed. A second payment of its request goes neither automatically nor by hand, and the
    // next resume reports it paid and sends its proof (Paykit spec 7.1, No new attempt once
    // paid; 7.2, "An owner that finds a payment it reported failed completed after all sends
    // its proof").
    #[derive(Clone, Copy, Debug)]
    enum Then {
        Automatic,
        ByHand,
        Resume,
    }
    for complete in [false, true] {
        for then in [Then::Automatic, Then::ByHand, Then::Resume] {
            let case = format!("{then:?}, complete history: {complete}");
            let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
            let history = if complete { &payer } else { &shop };
            world.rail.set_history_payer(history.identity());
            let (id, request) = Box::pin(attempt(
                &world,
                &mut payer,
                &mut shop,
                &key,
                Behaviour::Fail,
                "7",
            ))
            .await;
            world.rail.complete_after_failure(&id);
            for _ in 0..2 {
                Box::pin(payer.receive(None)).await.unwrap();
            }
            assert!(!shown_paid(&payer, &id).await, "{case}");
            assert_ne!(
                status(&payer, &request).await,
                RequestStatus::Paid,
                "{case}"
            );
            let before = world.rail.all_executions();
            match then {
                Then::Automatic => {
                    let again = Box::pin(payer.pay_under_allowance(&request, &key)).await;
                    assert!(again.outcome.is_err(), "{case}: {again:?}");
                }
                Then::ByHand => {
                    let options = PayOptions::default();
                    let again = Box::pin(payer.pay_request(&request, options)).await;
                    assert_eq!(
                        again.outcome.as_ref().err().and_then(|e| e.refusal()),
                        Some(&Refusal::AlreadyPaid),
                        "{case}: {again:?}"
                    );
                }
                Then::Resume => {}
            }
            assert_eq!(world.rail.all_executions(), before, "{case}");
            let outcomes = Box::pin(payer.resume_payments()).await.unwrap();
            assert!(
                outcomes.iter().any(|outcome| matches!(
                    outcome,
                    PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. } if *attempt_id == id
                )),
                "{case}: {outcomes:?}"
            );
            assert!(shown_paid(&payer, &id).await, "{case}");
            assert_eq!(
                status(&payer, &request).await,
                RequestStatus::Paid,
                "{case}"
            );
            assert_eq!(lifetime(&mut payer, &key).await, "7", "{case}");
            assert_eq!(world.rail.all_executions(), before, "{case}");
        }
    }
}

/// Another installation of `payer`'s app, restored from its backup, that goes on under the
/// Allowance at `key`, both wallets supplying the complete history.
pub(super) async fn another_installation(
    world: &World,
    payer: &mut Paykit,
    key: &[u8; 32],
) -> Paykit {
    world.rail.set_history_payer(payer.identity());
    let backup = Box::pin(payer.backup()).await.unwrap();
    let mut other = Box::pin(restored_on_a_new_device(world, &backup)).await;
    Box::pin(other.resume_allowance_executor(key))
        .await
        .unwrap();
    let hold = other.allowance(key).await.unwrap().hold;
    Box::pin(other.confirm_allowance_executor(&hold, UserConfirmed::new()))
        .await
        .unwrap();
    Box::pin(share_keys(payer, &other)).await;
    Box::pin(crate::common::finish_listing(&mut other)).await;
    other
}

#[tokio::test]
async fn test_allowance_payment_stops_for_a_ledger_written_since_the_receive() {
    // After this wallet's receive, another installation pays 30 under the same Allowance, once
    // or twice: this wallet's next payment, with no receive between, finds reservations it
    // didn't make, and is held for the user.
    for writes in [1_usize, 2] {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(payer.identity());
        Box::pin(attempt(
            &world,
            &mut payer,
            &mut shop,
            &key,
            Behaviour::Fail,
            "5",
        ))
        .await;
        // Both installations hold the requests: they came before the backup.
        let mut requests = Vec::new();
        for amount in ["90", "30", "30"] {
            let draft = draft(amount, world.clock.now_ms());
            requests.push(Box::pin(request_from(&mut shop, payer.identity(), draft)).await);
        }
        Box::pin(payer.receive(None)).await.unwrap();
        let mut other = Box::pin(another_installation(&world, &mut payer, &key)).await;
        Box::pin(crate::common::finish_listing(&mut payer)).await;
        for theirs in &requests[1..=writes] {
            if let Some(held) = other.request(theirs).await.unwrap().held {
                Box::pin(other.confirm_possibly_cancelled(theirs, &held, UserConfirmed::new()))
                    .await
                    .unwrap();
            }
            let paid = Box::pin(other.pay_under_allowance(theirs, &key)).await;
            assert!(
                matches!(paid.outcome, Ok(PayOutcome::Paid { .. })),
                "{writes} writes: {paid:?}"
            );
        }
        let before = world.rail.all_executions();
        let over = Box::pin(payer.pay_under_allowance(&requests[0], &key)).await;
        assert_held(&over);
        assert_eq!(world.rail.all_executions(), before, "{writes} writes");
        // The next receive takes the ledger that moved.
        assert!(read_in_a_receive(&world, &mut payer).await > 0);
    }
}

/// Whether a ledger write of `app`'s waits for its answer.
pub(super) async fn prepared(app: &Paykit) -> bool {
    let rows = app.app().protocol_scan("paykit", b"lb/").await.unwrap();
    !rows.is_empty()
}

#[tokio::test]
async fn test_allowance_receive_follows_up_a_pending_ledger_write() {
    // A reservation's batch gets no answer beside a failed entry, whether it was applied or
    // never arrived: the next receive still reads the ledger in full, and nothing of the
    // reservation stays prepared.
    for applied in [true, false] {
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(shop.identity());
        Box::pin(attempt(
            &world,
            &mut payer,
            &mut shop,
            &key,
            Behaviour::Fail,
            "5",
        ))
        .await;
        let request = Box::pin(request_from(
            &mut shop,
            payer.identity(),
            draft("7", world.clock.now_ms()),
        ))
        .await;
        Box::pin(payer.receive(None)).await.unwrap();
        let path = "/ops".into();
        world.alice.dispatch().fail_next(if applied {
            Fault::LoseAnswer { path }
        } else {
            Fault::Unreachable { path, after: 0 }
        });
        let lost = Box::pin(payer.pay_under_allowance(&request, &key)).await;
        assert!(
            lost.outcome.unwrap_err().kept_batch().is_some(),
            "applied: {applied}"
        );
        assert!(prepared(&payer).await, "applied: {applied}");
        assert!(
            read_in_a_receive(&world, &mut payer).await > 0,
            "applied: {applied}"
        );
        assert!(!prepared(&payer).await, "applied: {applied}");
    }
}

#[tokio::test]
async fn test_allowance_payment_raises_the_alarm_for_a_ledger_lost_since_the_receive() {
    // The service loses the ledger after a receive left it unread: the read before the next
    // payment finds it gone, raises the rollback alarm and pays nothing (Paykit spec 8.3, Last
    // ledger version).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(shop.identity());
    Box::pin(attempt(
        &world,
        &mut payer,
        &mut shop,
        &key,
        Behaviour::Fail,
        "5",
    ))
    .await;
    let request = Box::pin(request_from(
        &mut shop,
        payer.identity(),
        draft("1", world.clock.now_ms()),
    ))
    .await;
    assert_eq!(read_in_a_receive(&world, &mut payer).await, 0);
    let ledger = ledger_key(&payer).await;
    world.alice.dispatch().drop_record(&ledger).unwrap();
    let executed = world.rail.all_executions().len();
    let paid = Box::pin(payer.pay_under_allowance(&request, &key)).await;
    assert!(paid.outcome.is_err(), "{paid:?}");
    assert!(payer.app().alarm().is_some(), "{paid:?}");
    assert_eq!(world.rail.all_executions().len(), executed);
}

#[tokio::test]
async fn test_allowance_receive_learns_another_installations_payment_made_after_all() {
    // An attempt this installation didn't journal, another installation's: the resume asks
    // nothing of it, so the receive still reads the ledger in full and asks the method, and
    // the request shows paid. One made after the backup it was restored from has its entry
    // rebuilt while it runs, so the resume asks about it, and the request shows paid then
    // (Paykit spec 7.2, 7.3).
    for after_backup in [false, true] {
        let case = format!("made after the backup: {after_backup}");
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        let (mut wallet, id, request) = if after_backup {
            world.rail.set_history_payer(payer.identity());
            let backup = Box::pin(payer.backup()).await.unwrap();
            let (id, request) =
                Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
            drop(payer);
            (Box::pin(restored_from(&world, &backup)).await, id, request)
        } else {
            let mut other = Box::pin(another_installation(&world, &mut payer, &key)).await;
            let (id, request) =
                Box::pin(open_attempt(&world, &mut other, &mut shop, &key, "7")).await;
            Box::pin(crate::common::finish_listing(&mut payer)).await;
            (payer, id, request)
        };
        let payments = wallet.payments().await.unwrap();
        let journaled = payments.iter().any(|view| view.attempt_id == id);
        assert_eq!(journaled, after_backup, "{case}");
        Box::pin(wallet.receive(None)).await.unwrap();
        assert_ne!(
            status(&wallet, &request).await,
            RequestStatus::Paid,
            "{case}"
        );
        world.rail.settle(&id, true);
        if after_backup {
            Box::pin(wallet.resume_payments()).await.unwrap();
        } else {
            assert!(read_in_a_receive(&world, &mut wallet).await > 0, "{case}");
        }
        assert_eq!(
            status(&wallet, &request).await,
            RequestStatus::Paid,
            "{case}"
        );
    }
}

/// From now on the method's lookups answer for a day, and its history survives a restore only
/// where `complete`: the wallet then supplies a complete history that keeps every payment.
/// Set only after the attempts are made, as an executor whose method keeps its history for a
/// time alone doesn't pay.
fn lookups_answer_for_a_day(world: &World, complete: bool) {
    if complete {
        world.rail.keep_complete_history_beside_retention();
    }
    let declared = world.rail.declaration();
    world.rail.set_declaration(
        declared
            .with_history_retention_ms(24 * HOUR_MS)
            .with_history_survives_restore(complete),
    );
}

/// A wallet whose user resolved its one attempt, of 7, as failed, and whose resume stopped
/// asking the method about it once its lookups' retention passed. `complete`: the wallet
/// supplies a complete history all the while.
async fn no_longer_asked(
    complete: bool,
) -> (World, Paykit, Paykit, [u8; 32], AttemptId, RequestRef) {
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    let history = if complete { &payer } else { &shop };
    world.rail.set_history_payer(history.identity());
    let (id, request) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
    lookups_answer_for_a_day(&world, complete);
    let obligation = only_ledger(&payer).await.0.entries[0].obligation;
    Box::pin(payer.resolve_attempt(&obligation, id, Resolution::Failed, UserConfirmed::new()))
        .await
        .unwrap();
    // The resume still asks: the receive leaves it to it.
    assert_eq!(read_in_a_receive(&world, &mut payer).await, 0);
    world.clock.advance_ms(25 * HOUR_MS);
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.resume_payments()).await.unwrap();
    (world, payer, shop, key, id, request)
}

#[tokio::test]
async fn test_allowance_receive_learns_a_payment_the_resume_no_longer_asks_about() {
    // The wallet's complete history still shows the payment made after all: the receive reads
    // as before, and the request shows paid. A method whose history can't answer any more is
    // asked nothing by that read either, so the ledger stays unread.
    for complete in [true, false] {
        let (world, mut payer, _shop, _key, id, request) =
            Box::pin(no_longer_asked(complete)).await;
        world.rail.settle(&id, true);
        let reads = read_in_a_receive(&world, &mut payer).await;
        assert_eq!(reads > 0, complete);
        let shown = status(&payer, &request).await;
        assert_eq!(shown == RequestStatus::Paid, complete, "{shown:?}");
    }
}

/// The next receive learns that `id` paid `request` after all, and the request isn't paid a
/// second time by hand.
async fn assert_learned_paid(
    world: &World,
    wallet: &mut Paykit,
    id: &AttemptId,
    request: &RequestRef,
    case: &str,
) {
    assert_ne!(status(wallet, request).await, RequestStatus::Paid, "{case}");
    assert!(read_in_a_receive(world, wallet).await > 0, "{case}");
    assert_eq!(status(wallet, request).await, RequestStatus::Paid, "{case}");
    let before = world.rail.all_executions();
    let again = Box::pin(wallet.pay_request(request, PayOptions::default())).await;
    assert_eq!(
        again.outcome.as_ref().err().and_then(|e| e.refusal()),
        Some(&Refusal::AlreadyPaid),
        "{case}: {again:?}"
    );
    assert_eq!(world.rail.all_executions(), before, "{case}");
    // One handoff in all, of that attempt.
    let calls = world.rail.all_pay_calls();
    assert_eq!(
        calls,
        std::collections::BTreeMap::from([(*id, 1)]),
        "{case}"
    );
}

#[tokio::test]
async fn test_allowance_receive_learns_a_counted_payment_past_the_lookups_retention() {
    // A confirmed resume counted an attempt in flight or failed. Its lookups' retention then
    // passes, and only the wallet's complete history, which came since, shows it paid: the
    // resume asks nothing of it any more, so the next receive learns it (Paykit spec 7.1, No
    // new attempt once paid; 7.2, "What a payment method declares").
    for behaviour in [Behaviour::Hang, Behaviour::Fail] {
        let case = format!("{behaviour:?}");
        let failed = matches!(behaviour, Behaviour::Fail);
        let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
        world.rail.set_history_payer(shop.identity());
        let (id, request) =
            Box::pin(attempt(&world, &mut payer, &mut shop, &key, behaviour, "7")).await;
        let backup = Box::pin(payer.backup()).await.unwrap();
        drop(payer);
        let mut wallet = Box::pin(restored_from(&world, &backup)).await;
        let offer = offered(&mut wallet, &key).await;
        Box::pin(wallet.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        lookups_answer_for_a_day(&world, true);
        world.rail.set_history_payer(wallet.identity());
        world.clock.advance_ms(25 * HOUR_MS);
        Box::pin(wallet.receive(None)).await.unwrap();
        Box::pin(wallet.resume_payments()).await.unwrap();
        if failed {
            world.rail.complete_after_failure(&id);
        } else {
            world.rail.settle(&id, true);
        }
        Box::pin(assert_learned_paid(
            &world,
            &mut wallet,
            &id,
            &request,
            &case,
        ))
        .await;
        assert_eq!(lifetime(&mut wallet, &key).await, "7", "{case}");
    }
}

#[tokio::test]
async fn test_allowance_receive_learns_a_failed_payment_past_the_lookups_retention() {
    // As above for a failure no resume counted, before any resume stopped asking about it.
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let (id, request) = Box::pin(attempt(
        &world,
        &mut payer,
        &mut shop,
        &key,
        Behaviour::Fail,
        "7",
    ))
    .await;
    lookups_answer_for_a_day(&world, true);
    assert_eq!(read_in_a_receive(&world, &mut payer).await, 0);
    world.clock.advance_ms(25 * HOUR_MS);
    world.rail.complete_after_failure(&id);
    Box::pin(assert_learned_paid(
        &world,
        &mut payer,
        &id,
        &request,
        "not counted",
    ))
    .await;
    assert_eq!(lifetime(&mut payer, &key).await, "7");
}

#[tokio::test]
async fn test_allowance_receive_learns_a_rebuilt_failure_past_the_lookups_retention() {
    // The installation a backup is of handed an attempt off after it, and the method called
    // it failed. The wallet restored 23 hours later rebuilds the attempt from its claim and
    // writes it failed. The payment then goes through after all, once the day the lookups
    // answer for is over: only the wallet's complete history shows it. The rebuilt entry is 2
    // hours old, which says nothing of the handoff's age, so the next receive learns the
    // payment, as above.
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let backup = Box::pin(payer.backup()).await.unwrap();
    let (id, request) = Box::pin(open_attempt(&world, &mut payer, &mut shop, &key, "7")).await;
    drop(payer);
    lookups_answer_for_a_day(&world, true);
    world.rail.settle(&id, false);
    world.clock.advance_ms(23 * HOUR_MS);
    let mut wallet = Box::pin(restored_from(&world, &backup)).await;
    let views = wallet.payments().await.unwrap();
    let rebuilt = views.iter().find(|view| view.attempt_id == id);
    assert!(rebuilt.is_some_and(|view| view.restored), "{views:?}");
    let obligation = rebuilt.unwrap().obligation;
    assert_eq!(lifetime(&mut wallet, &key).await, "0");
    Box::pin(wallet.receive(None)).await.unwrap();
    assert_eq!(outcome_of(&wallet, &id).await, Some(EntryOutcome::Failed));
    let claim = wallet.app().claim_evidence(&obligation).await;
    let view = claim.unwrap().unwrap().view;
    let shown = view.attempt(&id.to_bytes()).unwrap().outcome;
    assert_eq!(shown, Outcome::Failed);
    world.clock.advance_ms(2 * HOUR_MS);
    // A lookup doesn't show the payment that completes now; the complete history does.
    assert!(world.rail.hold_lookup_outcome(&id));
    world.rail.complete_after_failure(&id);
    Box::pin(assert_learned_paid(
        &world,
        &mut wallet,
        &id,
        &request,
        "rebuilt",
    ))
    .await;
    assert_eq!(lifetime(&mut wallet, &key).await, "7");
}

#[tokio::test]
async fn test_allowance_receive_reads_a_failure_a_payer_record_proves_paid() {
    // Another installation learns that a payment both hold as failed was made after all, and
    // writes its proof into the payer record, but not the outcome into the ledger. For this
    // one the claim still shows it failed and the resume still asks about it: the proof alone
    // makes the receive read the ledger, which copies the outcome (Paykit spec 8.3, Outcomes
    // in the ledger).
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(payer.identity());
    let (id, _) = Box::pin(attempt(
        &world,
        &mut payer,
        &mut shop,
        &key,
        Behaviour::Fail,
        "7",
    ))
    .await;
    let obligation = only_ledger(&payer).await.0.entries[0].obligation;
    let mut other = Box::pin(another_installation(&world, &mut payer, &key)).await;
    Box::pin(crate::common::finish_listing(&mut payer)).await;
    assert_eq!(read_in_a_receive(&world, &mut payer).await, 0);
    world.rail.complete_after_failure(&id);
    let records = other.app().records_of("paykit.payer_activity").await;
    world.alice.dispatch().fail_next(Fault::Unreachable {
        path: format!("/records/{}", b64(&records.unwrap()[0].key)),
        after: 0,
    });
    Box::pin(other.resume_payments()).await.unwrap();
    assert!(shown_paid(&other, &id).await);
    assert_eq!(outcome_of(&other, &id).await, Some(EntryOutcome::Failed));
    assert!(read_in_a_receive(&world, &mut payer).await > 0);
    let claim = payer.app().claim_evidence(&obligation).await;
    let view = claim.unwrap().unwrap().view;
    let shown = view.attempt(&id.to_bytes()).unwrap().outcome;
    assert_eq!(shown, Outcome::Failed);
    assert_eq!(outcome_of(&payer, &id).await, Some(EntryOutcome::Done));
}

#[tokio::test]
async fn test_allowance_receive_leaves_an_attempt_a_confirmed_resume_counted_unread() {
    // A failure the resume stopped asking about, then restored with a method that answers own
    // lookups for good and gives no complete history. The resume the user confirms counts the
    // attempt spent whatever the method says, so nothing asks about it, and the receive leaves
    // the ledger unread.
    let (world, mut payer, shop, key, id, _) = Box::pin(no_longer_asked(false)).await;
    let mut declared = world.rail.declaration();
    declared.history_retention_ms = None;
    declared.history_survives_restore = false;
    world.rail.set_declaration(declared);
    world.rail.set_history_payer(shop.identity());
    let backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    let mut restored = Box::pin(restored_from(&world, &backup)).await;
    let offer = offered(&mut restored, &key).await;
    Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
        .await
        .unwrap();
    let asked = world.rail.lookups_asked(&id);
    assert_eq!(read_in_a_receive(&world, &mut restored).await, 0);
    assert_eq!(world.rail.lookups_asked(&id), asked);
    assert_eq!(lifetime(&mut restored, &key).await, "7");
}

#[tokio::test]
async fn test_allowance_receive_reads_a_restored_ledger_until_it_is_resumed() {
    // A restored wallet with no complete history and a failed attempt: until its user confirms
    // a resume every receive reads, as nothing shows the copy it holds followed the ledger.
    // Once confirmed, the attempt counts spent whatever the method says, and nothing is read.
    // Another restore keeps what was counted, and not that it was resumed: it reads again.
    let (world, mut payer, mut shop, key) = Box::pin(first_grant()).await;
    world.rail.set_history_payer(shop.identity());
    let (id, _) = Box::pin(attempt(
        &world,
        &mut payer,
        &mut shop,
        &key,
        Behaviour::Fail,
        "5",
    ))
    .await;
    let mut backup = Box::pin(payer.backup()).await.unwrap();
    drop(payer);
    for restore in ["first", "second"] {
        let mut restored = Box::pin(restored_from(&world, &backup)).await;
        for _ in 0..2 {
            assert!(
                read_in_a_receive(&world, &mut restored).await > 0,
                "{restore}"
            );
        }
        let offer = offered(&mut restored, &key).await;
        Box::pin(restored.confirm_allowance_resume(&offer, UserConfirmed::new()))
            .await
            .unwrap();
        let asked = world.rail.lookups_asked(&id);
        assert_eq!(
            read_in_a_receive(&world, &mut restored).await,
            0,
            "{restore}"
        );
        assert_eq!(world.rail.lookups_asked(&id), asked, "{restore}");
        assert_eq!(lifetime(&mut restored, &key).await, "5", "{restore}");
        backup = Box::pin(restored.backup()).await.unwrap();
    }
}
