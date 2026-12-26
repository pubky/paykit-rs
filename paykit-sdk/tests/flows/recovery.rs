//! Recovering a payment a crash or a lost answer left open (Paykit spec 7.2, "What a payment
//! method declares", "No second execution"): what the payment method declares decides, and
//! a device clock that went back makes no finite retention look current.

use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{PayOptions, PayOutcome, RailDeclaration, Stage};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_core::claims::{ClaimStatus, Outcome};

use crate::common::{draft, keep_sighting, list_version, request_from, store, World, HOUR_MS};

const DAY_MS: u64 = 24 * HOUR_MS;

/// A payment left in flight on a wallet on `base`, then the wallet dropped. Returns the
/// attempt and the wallet's App ID.
async fn in_flight(
    w: &World,
    base: &Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (paykit_lib::AttemptId, [u8; 16]) {
    in_flight_with(w, base, crate::common::day_window()).await
}

/// As [`in_flight`], the wallet planning the payment under `config`.
async fn in_flight_with(
    w: &World,
    base: &Arc<dyn pubky_dispatch_client::store::StateStore>,
    config: paykit_sdk::PaykitConfig,
) -> (paykit_lib::AttemptId, [u8; 16]) {
    let mut wallet = w.wallet_with("wallet", Arc::clone(base), config).await;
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
    (attempt_id, wallet.app_id())
}

/// The device clock, an hour behind the time the payment was journaled.
fn clock_gone_back(w: &World) -> Arc<TestClock> {
    Arc::new(TestClock::new(w.clock.now_ms() - HOUR_MS))
}

#[tokio::test]
async fn test_recovery_clock_gone_back_empty_history_stays_uncertain() {
    let w = World::new();
    let base = store();
    let (attempt_id, app_id) = in_flight(&w, &base).await;
    // A history kept for a day: empty, it shows a handoff never started only within that
    // day of the journaling, which a clock now behind it can't tell.
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(DAY_MS)
        .with_history_survives_restore(true),
    );
    w.rail.forget_history(&attempt_id);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, clock_gone_back(&w))
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    // Nothing was written `failed`: the attempt stays open, "may be paid".
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, Stage::Paying);
    let claim = wallet
        .app_mut()
        .read_claim(&payment.obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Attempting);
    assert_eq!(claim.view.attempts[0].outcome, Outcome::Open);
}

#[tokio::test]
async fn test_recovery_clock_gone_back_idempotent_rail_not_handed_off_again() {
    let w = World::new();
    let base = store();
    let (attempt_id, app_id) = in_flight(&w, &base).await;
    // Idempotent for a day, without a history: a repeat is harmless only while the method
    // still remembers the key, which a clock now behind the journaling can't tell.
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_idempotency_retention_ms(DAY_MS),
    );
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, clock_gone_back(&w))
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_recovery_within_retention_idempotent_rail_asked_again() {
    let w = World::new();
    let base = store();
    let (attempt_id, app_id) = in_flight(&w, &base).await;
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_idempotency_retention_ms(DAY_MS),
    );
    // The clock moved on, within the day: the method still remembers the key, and every
    // check before paying passes again.
    w.clock.advance_ms(HOUR_MS);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&base),
            app_id,
            Arc::new(TestClock::new(w.clock.now_ms())),
        )
        .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Pending { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 2);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_recovery_clock_gone_back_own_identity_read_again() {
    let w = World::new();
    let base = store();
    let wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let device = Arc::new(TestClock::new(w.clock.now_ms()));
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&device))
        .await;
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app_mut()
        .refresh_identity()
        .await
        .unwrap()
        .confirmed_at()
        .is_some());
    // The own identity.json goes missing, and the device clock goes back 10 minutes: the
    // confirmation it now puts in the future shows nothing recent (Paykit spec 4).
    w.homeserver
        .remove(w.alice_id(), pubky_dispatch_core::records::IDENTITY_PATH);
    device.set_ms(device.now_ms() - 10 * 60_000);
    let refused = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(paykit_sdk::Refusal::IdentityUnavailable(_))
        ),
        "{refused:?}"
    );
    assert!(w.rail.all_executions().is_empty());
}

/// An idempotent rail without a history, remembering keys for good: only the claim can tell
/// a resume that an attempt was resolved.
pub(crate) fn idempotent_without_history() -> RailDeclaration {
    RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    )
    .with_idempotent(true)
}

