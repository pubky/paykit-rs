use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use paykit_lib::{derive::payment_obligation, AttemptId};
use pubky_dispatch_client::app::{server_time_in, ClaimOp, ObligationDeadline, OpBatch};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{
    AcquireOutcome, CommitOutcome, KeyValue, MemoryStore, StateStore, StoreOwner, Write, WriteBatch,
};

use crate::common::{FinishRestore, World};

struct CommitClock {
    inner: MemoryStore,
    clock: Arc<TestClock>,
    advance: AtomicU64,
    stop: Mutex<Option<RecordingStop>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordingStop {
    BeforeCustody,
    AfterCustody,
    Closed,
}

impl CommitClock {
    fn queues_batch(writes: &WriteBatch) -> bool {
        writes
            .writes()
            .iter()
            .any(|write| matches!(write, Write::Put { key, .. } if key.starts_with(b"opq/")))
    }

    fn after_queue(&self) {
        self.clock
            .advance_ms(self.advance.swap(0, Ordering::SeqCst));
    }

    fn apply(
        &self,
        writes: WriteBatch,
        apply: impl FnOnce(WriteBatch) -> Result<CommitOutcome, StoreError>,
    ) -> Result<CommitOutcome, StoreError> {
        let queued = Self::queues_batch(&writes);
        // A recording's attempt index and its signed operations share one commit.
        let recording = writes.writes().iter().any(|write| {
            matches!(
                write, Write::Put { key, .. } if key.starts_with(b"kba/")
            )
        });
        let mut stop = self.stop.lock().unwrap();
        if *stop == Some(RecordingStop::Closed)
            || (recording && *stop == Some(RecordingStop::BeforeCustody))
        {
            *stop = Some(RecordingStop::Closed);
            return Err(StoreError::Unavailable);
        }
        let outcome = apply(writes)?;
        if recording
            && *stop == Some(RecordingStop::AfterCustody)
            && outcome == CommitOutcome::Applied
        {
            *stop = Some(RecordingStop::Closed);
            return Err(StoreError::Unknown);
        }
        if queued && outcome == CommitOutcome::Applied {
            self.after_queue();
        }
        Ok(outcome)
    }
}

impl StateStore for CommitClock {
    fn get(&self, namespace: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if *self.stop.lock().unwrap() == Some(RecordingStop::Closed) {
            return Err(StoreError::Unavailable);
        }
        self.inner.get(namespace, key)
    }

    fn scan(
        &self,
        namespace: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        self.inner.scan(namespace, prefix, after, limit)
    }

    fn commit(&self, writes: WriteBatch) -> Result<(), StoreError> {
        self.apply(writes, |writes| {
            self.inner.commit(writes)?;
            Ok(CommitOutcome::Applied)
        })
        .map(|_| ())
    }

    fn acquire(&self, namespace: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.inner.acquire(namespace, owner)
    }

