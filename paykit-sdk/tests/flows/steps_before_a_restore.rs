//! A wallet restored from a backup taken after any step of a payment (Paykit spec 7.2, "What a
//! restore loses"): whatever the backup misses, the list of the requests, the preview of a
//! payment and the payment itself say the same after every call, a payment handed to the method
//! is never shown as not made, and the money moves once.

use std::sync::{Arc, Mutex};

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, Paykit, PaykitConfig, Rail, ReconcileFinish, Refusal, RequestRef, RequestStatus,
};
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{
    AcquireOutcome, CommitOutcome, Fault, FaultStore, KeyValue, MemoryStore, StateStore,
    StoreOwner, Write, WriteBatch,
};

use crate::common::{store, World};
use crate::finish_reconcile::restore_on;
use crate::status_after_restore::{history_lost_with_the_device, Asked};

/// A store that keeps every batch it applied, so that it can be had again as it was after any
/// of them.
#[derive(Default)]
struct StepStore {
    inner: MemoryStore,
    applied: Mutex<Vec<WriteBatch>>,
}

impl StepStore {
    fn steps(&self) -> usize {
        self.applied.lock().unwrap().len()
    }

    /// The store as it was after its first `steps` batches.
    fn after(&self, steps: usize) -> Arc<dyn StateStore> {
        let copy = store();
        for batch in self.applied.lock().unwrap().iter().take(steps) {
            copy.commit(batch.clone()).unwrap();
        }
        copy
    }

    /// Whether the batch at `step`, from 1, wrote what is kept of a payment: its journal entry
    /// and facts, its outcome, its settled mark, its claim or a record.
    fn about_a_payment(&self, step: usize) -> bool {
        const KEPT: [&[u8]; 6] = [
            b"p/paykit/j/",
            b"p/paykit/jf/",
            b"p/paykit/po/",
            b"p/paykit/so/",
            b"claim/",
            b"rec/",
        ];
        let applied = self.applied.lock().unwrap();
        applied.get(step - 1).is_some_and(|batch| {
            batch.writes().iter().any(|write| {
                let (Write::Put { key, .. } | Write::Delete { key, .. }) = write else {
                    return false;
                };
                KEPT.iter().any(|kept| key.starts_with(kept))
            })
        })
    }
}

impl StateStore for StepStore {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.inner.commit(batch.clone())?;
        self.applied.lock().unwrap().push(batch);
        Ok(())
    }

    fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: StoreOwner,
        batch: WriteBatch,
    ) -> Result<CommitOutcome, StoreError> {
        let outcome = self.inner.commit_if(ns, owner, batch.clone())?;
        if outcome == CommitOutcome::Applied {
            self.applied.lock().unwrap().push(batch);
        }
        Ok(outcome)
    }
}

/// How the paying installation goes on after the step whose backup is restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Payer {
    /// It finishes the payment.
    Finishes,
    /// It stops right after the step.
    Stops,
    /// It stops right before the next step's writes: what it asked of the Dispatch and of the
    /// payment method before them is done.
    StopsBeforeNext,
}

/// A payment, and how its method goes about it.
#[derive(Clone, Copy, Debug)]
struct Case {
    asked: Asked,
    /// The method first says that the payment is running, and shows it made later.
    running_first: bool,
    /// The method's history survives a restore; it is lost with the device otherwise.
    history_survives: bool,
    payer: Payer,
}

/// A payment made up to a step, by an installation that is gone.
struct Paid {
    w: World,
    request: RequestRef,
    steps: Arc<StepStore>,
    /// The steps before the payment.
    before: usize,
    app_id: [u8; 16],
}

impl Paid {
    async fn load(&self, storage: Arc<dyn StateStore>) -> Paykit {
        Paykit::load(
            self.w.env(&self.w.alice, storage),
            PaykitConfig::default(),
            self.app_id,
            Arc::clone(&self.w.rail) as Arc<dyn Rail>,
            self.w.timer(),
        )
        .await
        .unwrap()
    }

    /// End every payment the method was handed as made.
    fn settle(&self) {
        for attempt in self.w.rail.all_pay_calls().into_keys() {
            self.w.rail.settle(&attempt, true);
        }
    }
}