#[tokio::test]
async fn test_recovery_attempt_resolved_failed_may_be_paid_again() {
    let w = World::new();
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
    // The user resolves the attempt as failed: the journal follows, so the request is
    // payable again, here as on the claim.
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Finished);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Open
    );
    // The method still reports the first payment pending, so the user pays again only over
    // that doubt, once shown it (Paykit spec 7.1, No automatic payment of doubtful claims).
    let held = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(paykit_sdk::Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = held.refusal()
    else {
        panic!("{held:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt_id]);
    let again = wallet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed((**doubt).clone()),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
}

#[tokio::test]
async fn test_recovery_attempt_resolved_done_never_dispatched_again() {
    let w = World::new();
    w.rail.set_declaration(idempotent_without_history());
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
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    // A resume finds nothing to do: the user said it was paid.
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_recovery_attempt_resolved_on_the_claim_not_handed_off_again() {
    let w = World::new();
    w.rail.set_declaration(idempotent_without_history());
    let base = store();
    let (attempt_id, app_id) = in_flight(&w, &base).await;
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&base),
            app_id,
            Arc::new(TestClock::new(w.clock.now_ms())),
        )
        .await;
    // The attempt is resolved on the claim behind the journal's back, as a receipt or
    // another own app's resolution would: the resume reads the claim before any repeat.
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let step = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .step;
    wallet
        .app_mut()
        .write_claim(
            pubky_dispatch_client::app::ClaimOp::done(
                obligation,
                step,
                attempt_id.to_bytes(),
                pubky_dispatch_core::claims::Basis::Owner,
                None,
            )
            .unwrap(),
            Vec::new(),
            pubky_dispatch_client::app::ObligationDeadline::NotKnown,
        )
        .await
        .unwrap();
    // The entry ends with nothing of this journal's to tell: reported once as resolved,
    // never as failed, and nothing after.
    let outcomes = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            outcomes.as_slice(),
            [PayOutcome::Resolved { attempt_id: resolved, .. }] if *resolved == attempt_id
        ),
        "{outcomes:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Finished);
    wallet
        .acknowledge_payment_outcome(&outcomes[0])
        .await
        .unwrap();
    assert!(wallet.resume_payments().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_recovery_repeat_refused_without_a_fresh_own_identity() {
    let w = World::new();
    w.rail.set_declaration(idempotent_without_history());
    let base = store();
    let (attempt_id, app_id) = in_flight(&w, &base).await;
    // The payer's identity.json goes missing, and its last confirmation is over 60 s old:
    // a repeat may execute money, so it needs the check a first handoff does (Paykit spec
    // 4, 7.2).
    w.homeserver
        .remove(w.alice_id(), pubky_dispatch_core::records::IDENTITY_PATH);
    w.clock.advance_ms(61_000);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&base),
            app_id,
            Arc::new(TestClock::new(w.clock.now_ms())),
        )
        .await;
    // The repeat is refused for that entry alone, which is left pending for the next resume.
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: left, .. }] if *left == attempt_id
        ),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Paying);
}

#[tokio::test]
async fn test_recovery_repeat_to_a_revoked_payee_app_held() {
    let w = World::new();
    w.rail.set_declaration(idempotent_without_history());
    let base = store();
    let (attempt_id, app_id) = in_flight(&w, &base).await;
    // Bob revokes the shop whose request carries the destination; the payer's copy of his
    // identity.json is looked up again once over 10 minutes old.
    let shop_id = w.bob.identity().app_keys("shop").app_id_bytes();
    let now = w.clock.now_ms();
    w.bob
        .next_doc(|body| {
            body.apps.retain(|a| a.app_id != shop_id);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id: shop_id,
                distrust_from: now,
            });
        })
        .unwrap();
    w.clock.advance_ms(11 * 60_000);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&base),
            app_id,
            Arc::new(TestClock::new(w.clock.now_ms())),
        )
        .await;
    // Not repeated, and not written `failed`: the first handoff may have paid.
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Paying);
}