    fn commit_if(
        &self,
        namespace: &str,
        owner: StoreOwner,
        writes: WriteBatch,
    ) -> Result<CommitOutcome, StoreError> {
        self.apply(writes, |writes| {
            self.inner.commit_if(namespace, owner, writes)
        })
    }
}

async fn record_after_commit(delay: u64) {
    let world = World::new();
    let store = Arc::new(CommitClock {
        inner: MemoryStore::new(),
        clock: Arc::clone(&world.clock),
        advance: AtomicU64::new(0),
        stop: Mutex::new(None),
    });
    let mut wallet = world.wallet_on("wallet", store.clone()).await;
    let attempt = AttemptId::generate().unwrap();
    let obligation = payment_obligation(wallet.app().naming_key(), &attempt);
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    let start = wallet.app().highest_service_time().unwrap();
    let deadline = start + 600_000;
    let claim = ClaimOp::attempt(obligation, 0, attempt.to_bytes(), 3600, Some(deadline));
    let batch = OpBatch::for_protocol("paykit")
        .op_if(claim.kind(), vec![server_time_in(None, Some(deadline))])
        .obligation_deadline(obligation, ObligationDeadline::At(deadline))
        .first_send_before(deadline);
    assert_eq!(world.clock.now_ms(), start);
    let before = world.router.log().len();
    store.advance.store(delay, Ordering::SeqCst);
    let result = wallet.app_mut().submit_batch(batch).await;
    assert_eq!(world.clock.now_ms(), start + delay);
    let requests = world.router.log();
    let posts = requests[before..]
        .iter()
        .filter(|request| request.starts_with("POST ") && request.ends_with("/ops"))
        .count();
    let observed = wallet.app_mut().read_claim(&obligation).await.unwrap();
    assert_eq!(world.rail.pay_calls(&attempt), 0);
    if delay == 0 {
        assert_eq!(posts, 1);
        assert_eq!(result.unwrap().proofs.len(), 1);
        let view = observed.unwrap().view;
        assert_eq!(view.attempts.len(), 1);
        assert_eq!(view.deadline, Some(deadline));
        assert!(view.attempt(&attempt.to_bytes()).is_some());
    } else {
        assert!(result.is_err());
        assert!(observed.is_none());
        assert_eq!(posts, 0, "an expired first recording must not be submitted");
    }
}

#[tokio::test]
async fn test_offline_public_original_attempt_has_authenticated_application_evidence() {
    record_after_commit(0).await;
}

#[tokio::test]
async fn test_offline_public_first_recording_waits_if_its_deadline_elapsed() {
    record_after_commit(600_000).await;
}

#[tokio::test]
async fn test_offline_public_renews_after_only_candidate_is_retired_unsent() {
    let world = World::new();
    let store = Arc::new(CommitClock {
        inner: MemoryStore::new(),
        clock: world.clock.clone(),
        advance: AtomicU64::new(0),
        stop: Mutex::new(None),
    });
    let mut wallet = world.wallet_on("wallet", store.clone()).await;
    let _shop = super::shop_with_endpoint(&world).await;
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    let id = wallet
        .pay_without_request(super::payment(&world))
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = payment_obligation(wallet.app().naming_key(), &id);
    world
        .router
        .add_dispatch(world.alice.origin(), world.alice.dispatch());

    let old_cutoff = world.clock.now_ms() + 600_000;
    store.advance.store(600_000, Ordering::SeqCst);
    let before = world.router.log().len();
    wallet.resume_payments().await.unwrap();
    assert_eq!(world.clock.now_ms(), old_cutoff);
    assert!(wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .is_none());
    assert!(world.router.log()[before..]
        .iter()
        .all(|r| !(r.starts_with("POST ") && r.ends_with("/ops"))));

    wallet.resume_payments().await.unwrap();
    let view = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    assert_eq!(view.deadline, Some(old_cutoff + 600_000));
    assert_eq!(view.attempts.len(), 1);
    assert_eq!(
        view.attempt(&id.to_bytes()).unwrap().outcome,
        pubky_dispatch_core::claims::Outcome::Done
    );
    assert_eq!(world.rail.pay_calls(&id), 1);
}

#[tokio::test]
async fn test_offline_public_reload_on_either_side_of_recording_custody() {
    use pubky_dispatch_client::app::{ClaimAttempt, KeptBatchStatus};
    for stop in [RecordingStop::BeforeCustody, RecordingStop::AfterCustody] {
        let world = World::new();
        let store = Arc::new(CommitClock {
            inner: MemoryStore::new(),
            clock: Arc::clone(&world.clock),
            advance: AtomicU64::new(0),
            stop: Mutex::new(None),
        });
        let mut wallet = world.wallet_on("wallet", store.clone()).await;
        let app_id = wallet.app_id();
        let mut shop = super::shop_with_endpoint(&world).await;
        wallet.receive(None).await.unwrap();
        world.router.remove(world.alice.origin());
        let id = wallet
            .pay_without_request(super::payment(&world))
            .await
            .outcome
            .unwrap()
            .attempt_id();
        let obligation = payment_obligation(wallet.app().naming_key(), &id);
        world
            .router
            .add_dispatch(world.alice.origin(), world.alice.dispatch());
        *store.stop.lock().unwrap() = Some(stop);
        let result = wallet.resume_payments().await;
        assert!(
            *store.stop.lock().unwrap() == Some(RecordingStop::Closed),
            "{result:?}"
        );
        drop(wallet);
        *store.stop.lock().unwrap() = None;
        let mut wallet = world
            .load_on_clock(&world.alice, store, app_id, world.clock.clone())
            .await;
        let attempt = ClaimAttempt {
            claim_key: obligation,
            attempt_id: id.to_bytes(),
        };
        let retained = wallet.app_mut().kept_attempt(attempt).await.unwrap();
        assert_eq!(retained.is_some(), stop == RecordingStop::AfterCustody);
        if let Some(original) = &retained {
            let backup = wallet.backup().await.unwrap();
            let mut restored = paykit_sdk::Paykit::restore(
                world.env(&world.alice, Arc::new(MemoryStore::new())),
                paykit_sdk::PaykitConfig::default(),
                &backup,
                Arc::clone(&world.rail) as Arc<dyn paykit_sdk::Rail>,
                world.timer(),
            )
            .await
            .unwrap();
            restored.receive(None).await.unwrap();
            restored.reconcile().await.unwrap();
            restored.finish_restore().await.unwrap();
            restored.resume_payments().await.unwrap();
            assert!(restored
                .app_mut()
                .kept_batch(original.batch_id)
                .await
                .unwrap()
                .is_none());
            assert!(restored
                .app_mut()
                .read_claim(&obligation)
                .await
                .unwrap()
                .is_none());
            assert_eq!(
                restored.payments().await.unwrap()[0].stage,
                paykit_sdk::Stage::RailPaid
            );
        }
        for _ in 0..2 {
            wallet.resume_payments().await.unwrap();
        }
        if let Some(original) = retained {
            assert!(matches!(
                wallet
                    .app_mut()
                    .kept_batch(original.batch_id)
                    .await
                    .unwrap(),
                Some(KeptBatchStatus::Applied { .. })
            ));
        }
        let view = wallet
            .app_mut()
            .read_claim(&obligation)
            .await
            .unwrap()
            .unwrap()
            .view;
        assert_eq!(view.attempts.len(), 1);
        assert_eq!(
            view.attempt(&id.to_bytes()).unwrap().outcome,
            pubky_dispatch_core::claims::Outcome::Done
        );
        assert_eq!(
            wallet.payments().await.unwrap()[0].stage,
            paykit_sdk::Stage::Finished
        );
        assert_eq!(world.rail.pay_calls(&id), 1);
        assert_eq!(world.rail.executions(&id), 1);
        shop.receive(None).await.unwrap();
        shop.receive(None).await.unwrap();
        let sales = shop.payee_activity().await.unwrap();
        assert_eq!(sales.len(), 1);
        assert_eq!(sales[0].status, paykit_sdk::PayeeStatus::ProofReceived);
    }
}

/// Count device reads until handoff so the changed sample lands on the last
/// one even when the number of earlier checks changes.
struct HandoffClock {
    now: u64,
    rail: Arc<paykit_sdk::rail::FakeRail>,
    change: Option<(usize, i64)>,
    reads: std::sync::Mutex<Option<usize>>,
}

impl Clock for HandoffClock {
    fn now_ms(&self) -> u64 {
        let mut reads = self.reads.lock().unwrap();
        if let Some(count) = reads.as_mut() {
            if self.rail.all_executions().is_empty() {
                *count += 1;
                if let Some((at, delta)) = self.change {
                    // Return to the ordinary time at handoff after observing a later
                    // sample. The payee and deny-list reads still cover that time.
                    if delta < 0 && *count + 1 == at {
                        return self.now + delta.unsigned_abs();
                    }
                    if delta >= 0 && *count == at {
                        return self.now.checked_add_signed(delta).unwrap();
                    }
                }
            }
        }
        self.now
    }
}

async fn offline_on_last_read(change: Option<(usize, i64)>) -> usize {
    use paykit_sdk::{PayOutcome, Paykit, PaykitConfig, PaykitError, Refusal};

    let world = World::new();
    let saved = crate::common::store();
    let app_id = world.wallet_on("wallet", saved.clone()).await.app_id();
    let _shop = super::shop_with_endpoint(&world).await;
    let clock = Arc::new(HandoffClock {
        now: world.clock.now_ms() + 10,
        rail: world.rail.clone(),
        change,
        reads: std::sync::Mutex::new(None),
    });
    let mut env = world.env(&world.alice, saved);
    env.clock = clock.clone();
    let mut wallet = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        world.rail.clone(),
        world.timer(),
    )
    .await
    .unwrap();
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    *clock.reads.lock().unwrap() = Some(0);
    let result = wallet
        .pay_without_request(super::payment(&world))
        .await
        .outcome;
    let last = clock.reads.lock().unwrap().take().unwrap();
    let entries = wallet.payments().await.unwrap();
    assert_eq!(entries.len(), 1);
    let id = entries[0].attempt_id;
    match change.map(|(_, delta)| delta) {
        None | Some(59_999) => {
            assert!(
                matches!(result, Ok(PayOutcome::PaidOutcomeUnwritten { attempt_id, .. }) if attempt_id == id),
                "{result:?}"
            );
            assert_eq!(world.rail.pay_calls(&id), 1);
        }
        Some(delta) => {
            assert!(
                matches!(
                    result,
                    Err(PaykitError::Refused(Refusal::IdentityUnavailable(_)))
                ),
                "{result:?}"
            );
            assert_eq!(world.rail.pay_calls(&id), 0);
            assert!(world.rail.all_executions().is_empty());
            if delta < 0 {
                assert_eq!(wallet.app().identity_confirmation_age_ms(), None);
                wallet.app_mut().refresh_identity().await.unwrap();
                assert_eq!(wallet.app().identity_confirmation_age_ms(), Some(0));
                let retried = wallet
                    .pay_without_request(super::payment(&world))
                    .await
                    .outcome
                    .unwrap()
                    .attempt_id();
                assert_ne!(retried, id);
                assert_eq!(world.rail.pay_calls(&retried), 1);
                assert_eq!(world.rail.pay_calls(&id), 0);
            }
        }
    }
    last
}

