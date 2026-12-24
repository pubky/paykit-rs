//! An alarm ends once the app follows a later generation of its identity (Pubky Dispatch spec
//! 10.1, "What ends an alarm"): after a declared loss the app reconciles before it pays, and
//! after a new service key it goes on. A claim the lost service is proved to have settled
//! doesn't stop it again.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, HeldForUserReason, PayOptions, PayOutcome, Paykit, PaykitError, Refusal, RequestRef,
};
use pubky_dispatch_client::app::{
    Alarm, AppError, AppEvent, ClaimOp, OpBatch, Refusal as ClientRefusal,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_client::transport::Transport;
use pubky_dispatch_core::claims::{Basis, ClaimStatus};
use pubky_dispatch_core::records::{Inbox, RemovedApp, CLOCK_TOLERANCE_MS};

use super::{declare_loss, executions, follow_loss};
use crate::common::{draft, list_version, request_from, store, World, ALICE_ORIGIN};
use crate::credit_once::EarlierAnswer;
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

/// A request of bob's that alice's apps hold, with its claim's key and deadline.
struct Requested {
    request: RequestRef,
    obligation: [u8; 32],
    deadline: u64,
}

impl Requested {
    fn attempt(&self, step: u64, attempt: [u8; 16]) -> ClaimOp {
        ClaimOp::attempt(self.obligation, step, attempt, 300, Some(self.deadline))
    }

    fn done(&self, step: u64, attempt: [u8; 16]) -> ClaimOp {
        ClaimOp::done(self.obligation, step, attempt, Basis::Owner, Some([7; 32])).unwrap()
    }
}

async fn requested(w: &World, apps: [&mut Paykit; 2]) -> Requested {
    let mut shop = w.shop().await;
    let deadline = w.clock.now_ms() + 90 * 24 * crate::common::HOUR_MS;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("1", w.clock.now_ms()).with_proposal_expires_at_ms(deadline),
    )
    .await;
    let mut obligation = [0; 32];
    for app in apps {
        app.receive(None).await.unwrap();
        obligation = paykit_lib::derive::request_obligation_blinded(
            &app.app().blind(&request.payee),
            &app.app().blind(&request.request_hash),
            0,
        );
    }
    Requested {
        request,
        obligation,
        deadline,
    }
}

/// `app` writes the claim entry `op`.
async fn claim(app: &mut Paykit, op: ClaimOp) {
    app.app_mut()
        .submit_batch(OpBatch::new().op(op.kind()))
        .await
        .unwrap();
}

/// The status and step of the claim of `asked` as the service shows them.
async fn claim_shown(app: &mut Paykit, asked: &Requested) -> (ClaimStatus, u64) {
    let read = app.app_mut().read_claim(&asked.obligation).await.unwrap();
    let view = read.expect("the claim").view;
    (view.status, view.step)
}

/// Whether the app keeps a proof of the settled claim of `asked`.
async fn keeps_a_proof(app: &Paykit, asked: &Requested) -> bool {
    let kept = app.app().claim_evidence(&asked.obligation).await.unwrap();
    kept.expect("the kept claim").settled_proof.is_some()
}