#[tokio::test]
async fn test_recovery_slow_failed_own_identity_read_refuses_the_repeat() {
    let w = World::new();
    w.rail.set_declaration(idempotent_without_history());
    let base = store();
    let (attempt_id, app_id) = in_flight(&w, &base).await;
    let homeserver = Arc::new(crate::common::ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    let mut wallet = w
        .load_with_homeserver(
            &w.alice,
            Arc::clone(&base),
            app_id,
            Arc::clone(&homeserver) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>,
        )
        .await;
    // Confirmed now; then the refresh before the repeat takes 61 s and fails. The 60 s are
    // judged on the clock after the read: the confirmation is too old, and nothing is paid
    // (Paykit spec 4).
    assert!(wallet
        .app_mut()
        .refresh_identity()
        .await
        .unwrap()
        .confirmed_at()
        .is_some());
    homeserver.then(w.alice_id(), 61_000, true);
    // The repeat is refused for that entry alone, which is left pending for the next resume.
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [paykit_sdk::PayOutcome::Pending { attempt_id: left, .. }] if *left == attempt_id
        ),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// A world where alice's wallet stopped right after journaling `Paying`, before the payment
/// method was called, on an idempotent rail without a history. Returns the world, the
/// attempt, the wallet's App ID and its store, as committed.
async fn stopped_before_the_rail() -> (
    World,
    paykit_lib::AttemptId,
    [u8; 16],
    Arc<dyn pubky_dispatch_client::store::StateStore>,
) {
    use pubky_dispatch_client::store::{Fault, FaultStore, StateStore};
    for n in 1..64 {
        let w = World::new();
        w.rail.set_declaration(idempotent_without_history());
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let app_id = wallet.app_id();
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        drop(wallet);
        let faulty: Arc<dyn StateStore> =
            Arc::new(FaultStore::new(Arc::clone(&base), Fault::StopAfter(n)));
        let mut crashing = w
            .load_on_clock(&w.alice, faulty, app_id, Arc::clone(&w.clock))
            .await;
        let _ = crashing
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        drop(crashing);
        if !w.rail.all_executions().is_empty() {
            panic!("the rail was reached before the stop at {n}");
        }
        let wallet = w
            .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
            .await;
        let payments = wallet.payments().await.unwrap();
        if let [payment] = payments.as_slice() {
            if payment.stage == Stage::Paying {
                let attempt_id = payment.attempt_id;
                drop(wallet);
                return (w, attempt_id, app_id, base);
            }
        }
    }
    panic!("no commit journals Paying");
}

/// Alice's signer publishes her next identity.json at `generation`, naming `inbox`, on her
/// Homeserver only: the Dispatch her wallet follows isn't told.
fn publish_provider(w: &World, generation: u64, inbox: pubky_dispatch_core::records::Inbox) {
    let held = w.homeserver.identity_doc(&w.alice_id()).unwrap();
    let old = held.body().inbox.clone();
    let old_generation = held.generation();
    w.alice
        .sign_next(|body| {
            body.service_keys
                .push(pubky_dispatch_core::records::ServiceKeyEntry {
                    generation: old_generation,
                    key: old.service_key,
                });
            body.generation = generation;
            body.inbox = inbox;
        })
        .unwrap();
}

async fn resume_after_provider_change(change: impl FnOnce(&World)) {
    let (w, attempt_id, app_id, base) = stopped_before_the_rail().await;
    change(&w);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    // The attempt was written at a service or generation the identity no longer names:
    // nothing is paid on it, and it stays "may be paid" until the move rules resolve it
    // (Paykit spec 4, 7.2; Dispatch spec 12.5, 12.6).
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    assert!(w.rail.all_executions().is_empty());
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Paying);
}

#[tokio::test]
async fn test_recovery_not_paid_after_a_provider_change() {
    resume_after_provider_change(|w| {
        let held = w.homeserver.identity_doc(&w.alice_id()).unwrap();
        publish_provider(
            w,
            held.generation() + 1,
            pubky_dispatch_core::records::Inbox::new("https://alice-next.example", w.bob_id()),
        );
    })
    .await;
}

#[tokio::test]
async fn test_recovery_not_paid_after_a_generation_change_at_the_same_service() {
    resume_after_provider_change(|w| {
        let held = w.homeserver.identity_doc(&w.alice_id()).unwrap();
        publish_provider(w, held.generation() + 1, held.body().inbox.clone());
    })
    .await;
}