/// Pay as `case` says, up to `step` of the payment where its payer stops there: the payment, a
/// read of the feed, a resume while the method shows it running, one once it was made, and the
/// host's word that it has seen the outcome.
async fn paid(case: Case, step: usize) -> Paid {
    let w = World::new();
    if !case.history_survives {
        history_lost_with_the_device(&w);
    }
    let steps = Arc::new(StepStore::default());
    let storage = Arc::clone(&steps) as Arc<dyn StateStore>;
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let request = case.asked.request(&w, &mut shop, &mut wallet).await;
    let paid = Paid {
        request,
        before: steps.steps(),
        steps,
        app_id: wallet.app_id(),
        w,
    };
    drop(wallet);

    let fault = match case.payer {
        Payer::Finishes => Fault::None,
        Payer::Stops if step > 0 => Fault::StopAfter(step as u64),
        Payer::Stops | Payer::StopsBeforeNext => Fault::StopBefore(step as u64 + 1),
    };
    let stopping = Arc::new(FaultStore::new(storage, fault));
    let mut wallet = paid
        .load(Arc::clone(&stopping) as Arc<dyn StateStore>)
        .await;
    if case.running_first {
        paid.w.rail.next(Behaviour::Hang);
    }
    if case.asked == Asked::PeriodByPolicy {
        // The policy pays only once a read got to the end of the feed (Paykit spec 8.1).
        let _ = wallet.receive(None).await;
    }
    let options = PayOptions::default();
    let _ = case.asked.pay(&mut wallet, &paid.request, options).await;
    let _ = wallet.receive(None).await;
    if case.running_first && !stopping.stopped() {
        let _ = wallet.resume_payments().await;
        if !stopping.stopped() {
            paid.settle();
            let _ = wallet.resume_payments().await;
        }
    }
    for outcome in wallet.payment_outcomes().await.unwrap_or_default() {
        let _ = wallet.acknowledge_payment_outcome(&outcome).await;
    }
    assert_eq!(stopping.stopped(), case.payer != Payer::Finishes);
    paid
}

/// What a call says of the payment: `None` where it can be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Says {
    Made,
    /// It may be made, or is being made.
    MayBeMade,
}

fn listed(status: &RequestStatus) -> Option<Says> {
    match status {
        RequestStatus::Open => None,
        RequestStatus::Paid => Some(Says::Made),
        RequestStatus::MayBePaid | RequestStatus::BeingPaidHere => Some(Says::MayBeMade),
        other => panic!("{other:?}"),
    }
}

fn answered<T: std::fmt::Debug>(answer: &paykit_sdk::Result<T>) -> Option<Says> {
    let refused = answer.as_ref().err()?;
    match refused.refusal() {
        Some(Refusal::AlreadyPaid) => Some(Says::Made),
        Some(Refusal::MayBePaid { .. } | Refusal::PaymentInProgress) => Some(Says::MayBeMade),
        _ => panic!("{refused:?}"),
    }
}

/// Restore the backup taken after `step` of the payment, and compare what each call leaves.
async fn restored_after(case: Case, step: usize) {
    let paid = paid(case, step).await;
    let (w, asked, request) = (&paid.w, case.asked, &paid.request);
    let mut copy = paid.load(paid.steps.after(paid.before + step)).await;
    let backup = copy.backup().await.unwrap();
    drop(copy);
    let handed_off = w.rail.all_pay_calls();
    assert!(handed_off.len() <= 1, "{handed_off:?}");
    if !case.history_survives {
        for attempt in handed_off.keys() {
            w.rail.forget_history(attempt);
        }
    }

    let mut wallet = restore_on(w, &backup, store()).await;
    for call in [
        "receive",
        "finish_reconcile",
        "resume_payments",
        "receive again",
    ] {
        let at = format!("{case:?}, step {step}, {call}");
        w.clock.advance_ms(1_000);
        match call {
            "finish_reconcile" => {
                let finish = wallet.finish_reconcile().await.unwrap();
                assert!(
                    matches!(finish, ReconcileFinish::Done(_)),
                    "{at}: {finish:?}"
                );
            }
            "resume_payments" => {
                // A payment running when its device was lost ends meanwhile.
                paid.settle();
                wallet.resume_payments().await.unwrap();
            }
            _ => drop(wallet.receive(None).await.unwrap()),
        }
        let status = asked.listed(&wallet, request).await;
        // Only the installation that is gone was paying it.
        assert_ne!(status, RequestStatus::BeingPaidHere, "{at}");
        let shown = listed(&status);
        if !handed_off.is_empty() {
            assert!(shown.is_some(), "{at}: handed off");
        }
        let options = PayOptions::default();
        let preview = asked.preview(&mut wallet, request, options).await;
        if wallet.app().reconcile_mode() {
            // No payment is made before the reconciliation ends, whatever is known of it.
            assert!(preview.is_err(), "{at}");
        } else {
            assert_eq!(shown, answered(&preview), "{at}: {preview:?}");
        }
    }
    let at = format!("{case:?}, step {step}");
    let shown = listed(&asked.listed(&wallet, request).await);
    let again = asked.pay(&mut wallet, request, PayOptions::default());
    let again = again.await;
    assert_eq!(shown, answered(&again), "{at}: {again:?}");
    let moved = w.rail.all_executions();
    assert_eq!(moved.values().sum::<u64>(), moved.len() as u64, "{at}");
    assert!(moved.len() <= 1, "{at}: {moved:?}");
}