/// The claim the phone saw settled at alice's service by another of her apps, with no proof
/// of it; that app never comes back to upload its own.
async fn seen_settled_without_a_proof(w: &World) -> (Paykit, Requested) {
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let asked = requested(w, [&mut wallet, &mut phone]).await;
    claim(&mut wallet, asked.attempt(0, [31; 16])).await;
    claim(&mut wallet, asked.done(1, [31; 16])).await;
    refused_as_paid(w, &mut phone, &asked.request).await;
    assert!(!keeps_a_proof(&phone, &asked).await);
    (phone, asked)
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
async fn test_alarm_end_a_claim_proved_settled_at_the_lost_service_raises_no_alarm_at_the_next() {
    // The wallet settled the claim while the tablet's attempt was open, so the phone read it
    // with its proofs. The wallet is removed with the loss and distrusted from before its
    // attempt, so the new service takes nothing of it, and the claim is free there once the
    // tablet's attempt failed. That service never held the settled claim, as the proof of the
    // lost one shows: the phone refuses the request as already paid and raises no alarm
    // (Paykit spec 7.2, Kept proofs; Dispatch spec 10.1, 12.6).
    let w = World::new();
    let mut tablet = w.wallet("tablet").await;
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let asked = requested(&w, [&mut wallet, &mut phone]).await;
    let removed = RemovedApp {
        app_id: wallet.app_id(),
        distrust_from: w.clock.now_ms(),
    };
    w.clock.advance_ms(60_000);
    let (paid, open) = ([31; 16], [32; 16]);
    claim(&mut wallet, asked.attempt(0, paid)).await;
    // The wallet's attempt is orphaned, and the user lets the tablet try.
    w.clock.advance_ms(400_000);
    claim(&mut tablet, ClaimOp::unknown(asked.obligation, 1, paid)).await;
    claim(&mut tablet, asked.attempt(2, open)).await;
    claim(&mut wallet, asked.done(3, paid)).await;
    refused_as_paid(&w, &mut phone, &asked.request).await;
    assert!(keeps_a_proof(&phone, &asked).await);

    w.clock.advance_ms(60_000);
    let next = declare_loss(&w);
    let doc = w
        .alice
        .sign_next(|body| {
            body.apps.retain(|app| app.app_id != removed.app_id);
            body.removed.push(removed);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    follow_loss(&mut tablet).await;
    let (_, step) = claim_shown(&mut tablet, &asked).await;
    claim(&mut tablet, ClaimOp::failed(asked.obligation, step, open)).await;
    follow_loss(&mut phone).await;
    for _ in 0..2 {
        refused_as_paid(&w, &mut phone, &asked.request).await;
    }
    assert_eq!(claim_shown(&mut phone, &asked).await.0, ClaimStatus::Free);
}

#[tokio::test]
async fn test_alarm_end_a_claim_seen_settled_without_a_proof_raises_the_alarm_at_the_next() {
    // What the phone keeps doesn't say which service showed the claim settled, so a free claim
    // at the new one may be that one's own rollback: the phone stops, and pays nothing (Paykit
    // spec 7.2, Kept proofs; Dispatch spec 10.1).
    let w = World::new();
    let mut tablet = w.wallet("tablet").await;
    let (mut phone, asked) = seen_settled_without_a_proof(&w).await;

    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut tablet).await;
    claim(&mut tablet, asked.attempt(0, [32; 16])).await;
    claim(&mut tablet, ClaimOp::failed(asked.obligation, 1, [32; 16])).await;
    follow_loss(&mut phone).await;
    rolled_back(&w, &mut phone, &asked).await;
}

#[tokio::test]
async fn test_alarm_end_a_claim_settled_at_the_next_service_too_raises_the_alarm_there() {
    // Another app makes the claim anew at the new service, then the wallet's upload settles it
    // there and the wallet reads it. That service held it settled, so its earlier answer that
    // shows the claim free is a rollback, whatever the proof of the lost service says (Paykit
    // spec 7.2, Kept proofs; Dispatch spec 10.1, 12.6).
    let w = World::new();
    let transport = EarlierAnswer::new(&w, super::NEXT_SECRET);
    let through = |name| {
        w.join_through(
            &w.alice,
            name,
            AppScopes::new().pay().build().unwrap(),
            Default::default(),
            store(),
            Arc::clone(&transport) as Arc<dyn Transport>,
        )
    };
    let mut tablet = through("tablet").await;
    let mut wallet = through("wallet").await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let asked = requested(&w, [&mut tablet, &mut wallet]).await;
    claim(&mut wallet, asked.attempt(0, [31; 16])).await;
    claim(&mut wallet, asked.done(1, [31; 16])).await;
    assert!(keeps_a_proof(&wallet, &asked).await);

    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut tablet).await;
    claim(&mut tablet, asked.attempt(0, [32; 16])).await;
    claim(&mut tablet, ClaimOp::failed(asked.obligation, 1, [32; 16])).await;
    *transport.path.lock().unwrap() = Some("/claims/".into());
    let shown = claim_shown(&mut tablet, &asked).await;
    assert_eq!(shown.0, ClaimStatus::Free);
    follow_loss(&mut wallet).await;
    let shown = claim_shown(&mut wallet, &asked).await;
    assert_eq!(shown.0, ClaimStatus::Settled);
    transport.overtaken.store(true, Ordering::SeqCst);
    rolled_back(&w, &mut wallet, &asked).await;
}

/// A phone that once failed to pay a request and keeps the proof of its claim, which the lost service
/// settled after six steps, by two apps the signer removes with the loss. The next one takes
/// nothing of theirs: it shows the phone the claim free, the answer `EarlierAnswer` keeps, and
/// the tablet settles the claim there after fewer steps. The phone hasn't seen that yet.
async fn settled_in_fewer_steps(w: &World) -> (Paykit, Requested, Arc<EarlierAnswer>) {
    let transport = EarlierAnswer::new(w, super::NEXT_SECRET);
    let mut wallet = w.wallet("wallet").await;
    let mut spare = w.wallet("spare").await;
    let mut tablet = w.wallet("tablet").await;
    let mut phone = w
        .join_through(
            &w.alice,
            "phone",
            AppScopes::new().pay().build().unwrap(),
            Default::default(),
            store(),
            Arc::clone(&transport) as Arc<dyn Transport>,
        )
        .await;
    let mut asked = requested(w, [&mut wallet, &mut phone]).await;
    let distrust_from = w.clock.now_ms();
    let removed = [wallet.app_id(), spare.app_id()].map(|app_id| RemovedApp {
        app_id,
        distrust_from,
    });
    w.clock.advance_ms(60_000);
    // The phone's own payment fails, so its record has it look at this claim when it reconciles.
    w.rail.next(Behaviour::Fail);
    let failed = phone
        .pay_request(&asked.request, PayOptions::default())
        .await
        .outcome;
    assert!(
        matches!(failed, Ok(PayOutcome::Failed { .. })),
        "{failed:?}"
    );
    let read = phone.app_mut().read_claim(&asked.obligation).await.unwrap();
    asked.deadline = read
        .expect("the claim")
        .view
        .deadline
        .expect("its deadline");
    let (paid, open) = ([31; 16], [32; 16]);
    claim(&mut wallet, asked.attempt(2, paid)).await;
    // The wallet's attempt is orphaned, and the user lets the spare app try: its attempt is
    // open when the wallet's is done, so the phone reads the claim with its entries.
    w.clock.advance_ms(400_000);
    claim(&mut spare, ClaimOp::unknown(asked.obligation, 3, paid)).await;
    claim(&mut spare, asked.attempt(4, open)).await;
    claim(&mut wallet, asked.done(5, paid)).await;
    refused_as_paid(w, &mut phone, &asked.request).await;
    assert!(keeps_a_proof(&phone, &asked).await);

    w.clock.advance_ms(60_000);
    let next = declare_loss(w);
    let doc = w
        .alice
        .sign_next(|body| {
            for app in removed {
                body.apps.retain(|listed| listed.app_id != app.app_id);
                body.removed.push(app);
            }
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    follow_loss(&mut tablet).await;
    claim(&mut tablet, asked.attempt(0, [33; 16])).await;
    claim(&mut tablet, ClaimOp::failed(asked.obligation, 1, [33; 16])).await;
    follow_loss(&mut phone).await;
    // The first answer the transport keeps, which the service gives again after its rollback.
    *transport.path.lock().unwrap() = Some("/claims/".into());
    refused_as_paid(w, &mut phone, &asked.request).await;
    // The phone's upload took a step of its own.
    let (_, step) = claim_shown(&mut tablet, &asked).await;
    claim(&mut tablet, asked.attempt(step, [34; 16])).await;
    claim(&mut tablet, asked.done(step + 1, [34; 16])).await;
    let read = tablet.app_mut().read_claim(&asked.obligation).await;
    let read = read.unwrap().expect("the claim");
    assert_eq!(
        (read.view.status, read.view.step),
        (ClaimStatus::Settled, 5)
    );
    assert!(read.entries.is_empty(), "{read:?}");
    (phone, asked, transport)
}

/// The service gives its earlier answer, which shows the claim of `asked` free. The phone
/// keeps what this service showed it, the claim settled, in place of the lost one's view.
async fn settled_then_free(
    w: &World,
    phone: &mut Paykit,
    asked: &Requested,
    transport: &EarlierAnswer,
) {
    let kept = phone.app().claim_evidence(&asked.obligation).await.unwrap();
    let kept = kept.unwrap().view;
    assert_eq!((kept.status, kept.step), (ClaimStatus::Settled, 5));
    transport.overtaken.store(true, Ordering::SeqCst);
    rolled_back(w, phone, asked).await;
}

#[tokio::test]
async fn test_alarm_end_a_claim_settled_in_fewer_steps_at_the_next_service_raises_the_alarm() {
    // A claim's steps start anew at the next service, so the phone takes its view in place of
    // the lost service's, though of an earlier step. It saw this one hold the claim settled,
    // so its answer that shows it free is a rollback (Paykit spec 7.2, Kept proofs; Dispatch
    // spec 10.1, 12.6).
    let w = World::new();
    let (mut phone, asked, transport) = settled_in_fewer_steps(&w).await;
    refused_as_paid(&w, &mut phone, &asked.request).await;
    settled_then_free(&w, &mut phone, &asked, &transport).await;
}

#[tokio::test]
async fn test_alarm_end_a_claim_a_reconciliation_saw_settled_in_fewer_steps_raises_the_alarm() {
    // The same where only a reconciliation saw the claim settled at the next service, before
    // any payment read it.
    let w = World::new();
    let (mut phone, asked, transport) = settled_in_fewer_steps(&w).await;
    phone.reconcile().await.unwrap();
    settled_then_free(&w, &mut phone, &asked, &transport).await;
}

/// The app takes the free claim of `asked` for a rollback: it stops, and pays nothing.
async fn rolled_back(w: &World, app: &mut Paykit, asked: &Requested) {
    let stopped = app
        .pay_request(&asked.request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            stopped,
            PaykitError::Client(AppError::Alarm(Alarm::ProtocolRollback { .. }))
        ),
        "{stopped:?}"
    );
    assert!(app.app().alarm().is_some());
    assert_eq!(executions(w), 0);
}

#[tokio::test]
async fn test_alarm_end_a_claim_missing_at_the_next_service_raises_no_alarm() {
    // No app makes the claim at the new service, which so shows none: it never held the
    // settled one, and the phone still refuses the request as already paid, with no alarm
    // (Paykit spec 7.2, Kept proofs; Dispatch spec 10.1, 12.6).
    let w = World::new();
    let (mut phone, asked) = seen_settled_without_a_proof(&w).await;

    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut phone).await;
    for _ in 0..2 {
        refused_as_paid(&w, &mut phone, &asked.request).await;
    }
}