#[tokio::test]
async fn test_recovery_stopped_before_the_rail_paid_at_the_same_service() {
    let (w, attempt_id, app_id, base) = stopped_before_the_rail().await;
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_recovery_not_paid_once_the_own_app_is_unlisted() {
    let (w, attempt_id, app_id, base) = stopped_before_the_rail().await;
    // The signer drops the wallet from the identity's apps: its identity.json no longer
    // authorizes it (Paykit spec 4).
    w.alice
        .sign_next(|body| body.apps.retain(|a| a.app_id != app_id))
        .unwrap();
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
}

#[tokio::test]
async fn test_recovery_failure_that_completed_after_all_sends_its_proof() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Failed { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    // The method reported a failure, but the payment completed after all: its history shows
    // it paid. The owner sends its proof (Paykit spec 7.2).
    w.rail.complete_after_failure(&attempt_id);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid {
                proof_msg_id: Some(_),
                ..
            }]
        ),
        "{resumed:?}"
    );
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Paid
    );
    // Asked once: once acknowledged, it isn't reported twice.
    wallet
        .acknowledge_payment_outcome(&resumed[0])
        .await
        .unwrap();
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    // The payee verifies it and its receipt settles the claim.
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales[0].attempt_id, Some(attempt_id));
    assert!(shop
        .confirm_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
    wallet.receive(None).await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
    assert_eq!(w.rail.executions(&attempt_id), 1);
}

#[tokio::test]
async fn test_recovery_failure_past_the_history_window_not_asked_again() {
    let w = World::new();
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_history(true)
        .with_history_retention_ms(DAY_MS)
        .with_history_survives_restore(true),
    );
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Fail);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Failed { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    wallet.acknowledge_payment_outcome(&outcome).await.unwrap();
    // Past the day the history keeps a handoff, it is no evidence either way.
    w.clock.advance_ms(2 * DAY_MS);
    w.rail.complete_after_failure(&attempt_id);
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    assert_ne!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Paid
    );
}

#[tokio::test]
async fn test_recovery_list_expiring_during_the_own_identity_read_not_paid() {
    let w = World::new();
    w.rail.set_declaration(idempotent_without_history());
    let base = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    // Bob's list expires in 30 s.
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt12"),
        paykit_lib::bodies::ListEndpoint {
            payload: paykit_lib::PaymentEndpointPayload::new("lno1reusable").unwrap(),
            single_use: false,
        },
    );
    let body = paykit_lib::bodies::PrivatePaymentList {
        version: list_version(1, 1),
        payment_endpoints: endpoints,
        expires_at: w.clock.now_ms() + 30_000,
    }
    .to_body()
    .unwrap();
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[app_id],
        "paykit.private_payment_list",
        Vec::new(),
        body,
    );
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_without_request(paykit_sdk::UnrequestedPayment::new(
            w.bob_id(),
            crate::common::btc("0.001"),
        ))
        .await
        .outcome
        .unwrap()
    else {
        panic!("pending");
    };
    drop(wallet);
    // On resume, the list is still usable at the destination check; the own identity.json's
    // read takes 31 s, past the list's expiry but within the own copy's minute. Nothing is paid on it
    // (Paykit spec 5, 7.2).
    let reads = Arc::new(crate::common::ScriptedIdentityReads::new(
        Arc::clone(&w.homeserver),
        Arc::clone(&w.clock),
    ));
    reads.then(w.alice_id(), 31_000, false);
    let mut wallet = w
        .load_with_homeserver(
            &w.alice,
            Arc::clone(&base),
            app_id,
            Arc::clone(&reads) as Arc<dyn pubky_dispatch_client::app::HomeserverReader>,
        )
        .await;
    wallet.take_feed_as_read();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// The retention the boundary tests declare.
const RETENTION_MS: u64 = HOUR_MS;

/// The ages around the retention's end the boundary tests resume at: one before, at, and
/// one after.
const AROUND_THE_END: [(u64, bool); 3] = [
    (RETENTION_MS - 1, true),
    (RETENTION_MS, false),
    (RETENTION_MS + 1, false),
];

