//! An alarm ends once the app follows a later generation of its identity (Pubky Dispatch spec
//! 10.1, "What ends an alarm"): after a declared loss the app reconciles before it pays, after
//! a new service key it goes on, and nothing the lost service showed stops it again.

use std::sync::Arc;

use paykit_sdk::{
    HeldForUserReason, PayOptions, PayOutcome, Paykit, PaykitError, Refusal, RequestRef,
};
use pubky_dispatch_client::app::{
    Alarm, AppError, AppEvent, ClaimOp, OpBatch, Refusal as ClientRefusal,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_core::claims::{Basis, ClaimStatus};
use pubky_dispatch_core::records::{Inbox, CLOCK_TOLERANCE_MS};

use super::{declare_loss, executions, follow_loss};
use crate::common::{draft, list_version, request_from, World, ALICE_ORIGIN};
use crate::local_state::lists_of;

/// Paykit finds alice's service at fault, and the wallet stops: it neither reads nor pays.
async fn stop(wallet: &mut Paykit) -> Alarm {
    let alarm = wallet
        .app_mut()
        .raise_rollback("paykit", "test rollback")
        .await
        .unwrap();
    let refused = wallet.receive(None).await.unwrap_err();
    assert!(
        matches!(
            refused,
            PaykitError::Client(AppError::Refused(ClientRefusal::Stopped))
        ),
        "{refused:?}"
    );
    alarm
}

/// The ends of an alarm told in `events`, with the generation followed.
fn ends(events: &[AppEvent]) -> Vec<(Alarm, u64)> {
    events
        .iter()
        .filter_map(|event| match event {
            AppEvent::AlarmEnded {
                alarm, generation, ..
            } => Some((alarm.clone(), *generation)),
            _ => None,
        })
        .collect()
}

/// Alice's signer changes her service's key in place: the same account at the next
/// generation, with no loss.
fn change_key(w: &World) -> Arc<ScriptedDispatch> {
    let next = w.alice.dispatch().change_key_into([0x5a; 32]);
    w.router.add_dispatch(ALICE_ORIGIN, &next);
    let doc = w
        .alice
        .sign_next(|body| {
            body.generation += 1;
            body.inbox = Inbox::new(ALICE_ORIGIN, next.service_key());
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    next
}

#[tokio::test]
async fn test_alarm_end_at_a_declared_loss_reconciles_before_a_payment() {
    // The receive that follows the declared loss ends the alarm and tells the host. No
    // attempt goes until the loss's reconciliation ended; then a request from after the
    // loss's window is paid (Dispatch spec 10.1, 12.6; Paykit spec 7.3).
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let before = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let alarm = stop(&mut wallet).await;

    declare_loss(&w);
    let read = wallet.receive(None).await.unwrap();
    assert_eq!(ends(&read.report.events), [(alarm, 2)]);
    assert_eq!(wallet.app().alarm(), None);
    assert!(wallet.app().reconcile_mode());
    let refused = wallet
        .pay_request(&before, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::HeldForUser(HeldForUserReason::DispatchClient(_)))
        ),
        "{refused:?}"
    );

    let uncertain_until_ms = follow_loss(&mut wallet).await;
    // The floor written anew lies the tolerance past the window's end, and a request counts as
    // later only past the tolerance again (Paykit wire 5.6).
    let left_ms = uncertain_until_ms.saturating_sub(w.clock.now_ms());
    w.clock.advance_ms(left_ms + 2 * CLOCK_TOLERANCE_MS + 1_000);
    let after = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request_automatically(&after, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 1);
}

#[tokio::test]
async fn test_alarm_end_at_a_new_service_key_takes_a_list_of_the_same_read() {
    // A new service key loses nothing, so the history stays continuous: a list the read that
    // ends the alarm brings is taken as after any read, with nothing held for the user, and a
    // payment goes at once (Dispatch spec 10.1; Paykit spec 6, "Continuous history").
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let alarm = stop(&mut wallet).await;

    change_key(&w);
    let read = wallet.receive(None).await.unwrap();
    assert_eq!(ends(&read.report.events), [(alarm, 2)]);
    assert_eq!(wallet.app().alarm(), None);
    assert!(!wallet.app().reconcile_mode());
    let held = wallet.app().protocol_scan("paykit", b"lh/").await.unwrap();
    assert!(held.is_empty(), "{held:?}");
    assert!(wallet
        .app_mut()
        .read_record(&lists_of(&w, &shop.app_id()))
        .await
        .unwrap()
        .is_some());
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
}

#[tokio::test]
async fn test_alarm_end_event_stays_until_the_host_acknowledges_it() {
    // The host may stop before it took the alarm off the screen: the end of the alarm is told
    // after every load until the host acknowledges it, and never again after (Dispatch spec
    // 10.1).
    let w = World::new();
    let disk = crate::common::store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&disk)).await;
    wallet.receive(None).await.unwrap();
    let app_id = wallet.app_id();
    let load = || {
        let clock = Arc::clone(&w.clock);
        w.load_on_clock(&w.alice, Arc::clone(&disk), app_id, clock)
    };
    let alarm = stop(&mut wallet).await;
    change_key(&w);
    let read = wallet.receive(None).await.unwrap();
    assert_eq!(ends(&read.report.events), [(alarm.clone(), 2)]);
    drop(wallet);

    let mut wallet = load().await;
    wallet.receive(None).await.unwrap();
    let owed = wallet.unacknowledged_events().await.unwrap();
    assert_eq!(ends(&owed), [(alarm, 2)]);
    let id = owed
        .iter()
        .find(|event| matches!(event, AppEvent::AlarmEnded { .. }))
        .and_then(AppEvent::id)
        .unwrap();
    wallet.app_mut().ack_events_for("paykit", id).await.unwrap();
    drop(wallet);

    let mut wallet = load().await;
    let read = wallet.receive(None).await.unwrap();
    assert_eq!(ends(&read.report.events), []);
    assert_eq!(ends(&wallet.unacknowledged_events().await.unwrap()), []);
}