#[tokio::test]
async fn test_offline_public_own_identity_at_last_read_before_handoff() {
    let last = offline_on_last_read(None).await;
    assert!(last > 1);
    for delta in [59_999, 60_000, -1] {
        offline_on_last_read(Some((last, delta))).await;
    }
}

/// Alice's wallet paying a public endpoint with her Dispatch away, on a device clock that
/// reads `left_ms` before the first instant at which no handoff goes under its certificate,
/// but for `change`. Returns the outcome, the clock's reads until the handoff and the wallet.
async fn offline_before_certificate_expiry(
    world: &World,
    left_ms: u64,
    change: Option<(usize, i64)>,
) -> (
    paykit_sdk::Result<paykit_sdk::PayOutcome>,
    usize,
    paykit_sdk::Paykit,
) {
    use paykit_sdk::{Paykit, PaykitConfig};
    use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;

    let saved = crate::common::store();
    let joined = world.wallet_on("wallet", saved.clone()).await;
    let app_id = joined.app_id();
    // The service time a handoff goes at is taken as the device clock plus the tolerance,
    // and the certificate must last the tolerance past it.
    let refused_from = joined.app().cert().expires_at() - 2 * CLOCK_TOLERANCE_MS;
    drop(joined);
    world
        .clock
        .advance_ms(refused_from - left_ms - world.clock.now_ms());
    // The shop is approved now, so its own certificate and its record last.
    let _shop = super::shop_with_endpoint(world).await;
    let clock = Arc::new(HandoffClock {
        now: refused_from - left_ms,
        rail: world.rail.clone(),
        change,
        reads: std::sync::Mutex::new(None),
    });
    let mut env = world.env(&world.alice, saved);
    env.clock = clock.clone();
    let mut wallet = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        world.rail.clone(),
        world.timer(),
    )
    .await
    .unwrap();
    wallet.receive(None).await.unwrap();
    world.router.remove(world.alice.origin());
    *clock.reads.lock().unwrap() = Some(0);
    let outcome = wallet
        .pay_without_request(super::payment(world))
        .await
        .outcome;
    let reads = clock.reads.lock().unwrap().take().unwrap();
    (outcome, reads, wallet)
}