#[tokio::test]
async fn test_recovery_empty_history_proves_nothing_from_the_retention_end() {
    // Within the history's retention, an idempotent method too: the empty history is read once
    // and the handoff written failed, never handed to the method again (Paykit spec 7.2, No
    // second execution). From the retention's end on, only the method without one is resumed.
    let cases = AROUND_THE_END
        .iter()
        .map(|&(age, kept)| (age, kept, false))
        .chain(std::iter::once((RETENTION_MS - 1, true, true)));
    for (age, kept, idempotent) in cases {
        let w = World::new();
        let base = store();
        let journaled = w.clock.now_ms();
        let (attempt_id, app_id) = in_flight(&w, &base).await;
        w.rail.set_declaration(
            RailDeclaration::new(
                paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
            )
            .with_history(true)
            .with_history_retention_ms(RETENTION_MS)
            .with_history_survives_restore(true)
            .with_idempotent(idempotent)
            .with_idempotency_retention_ms(RETENTION_MS),
        );
        w.rail.forget_history(&attempt_id);
        let mut wallet = w
            .load_on_clock(
                &w.alice,
                Arc::clone(&base),
                app_id,
                Arc::new(TestClock::new(journaled + age)),
            )
            .await;
        let resumed = wallet.resume_payments().await.unwrap();
        // Within the retention an empty history shows the handoff never started; from its
        // end on, the history may have dropped it (Paykit spec 7.2).
        if kept {
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Failed { .. }]),
                "age {age} idempotent {idempotent}: {resumed:?}"
            );
            assert_eq!(w.rail.lookups_asked(&attempt_id), 1, "age {age}");
            assert_eq!(w.rail.pay_calls(&attempt_id), 1, "age {age}");
        } else {
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
                "age {age}: {resumed:?}"
            );
            assert_eq!(resumed[0].attempt_id(), attempt_id);
        }
    }
}

#[tokio::test]
async fn test_recovery_repeat_only_before_the_idempotency_retention_end() {
    for (age, kept) in AROUND_THE_END {
        let w = World::new();
        let base = store();
        let journaled = w.clock.now_ms();
        let (attempt_id, app_id) = in_flight(&w, &base).await;
        w.rail.set_declaration(
            RailDeclaration::new(
                paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
            )
            .with_idempotent(true)
            .with_idempotency_retention_ms(RETENTION_MS),
        );
        w.clock.set_ms(journaled + age);
        let mut wallet = w
            .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
            .await;
        wallet.take_feed_as_read();
        let resumed = wallet.resume_payments().await.unwrap();
        // At the retention's end the method may have forgotten the key: no repeat.
        if kept {
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Pending { .. }]),
                "age {age}: {resumed:?}"
            );
            assert_eq!(resumed[0].attempt_id(), attempt_id);
            assert_eq!(w.rail.pay_calls(&attempt_id), 2, "age {age}");
        } else {
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
                "age {age}: {resumed:?}"
            );
            assert_eq!(resumed[0].attempt_id(), attempt_id);
            assert_eq!(w.rail.pay_calls(&attempt_id), 1, "age {age}");
        }
    }
}

#[tokio::test]
async fn test_recovery_failure_asked_about_only_before_the_history_retention_end() {
    for (age, kept) in AROUND_THE_END {
        let w = World::new();
        let base = store();
        let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
        let app_id = wallet.app_id();
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        w.rail.set_declaration(
            RailDeclaration::new(
                paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
                paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
            )
            .with_idempotent(true)
            .with_history(true)
            .with_history_retention_ms(RETENTION_MS)
            .with_history_survives_restore(true),
        );
        let journaled = w.clock.now_ms();
        w.rail.next(Behaviour::Fail);
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        let PayOutcome::Failed { attempt_id, .. } = outcome else {
            panic!("{outcome:?}");
        };
        wallet.acknowledge_payment_outcome(&outcome).await.unwrap();
        drop(wallet);
        w.rail.complete_after_failure(&attempt_id);
        let mut wallet = w
            .load_on_clock(
                &w.alice,
                Arc::clone(&base),
                app_id,
                Arc::new(TestClock::new(journaled + age)),
            )
            .await;
        let resumed = wallet.resume_payments().await.unwrap();
        if kept {
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
                "age {age}: {resumed:?}"
            );
        } else {
            assert!(resumed.is_empty(), "age {age}: {resumed:?}");
        }
    }
}

/// How many payment proofs `shop` receives at its next read.
async fn proofs_received(shop: &mut paykit_sdk::Paykit) -> usize {
    let got = shop.receive(None).await.unwrap();
    got.report
        .events
        .iter()
        .filter(|e| {
            matches!(
                e,
                pubky_dispatch_client::app::AppEvent::MessageReceived { kind, .. }
                    if kind == "paykit.payment_proof"
            )
        })
        .count()
}