/// Bob's request, whose claim the phone saw settled at alice's service by another of her
/// apps, with no proof of it; that app never comes back to upload its own.
async fn seen_settled_without_a_proof(w: &World) -> (Paykit, RequestRef, [u8; 32], u64) {
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let deadline = w.clock.now_ms() + 90 * 24 * crate::common::HOUR_MS;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("1", w.clock.now_ms()).with_proposal_expires_at_ms(deadline),
    )
    .await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let obligation = paykit_lib::derive::request_obligation_blinded(
        &phone.app().blind(&request.payee),
        &phone.app().blind(&request.request_hash),
        0,
    );
    let settled = [31; 16];
    let attempt = ClaimOp::attempt(obligation, 0, settled, 300, Some(deadline)).kind();
    let done = ClaimOp::done(obligation, 1, settled, Basis::Owner, Some([7; 32]))
        .unwrap()
        .kind();
    for op in [attempt, done] {
        wallet
            .app_mut()
            .submit_batch(OpBatch::new().op(op))
            .await
            .unwrap();
    }
    refused_as_paid(w, &mut phone, &request).await;
    let kept = phone.app().claim_evidence(&obligation).await.unwrap();
    assert!(kept.is_some_and(|kept| kept.settled_proof.is_none()));
    (phone, request, obligation, deadline)
}

/// The app refuses `request` as already paid, with no alarm and nothing handed to the method.
async fn refused_as_paid(w: &World, app: &mut Paykit, request: &RequestRef) {
    let refused = app
        .pay_request(request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(app.app().alarm(), None);
    assert_eq!(executions(w), 0);
}

#[tokio::test]
async fn test_alarm_end_a_claim_settled_at_the_lost_service_raises_no_alarm_at_the_next() {
    // At the new service another app makes the claim anew, and it is free: that service never
    // held the settled one, so the phone refuses the request as already paid and raises no
    // alarm (Paykit spec 7.2, Kept proofs; Dispatch spec 10.1, 12.6).
    let w = World::new();
    let mut tablet = w.wallet("tablet").await;
    let (mut phone, request, obligation, deadline) = seen_settled_without_a_proof(&w).await;

    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut tablet).await;
    let failed = [32; 16];
    for op in [
        ClaimOp::attempt(obligation, 0, failed, 300, Some(deadline)).kind(),
        ClaimOp::failed(obligation, 1, failed).kind(),
    ] {
        tablet
            .app_mut()
            .submit_batch(OpBatch::new().op(op))
            .await
            .unwrap();
    }
    follow_loss(&mut phone).await;
    for _ in 0..2 {
        refused_as_paid(&w, &mut phone, &request).await;
    }
    let claim = phone.app_mut().read_claim(&obligation).await.unwrap();
    assert_eq!(claim.expect("the new claim").view.status, ClaimStatus::Free);
}

#[tokio::test]
#[ignore = "the pinned client takes a claim missing after a loss for a rollback of the new service"]
async fn test_alarm_end_a_claim_missing_at_the_next_service_raises_no_alarm() {
    // No app makes the claim at the new service, which so shows none: it never held the
    // settled one, and the phone still refuses the request as already paid, with no alarm
    // (Paykit spec 7.2, Kept proofs; Dispatch spec 10.1, 12.6).
    let w = World::new();
    let (mut phone, request, _, _) = seen_settled_without_a_proof(&w).await;

    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut phone).await;
    for _ in 0..2 {
        refused_as_paid(&w, &mut phone, &request).await;
    }
}