fn certificate_expires(outcome: &paykit_sdk::Result<paykit_sdk::PayOutcome>) -> bool {
    matches!(
        outcome.as_ref().map_err(paykit_sdk::PaykitError::refusal),
        Err(Some(paykit_sdk::Refusal::HeldForUser(
            paykit_sdk::HeldForUserReason::AttemptCheck(why)
        ))) if why.contains("certificate expires")
    )
}

#[tokio::test]
async fn test_offline_public_expired_own_certificate_starts_no_payment() {
    // The payee takes no proof signed under an expired certificate and the own Dispatch
    // records no payment under it, so nothing is journaled or paid (Paykit spec 7.2 step 1,
    // "Handoff window"; 8.4).
    let world = World::new();
    let (outcome, _, wallet) = offline_before_certificate_expiry(&world, 0, None).await;
    assert!(certificate_expires(&outcome), "{outcome:?}");
    assert!(wallet.payments().await.unwrap().is_empty());
    assert!(world.rail.all_executions().is_empty());
}

#[tokio::test]
async fn test_offline_public_own_certificate_is_judged_again_at_the_handoff() {
    // Within its time at every check, the payment goes. Expired only by the clock's last
    // sample, after the payment was journaled, it is ended and nothing is handed off.
    let world = World::new();
    let (outcome, last, _) = offline_before_certificate_expiry(&world, 1_000, None).await;
    assert!(
        matches!(
            outcome,
            Ok(paykit_sdk::PayOutcome::PaidOutcomeUnwritten { .. })
        ),
        "{outcome:?}"
    );
    assert_eq!(world.rail.all_executions().len(), 1);

    let world = World::new();
    let (outcome, _, wallet) =
        offline_before_certificate_expiry(&world, 1_000, Some((last, 1_000))).await;
    assert!(certificate_expires(&outcome), "{outcome:?}");
    let payments = wallet.payments().await.unwrap();
    assert_eq!(payments.len(), 1);
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Abandoned);
    assert!(world.rail.all_executions().is_empty());
}