/// Restore after every step of the payment that writes what is kept of it, and before the
/// first.
async fn every_step(asked: Asked, running_first: bool) {
    for history_survives in [true, false] {
        let mut case = Case {
            asked,
            running_first,
            history_survives,
            payer: Payer::Finishes,
        };
        let whole = paid(case, 0).await;
        let last = whole.steps.steps() - whole.before;
        let steps: Vec<usize> = (1..=last)
            .filter(|step| whole.steps.about_a_payment(whole.before + step))
            .collect();
        for payer in [Payer::Finishes, Payer::Stops, Payer::StopsBeforeNext] {
            case.payer = payer;
            if payer != Payer::StopsBeforeNext {
                restored_after(case, 0).await;
            }
            for step in &steps {
                let before_it = usize::from(payer == Payer::StopsBeforeNext);
                restored_after(case, step - before_it).await;
            }
        }
    }
}

#[tokio::test]
async fn test_restore_after_every_step_of_a_request_paid_at_once() {
    every_step(Asked::Once, false).await;
}

#[tokio::test]
async fn test_restore_after_every_step_of_a_request_running_first() {
    every_step(Asked::Once, true).await;
}

#[tokio::test]
async fn test_restore_after_every_step_of_a_period_paid_at_once() {
    every_step(Asked::Period, false).await;
}

#[tokio::test]
async fn test_restore_after_every_step_of_a_period_running_first() {
    every_step(Asked::Period, true).await;
}

#[tokio::test]
async fn test_restore_after_every_step_of_an_automatic_period_paid_at_once() {
    every_step(Asked::PeriodByPolicy, false).await;
}

#[tokio::test]
async fn test_restore_after_every_step_of_an_automatic_period_running_first() {
    every_step(Asked::PeriodByPolicy, true).await;
}

#[tokio::test]
async fn test_restore_of_a_payment_over_and_acknowledged_is_paid_from_the_first_read() {
    // The backup holds the payment as it stays: the entry finished with the proof, the claim's
    // settled mark, the outcome the host acknowledged. Nothing is left to resume.
    for asked in [Asked::Once, Asked::Period, Asked::PeriodByPolicy] {
        let paid = paid(
            Case {
                asked,
                running_first: false,
                history_survives: false,
                payer: Payer::Finishes,
            },
            0,
        )
        .await;
        let (w, request) = (&paid.w, &paid.request);
        let mut copy = paid.load(paid.steps.after(paid.steps.steps())).await;
        let payments = copy.payments().await.unwrap();
        assert_eq!(payments[0].stage, paykit_sdk::Stage::Finished);
        assert!(copy.payment_outcomes().await.unwrap().is_empty());
        let backup = copy.backup().await.unwrap();
        drop(copy);

        let mut wallet = restore_on(w, &backup, store()).await;
        wallet.receive(None).await.unwrap();
        assert_eq!(asked.listed(&wallet, request).await, RequestStatus::Paid);
        w.clock.advance_ms(1_000);
        let finish = wallet.finish_reconcile().await.unwrap();
        assert!(matches!(finish, ReconcileFinish::Done(_)), "{finish:?}");
        assert!(wallet.resume_payments().await.unwrap().is_empty());
        assert_eq!(asked.listed(&wallet, request).await, RequestStatus::Paid);
        let options = PayOptions::default();
        let preview = asked.preview(&mut wallet, request, options).await;
        assert_eq!(answered(&preview), Some(Says::Made), "{preview:?}");
    }
}