#[tokio::test]
async fn test_recovery_repeat_of_a_request_cancelled_since_withheld_and_paid_once() {
    // The payment is in flight, and the method keeps no history: a resume would repeat it.
    // Bob cancels the request meanwhile, and the wallet places his cancellation. The repeat
    // is withheld: the first handoff may have paid, so the attempt stays open, nothing
    // written. The method's history then shows the payment made: it ends paid, once, its
    // outcome written and its proof sent once.
    let w = World::new();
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
    w.rail.set_declaration(idempotent_without_history());
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, Stage::Paying);
    let obligation = payment.obligation;
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(claim.status, ClaimStatus::Attempting);
    // The method's history now shows the payment made.
    w.rail.settle(&attempt_id, true);
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true)
        .with_history(true),
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(w.rail.executions(&attempt_id), 1);
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(claim.status, ClaimStatus::Settled);
    assert_eq!(proofs_received(&mut shop).await, 1);
    wallet
        .acknowledge_payment_outcome(&resumed[0])
        .await
        .unwrap();
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    assert_eq!(proofs_received(&mut shop).await, 0);
}

#[tokio::test]
async fn test_recovery_repeat_withheld_by_a_kept_stop_it_couldnt_place() {
    // As above, but the wallet couldn't place bob's cancellation in the record, at its read
    // or at the resume: the cancellation it keeps withholds the repeat all the same.
    let w = World::new();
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
    w.rail.set_declaration(idempotent_without_history());
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    let refuse_next_batch = || {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: serde_json::Value::Null,
            });
    };
    refuse_next_batch();
    wallet.receive(None).await.unwrap();
    refuse_next_batch();
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    let key = wallet.request(&request).await.unwrap().record;
    let held = wallet.app().shared_record(&key).await.unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
    assert!(value["cancellation"].is_null(), "{value}");
}

/// The payment in flight, the method keeping no history, as a resume would repeat it.
async fn in_flight_without_history(
    w: &World,
) -> (
    paykit_sdk::Paykit,
    paykit_sdk::RequestRef,
    paykit_lib::AttemptId,
) {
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
    w.rail.set_declaration(idempotent_without_history());
    (wallet, request, attempt_id)
}

#[tokio::test]
async fn test_recovery_repeat_over_a_request_record_not_found_withheld() {
    // The Dispatch answers the request record's read `404`, though the wallet keeps its open
    // copy: nothing shows the request still open, so the repeat is withheld and the attempt
    // stays "may be paid".
    let w = World::new();
    let (mut wallet, _request, attempt_id) = in_flight_without_history(&w).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/records/".into(),
            code: pubky_dispatch_core::http::ErrorCode::NotFound,
            current: serde_json::Value::Null,
        });
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    assert_eq!(wallet.payments().await.unwrap()[0].stage, Stage::Paying);
}

#[tokio::test]
async fn test_recovery_repeat_over_a_newer_request_record_refused_withheld() {
    // Another own app wrote the request record over with a value the wallet refuses: the
    // copy it keeps is no evidence the request is open, so the repeat is withheld.
    let w = World::new();
    let (mut wallet, request, attempt_id) = in_flight_without_history(&w).await;
    let mut phone = w.wallet("phone").await;
    phone.receive(None).await.unwrap();
    crate::outcome_record::phone_writes(&mut phone, &request, Some(crate::outcome_record::INVALID))
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_recovery_repeat_ends_the_resume_at_a_store_failure_in_its_identity_read() {
    // Two payments in flight on an idempotent method without a history: a resume repeats
    // each, and reads the own identity.json again before the repeat. A newer one is
    // published, so the first repeat's read commits it, and that one commit fails. A store
    // failure stops the wallet as a whole: the resume returns it, and the later payment is
    // neither repeated nor written.
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    w.rail.set_declaration(idempotent_without_history());
    let faulty = Arc::new(FaultStore::new(store(), Fault::None));
    let base = Arc::clone(&faulty) as Arc<dyn pubky_dispatch_client::store::StateStore>;
    let mut wallet = w
        .wallet_with("wallet", Arc::clone(&base), crate::common::day_window())
        .await;
    let mut shop = w.shop().await;
    let requests = [
        request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await,
        request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await,
    ];
    wallet.receive(None).await.unwrap();
    for request in &requests {
        w.rail.next(Behaviour::Hang);
        let outcome = wallet
            .pay_request(request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    }
    let order = wallet.payments().await.unwrap();
    assert!(order.iter().all(|p| p.stage == Stage::Paying));
    let later = order[1].attempt_id;
    let doc = w.alice.sign_next(|_| {}).unwrap();
    w.alice.dispatch().deliver_identity(&doc).unwrap();
    // Past the 60 s of the last confirmation, a repeat reads the own identity.json again.
    w.clock.advance_ms(61_000);
    // The first commit of the own identity copy fails.
    let own = format!(
        "ident/{}/",
        pubky_dispatch_core::enc::pubky_id(&w.alice_id())
    );
    faulty.fail_put_once(own.as_bytes());
    let resumed = wallet.resume_payments().await;
    assert!(
        matches!(
            &resumed,
            Err(paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Store(_)
            ))
        ),
        "{resumed:?}"
    );
    assert_eq!(w.rail.pay_calls(&later), 1);
    let later = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == later)
        .unwrap();
    assert_eq!(later.stage, Stage::Paying);
}

/// A payment left pending, with a sighting of it made from `source` kept beside it, as a
/// record kept from before holds one; then the method reports it definitively failed.
/// Returns the world, the wallet, the request, the attempt and its obligation.
async fn failed_over_a_kept_sighting(
    source: serde_json::Value,
) -> (
    World,
    paykit_sdk::Paykit,
    paykit_sdk::RequestRef,
    paykit_lib::AttemptId,
    [u8; 32],
) {
    let w = World::new();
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
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    keep_sighting(
        &mut wallet,
        attempt_id,
        obligation,
        source,
        w.clock.now_ms(),
    )
    .await;
    w.rail.settle(&attempt_id, false);
    (w, wallet, request, attempt_id, obligation)
}

/// The method's definitive failure over a weak sighting, `source`: the resume records the
/// failure on the claim, and the user may pay the request again by hand (Paykit spec 7.2,
/// "Failed means definitively not paid"; 8.3, `failed` releases).
async fn method_failure_over_a_weak_sighting_is_recorded(source: serde_json::Value) {
    let (w, mut wallet, request, attempt_id, obligation) =
        failed_over_a_kept_sighting(source).await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id: id, .. }] if *id == attempt_id),
        "{resumed:?}"
    );
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.attempts[0].outcome, Outcome::Failed);
    let payment = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    assert_eq!(payment.stage, Stage::Finished);
    // Once acknowledged, nothing is left to resume, nor in progress: the user pays the
    // request again.
    wallet
        .acknowledge_payment_outcome(&resumed[0])
        .await
        .unwrap();
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
    assert_ne!(again.attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_recovery_method_failure_over_an_unsigned_done_is_recorded_failed() {
    // A claim read once showed the attempt `done` without a signature: a faulty, divergent
    // or rebuilt view can show that, so it doesn't stand against the method's failure.
    method_failure_over_a_weak_sighting_is_recorded(serde_json::json!({
        "kind": "claim_shows_done"
    }))
    .await;
}

#[tokio::test]
async fn test_recovery_method_failure_over_an_undated_proof_is_recorded_failed() {
    // A copy of a payer proof was held without a dated write of the record.
    method_failure_over_a_weak_sighting_is_recorded(serde_json::json!({
        "kind": "payer_proof", "dated": false
    }))
    .await;
}

/// The sources a kept sighting may name that stand against a failure (Paykit spec 7.2,
/// "Failed means definitively not paid").
fn strong_sources() -> [serde_json::Value; 4] {
    [
        serde_json::json!({ "kind": "method_proof" }),
        serde_json::json!({ "kind": "paid_history" }),
        serde_json::json!({ "kind": "signed_done" }),
        serde_json::json!({ "kind": "payer_proof", "dated": true }),
    ]
}

/// The weak sources a record kept from before may name.
fn weak_sources() -> [serde_json::Value; 2] {
    [
        serde_json::json!({ "kind": "claim_shows_done" }),
        serde_json::json!({ "kind": "payer_proof", "dated": false }),
    ]
}

#[tokio::test]
async fn test_recovery_method_failure_over_a_strong_sighting_stays_uncertain() {
    use pubky_dispatch_client::app::UserConfirmed;
    for source in strong_sources() {
        let (w, mut wallet, request, attempt_id, obligation) =
            failed_over_a_kept_sighting(source.clone()).await;
        // No `failed` is written, by the resume or the user, and no second payment goes.
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
            "{source}: {resumed:?}"
        );
        let refused = wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                paykit_sdk::Resolution::Failed,
                UserConfirmed::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&paykit_sdk::Refusal::AlreadyPaid),
            "{source}: {refused:?}"
        );
        let claim = wallet
            .app_mut()
            .read_claim(&obligation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.view.attempts[0].outcome, Outcome::Open, "{source}");
        let again = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome;
        assert_eq!(
            again.as_ref().err().and_then(|e| e.refusal()),
            Some(&paykit_sdk::Refusal::PaymentInProgress),
            "{source}: {again:?}"
        );
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    }
}

#[tokio::test]
async fn test_recovery_users_failure_over_a_weak_sighting_is_accepted() {
    // The user's `failed` is refused only over a strong sighting (Paykit spec 7.2, "Failed
    // means definitively not paid"; 7.3): over a weak one it is written, and the request can
    // be paid again.
    use pubky_dispatch_client::app::UserConfirmed;
    for source in weak_sources() {
        let (w, mut wallet, request, attempt_id, obligation) =
            failed_over_a_kept_sighting(source.clone()).await;
        wallet
            .resolve_attempt(
                &obligation,
                attempt_id,
                paykit_sdk::Resolution::Failed,
                UserConfirmed::new(),
            )
            .await
            .unwrap_or_else(|error| panic!("{source}: {error:?}"));
        let claim = wallet
            .app_mut()
            .read_claim(&obligation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.view.attempts[0].outcome, Outcome::Failed, "{source}");
        let again = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(
            matches!(again, PayOutcome::Paid { .. }),
            "{source}: {again:?}"
        );
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    }
}

#[tokio::test]
async fn test_recovery_method_failure_over_a_signed_done_stays_uncertain() {
    // A signed `done` once seen stands: nothing writes `failed` over it, every resume
    // reports it uncertain, and neither the user's `failed` nor a second payment goes. The
    // user's `done`, which is what the sighting says, settles it (Paykit spec 7.2, "Failed
    // means definitively not paid"; 7.3).
    use pubky_dispatch_client::app::UserConfirmed;
    let (w, mut wallet, request, attempt_id, obligation) =
        failed_over_a_kept_sighting(serde_json::json!({ "kind": "signed_done" })).await;
    for _ in 0..2 {
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id: id, .. }] if *id == attempt_id),
            "{resumed:?}"
        );
    }
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.attempts[0].outcome, Outcome::Open);
    let refused = wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Failed,
            UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{refused:?}"
    );
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert_eq!(
        again.as_ref().err().and_then(|e| e.refusal()),
        Some(&paykit_sdk::Refusal::PaymentInProgress),
        "{again:?}"
    );

    // The user's `done` finishes the entry and settles the claim: nothing is left to resume,
    // and the obligation reads paid.
    wallet
        .resolve_attempt(
            &obligation,
            attempt_id,
            paykit_sdk::Resolution::Done,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    let payment = wallet
        .payments()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.attempt_id == attempt_id)
        .unwrap();
    assert_eq!(payment.stage, Stage::Finished);
    let claim = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
    assert_eq!(claim.view.attempts[0].outcome, Outcome::Done);
    let again = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    assert_eq!(
        again.as_ref().err().and_then(|e| e.refusal()),
        Some(&paykit_sdk::Refusal::AlreadyPaid),
        "{again:?}"
    );
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// The history's retention ends while the method looks the handoff up: the empty history it
/// gives is judged when it answers, past the retention, so it proves nothing, and the
/// payment stays open (Paykit spec 7.2: silence after the history's retention can't prove
/// nonpayment).
#[tokio::test]
async fn test_recovery_retention_ending_during_the_lookup_proves_nothing() {
    let w = World::new();
    let base = store();
    let journaled = w.clock.now_ms();
    let (attempt_id, app_id) = in_flight(&w, &base).await;
    w.rail.set_declaration(
        RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(RETENTION_MS)
        .with_history_survives_restore(true),
    );
    w.rail.forget_history(&attempt_id);
    w.clock.set_ms(journaled + RETENTION_MS - 1);
    let clock = Arc::clone(&w.clock);
    w.rail
        .during_next_lookup(move || clock.set_ms(journaled + RETENTION_MS));
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
        "{resumed:?}"
    );
    assert_eq!(resumed[0].attempt_id(), attempt_id);
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}
