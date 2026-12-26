//! The payer's cancellation of a subscription while one of its Billing Periods is being paid
//! (Paykit spec 8.1, "Messages that cross"; 8.2, "Attempted periods", "Ending"; Paykit wire
//! 4.8, 5.3): it goes whatever its periods' claims hold, no attempt planned before it applies
//! after it, an attempt it crosses is resolved as any other, and only one that its owner's
//! current journal shows before its handoff is written `failed`. Its cases under an Allowance
//! are in `allowance_executor`.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

use paykit_lib::bodies::{PaymentProof, PeriodDetails};
use paykit_lib::derive::natural_key;
use paykit_lib::kinds::Kind;
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::StoredMessage;
use paykit_lib::{derive, Body};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, CommitOutcome, PayOptions, PayOutcome, PayeeStatus, Paykit, PaykitBackup,
    PaykitConfig, PaykitError, Rail, RailDeclaration, Refusal, RequestRef, RequestStatus,
    Resolution, Stage, StoppedBy,
};
use pubky_dispatch_client::app::{
    AppError, ClaimOp, LocalWrite, ObligationDeadline, UserConfirmed,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::claims::{Basis, ClaimStatus, ClaimView, Outcome};
use pubky_dispatch_core::enc::pubky_id;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::Condition;
use pubky_dispatch_core::records::{IdentityDoc, ServiceKeyEntry};

use crate::common::{
    draft, endpoint, is_corrupt, request_from, FailNextKeep, FinishRestore, ReadHook, World,
};
use crate::period_payments::{
    by_policy, by_user, early, february, january, monthly, natural_target, period_natural,
    period_record, proof_of, request_puts, request_record, restored, subscribed_to,
    write_payer_record, StageStore,
};
use crate::periods::writes_value;
use crate::provider_loss::doubt_of;

/// Past the orphan age of an attempt on the fake rail.
const ORPHANED_MS: u64 = 4201 * 1000;

const DAY_MS: u64 = 24 * crate::common::HOUR_MS;

/// A subscription of alice's to bob's shop, accepted, which both her apps hold.
struct Subscribed {
    w: World,
    shop: Paykit,
    /// The shop's record of the subscription.
    sale: [u8; 32],
    request: RequestRef,
    /// Its journal writes run the hook of `stages`, and its reads the hook of `reads`.
    wallet: Paykit,
    stages: Arc<StageStore>,
    reads: Arc<ReadHook>,
    phone: Paykit,
}

async fn subscribed() -> Subscribed {
    let stages = Arc::new(StageStore::default());
    subscribed_on(stages.clone(), stages).await
}

/// [`subscribed`], the wallet on `store`.
async fn subscribed_on(stages: Arc<StageStore>, store: Arc<dyn StateStore>) -> Subscribed {
    let w = World::new();
    let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = Box::pin(w.join_through(
        &w.alice,
        "wallet",
        AppScopes::new().pay().manage_contacts().build().unwrap(),
        PaykitConfig::default(),
        store,
        reads.clone(),
    ))
    .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut phone = w.wallet("phone").await;
    let mut shop = w.shop().await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    phone.receive(None).await.unwrap();
    Subscribed {
        w,
        shop,
        sale,
        request,
        wallet,
        stages,
        reads,
        phone,
    }
}

impl Subscribed {
    /// The wallet's user cancels, and the batch can't be delivered: the client keeps it, and
    /// the wallet keeps the cancellation.
    async fn cancels_with_no_answer(&mut self) {
        self.unreachable();
        let reason = Some(REASON.to_owned());
        let kept = self.wallet.cancel_request(&self.request, reason).await;
        let kept = kept.unwrap_err();
        assert!(kept.kept_batch().is_some(), "{kept:?}");
        assert_eq!(unanswered(&self.wallet).await.len(), 1);
        assert_eq!(batch_of(&self.wallet).await, kept.kept_batch());
    }

    /// The store damages the user's cancellation the wallet keeps. Returns it as it was.
    async fn damages_its_cancellation(&mut self) -> (Vec<u8>, Vec<u8>) {
        let record = record_key(&self.wallet, &self.request, Read::Subscription);
        let key = format!("uc/{}", pubky_dispatch_core::enc::b64(&record));
        let value = crate::local_state::held(&self.wallet, &key).await.unwrap();
        let key = key.into_bytes();
        self.keeps_its_cancellation((key.clone(), b"{}".to_vec()))
            .await;
        (key, value)
    }

    /// The store holds `kept`, the key and value of the user's cancellation.
    async fn keeps_its_cancellation(&mut self, (key, value): (Vec<u8>, Vec<u8>)) {
        let write = LocalWrite::Put { key, value };
        let app = self.wallet.app_mut();
        app.protocol_commit("paykit", &[write]).await.unwrap();
    }

    /// The wallet's user blocks the payee when `held`: sends to it are held from then on.
    async fn blocks(&mut self, held: bool) {
        if held {
            self.wallet.block(&self.w.bob_id()).await.unwrap();
        }
    }

    /// The wallet, loaded again from its store as after a restart.
    async fn loaded_again(mut self) -> Self {
        let app_id = self.wallet.app_id();
        drop(self.wallet);
        let (store, clock) = (self.stages.clone(), self.w.clock.clone());
        self.wallet = self
            .w
            .load_on_clock(&self.w.alice, store, app_id, clock)
            .await;
        self
    }

    /// The wallet's user cancels and its process stops at `stop`; then the wallet, loaded
    /// again, and whether the process stopped before the call returned.
    async fn cut_off_cancelling(mut self, stop: StoreFault) -> (Self, bool) {
        let app_id = self.wallet.app_id();
        drop(self.wallet);
        let store = Arc::new(FaultStore::new(self.stages.clone(), stop));
        let clock = self.w.clock.clone();
        self.wallet = self
            .w
            .load_on_clock(&self.w.alice, store.clone(), app_id, clock)
            .await;
        let reason = Some(REASON.to_owned());
        let _ = self.wallet.cancel_request(&self.request, reason).await;
        let stopped = store.stopped();
        (self.loaded_again().await, stopped)
    }

    /// No payment of January starts, by hand, by policy or staged: refused as cancelled, or,
    /// with the payee blocked, for whichever stop is read first.
    async fn starts_no_payment(&mut self, held: bool) {
        if !held {
            return self.refuses_every_payment().await;
        }
        let calls = all_pay_calls(&self.w);
        for by in [By::Hand, By::Policy] {
            let refused = by.pay(&mut self.wallet, &self.request, january()).await;
            assert!(refused.unwrap_err().refusal().is_some(), "{by:?}");
        }
        assert_eq!(all_pay_calls(&self.w), calls);
    }

    /// The call changed nothing: the wallet keeps nothing of it, January is paid as before it,
    /// and the user's next call cancels.
    async fn was_not_cancelled(&mut self, held: bool) {
        assert!(unanswered(&self.wallet).await.is_empty(), "held {held}");
        assert_eq!(batch_of(&self.wallet).await, None, "held {held}");
        if held {
            self.wallet.unblock(&self.w.bob_id()).await.unwrap();
        }
        assert_eq!(
            status(&self.wallet, &self.request).await,
            RequestStatus::Subscribed
        );
        let paid = by_user(&mut self.wallet, &self.request, february(), early()).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        self.blocks(held).await;
        self.wallet
            .cancel_request(&self.request, None)
            .await
            .unwrap();
        self.is_cancelled(&self.wallet).await;
    }

    /// The shop learns of the cancellation and its reason, once sends to it aren't held.
    async fn shop_is_told(&mut self, held: bool) {
        if held {
            self.shop.receive(None).await.unwrap();
            let sold = &self.shop.payee_activity().await.unwrap()[0];
            assert_eq!(sold.status, PayeeStatus::Accepted);
            self.wallet.unblock(&self.w.bob_id()).await.unwrap();
        }
        // The message of a batch sent again goes with the host's next flush.
        self.wallet.receive(None).await.unwrap();
        self.wallet.flush().await.unwrap();
        self.shop.receive(None).await.unwrap();
        let sold = &self.shop.payee_activity().await.unwrap()[0];
        assert_eq!(sold.status, PayeeStatus::Cancelled);
        assert_eq!(sold.stop_reason.as_deref(), Some(REASON));
    }

    /// The next batch to alice's Dispatch doesn't reach it.
    fn unreachable(&self) {
        self.w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
    }

    /// The next batch to alice's Dispatch meets a full limit.
    fn limit_is_full(&self) {
        self.w.alice.dispatch().fail_next(Fault::Error {
            path: "/ops".into(),
            code: ErrorCode::QuotaExceeded,
            current: serde_json::json!({ "limit": "storage" }),
        });
    }

    /// The phone writes the request record again, its value the same, so a batch kept before
    /// is refused and nothing the record holds refuses a payment.
    async fn phone_writes(&mut self) {
        let record = request_record(&self.w, &self.phone, &self.request).await;
        write_payer_record(&mut self.phone, &request_natural(&self.request), &record).await;
    }

    /// A payment of January by hand, by policy and staged is each refused as cancelled, with
    /// nothing attempted.
    async fn refuses_every_payment(&mut self) {
        let calls = all_pay_calls(&self.w);
        for by in [By::Hand, By::Policy] {
            let refused = by.pay(&mut self.wallet, &self.request, january()).await;
            assert_eq!(refusal(&refused.unwrap_err()), Refusal::Cancelled, "{by:?}");
        }
        let staged = Box::pin(self.wallet.pay_period_staged(
            &self.request,
            &january(),
            PayOptions::default(),
            |_staged| async { CommitOutcome::Pending },
        ))
        .await
        .outcome;
        assert_eq!(refusal(&staged.unwrap_err()), Refusal::Cancelled);
        assert!(claim(&mut self.wallet, &self.request, january())
            .await
            .is_none());
        assert_eq!(all_pay_calls(&self.w), calls);
    }

    /// The payer's cancellation is in the request record, `app` waits for none any more, and
    /// its user was told nothing.
    async fn is_cancelled(&self, app: &Paykit) {
        let record = request_record(&self.w, app, &self.request).await;
        assert!(record.cancellation.is_some());
        let view = app.request(&self.request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Cancelled);
        assert_eq!(view.stopped_by, Some(StoppedBy::Payer));
        assert!(unanswered(app).await.is_empty());
        assert_eq!(batch_of(app).await, None);
        assert!(app.notices().await.unwrap().is_empty());
    }
}

/// Why the wallet's user cancels.
const REASON: &str = "too many bills";

/// The ID of the batch of its user's cancellation `app` keeps, from its marker.
async fn batch_of(app: &Paykit) -> Option<[u8; 16]> {
    let kept = app.app().protocol_scan("paykit", b"ub/").await.unwrap();
    assert!(kept.len() < 2);
    kept.first()
        .map(|(_, id)| id.as_slice().try_into().unwrap())
}

/// The cancellations of its user's `app` keeps, not recorded yet, as it stores them.
async fn unanswered(app: &Paykit) -> Vec<serde_json::Value> {
    let kept = app.app().protocol_scan("paykit", b"uc/").await.unwrap();
    kept.iter()
        .map(|(_, value)| serde_json::from_slice(value).unwrap())
        .collect()
}

/// Alice's wallet restored from `backup` onto a fresh store, and reconciled: it may pay.
async fn restored_to_pay(w: &World, backup: &PaykitBackup) -> Paykit {
    let mut app = restored(w, backup).await;
    app.reconcile().await.unwrap();
    app.finish_restore().await.unwrap();
    app
}

/// The fake rail's declaration, with a repeat of a handoff taken as the same payment.
fn idempotent() -> RailDeclaration {
    RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    )
    .with_idempotent(true)
}

/// Who starts a payment that isn't under an Allowance.
#[derive(Clone, Copy, Debug)]
enum By {
    Hand,
    Policy,
}

impl By {
    async fn pay(
        self,
        app: &mut Paykit,
        request: &RequestRef,
        period: PeriodRef,
    ) -> paykit_sdk::Result<PayOutcome> {
        match self {
            Self::Hand => by_user(app, request, period, PayOptions::default()).await,
            Self::Policy => by_policy(app, request, period).await,
        }
    }
}

/// Run `flow` to its end on a thread of its own: what another app does inside a hook.
fn aside<T, F>(flow: impl FnOnce() -> F + Send + 'static) -> T
where
    T: Send + 'static,
    F: std::future::Future<Output = T>,
{
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(flow())
    })
    .join()
    .unwrap()
}

/// A hook in which `app` cancels `request`, and where it gives the app back.
fn cancels(
    mut app: Paykit,
    request: RequestRef,
) -> (impl FnOnce() + Send + 'static, mpsc::Receiver<Paykit>) {
    let (sent, back) = mpsc::channel();
    let hook = move || {
        let app = aside(move || async move {
            app.receive(None).await.unwrap();
            app.cancel_request(&request, None).await.unwrap();
            app
        });
        assert!(sent.send(app).is_ok());
    };
    (hook, back)
}

fn request_natural(request: &RequestRef) -> Vec<u8> {
    natural_key::request_record(&request.payee, &request.request_hash)
}

fn obligation(app: &Paykit, request: &RequestRef, period: PeriodRef) -> [u8; 32] {
    derive::request_obligation(
        app.app().naming_key(),
        &request.payee,
        &request.request_hash,
        period.start_secs(),
    )
}

async fn claim(app: &mut Paykit, request: &RequestRef, period: PeriodRef) -> Option<ClaimView> {
    let key = obligation(app, request, period);
    app.app_mut()
        .read_claim(&key)
        .await
        .unwrap()
        .map(|read| read.view)
}

/// The outcome of the last attempt on `period`'s claim.
async fn outcome(app: &mut Paykit, request: &RequestRef, period: PeriodRef) -> Outcome {
    let claim = claim(app, request, period).await.unwrap();
    claim.attempts.last().unwrap().outcome
}

async fn status(app: &Paykit, request: &RequestRef) -> RequestStatus {
    app.request(request).await.unwrap().status
}

/// The periods `app` shows its user as ones that may still be paid.
async fn may_be_paid(app: &Paykit, request: &RequestRef) -> Vec<PeriodRef> {
    let view = app.request(request).await.unwrap();
    view.periods
        .into_iter()
        .filter(|period| period.may_be_paid)
        .map(|period| period.billing_period)
        .collect()
}

/// The periods `app` shows its user as ones it is paying itself.
async fn being_paid_here(app: &Paykit, request: &RequestRef) -> Vec<PeriodRef> {
    let view = app.request(request).await.unwrap();
    view.periods
        .into_iter()
        .filter(|period| period.being_paid_here)
        .map(|period| period.billing_period)
        .collect()
}

/// The claims the last write of the request record is conditioned on.
fn claims_of_the_last_put(w: &World, app: &Paykit, request: &RequestRef) -> Vec<[u8; 32]> {
    request_puts(w, app, request)
        .last()
        .unwrap()
        .iter()
        .filter_map(|condition| match condition {
            Condition::ClaimStep { claim_key, .. } => Some(*claim_key),
            _ => None,
        })
        .collect()
}

fn refusal(error: &PaykitError) -> Refusal {
    error
        .refusal()
        .cloned()
        .unwrap_or_else(|| panic!("{error:?}"))
}

fn all_pay_calls(w: &World) -> u64 {
    w.rail.all_pay_calls().values().sum()
}

#[tokio::test]
async fn test_subscription_cancelled_between_an_attempts_plan_and_its_batch_pays_nothing() {
    // The wallet has planned January's payment and journaled its attempt when the phone
    // cancels: the attempt's batch fails on the version of the request record it was planned
    // on, for a period the record lists already and for one it doesn't, by hand and by the
    // app's own policy.
    for by in [By::Hand, By::Policy] {
        for listed in [false, true] {
            let mut s = subscribed().await;
            if listed {
                s.w.rail.next(Behaviour::Fail);
                by.pay(&mut s.wallet, &s.request, january()).await.unwrap();
            }
            let calls = all_pay_calls(&s.w);
            let (cancel, phone) = cancels(s.phone, s.request);
            s.stages.on_stage("recorded", cancel);
            let error = by
                .pay(&mut s.wallet, &s.request, january())
                .await
                .unwrap_err();
            assert!(
                matches!(error, PaykitError::Conflict(_)),
                "{by:?}, listed {listed}: {error:?}"
            );
            assert!(phone.try_recv().is_ok());
            assert_eq!(all_pay_calls(&s.w), calls, "{by:?}, listed {listed}");
            let attempts = claim(&mut s.wallet, &s.request, january())
                .await
                .map_or(0, |claim| claim.attempts.len());
            assert_eq!(attempts, usize::from(listed), "{by:?}");
            s.wallet.receive(None).await.unwrap();
            assert_eq!(
                status(&s.wallet, &s.request).await,
                RequestStatus::Cancelled
            );
            let refused = by
                .pay(&mut s.wallet, &s.request, january())
                .await
                .unwrap_err();
            assert_eq!(refusal(&refused), Refusal::Cancelled);
        }
    }
}

#[tokio::test]
async fn test_subscription_cancelled_before_a_kept_attempt_is_sent_again_pays_nothing() {
    // The attempt's batch gets no answer and is kept; the phone cancels before it goes again.
    for listed in [false, true] {
        let mut s = subscribed().await;
        if listed {
            s.w.rail.next(Behaviour::Fail);
            By::Hand
                .pay(&mut s.wallet, &s.request, january())
                .await
                .unwrap();
        }
        let calls = all_pay_calls(&s.w);
        s.w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
        let kept = By::Hand
            .pay(&mut s.wallet, &s.request, january())
            .await
            .unwrap_err();
        assert!(kept.kept_batch().is_some(), "listed {listed}: {kept:?}");
        s.phone.receive(None).await.unwrap();
        s.phone.cancel_request(&s.request, None).await.unwrap();
        s.wallet.receive(None).await.unwrap();
        s.wallet.resume_payments().await.unwrap();
        assert_eq!(all_pay_calls(&s.w), calls, "listed {listed}");
        let attempts = claim(&mut s.wallet, &s.request, january())
            .await
            .map_or(0, |claim| claim.attempts.len());
        assert_eq!(attempts, usize::from(listed));
        assert!(s
            .wallet
            .payments()
            .await
            .unwrap()
            .iter()
            .all(|payment| matches!(payment.stage, Stage::Finished | Stage::Abandoned)));
        assert_eq!(
            status(&s.wallet, &s.request).await,
            RequestStatus::Cancelled
        );
    }
}

#[tokio::test]
async fn test_subscription_cancelled_while_a_payment_is_in_flight_takes_its_late_proof() {
    // January's payment is in flight at the method, made by the cancelling wallet or by the
    // phone: the cancellation goes and keeps the period listed, the wallet shows that it may
    // still be paid, as being paid here only where it makes the payment, and nobody writes the
    // attempt `failed`. Its proof then credits January, and the subscription stays cancelled.
    for own in [true, false] {
        let mut s = subscribed().await;
        s.w.rail.next(Behaviour::Hang);
        let payer = if own { &mut s.wallet } else { &mut s.phone };
        let attempt = By::Hand
            .pay(payer, &s.request, january())
            .await
            .unwrap()
            .attempt_id();
        s.wallet.receive(None).await.unwrap();
        let paid_here = if own { vec![january()] } else { Vec::new() };
        assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
        assert_eq!(being_paid_here(&s.wallet, &s.request).await, paid_here);

        s.wallet.cancel_request(&s.request, None).await.unwrap();
        assert_eq!(
            status(&s.wallet, &s.request).await,
            RequestStatus::Cancelled
        );
        assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
        assert_eq!(being_paid_here(&s.wallet, &s.request).await, paid_here);
        let record = request_record(&s.w, &s.wallet, &s.request).await;
        assert_eq!(record.attempted_periods, [january().start_secs()]);
        assert!(claims_of_the_last_put(&s.w, &s.wallet, &s.request).is_empty());
        s.phone.receive(None).await.unwrap();
        for app in [&mut s.wallet, &mut s.phone] {
            app.resume_payments().await.unwrap();
        }
        assert_eq!(
            outcome(&mut s.wallet, &s.request, january()).await,
            Outcome::Open,
            "own {own}"
        );
        s.shop.receive(None).await.unwrap();
        let sold = &s.shop.payee_activity().await.unwrap()[0];
        assert_eq!(sold.status, PayeeStatus::Cancelled);

        s.w.rail.settle(&attempt, true);
        let payer = if own { &mut s.wallet } else { &mut s.phone };
        let resumed = payer.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Paid { attempt_id, .. }] if *attempt_id == attempt),
            "own {own}: {resumed:?}"
        );
        s.shop.receive(None).await.unwrap();
        let period = s.shop.payee_activity().await.unwrap()[0].periods[0].record;
        assert!(s.shop.confirm_payment(&period).await.unwrap().is_some());
        let sold = &s.shop.payee_activity().await.unwrap()[0];
        assert_eq!(sold.record, s.sale);
        assert_eq!(sold.status, PayeeStatus::Cancelled);
        assert!(sold.periods[0].credited);
        s.wallet.receive(None).await.unwrap();
        let view = s.wallet.request(&s.request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Cancelled);
        assert!(view.periods[0].paid && view.periods[0].credited);
        assert!(may_be_paid(&s.wallet, &s.request).await.is_empty());
        assert!(being_paid_here(&s.wallet, &s.request).await.is_empty());
        let refused = by_user(&mut s.wallet, &s.request, february(), early())
            .await
            .unwrap_err();
        assert_eq!(refusal(&refused), Refusal::Cancelled);
        assert_eq!(s.w.rail.executions(&attempt), 1);
    }
}

#[tokio::test]
async fn test_subscription_cancelled_proof_that_doesnt_verify_credits_nothing() {
    // A proof of January reaches the shop after the cancellation, for a payment its method
    // doesn't show made.
    let mut s = subscribed().await;
    s.w.rail.next(Behaviour::Hang);
    let attempt_id = By::Hand
        .pay(&mut s.wallet, &s.request, january())
        .await
        .unwrap()
        .attempt_id();
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    let proof = PaymentProof {
        attempt_id,
        billing_period: Some(january()),
        payment_endpoint_identifier: endpoint("btc-lightning-bolt11"),
        payment_app_id: s.shop.app_id(),
        list_version: None,
        amount: None,
        allowance_id: None,
        label: None,
        payment_reference: None,
        proof: serde_json::Map::from_iter([("rail".into(), "fake".into())]),
    };
    s.w.inject(
        &s.w.alice,
        "wallet",
        &s.w.bob,
        &[s.shop.app_id()],
        Kind::PaymentProof.as_str(),
        vec![s.request.request_hash],
        proof.to_body(1).unwrap(),
    );
    s.shop.receive(None).await.unwrap();
    let period = s.shop.payee_activity().await.unwrap()[0].periods[0].record;
    let credited = s.shop.confirm_payment(&period).await;
    assert!(!matches!(credited, Ok(Some(_))), "{credited:?}");
    let sold = &s.shop.payee_activity().await.unwrap()[0];
    assert_eq!(sold.status, PayeeStatus::Cancelled);
    assert!(sold.periods[0].paid && !sold.periods[0].credited);
}

#[tokio::test]
async fn test_subscription_cancelled_before_a_handoff_never_calls_the_method() {
    // The wallet's attempt is on the claim, and the phone cancels before the wallet reads the
    // records its handoff goes by. The phone writes no outcome for it; the wallet pays nothing
    // and writes it `failed`.
    for by in [By::Hand, By::Policy] {
        let mut s = subscribed().await;
        let (cancel, phone) = cancels(s.phone, s.request);
        s.stages.on_stage("attempted", cancel);
        let held = by.pay(&mut s.wallet, &s.request, january()).await.unwrap();
        assert!(
            matches!(held, PayOutcome::Pending { .. }),
            "{by:?}: {held:?}"
        );
        let attempt = held.attempt_id();
        assert_eq!(s.w.rail.pay_calls(&attempt), 0, "{by:?}");
        let mut phone = phone.try_recv().unwrap();
        phone.resume_payments().await.unwrap();
        assert_eq!(
            outcome(&mut phone, &s.request, january()).await,
            Outcome::Open,
            "{by:?}"
        );
        assert_eq!(may_be_paid(&phone, &s.request).await, [january()]);

        let resumed = s.wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Failed { attempt_id, .. }] if *attempt_id == attempt),
            "{by:?}: {resumed:?}"
        );
        assert_eq!(
            outcome(&mut s.wallet, &s.request, january()).await,
            Outcome::Failed
        );
        assert_eq!(s.w.rail.pay_calls(&attempt), 0);
        assert!(may_be_paid(&s.wallet, &s.request).await.is_empty());
    }
}

/// The key of the record of `request`, or of its period January, as alice's apps hold it.
fn record_key(app: &Paykit, request: &RequestRef, of: Read) -> [u8; 32] {
    let natural = match of {
        Read::Subscription => request_natural(request),
        Read::Period => period_natural(request, january()),
    };
    app.app().record_key(&natural_target(&natural)).unwrap()
}

/// The records read before a Billing Period's handoff (Paykit spec 14, "Payment checks").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Read {
    Subscription,
    Period,
}

/// The reads of the record at `key` in the requests from line `from` on.
fn reads_of(w: &World, from: usize, key: &[u8; 32]) -> usize {
    let path = format!("/records/{}", pubky_dispatch_core::enc::b64(key));
    w.router.log()[from..]
        .iter()
        .filter(|line| line.starts_with("GET") && line.contains(&path))
        .count()
}

#[tokio::test]
async fn test_subscription_cancelled_after_its_record_was_read_is_too_late() {
    // The wallet has read both records and journaled the start of the payment: the phone's
    // cancellation goes, as an open attempt refuses none, and is too late for this payment,
    // which reads nothing more (Paykit spec 8.2, "Ending"; 14, "Payment checks").
    for by in [By::Hand, By::Policy] {
        let mut s = subscribed().await;
        let (cancel, phone) = cancels(s.phone, s.request);
        s.stages.on_stage("paying", cancel);
        let paid = by.pay(&mut s.wallet, &s.request, january()).await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{by:?}: {paid:?}");
        assert_eq!(s.w.rail.pay_calls(&paid.attempt_id()), 1);
        assert!(s.stages.fired());
        assert_eq!(
            status(&phone.try_recv().unwrap(), &s.request).await,
            RequestStatus::Cancelled
        );
        s.wallet.receive(None).await.unwrap();
        assert_eq!(
            status(&s.wallet, &s.request).await,
            RequestStatus::Cancelled
        );
        let next = by_user(&mut s.wallet, &s.request, february(), early()).await;
        assert_eq!(refusal(&next.unwrap_err()), Refusal::Cancelled);
    }
}

#[tokio::test]
async fn test_subscription_period_reads_each_record_once_before_it_starts_paying() {
    // By the user the two records, by policy the deny list too, and no other request until
    // the payment starts (Paykit spec 14, "Payment checks").
    for (by, reads) in [(By::Hand, 2), (By::Policy, 3)] {
        let mut s = subscribed().await;
        let [subscription, period] =
            [Read::Subscription, Read::Period].map(|of| record_key(&s.wallet, &s.request, of));
        let (marks, seen) = mpsc::channel();
        let router = Arc::clone(&s.w.router);
        let (stages, mark) = (Arc::clone(&s.stages), marks.clone());
        s.stages.on_stage("attempted", move || {
            mark.send(router.log().len()).unwrap();
            stages.on_stage("paying", move || marks.send(router.log().len()).unwrap());
        });
        let paid = by.pay(&mut s.wallet, &s.request, january()).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        let (attempted, paying) = (seen.try_recv().unwrap(), seen.try_recv().unwrap());
        assert_eq!(all_pay_calls(&s.w), 1);
        let between = &s.w.router.log()[attempted..paying];
        assert_eq!(between.len(), reads, "{by:?}: {between:?}");
        for key in [subscription, period] {
            // Read once, there, and not again by the end of the payment.
            assert_eq!(reads_of(&s.w, attempted, &key), 1, "{by:?}");
            assert_eq!(reads_of(&s.w, paying, &key), 0, "{by:?}");
        }
    }
}

#[tokio::test]
async fn test_subscription_records_divergent_before_the_read_hold_a_period() {
    // Another view leaves the subscription's or the period's record divergent: before the
    // wallet reads it, the payment is held; after, it is too late for this payment.
    for by in [By::Hand, By::Policy] {
        for of in [Read::Subscription, Read::Period] {
            for stage in ["attempted", "paying"] {
                let mut s = subscribed().await;
                let key = record_key(&s.wallet, &s.request, of);
                let (dispatch, app) = (s.w.alice.dispatch().clone(), s.wallet.app_id());
                s.stages.on_stage(stage, move || {
                    dispatch.make_divergent(app, key, [7; 32]).unwrap();
                });
                let outcome = by.pay(&mut s.wallet, &s.request, january()).await.unwrap();
                assert!(s.stages.fired());
                let calls = s.w.rail.pay_calls(&outcome.attempt_id());
                if stage == "attempted" {
                    assert!(
                        matches!(outcome, PayOutcome::Pending { .. }),
                        "{by:?} {of:?}: {outcome:?}"
                    );
                    assert_eq!(calls, 0, "{by:?} {of:?}");
                } else {
                    assert_eq!(calls, 1, "{by:?} {of:?}: {outcome:?}");
                }
            }
        }
    }
}

#[tokio::test]
async fn test_subscription_seen_divergent_stays_paused_when_the_next_read_fails() {
    // The first read before the handoff shows the subscription's record divergent, and the
    // read of the period's fails. Nothing is paid, and a newer view of the subscription's
    // doesn't end the pause: the user confirms it first (Paykit spec 6, Divergent records).
    for by in [By::Hand, By::Policy] {
        let mut s = subscribed().await;
        let parent = record_key(&s.wallet, &s.request, Read::Subscription);
        let period = record_key(&s.wallet, &s.request, Read::Period);
        let (dispatch, app) = (s.w.alice.dispatch().clone(), s.wallet.app_id());
        s.stages.on_stage("attempted", move || {
            dispatch.make_divergent(app, parent, [7; 32]).unwrap();
            dispatch.fail_next(Fault::Unreachable {
                path: format!("/records/{}", pubky_dispatch_core::enc::b64(&period)),
                after: 0,
            });
        });
        let outcome = by.pay(&mut s.wallet, &s.request, january()).await;
        assert!(s.stages.fired());
        assert_eq!(all_pay_calls(&s.w), 0, "{by:?}: {outcome:?}");
        assert_eq!(outcome.is_err(), matches!(by, By::Hand), "{outcome:?}");
        let disk: Arc<dyn StateStore> = s.stages.clone();
        crate::divergent::set_divergent(&disk, &s.wallet, &parent, false);
        assert!(
            crate::divergent::shown_paused(&s.wallet, &parent).await,
            "{by:?}"
        );
    }
}

#[tokio::test]
async fn test_subscription_record_answered_at_a_later_generation_holds_an_automatic_payment() {
    // The account's service goes on to a later generation, which the wallet doesn't follow
    // yet, before the read of the subscription's record or of the period's: the answer shows
    // the wallet nothing (Dispatch wire 7.1). An automatic payment is held, as for any read
    // that fails (Paykit spec 14, "Payment checks").
    for of in [Read::Subscription, Read::Period] {
        let mut s = subscribed().await;
        let read_before = match of {
            Read::Period => {
                let parent = record_key(&s.wallet, &s.request, Read::Subscription);
                format!("/records/{}", pubky_dispatch_core::enc::b64(&parent))
            }
            _ => "/allow".to_owned(),
        };
        let alice = &s.w.alice;
        let mut next = alice.body();
        next.service_keys.push(ServiceKeyEntry {
            generation: next.generation,
            key: next.inbox.service_key,
        });
        next.version += 1;
        next.generation += 1;
        let next = IdentityDoc::sign(alice.identity().key(), next).unwrap();
        let (dispatch, router) = (alice.dispatch().clone(), s.w.router.clone());
        let (reads, same_key) = (s.reads.clone(), alice.identity().service_secret());
        s.stages.on_stage("attempted", move || {
            reads.after_read(&read_before, move || {
                let later = dispatch.change_key_into(same_key);
                later.deliver_identity(&next).unwrap();
                router.add_dispatch(crate::common::ALICE_ORIGIN, &later);
            });
        });
        let held = By::Policy.pay(&mut s.wallet, &s.request, january()).await;
        assert!(s.reads.fired(), "{of:?}");
        assert!(
            matches!(held, Ok(PayOutcome::Pending { .. })),
            "{of:?}: {held:?}"
        );
        assert_eq!(all_pay_calls(&s.w), 0, "{of:?}");
        let payment = s.wallet.payments().await.unwrap().remove(0);
        assert_eq!(payment.stage, Stage::Attempted, "{of:?}");
    }
}

#[tokio::test]
async fn test_subscription_records_as_read_judged_again_after_the_payment_starts() {
    // After the journal write that starts the payment, the copies held are judged with no
    // request: one that holds the user's cancellation, doesn't open or was found gone stops
    // it, and so does the user's cancellation kept beside them for an automatic payment. The
    // method isn't called.
    for by in [By::Hand, By::Policy] {
        for (of, turns) in [
            (Read::Subscription, "cancelled"),
            (Read::Subscription, "stop kept"),
            (Read::Subscription, "unopened"),
            (Read::Subscription, "gone"),
            (Read::Period, "unopened"),
            (Read::Period, "gone"),
        ] {
            if turns == "stop kept" && matches!(by, By::Hand) {
                continue;
            }
            let mut s = subscribed().await;
            let key = record_key(&s.wallet, &s.request, of);
            let disk: Arc<dyn pubky_dispatch_client::store::StateStore> = s.stages.clone();
            let app_id = s.wallet.app_id();
            let (mut phone, request) = (s.phone, s.request);
            s.stages.on_stage("paying", move || {
                let cancelled = aside(move || async move {
                    phone.receive(None).await.unwrap();
                    phone.cancel_request(&request, None).await.unwrap();
                    let key = record_key(&phone, &request, Read::Subscription);
                    let held = phone.app().shared_record(&key).await.unwrap().unwrap();
                    pubky_dispatch_core::enc::b64(held.content.value().unwrap())
                });
                if turns == "stop kept" {
                    let ns = pubky_dispatch_client::store::client_namespace(&app_id);
                    // The store's version, as the journal entry just written carries it.
                    let journaled = disk.scan(&ns, b"p/paykit/j/", None, 1).unwrap().remove(0).1;
                    let journaled: serde_json::Value = serde_json::from_slice(&journaled).unwrap();
                    let stop = serde_json::json!({ "v": journaled["v"], "d": {
                        "payee": pubky_dispatch_core::enc::b64(&request.payee),
                        "request_hash": pubky_dispatch_core::enc::b64(&request.request_hash),
                        "reason": null,
                    }});
                    let at = format!("p/paykit/uc/{}", pubky_dispatch_core::enc::b64(&key));
                    let mut batch = pubky_dispatch_client::store::WriteBatch::new();
                    let stop = serde_json::to_vec(&stop).unwrap();
                    batch.put(&ns, at.into_bytes(), stop).unwrap();
                    return disk.commit(batch).unwrap();
                }
                crate::divergent::edit_held(&disk, &app_id, &key, |row| match turns {
                    "cancelled" => row["content"] = serde_json::json!({ "Value": cancelled }),
                    "unopened" => row["content"] = "DoesNotOpen".into(),
                    _ => row["gone"] = true.into(),
                });
            });
            let held = by.pay(&mut s.wallet, &s.request, january()).await;
            assert!(s.stages.fired());
            assert!(
                matches!(held, Ok(PayOutcome::Pending { .. })),
                "{by:?} {of:?} {turns}: {held:?}"
            );
            assert_eq!(all_pay_calls(&s.w), 0, "{by:?} {of:?} {turns}");
        }
    }
}

/// A read of `key` that fails: `/ops` too, when the attempt's end can't be written either.
fn fail_read(s: &Subscribed, key: &[u8; 32], unavailable: bool, ops_too: bool) {
    let dispatch = s.w.alice.dispatch().clone();
    let path = format!("/records/{}", pubky_dispatch_core::enc::b64(key));
    s.stages.on_stage("attempted", move || {
        dispatch.fail_next(if unavailable {
            Fault::Error {
                path,
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            }
        } else {
            Fault::Unreachable { path, after: 0 }
        });
        if ops_too {
            dispatch.fail_next(Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
        }
    });
}

#[tokio::test]
async fn test_subscription_record_unread_before_paying_fails_the_attempt_and_the_next_pays() {
    // The read of the subscription's or the period's record fails, before the payment starts:
    // the attempt is written failed, and the user's next try pays at once.
    for of in [Read::Subscription, Read::Period] {
        for unavailable in [false, true] {
            let mut s = subscribed().await;
            let key = record_key(&s.wallet, &s.request, of);
            fail_read(&s, &key, unavailable, false);
            let failed = By::Hand.pay(&mut s.wallet, &s.request, january()).await;
            let failed = failed.unwrap_err();
            assert!(
                matches!(failed.refusal(), Some(Refusal::AttemptFailed(why))
                    if matches!(**why, Refusal::DispatchUnavailable(_))),
                "{of:?}, unavailable {unavailable}: {failed:?}"
            );
            assert_eq!(all_pay_calls(&s.w), 0);
            assert_eq!(
                outcome(&mut s.wallet, &s.request, january()).await,
                Outcome::Failed,
                "{of:?}, unavailable {unavailable}"
            );
            let paid = By::Hand.pay(&mut s.wallet, &s.request, january()).await;
            assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
            assert_eq!(all_pay_calls(&s.w), 1);
        }
    }
}

#[tokio::test]
async fn test_subscription_record_unread_and_the_failed_write_too_waits_for_a_resume() {
    let mut s = subscribed().await;
    let key = record_key(&s.wallet, &s.request, Read::Subscription);
    fail_read(&s, &key, false, true);
    let failed = By::Hand.pay(&mut s.wallet, &s.request, january()).await;
    assert!(
        matches!(
            refusal(&failed.unwrap_err()),
            Refusal::DispatchUnavailable(_)
        ),
        "the read's error"
    );
    let payment = s.wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, Stage::Attempted);
    let again = By::Hand.pay(&mut s.wallet, &s.request, january()).await;
    assert_eq!(refusal(&again.unwrap_err()), Refusal::PaymentInProgress);
    s.wallet.resume_payments().await.unwrap();
    let paid = By::Hand.pay(&mut s.wallet, &s.request, january()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(all_pay_calls(&s.w), 1);
}

#[tokio::test]
async fn test_subscription_deny_list_unread_before_paying_a_period_by_hand_fails_the_attempt() {
    // The deny copy turns ten minutes old once the attempt is made, and the read of the list
    // before the payment starts fails: the attempt is written failed and the user's next try
    // pays once. When that write fails too, a resume makes it (Paykit spec 8.1).
    for ops_too in [false, true] {
        let mut s = subscribed().await;
        s.wallet.allow_list().await.unwrap();
        s.w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS - 1);
        let (clock, dispatch) = (s.w.clock.clone(), s.w.alice.dispatch().clone());
        s.stages.on_stage("attempted", move || {
            clock.advance_ms(1);
            for path in ["/allow"].into_iter().chain(ops_too.then_some("/ops")) {
                dispatch.fail_next(Fault::Unreachable {
                    path: path.into(),
                    after: 0,
                });
            }
        });
        let failed = By::Hand.pay(&mut s.wallet, &s.request, january()).await;
        let failed = refusal(&failed.unwrap_err());
        if ops_too {
            assert!(
                matches!(failed, Refusal::DispatchUnavailable(_)),
                "{failed:?}"
            );
            let again = By::Hand.pay(&mut s.wallet, &s.request, january()).await;
            assert_eq!(refusal(&again.unwrap_err()), Refusal::PaymentInProgress);
            s.wallet.resume_payments().await.unwrap();
        } else {
            assert!(
                matches!(&failed, Refusal::AttemptFailed(why)
                    if matches!(**why, Refusal::DispatchUnavailable(_))),
                "{failed:?}"
            );
        }
        assert_eq!(all_pay_calls(&s.w), 0);
        assert_eq!(
            outcome(&mut s.wallet, &s.request, january()).await,
            Outcome::Failed
        );
        let paid = By::Hand.pay(&mut s.wallet, &s.request, january()).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        assert_eq!(all_pay_calls(&s.w), 1);
    }
}

#[tokio::test]
async fn test_subscription_record_unread_leaves_a_staged_attempt_waiting() {
    // The host's commit is made, and the read before the payment starts fails: the attempt
    // waits, its commit kept, and is funded once the Dispatch answers.
    let mut s = subscribed().await;
    let key = record_key(&s.wallet, &s.request, Read::Subscription);
    let dispatch = s.w.alice.dispatch().clone();
    let failed = Box::pin(s.wallet.pay_period_staged(
        &s.request,
        &january(),
        PayOptions::default(),
        |_staged| async move {
            dispatch.fail_next(Fault::Unreachable {
                path: format!("/records/{}", pubky_dispatch_core::enc::b64(&key)),
                after: 0,
            });
            CommitOutcome::Proceed
        },
    ))
    .await
    .outcome
    .unwrap_err();
    assert!(
        matches!(refusal(&failed), Refusal::DispatchUnavailable(_)),
        "{failed:?}"
    );
    assert_eq!(
        outcome(&mut s.wallet, &s.request, january()).await,
        Outcome::Open
    );
    let payment = s.wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, Stage::Attempted);
    assert_eq!(all_pay_calls(&s.w), 0);
    let funded = s.wallet.fund_staged_attempt(payment.attempt_id).await;
    assert!(matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
    assert_eq!(all_pay_calls(&s.w), 1);
}

/// `app` opens January's attempt and waits for its host's commit, its payment not started.
async fn waits_before_its_handoff(app: &mut Paykit, request: &RequestRef) -> paykit_lib::AttemptId {
    let waiting = Box::pin(app.pay_period_staged(
        request,
        &january(),
        PayOptions::default(),
        |_staged| async { CommitOutcome::Pending },
    ))
    .await
    .outcome
    .unwrap();
    assert!(matches!(waiting, PayOutcome::Pending { .. }), "{waiting:?}");
    waiting.attempt_id()
}

#[tokio::test]
async fn test_subscription_cancelling_app_fails_its_own_attempt_before_its_handoff() {
    let mut s = subscribed().await;
    let attempt = waits_before_its_handoff(&mut s.wallet, &s.request).await;
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    assert_eq!(
        outcome(&mut s.wallet, &s.request, january()).await,
        Outcome::Failed
    );
    assert!(may_be_paid(&s.wallet, &s.request).await.is_empty());
    // The host is told, and can't fund it any more.
    let told = s.wallet.payment_outcomes().await.unwrap();
    assert!(
        matches!(told.as_slice(), [PayOutcome::Failed { attempt_id, .. }] if *attempt_id == attempt),
        "{told:?}"
    );
    let funded = s.wallet.fund_staged_attempt(attempt).await;
    assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
    assert_eq!(s.w.rail.pay_calls(&attempt), 0);
}

#[tokio::test]
async fn test_subscription_cancelling_app_leaves_another_own_apps_attempt_to_it() {
    let mut s = subscribed().await;
    let attempt = waits_before_its_handoff(&mut s.phone, &s.request).await;
    s.wallet.receive(None).await.unwrap();
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    s.wallet.resume_payments().await.unwrap();
    assert_eq!(
        outcome(&mut s.wallet, &s.request, january()).await,
        Outcome::Open
    );
    assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
    s.phone.receive(None).await.unwrap();
    s.phone.resume_payments().await.unwrap();
    assert_eq!(
        outcome(&mut s.phone, &s.request, january()).await,
        Outcome::Failed
    );
    assert_eq!(s.w.rail.pay_calls(&attempt), 0);
}

/// How alice cancels once a payment of January was handed off.
#[derive(Clone, Copy, Debug)]
enum Cancels {
    Here,
    OnThePhone,
    /// In a batch the phone's write refuses, sent only once the resume goes on.
    Unrecorded,
    /// As [`Cancels::Unrecorded`], the wallet loaded again from its store in between: only
    /// the store still holds the cancellation.
    UnrecordedThenLoaded,
}

#[tokio::test]
async fn test_subscription_cancelled_by_the_payer_isnt_handed_off_again_at_a_resume() {
    // January's payment was handed off to a method that takes a repeat, and nothing tells
    // what became of it. The resume repeats it, but never once the payer cancelled, from
    // either wallet or in a batch that isn't recorded yet, also after a restart: the attempt
    // stays open as one that may still be paid.
    for by in [By::Hand, By::Policy] {
        for cancels in [
            None,
            Some(Cancels::Here),
            Some(Cancels::OnThePhone),
            Some(Cancels::Unrecorded),
            Some(Cancels::UnrecordedThenLoaded),
        ] {
            let mut s = subscribed().await;
            s.w.rail.set_declaration(idempotent());
            s.w.rail.next(Behaviour::Hang);
            let handed = by.pay(&mut s.wallet, &s.request, january()).await.unwrap();
            assert!(matches!(handed, PayOutcome::Pending { .. }), "{handed:?}");
            let attempt = handed.attempt_id();
            s.phone.receive(None).await.unwrap();
            match cancels {
                None => {}
                Some(Cancels::Here) => {
                    s.wallet.cancel_request(&s.request, None).await.unwrap();
                }
                Some(Cancels::OnThePhone) => {
                    s.phone.cancel_request(&s.request, None).await.unwrap();
                }
                Some(Cancels::Unrecorded) => {
                    s.cancels_with_no_answer().await;
                    s.phone_writes().await;
                    s.unreachable();
                }
                Some(Cancels::UnrecordedThenLoaded) => {
                    s.cancels_with_no_answer().await;
                    s.phone_writes().await;
                    s = s.loaded_again().await;
                    assert_eq!(unanswered(&s.wallet).await.len(), 1);
                    s.unreachable();
                }
            }
            s.w.clock.advance_ms(60_000);
            s.wallet.resume_payments().await.unwrap();
            let calls = s.w.rail.pay_calls(&attempt);
            assert_eq!(
                calls,
                1 + u64::from(cancels.is_none()),
                "{by:?}, {cancels:?}"
            );
            if cancels.is_none() {
                continue;
            }
            s.wallet.resume_payments().await.unwrap();
            assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{by:?}, {cancels:?}");
            s.is_cancelled(&s.wallet).await;
            assert_eq!(
                outcome(&mut s.wallet, &s.request, january()).await,
                Outcome::Open
            );
            assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
        }
    }
}

#[tokio::test]
async fn test_subscription_cancelled_after_an_attempt_whose_answer_was_lost() {
    // The attempt's batch applied and its answer was lost: the cancellation sends it again
    // first, meets the record it wrote, and goes on the next try with January listed. The
    // attempt's payment never started, so it is written `failed` with nothing told but that.
    let mut s = subscribed().await;
    s.w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let lost = By::Hand
        .pay(&mut s.wallet, &s.request, january())
        .await
        .unwrap_err();
    assert!(lost.kept_batch().is_some(), "{lost:?}");
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled
    );
    let record = request_record(&s.w, &s.wallet, &s.request).await;
    assert_eq!(record.attempted_periods, [january().start_secs()]);
    assert_eq!(
        outcome(&mut s.wallet, &s.request, january()).await,
        Outcome::Failed
    );
    assert!(may_be_paid(&s.wallet, &s.request).await.is_empty());
    assert_eq!(all_pay_calls(&s.w), 0);
    assert!(s.wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_subscription_cancelled_after_a_restore_leaves_an_attempt_the_backup_shows_waiting() {
    // The backup shows January's attempt before its handoff; the wallet it came from may have
    // handed it off since. The restored wallet's cancellation goes, and writes no `failed`.
    let mut s = subscribed().await;
    waits_before_its_handoff(&mut s.wallet, &s.request).await;
    let backup = s.wallet.backup().await.unwrap();
    drop(s.wallet);
    let mut wallet = restored(&s.w, &backup).await;
    wallet.cancel_request(&s.request, None).await.unwrap();
    assert_eq!(status(&wallet, &s.request).await, RequestStatus::Cancelled);
    assert_eq!(
        outcome(&mut wallet, &s.request, january()).await,
        Outcome::Open
    );
    assert_eq!(may_be_paid(&wallet, &s.request).await, [january()]);
}

#[tokio::test]
async fn test_subscription_cancelled_since_a_backup_that_keeps_an_attempts_batch() {
    // The backup holds January's attempt in a batch without an answer, and is older than the
    // cancellation: the restored wallet reads it in the record, and nothing is attempted.
    let mut s = subscribed().await;
    s.w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "/ops".into(),
        after: 0,
    });
    let kept = By::Hand
        .pay(&mut s.wallet, &s.request, january())
        .await
        .unwrap_err();
    assert!(kept.kept_batch().is_some(), "{kept:?}");
    let backup = s.wallet.backup().await.unwrap();
    drop(s.wallet);
    assert!(claim(&mut s.phone, &s.request, january()).await.is_none());
    s.phone.cancel_request(&s.request, None).await.unwrap();
    let mut wallet = restored(&s.w, &backup).await;
    wallet.reconcile().await.unwrap();
    wallet.flush().await.unwrap();
    wallet.resume_payments().await.unwrap();
    assert_eq!(status(&wallet, &s.request).await, RequestStatus::Cancelled);
    assert!(claim(&mut wallet, &s.request, january()).await.is_none());
    assert_eq!(all_pay_calls(&s.w), 0);
}

#[tokio::test]
async fn test_subscription_cancellation_drops_finished_periods_and_keeps_open_ones() {
    // January is paid and February's payment in flight: the cancellation drops January,
    // conditioned on its claim, and keeps February, with no condition. With January alone it
    // leaves none.
    for open in [true, false] {
        let mut s = subscribed().await;
        By::Hand
            .pay(&mut s.wallet, &s.request, january())
            .await
            .unwrap();
        let mut left = Vec::new();
        if open {
            // Listed beside January, whose claim the phone reads as open no more: the phone's
            // write drops it, so the wallet lists it again below.
            s.phone.receive(None).await.unwrap();
            s.w.rail.next(Behaviour::Hang);
            by_user(&mut s.phone, &s.request, february(), early())
                .await
                .unwrap();
            s.wallet.receive(None).await.unwrap();
            let mut record = request_record(&s.w, &s.wallet, &s.request).await;
            record.attempted_periods = vec![january().start_secs(), february().start_secs()];
            write_payer_record(&mut s.wallet, &request_natural(&s.request), &record).await;
            left.push(february());
        }
        s.wallet.cancel_request(&s.request, None).await.unwrap();
        let record = request_record(&s.w, &s.wallet, &s.request).await;
        let starts: Vec<u64> = left.iter().map(PeriodRef::start_secs).collect();
        assert_eq!(record.attempted_periods, starts);
        assert_eq!(
            claims_of_the_last_put(&s.w, &s.wallet, &s.request),
            [obligation(&s.wallet, &s.request, january())]
        );
        assert_eq!(may_be_paid(&s.wallet, &s.request).await, left);
    }
}

#[tokio::test]
async fn test_subscription_cancellation_tries_again_over_another_own_apps_write() {
    // The phone wrote the request record after the wallet read it: a mark, or an attempt on a
    // period not listed. The wallet's first try fails, and the next one keeps what the phone
    // wrote, with nothing told to the user.
    for attempts in [false, true] {
        let mut s = subscribed().await;
        let mut left = Vec::new();
        if attempts {
            s.w.rail.next(Behaviour::Hang);
            By::Policy
                .pay(&mut s.phone, &s.request, january())
                .await
                .unwrap();
            left.push(january());
        } else {
            let mut record = request_record(&s.w, &s.phone, &s.request).await;
            record.manual_only = true;
            write_payer_record(&mut s.phone, &request_natural(&s.request), &record).await;
        }
        let writes = request_puts(&s.w, &s.wallet, &s.request).len();
        s.wallet.cancel_request(&s.request, None).await.unwrap();
        assert_eq!(
            status(&s.wallet, &s.request).await,
            RequestStatus::Cancelled
        );
        assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 1);
        let record = request_record(&s.w, &s.wallet, &s.request).await;
        let starts: Vec<u64> = left.iter().map(PeriodRef::start_secs).collect();
        assert_eq!(record.attempted_periods, starts);
        assert_eq!(record.manual_only, !attempts);
        assert_eq!(may_be_paid(&s.wallet, &s.request).await, left);
        assert!(s.wallet.notices().await.unwrap().is_empty());
        s.shop.receive(None).await.unwrap();
        assert_eq!(
            s.shop.payee_activity().await.unwrap()[0].status,
            PayeeStatus::Cancelled
        );
    }
}

#[tokio::test]
async fn test_subscription_cancellation_tries_again_over_a_new_attempt_on_a_dropped_period() {
    // January is listed and its attempt failed. Between the wallet's read of its claim and
    // the cancellation's batch, the phone attempts January again, which writes no request
    // record: the claim's step moved, and the next try keeps January listed.
    let mut s = subscribed().await;
    s.w.rail.next(Behaviour::Fail);
    By::Policy
        .pay(&mut s.phone, &s.request, january())
        .await
        .unwrap();
    s.wallet.receive(None).await.unwrap();
    s.w.rail.next(Behaviour::Hang);
    let (mut phone, request) = (s.phone, s.request);
    let (sent, back) = mpsc::channel();
    s.reads.after_read("/claims/", move || {
        let phone = aside(move || async move {
            let again = By::Policy.pay(&mut phone, &request, january()).await;
            assert!(matches!(again, Ok(PayOutcome::Pending { .. })), "{again:?}");
            phone
        });
        assert!(sent.send(phone).is_ok());
    });
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    assert!(s.reads.fired() && back.try_recv().is_ok());
    assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 1);
    let record = request_record(&s.w, &s.wallet, &s.request).await;
    assert_eq!(record.attempted_periods, [january().start_secs()]);
    assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
    assert!(s.wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_subscription_cancellation_goes_over_a_new_attempt_on_a_period_it_keeps() {
    // January is listed with the phone's payment in flight. Between the wallet's read of its
    // claim and the cancellation's batch, that attempt fails and the phone attempts January
    // again: the batch keeps January listed, so it isn't conditioned on its claim and applies
    // at once, with no second read.
    let mut s = subscribed().await;
    s.w.rail.next(Behaviour::Hang);
    let first = By::Policy
        .pay(&mut s.phone, &s.request, january())
        .await
        .unwrap()
        .attempt_id();
    s.wallet.receive(None).await.unwrap();
    s.w.rail.settle(&first, false);
    let (rail, mut phone, request) = (s.w.rail.clone(), s.phone, s.request);
    let (sent, back) = mpsc::channel();
    let read_again = Arc::new(AtomicBool::new(false));
    let (reads, again) = (Arc::clone(&s.reads), Arc::clone(&read_again));
    s.reads.after_read("/claims/", move || {
        let phone = aside(move || async move {
            phone.resume_payments().await.unwrap();
            rail.next(Behaviour::Hang);
            let next = By::Policy.pay(&mut phone, &request, january()).await;
            assert!(matches!(next, Ok(PayOutcome::Pending { .. })), "{next:?}");
            phone
        });
        assert!(sent.send(phone).is_ok());
        reads.after_read("/claims/", move || again.store(true, Ordering::SeqCst));
    });
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    assert!(s.reads.fired() && back.try_recv().is_ok());
    assert!(!read_again.load(Ordering::SeqCst));
    assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 1);
    assert!(claims_of_the_last_put(&s.w, &s.wallet, &s.request).is_empty());
    let record = request_record(&s.w, &s.wallet, &s.request).await;
    assert_eq!(record.attempted_periods, [january().start_secs()]);
    let attempts = claim(&mut s.wallet, &s.request, january()).await.unwrap();
    let outcomes: Vec<Outcome> = attempts.attempts.iter().map(|a| a.outcome).collect();
    assert_eq!(outcomes, [Outcome::Failed, Outcome::Open]);
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled
    );
    assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
    assert!(s.wallet.notices().await.unwrap().is_empty());
}

/// After each of the next `left` reads of a claim, `phone` writes the request record again;
/// it is then sent back.
fn writes_after_each_claim_read(
    reads: Arc<ReadHook>,
    mut phone: Paykit,
    natural: Vec<u8>,
    record: paykit_lib::records::ActivityRecord,
    left: usize,
    sent: mpsc::Sender<Paykit>,
) {
    let next = Arc::clone(&reads);
    reads.after_read("/claims/", move || {
        let written = record.clone();
        let key = natural.clone();
        let phone = aside(move || async move {
            write_payer_record(&mut phone, &key, &written).await;
            phone
        });
        if left > 1 {
            writes_after_each_claim_read(next, phone, natural, record, left - 1, sent);
        } else {
            assert!(sent.send(phone).is_ok());
        }
    });
}

#[tokio::test]
async fn test_subscription_cancellation_stops_trying_after_three_conflicts() {
    // Another own app writes the record after every read: the third conflict is the call's
    // error, nothing is cancelled or left to finish, a payment goes, and the user's next call
    // cancels.
    for held in [false, true] {
        let mut s = subscribed().await;
        By::Policy
            .pay(&mut s.wallet, &s.request, january())
            .await
            .unwrap();
        s.blocks(held).await;
        s.phone.receive(None).await.unwrap();
        let record = request_record(&s.w, &s.phone, &s.request).await;
        let natural = request_natural(&s.request);
        let (sent, back) = mpsc::channel();
        writes_after_each_claim_read(s.reads.clone(), s.phone, natural, record, 3, sent);
        let error = s.wallet.cancel_request(&s.request, None).await.unwrap_err();
        s.phone = back.try_recv().unwrap();
        assert!(matches!(error, PaykitError::Conflict(_)), "{error:?}");
        s.was_not_cancelled(held).await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_refused_for_a_full_limit_goes_once_there_is_room() {
    // Refused in its own call, or once a batch kept without an answer goes again: nothing is
    // paid while the limit is full, and the cancellation is recorded by itself after.
    for kept_first in [false, true] {
        let mut s = subscribed().await;
        if kept_first {
            s.cancels_with_no_answer().await;
            s.limit_is_full();
            s.limit_is_full();
        } else {
            s.limit_is_full();
            let reason = Some(REASON.to_owned());
            let error = s.wallet.cancel_request(&s.request, reason).await;
            let error = error.unwrap_err();
            assert_eq!(error.code(), Some(ErrorCode::QuotaExceeded), "{error:?}");
            assert_eq!(error.kept_batch(), None);
        }
        assert_eq!(unanswered(&s.wallet).await.len(), 1);
        s.refuses_every_payment().await;
        if kept_first {
            s.wallet.receive(None).await.unwrap();
            assert_eq!(unanswered(&s.wallet).await.len(), 1);
            s.refuses_every_payment().await;
        }
        s.wallet.receive(None).await.unwrap();
        s.is_cancelled(&s.wallet).await;
        s.refuses_every_payment().await;
        s.shop_is_told(false).await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_refused_for_good_leaves_nothing() {
    // The store refuses to keep the batch, or the Dispatch refuses it for good.
    for held in [false, true] {
        for by_the_store in [true, false] {
            let store = Arc::new(FailNextKeep::default());
            let mut s = subscribed_on(Arc::default(), store.clone()).await;
            s.blocks(held).await;
            if by_the_store {
                store.fail_before_keep();
            } else {
                s.w.alice.dispatch().fail_next(Fault::Error {
                    path: "/ops".into(),
                    code: ErrorCode::PermissionMissing,
                    current: serde_json::Value::Null,
                });
            }
            let error = s.wallet.cancel_request(&s.request, None).await.unwrap_err();
            assert_eq!(error.kept_batch(), None, "{error:?}");
            s.was_not_cancelled(held).await;
        }
    }
}

#[tokio::test]
async fn test_subscription_cancellation_the_store_cant_tell_of_is_finished() {
    // The commit that keeps the batch loses its answer, and nothing tells whether the batch is
    // kept: the subscription shows cancelled, nothing is paid, and the next receive cancels.
    for held in [false, true] {
        let store = Arc::new(FailNextKeep::default());
        let mut s = subscribed_on(Arc::default(), store.clone()).await;
        s.blocks(held).await;
        store.lose_keep_answer();
        store.fail_pending_reads();
        let reason = Some(REASON.to_owned());
        let error = s.wallet.cancel_request(&s.request, reason).await;
        let error = error.unwrap_err();
        assert!(
            matches!(
                error,
                PaykitError::Client(AppError::Store(StoreError::Unknown))
            ),
            "{error:?}"
        );
        store.heal_pending();
        assert_eq!(unanswered(&s.wallet).await.len(), 1, "held {held}");
        assert_eq!(
            status(&s.wallet, &s.request).await,
            RequestStatus::Cancelled
        );
        s.starts_no_payment(held).await;
        s.wallet.receive(None).await.unwrap();
        s.is_cancelled(&s.wallet).await;
        s.shop_is_told(held).await;
    }
}

/// The wallet's process stops at `stop` while its user cancels, then runs again. Whether it
/// stopped before the call returned, and where: nothing kept yet, the cancellation without its
/// batch, or both.
async fn cut_off_then_finished(
    stop: StoreFault,
    held: bool,
    phone_writes: bool,
    resumes: bool,
) -> Option<(bool, bool)> {
    let case = format!("{stop:?}, held {held}, phone writes {phone_writes}, resumes {resumes}");
    let mut s = subscribed().await;
    s.blocks(held).await;
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    let (mut s, stopped) = s.cut_off_cancelling(stop).await;
    if !stopped {
        return None;
    }
    let left = !unanswered(&s.wallet).await.is_empty();
    let kept = batch_of(&s.wallet).await.is_some();
    let sent = request_puts(&s.w, &s.wallet, &s.request).len() > writes;
    if !left && !sent {
        // Stopped before the user's cancellation was kept: nothing of the call is left.
        assert!(!kept, "{case}");
        let before = if held {
            RequestStatus::Blocked
        } else {
            RequestStatus::Subscribed
        };
        assert_eq!(status(&s.wallet, &s.request).await, before, "{case}");
        return Some((left, kept));
    }
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled,
        "{case}"
    );
    // The phone writes the record before the batch goes, so it is refused.
    let refused = phone_writes && !sent;
    if refused {
        s.phone_writes().await;
    }
    s.starts_no_payment(held).await;
    if resumes {
        s.wallet.resume_payments().await.unwrap();
    } else {
        s.wallet.receive(None).await.unwrap();
    }
    s.is_cancelled(&s.wallet).await;
    assert_eq!(
        request_puts(&s.w, &s.wallet, &s.request).len(),
        writes + 1 + usize::from(refused),
        "{case}"
    );
    s.shop_is_told(held).await;
    Some((left, kept))
}

/// Stop the wallet before and after every commit of its user's cancellation: whatever was
/// kept by then is finished, and nothing is paid meanwhile.
async fn cut_off_at_every_commit(held: bool, phone_writes: bool, resumes: bool) {
    let mut found = std::collections::BTreeSet::new();
    for stop in [
        StoreFault::StopAfter as fn(u64) -> StoreFault,
        StoreFault::StopBefore,
    ] {
        let mut n = 1;
        // Each case runs as a task of its own: its poll starts from the runtime, not under
        // the frames of the tests above it, which are large in a debug build.
        while let Some(at) =
            tokio::spawn(cut_off_then_finished(stop(n), held, phone_writes, resumes))
                .await
                .unwrap()
        {
            found.insert(at);
            n += 1;
            assert!(n < 64, "the call never finished");
        }
    }
    // Before the cancellation is kept, before its batch is, and before the batch's answer.
    for at in [(false, false), (true, false), (true, true)] {
        assert!(found.contains(&at), "{at:?} of {found:?}");
    }
}

#[tokio::test]
async fn test_subscription_cancellation_cut_off_anywhere_is_finished() {
    for resumes in [false, true] {
        Box::pin(cut_off_at_every_commit(false, false, resumes)).await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_cut_off_then_refused_is_made_again() {
    for resumes in [false, true] {
        Box::pin(cut_off_at_every_commit(false, true, resumes)).await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_cut_off_while_sends_are_held_is_finished() {
    for phone_writes in [false, true] {
        Box::pin(cut_off_at_every_commit(true, phone_writes, phone_writes)).await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_made_again_by_the_user_while_its_batch_is_kept() {
    // The user cancels again before any receive. The first batch goes first, and no other
    // beside it, though a second one wouldn't get through: applied, refused over the phone's
    // write and made again, or the phone having cancelled, the subscription is found
    // cancelled, once. Nothing is left to finish.
    for (phone_writes, phone_cancels) in [(true, false), (false, false), (false, true)] {
        let mut s = subscribed().await;
        let writes = request_puts(&s.w, &s.wallet, &s.request).len();
        s.cancels_with_no_answer().await;
        if phone_writes {
            s.phone_writes().await;
        }
        if phone_cancels {
            s.phone.cancel_request(&s.request, None).await.unwrap();
        }
        if !phone_writes {
            s.w.alice.dispatch().fail_next(Fault::Unreachable {
                path: "/ops".into(),
                after: 1,
            });
        }
        let again = s.wallet.cancel_request(&s.request, None).await;
        assert_eq!(refusal(&again.unwrap_err()), Refusal::Cancelled);
        s.is_cancelled(&s.wallet).await;
        assert_eq!(
            request_puts(&s.w, &s.wallet, &s.request).len(),
            writes + 1 + usize::from(phone_writes)
        );
        if !phone_cancels {
            // With the first call's reason.
            s.shop_is_told(false).await;
        }
    }
}

#[tokio::test]
async fn test_subscription_cancellation_made_again_by_the_user_while_its_batch_still_waits() {
    // The first batch doesn't get through at the second call either: the call names that
    // batch, the cancellation stays as the user first made it, and the next receive applies
    // it, once.
    let mut s = subscribed().await;
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    s.cancels_with_no_answer().await;
    let (first, batch) = (unanswered(&s.wallet).await, batch_of(&s.wallet).await);
    s.unreachable();
    let again = s.wallet.cancel_request(&s.request, None).await.unwrap_err();
    assert!(again.kept_batch().is_some(), "{again:?}");
    assert_eq!(again.kept_batch(), batch);
    assert_eq!(batch_of(&s.wallet).await, batch);
    assert_eq!(unanswered(&s.wallet).await, first);
    s.refuses_every_payment().await;
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
    assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 1);
    s.shop_is_told(false).await;
}

#[tokio::test]
async fn test_subscription_cancellation_made_again_waits_for_no_stranger() {
    // Carol's request waits unread and no Homeserver answers when the user cancels again. The
    // first batch applies, is refused over the phone's write, or gets no answer once more:
    // the call ends as it does without her, asks for nothing of hers and leaves her request to
    // the next receive.
    for (phone_writes, answered) in [(false, true), (true, true), (false, false)] {
        let mut s = subscribed().await;
        let carol = s.w.carol_id();
        s.wallet.app_mut().invite(&carol).await.unwrap();
        let scopes = AppScopes::new().request().build().unwrap();
        let mut stranger = s.w.join(&s.w.carol, "shop", scopes).await;
        s.cancels_with_no_answer().await;
        let batch = batch_of(&s.wallet).await;
        let now = s.w.clock.now_ms();
        let waiting = request_from(&mut stranger, s.w.alice_id(), draft("1", now)).await;
        if phone_writes {
            s.phone_writes().await;
        }
        if !answered {
            s.unreachable();
        }
        let asked = s.w.homeserver.identity_reads(&carol);
        s.reads.after_read(&pubky_id(&carol), || ());
        s.w.homeserver.set_down(true);
        let again = s.wallet.cancel_request(&s.request, None).await.unwrap_err();
        s.w.homeserver.set_down(false);
        assert_eq!(s.w.homeserver.identity_reads(&carol), asked);
        assert!(!s.reads.fired());
        assert!(s.wallet.request(&waiting).await.is_err());
        if answered {
            assert_eq!(refusal(&again), Refusal::Cancelled);
            s.is_cancelled(&s.wallet).await;
        } else {
            assert_eq!(again.kept_batch(), batch, "{again:?}");
            assert_eq!(batch_of(&s.wallet).await, batch);
        }
        s.wallet.receive(None).await.unwrap();
        s.is_cancelled(&s.wallet).await;
        s.wallet.request(&waiting).await.unwrap();
    }
}

#[tokio::test]
async fn test_subscription_cancellation_kept_that_doesnt_read_is_an_error() {
    // The store damaged the user's cancellation: a corrupt store, never a stop.
    let mut s = subscribed().await;
    s.cancels_with_no_answer().await;
    s.damages_its_cancellation().await;
    let view = s.wallet.request(&s.request).await.unwrap_err();
    assert!(is_corrupt(&view), "{view:?}");
    for by in [By::Hand, By::Policy] {
        let refused = by.pay(&mut s.wallet, &s.request, january()).await;
        assert!(is_corrupt(&refused.unwrap_err()), "{by:?}");
    }
}

#[tokio::test]
async fn test_subscription_cancellation_kept_shows_in_a_list_as_alone() {
    let mut s = subscribed().await;
    s.cancels_with_no_answer().await;
    let alone = s.wallet.request(&s.request).await.unwrap();
    assert_eq!(alone.status, RequestStatus::Cancelled);
    let shown = s.wallet.requests().await.unwrap();
    assert_eq!(shown.entries, [alone]);
    // One that doesn't read is a corrupt store for its own request alone.
    let damaged = serde_json::json!({});
    let other = format!("uc/{}", pubky_dispatch_core::enc::b64(&[3; 32]));
    crate::local_state::put(&mut s.wallet, &other, &damaged).await;
    assert_eq!(s.wallet.requests().await.unwrap(), shown);
    s.damages_its_cancellation().await;
    let error = s.wallet.requests().await.unwrap_err();
    assert!(is_corrupt(&error), "{error:?}");
}

#[tokio::test]
async fn test_subscription_cancellation_made_again_over_a_damaged_one_is_an_error() {
    // The phone's write has the first batch refused, so the call finishes the kept
    // cancellation first: one that doesn't read is a corrupt store, never passed over.
    // Nothing is written. Read again, the next receive makes it as the user first did.
    let mut s = subscribed().await;
    s.cancels_with_no_answer().await;
    s.phone_writes().await;
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    let kept = s.damages_its_cancellation().await;
    let error = s.wallet.cancel_request(&s.request, None).await.unwrap_err();
    assert!(is_corrupt(&error), "{error:?}");
    let sent = request_puts(&s.w, &s.wallet, &s.request).len();
    assert!(sent <= writes + 1, "only the first batch goes: {sent}");
    s.keeps_its_cancellation(kept).await;
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
    s.shop_is_told(false).await;
}

#[tokio::test]
async fn test_subscription_cancellation_kept_past_the_proposal_expiry_shows_cancelled() {
    // A subscription never accepted, past its proposal expiry, is cancelled as any other, and
    // shows it before the cancellation is recorded too.
    let mut s = subscribed().await;
    s.request = request_from(&mut s.shop, s.w.alice_id(), monthly()).await;
    s.wallet.receive(None).await.unwrap();
    s.w.clock.advance_ms(DAY_MS + 1);
    s.wallet.receive(None).await.unwrap();
    assert_eq!(status(&s.wallet, &s.request).await, RequestStatus::Expired);
    s.cancels_with_no_answer().await;
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled
    );
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
}

/// The floor's batch the wallet keeps.
async fn floor_batch(app: &Paykit) -> Option<[u8; 16]> {
    let kept = app.app().protocol_get("paykit", b"fb").await.unwrap();
    kept.map(|id| id.try_into().unwrap())
}

#[tokio::test]
async fn test_subscription_cancelled_beside_a_block_floor_raise_without_an_answer() {
    // Another own app unblocked carol, and the call's read of the lists raises the block floor
    // (Paykit wire 5.6, Raising), whose batch gets no answer. The host isn't told of that
    // batch: the cancellation is recorded, its message held while the deny list isn't known,
    // or the call's own error comes back when nothing gets an answer.
    for answered in [true, false] {
        let mut s = subscribed().await;
        s.wallet.block(&s.w.carol_id()).await.unwrap();
        let scopes = AppScopes::new().manage_contacts().build().unwrap();
        let mut contacts = s.w.join(&s.w.alice, "contacts", scopes).await;
        contacts.unblock(&s.w.carol_id()).await.unwrap();
        s.w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
        for _ in 0..if answered { 1 } else { 2 } {
            s.w.alice.dispatch().fail_next(Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
        }
        let reason = Some(REASON.to_owned());
        let cancelled = s.wallet.cancel_request(&s.request, reason).await;
        if answered {
            cancelled.unwrap();
        } else {
            let error = cancelled.unwrap_err();
            assert!(floor_batch(&s.wallet).await.is_some(), "{error:?}");
            assert_eq!(error.kept_batch(), batch_of(&s.wallet).await, "{error:?}");
            assert_eq!(error.kept_batch(), None, "{error:?}");
            assert!(unanswered(&s.wallet).await.is_empty());
            assert_eq!(
                status(&s.wallet, &s.request).await,
                RequestStatus::Subscribed
            );
            let reason = Some(REASON.to_owned());
            s.wallet.cancel_request(&s.request, reason).await.unwrap();
        }
        s.is_cancelled(&s.wallet).await;
        s.wallet.receive(None).await.unwrap();
        s.wallet.receive(None).await.unwrap();
        s.shop_is_told(false).await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_kept_takes_no_period_details() {
    // The payee's details of January arrive while the cancellation's batch still waits: they
    // open no period.
    for held in [false, true] {
        let mut s = subscribed().await;
        s.blocks(held).await;
        s.cancels_with_no_answer().await;
        let details = PeriodDetails {
            billing_period: january(),
            payment_endpoints: Some(std::collections::BTreeMap::from([(
                endpoint("btc-lightning-bolt11"),
                paykit_lib::PaymentEndpointPayload::new("lnbc1january").unwrap(),
            )])),
            rates: None,
            expires_at: s.w.clock.now_ms() + 24 * 60 * 60_000,
        };
        let sent = s.shop.send_period_details(&s.sale, details).await;
        sent.unwrap();
        s.unreachable();
        let _ = s.wallet.receive(None).await;
        assert_eq!(unanswered(&s.wallet).await.len(), 1, "held {held}");
        let opened = period_record(&s.w, &s.wallet, &s.request, january()).await;
        assert!(opened.is_none(), "held {held}");
        s.wallet.receive(None).await.unwrap();
        s.is_cancelled(&s.wallet).await;
        let opened = period_record(&s.w, &s.wallet, &s.request, january()).await;
        assert!(opened.is_none(), "held {held}");
    }
}

#[tokio::test]
async fn test_subscription_cancelled_the_user_resolves_an_orphaned_attempt() {
    // The phone's payment stays in flight past its orphan age, and the phone is then removed:
    // after the cancellation the user's `unknown`, then `failed`, apply as before it.
    let mut s = subscribed().await;
    s.w.rail.next(Behaviour::Hang);
    let attempt = By::Hand
        .pay(&mut s.phone, &s.request, january())
        .await
        .unwrap()
        .attempt_id();
    s.wallet.receive(None).await.unwrap();
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    s.w.clock.advance_ms(ORPHANED_MS);
    s.wallet.receive(None).await.unwrap();
    let key = obligation(&s.wallet, &s.request, january());
    for (resolution, applied) in [
        (Resolution::Unknown, Outcome::Unknown),
        (Resolution::Failed, Outcome::Failed),
    ] {
        assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
        s.wallet
            .resolve_attempt(&key, attempt, resolution, UserConfirmed::new())
            .await
            .unwrap();
        assert_eq!(outcome(&mut s.wallet, &s.request, january()).await, applied);
        if resolution == Resolution::Unknown {
            crate::wallets::remove_from_alice(&s.w, s.phone.app_id());
            s.wallet.receive(None).await.unwrap();
        }
    }
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled
    );
}

/// The phone's payment of January is in flight past its orphan age, and January's record
/// holds that attempt's signed proof, so the user may state it paid (Paykit spec 8.2).
async fn orphan_with_its_proof(s: &mut Subscribed) -> paykit_lib::AttemptId {
    // February's own payment gives the body of a proof the record takes.
    by_user(&mut s.phone, &s.request, february(), early())
        .await
        .unwrap();
    s.w.rail.next(Behaviour::Hang);
    // Over the doubt an earlier attempt left, when there is one.
    let mut paid = By::Hand.pay(&mut s.phone, &s.request, january()).await;
    if paid.is_err() {
        let over = PayOptions::default().with_may_be_paid_confirmed(doubt_of(&paid));
        paid = by_user(&mut s.phone, &s.request, january(), over).await;
    }
    let attempt = paid.unwrap().attempt_id();
    let paid = period_record(&s.w, &s.phone, &s.request, february())
        .await
        .unwrap();
    let mut proof = proof_of(&paid).1.clone();
    proof.attempt_id = attempt;
    proof.billing_period = Some(january());
    let signed = s.w.sign_as(
        &s.w.alice,
        "phone",
        &s.w.bob,
        Kind::PaymentProof.as_str(),
        vec![s.request.request_hash],
        proof.to_body(1).unwrap(),
    );
    let mut record = period_record(&s.w, &s.phone, &s.request, january())
        .await
        .unwrap();
    record.proof = Some(
        StoredMessage::new(
            s.w.alice_id(),
            s.phone.app().cert().signed(),
            signed,
            None,
            &s.w.bob_id(),
        )
        .unwrap(),
    );
    assert!(matches!(
        record.proof.as_ref().unwrap().body(),
        Body::PaymentProof(_)
    ));
    let natural = period_natural(&s.request, january());
    write_payer_record(&mut s.phone, &natural, &record).await;
    s.w.clock.advance_ms(ORPHANED_MS);
    s.wallet.receive(None).await.unwrap();
    attempt
}

#[tokio::test]
async fn test_subscription_cancelled_beside_the_users_done_applies_both() {
    // The phone cancels between the wallet's read of the claim and the batch of the user's
    // `done`, which is conditioned on the request record: both records are read again, and
    // the `done` applies over the cancellation.
    let mut s = subscribed().await;
    let attempt = orphan_with_its_proof(&mut s).await;
    let key = obligation(&s.wallet, &s.request, january());
    let (cancel, phone) = cancels(s.phone, s.request);
    s.reads.after_read("/claims/", cancel);
    s.wallet
        .resolve_attempt(&key, attempt, Resolution::Done, UserConfirmed::new())
        .await
        .unwrap();
    assert!(phone.try_recv().is_ok());
    let settled = claim(&mut s.wallet, &s.request, january()).await.unwrap();
    assert_eq!(settled.status, ClaimStatus::Settled);
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled
    );
    assert!(may_be_paid(&s.wallet, &s.request).await.is_empty());
}

#[tokio::test]
async fn test_subscription_users_done_isnt_tried_again_over_a_claim_that_changed() {
    // The phone reports its payment failed between the wallet's read of the claim and the
    // batch of the user's `done`: the call is refused, and the claim keeps the owner's word.
    let mut s = subscribed().await;
    let attempt = orphan_with_its_proof(&mut s).await;
    let key = obligation(&s.wallet, &s.request, january());
    s.w.rail.settle(&attempt, false);
    let mut phone = s.phone;
    s.reads.after_read("/claims/", move || {
        aside(move || async move { phone.resume_payments().await.unwrap() });
    });
    let refused = s
        .wallet
        .resolve_attempt(&key, attempt, Resolution::Done, UserConfirmed::new())
        .await;
    assert!(refused.is_err());
    assert!(s.reads.fired());
    assert_eq!(
        outcome(&mut s.wallet, &s.request, january()).await,
        Outcome::Failed
    );
}

/// The wallet's user states January's orphaned attempt done. Between the read of the claim
/// and the batch, the phone cancels the subscription, whose record alone the conflict names,
/// and writes the claim: that attempt `unknown`, or an earlier one, `unknown` until then,
/// `done`. The claim isn't the one the user judged any more, so nothing is written on it.
async fn done_over_a_moved_claim(settled_by_another: bool) {
    let mut s = subscribed().await;
    let key = obligation(&s.phone, &s.request, january());
    let mut earlier = None;
    if settled_by_another {
        s.w.rail.next(Behaviour::Hang);
        let paid = By::Hand.pay(&mut s.phone, &s.request, january()).await;
        let attempt = paid.unwrap().attempt_id();
        s.w.clock.advance_ms(ORPHANED_MS);
        s.phone
            .resolve_attempt(&key, attempt, Resolution::Unknown, UserConfirmed::new())
            .await
            .unwrap();
        earlier = Some(attempt);
    }
    let attempt = orphan_with_its_proof(&mut s).await;
    let before = claim(&mut s.wallet, &s.request, january()).await.unwrap();
    let op = match earlier {
        Some(earlier) => {
            ClaimOp::done(key, before.step, earlier.to_bytes(), Basis::Owner, None).unwrap()
        }
        None => ClaimOp::unknown(key, before.step, attempt.to_bytes()),
    };
    let (cancel, phone) = cancels(s.phone, s.request);
    let (moved, back) = mpsc::channel();
    s.reads.after_read("/claims/", move || {
        cancel();
        let mut phone = phone.recv().unwrap();
        let phone = aside(move || async move {
            phone
                .app_mut()
                .write_claim(op, Vec::new(), ObligationDeadline::NotKnown)
                .await
                .unwrap();
            phone
        });
        assert!(moved.send(phone).is_ok());
    });
    let refused = s
        .wallet
        .resolve_attempt(&key, attempt, Resolution::Done, UserConfirmed::new())
        .await
        .unwrap_err();
    assert!(matches!(refused, PaykitError::Conflict(_)), "{refused:?}");
    let mut phone = back.try_recv().unwrap();
    let after = claim(&mut phone, &s.request, january()).await.unwrap();
    assert_eq!(after.step, before.step + 1);
    let left = after.attempt(&attempt.to_bytes()).unwrap().outcome;
    assert_ne!(left, Outcome::Done);
    assert_eq!(left == Outcome::Unknown, !settled_by_another);
}

#[tokio::test]
async fn test_subscription_users_done_isnt_tried_again_over_a_claim_another_wallet_moved() {
    for settled_by_another in [false, true] {
        Box::pin(done_over_a_moved_claim(settled_by_another)).await;
    }
}

#[tokio::test]
async fn test_subscription_cancelled_while_sends_to_the_payee_are_held() {
    // The user blocks the payee, then cancels with January's payment in flight: recorded
    // though its message waits, the cancellation drops nothing that may still be paid, and
    // tries again over a write of the phone's.
    let mut s = subscribed().await;
    s.w.rail.next(Behaviour::Hang);
    let attempt = By::Policy
        .pay(&mut s.wallet, &s.request, january())
        .await
        .unwrap()
        .attempt_id();
    s.wallet.block(&s.w.bob_id()).await.unwrap();
    s.phone.receive(None).await.unwrap();
    let mut record = request_record(&s.w, &s.phone, &s.request).await;
    record.manual_only = true;
    write_payer_record(&mut s.phone, &request_natural(&s.request), &record).await;
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    let record = request_record(&s.w, &s.wallet, &s.request).await;
    assert!(record.cancellation.is_some() && record.manual_only);
    assert_eq!(record.attempted_periods, [january().start_secs()]);
    assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
    s.shop.receive(None).await.unwrap();
    let sold = &s.shop.payee_activity().await.unwrap()[0];
    assert_eq!(sold.status, PayeeStatus::Accepted);
    s.w.rail.settle(&attempt, true);
    s.wallet.resume_payments().await.unwrap();
    assert_eq!(
        outcome(&mut s.wallet, &s.request, january()).await,
        Outcome::Done
    );
}

#[tokio::test]
async fn test_subscription_cancelled_before_a_provider_loss_stays_cancelled() {
    // The own Dispatch is lost after the cancellation: the record uploaded to the next one
    // still holds it and lists January, whose payment stayed in flight.
    let mut s = subscribed().await;
    s.w.rail.next(Behaviour::Hang);
    let attempt = By::Policy
        .pay(&mut s.wallet, &s.request, january())
        .await
        .unwrap()
        .attempt_id();
    s.wallet.cancel_request(&s.request, None).await.unwrap();
    s.w.clock.advance_ms(60_000);
    let _next = crate::provider_loss::declare_loss(&s.w);
    crate::provider_loss::follow_loss(&mut s.wallet).await;
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled
    );
    let record = request_record(&s.w, &s.wallet, &s.request).await;
    assert_eq!(record.attempted_periods, [january().start_secs()]);
    assert_eq!(may_be_paid(&s.wallet, &s.request).await, [january()]);
    for by in [By::Hand, By::Policy] {
        let refused = by
            .pay(&mut s.wallet, &s.request, january())
            .await
            .unwrap_err();
        assert_eq!(refusal(&refused), Refusal::Cancelled, "{by:?}");
    }
    assert_eq!(s.w.rail.pay_calls(&attempt), 1);
}

#[tokio::test]
async fn test_subscription_cancellation_kept_then_refused_is_made_again() {
    // The cancellation gets no answer, and the phone writes the request record before it goes
    // again: the batch is refused, and the next receive or resume cancels over the phone's
    // write, once, with nothing told to the user.
    for resumes in [false, true] {
        let mut s = subscribed().await;
        let writes = request_puts(&s.w, &s.wallet, &s.request).len();
        s.cancels_with_no_answer().await;
        // The user sees the subscription cancelled at once, with no message to name yet.
        let view = s.wallet.request(&s.request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Cancelled);
        assert_eq!((view.stopped_by, view.stop_reason), (None, None));
        s.phone_writes().await;
        if resumes {
            s.wallet.resume_payments().await.unwrap();
        } else {
            s.wallet.receive(None).await.unwrap();
        }
        s.is_cancelled(&s.wallet).await;
        s.wallet.receive(None).await.unwrap();
        s.wallet.resume_payments().await.unwrap();
        // The phone's write and the wallet's.
        assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 2);
        s.shop.receive(None).await.unwrap();
        let sold = &s.shop.payee_activity().await.unwrap()[0];
        assert_eq!(sold.status, PayeeStatus::Cancelled);
        assert_eq!(sold.stop_reason.as_deref(), Some(REASON));
    }
}

#[tokio::test]
async fn test_subscription_cancellation_kept_then_made_again_for_a_blocked_payee_holds_its_message()
{
    // The user blocks the payee before the refused cancellation is made again: it is
    // recorded all the same, and its message goes to the payee only after the unblock.
    let mut s = subscribed().await;
    s.cancels_with_no_answer().await;
    s.phone_writes().await;
    s.wallet.block(&s.w.bob_id()).await.unwrap();
    assert_eq!(unanswered(&s.wallet).await.len(), 1);
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled
    );
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
    s.shop.receive(None).await.unwrap();
    let sold = &s.shop.payee_activity().await.unwrap()[0];
    assert_eq!(sold.status, PayeeStatus::Accepted);
    s.wallet.unblock(&s.w.bob_id()).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    s.shop.receive(None).await.unwrap();
    let sold = &s.shop.payee_activity().await.unwrap()[0];
    assert_eq!(sold.status, PayeeStatus::Cancelled);
    assert_eq!(sold.stop_reason.as_deref(), Some(REASON));
}

#[tokio::test]
async fn test_subscription_cancellation_kept_refuses_every_payment_until_it_applies() {
    // No receive ran since the cancellation: whether the client still keeps its batch or it
    // was refused already, the wallet starts no payment, and the next receive cancels.
    for refused in [true, false] {
        let mut s = subscribed().await;
        s.cancels_with_no_answer().await;
        s.phone_writes().await;
        if refused {
            s.wallet.flush().await.unwrap();
        }
        s.refuses_every_payment().await;
        assert_eq!(unanswered(&s.wallet).await.len(), 1, "refused {refused}");
        s.wallet.receive(None).await.unwrap();
        s.is_cancelled(&s.wallet).await;
        s.refuses_every_payment().await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_kept_waits_while_it_cant_be_delivered() {
    // The kept batch still doesn't reach the Dispatch at the next receive: it is the one that
    // goes later, no other is made beside it, and nothing is paid meanwhile.
    let mut s = subscribed().await;
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    s.cancels_with_no_answer().await;
    let kept = unanswered(&s.wallet).await;
    s.unreachable();
    let _ = s.wallet.receive(None).await;
    assert_eq!(unanswered(&s.wallet).await, kept);
    s.refuses_every_payment().await;
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
    assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 1);
}

#[tokio::test]
async fn test_subscription_cancellation_kept_again_waits_for_its_new_batch() {
    // The first batch was refused, and the next try gets no answer either: the wallet waits
    // for the new batch, which applies once.
    let mut s = subscribed().await;
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    s.cancels_with_no_answer().await;
    let (first, batch) = (unanswered(&s.wallet).await, batch_of(&s.wallet).await);
    s.phone_writes().await;
    s.wallet.flush().await.unwrap();
    s.unreachable();
    let _ = s.wallet.receive(None).await;
    let next = batch_of(&s.wallet).await;
    assert!(next.is_some() && next != batch);
    assert_eq!(unanswered(&s.wallet).await, first);
    s.refuses_every_payment().await;
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
    // The phone's write and the wallet's.
    assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 2);
}

#[tokio::test]
async fn test_subscription_cancellation_applied_without_its_answer_is_made_once() {
    // The batch applied and only its answer was lost: nothing is written again, and the
    // wallet's own attempt that waits before its handoff ends `failed` at the next resume.
    let mut s = subscribed().await;
    let attempt = waits_before_its_handoff(&mut s.wallet, &s.request).await;
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    s.w.alice.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let lost = s.wallet.cancel_request(&s.request, None).await.unwrap_err();
    assert!(lost.kept_batch().is_some(), "{lost:?}");
    assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 1);
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
    s.wallet.resume_payments().await.unwrap();
    assert_eq!(
        outcome(&mut s.wallet, &s.request, january()).await,
        Outcome::Failed
    );
    assert_eq!(s.w.rail.pay_calls(&attempt), 0);
    assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 1);
}

#[tokio::test]
async fn test_subscription_cancellation_kept_ends_with_another_own_apps() {
    // The phone cancelled the subscription meanwhile: the wallet's own is over, unsaid.
    let mut s = subscribed().await;
    let writes = request_puts(&s.w, &s.wallet, &s.request).len();
    s.cancels_with_no_answer().await;
    s.phone.cancel_request(&s.request, None).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
    // The phone's write alone.
    assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes + 1);
}

#[tokio::test]
async fn test_subscription_cancellation_kept_before_an_answer_refuses_one() {
    // A subscription not accepted yet: its kept cancellation refuses the user's acceptance and
    // rejection, and the phone's rejection ends it.
    let mut s = subscribed().await;
    s.request = request_from(&mut s.shop, s.w.alice_id(), monthly()).await;
    s.wallet.receive(None).await.unwrap();
    s.phone.receive(None).await.unwrap();
    s.cancels_with_no_answer().await;
    assert_eq!(
        status(&s.wallet, &s.request).await,
        RequestStatus::Cancelled
    );
    let accepted = s.wallet.accept_subscription(&s.request).await;
    assert_eq!(refusal(&accepted.unwrap_err()), Refusal::Cancelled);
    let rejected = s.wallet.reject_request(&s.request, None).await;
    assert_eq!(refusal(&rejected.unwrap_err()), Refusal::Cancelled);
    s.phone.reject_request(&s.request, None).await.unwrap();
    s.wallet.receive(None).await.unwrap();
    assert_eq!(status(&s.wallet, &s.request).await, RequestStatus::Rejected);
    assert!(unanswered(&s.wallet).await.is_empty());
    assert!(s.wallet.notices().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_subscription_cancellation_kept_ends_a_staged_attempt_before_its_handoff() {
    // The host funds January's waiting attempt after its user cancelled, whether or not the
    // cancellation's batch was refused by then: the method is never called.
    for refused in [true, false] {
        let mut s = subscribed().await;
        let attempt = waits_before_its_handoff(&mut s.wallet, &s.request).await;
        s.phone.receive(None).await.unwrap();
        s.cancels_with_no_answer().await;
        s.phone_writes().await;
        if refused {
            s.wallet.flush().await.unwrap();
        }
        let funded = s.wallet.fund_staged_attempt(attempt).await;
        assert!(
            !matches!(funded, Ok(PayOutcome::Paid { .. })),
            "refused {refused}: {funded:?}"
        );
        s.wallet.resume_payments().await.unwrap();
        assert_eq!(s.w.rail.pay_calls(&attempt), 0);
        assert_eq!(
            outcome(&mut s.wallet, &s.request, january()).await,
            Outcome::Failed
        );
        s.is_cancelled(&s.wallet).await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_kept_waits_for_a_record_the_app_doesnt_hold() {
    // After a restore the request record doesn't read, or isn't there: the cancellation stays
    // through every run, no write of it is tried and nothing is paid, and it goes once the
    // record is back.
    for absent in [false, true] {
        let mut s = subscribed().await;
        s.cancels_with_no_answer().await;
        let record = request_record(&s.w, &s.phone, &s.request).await;
        let natural = request_natural(&s.request);
        let target = natural_target(&natural);
        let backup = s.wallet.backup().await.unwrap();
        if absent {
            let key = s.wallet.app().record_key(&target).unwrap();
            s.w.alice.dispatch().drop_record(&key).unwrap();
        } else {
            writes_value(&mut s.phone, &target, br#"{"v":99}"#).await;
        }
        s.wallet = restored_to_pay(&s.w, &backup).await;
        let writes = request_puts(&s.w, &s.wallet, &s.request).len();
        for _ in 0..2 {
            s.wallet.receive(None).await.unwrap();
            s.wallet.resume_payments().await.unwrap();
            assert_eq!(unanswered(&s.wallet).await.len(), 1, "absent {absent}");
            assert_eq!(request_puts(&s.w, &s.wallet, &s.request).len(), writes);
            let refused = By::Hand
                .pay(&mut s.wallet, &s.request, january())
                .await
                .unwrap_err();
            assert!(refused.refusal().is_some(), "{refused:?}");
        }
        let writer = if absent { &mut s.wallet } else { &mut s.phone };
        write_payer_record(writer, &natural, &record).await;
        s.wallet.receive(None).await.unwrap();
        s.is_cancelled(&s.wallet).await;
        s.refuses_every_payment().await;
    }
}

#[tokio::test]
async fn test_subscription_cancellation_kept_goes_from_a_restored_backup() {
    // The backup holds the cancellation and not its batch: the restored wallet judges it by
    // the request record, which the phone wrote or cancelled meanwhile.
    for phone_cancels in [false, true] {
        let mut s = subscribed().await;
        let writes = request_puts(&s.w, &s.wallet, &s.request).len();
        s.cancels_with_no_answer().await;
        let backup = s.wallet.backup().await.unwrap();
        if phone_cancels {
            s.phone.cancel_request(&s.request, None).await.unwrap();
        } else {
            s.phone_writes().await;
        }
        s.wallet = restored_to_pay(&s.w, &backup).await;
        s.is_cancelled(&s.wallet).await;
        s.refuses_every_payment().await;
        // The phone's write, and the wallet's unless the phone cancelled.
        assert_eq!(
            request_puts(&s.w, &s.wallet, &s.request).len(),
            writes + 1 + usize::from(!phone_cancels)
        );
    }
}

#[tokio::test]
async fn test_subscription_cancellation_kept_survives_an_older_in_place_restore() {
    // The backup is older than the cancellation, whose batch the restore leaves out: the
    // installation's own entry stays, and the next receive cancels.
    let mut s = subscribed().await;
    let backup = s.wallet.backup().await.unwrap();
    s.cancels_with_no_answer().await;
    let kept = unanswered(&s.wallet).await;
    drop(s.wallet);
    s.wallet = Box::pin(Paykit::restore(
        s.w.env(&s.w.alice, s.stages.clone()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&s.w.rail) as Arc<dyn Rail>,
        s.w.timer(),
    ))
    .await
    .unwrap();
    assert_eq!(unanswered(&s.wallet).await, kept);
    s.wallet.receive(None).await.unwrap();
    s.is_cancelled(&s.wallet).await;
    s.wallet.reconcile().await.unwrap();
    s.wallet.finish_restore().await.unwrap();
    s.refuses_every_payment().await;
}

#[tokio::test]
async fn test_one_time_cancellation_kept_then_refused_leaves_the_request_open() {
    // A one-time request's cancellation keeps nothing of its own: refused later, the request
    // is open as before, and the user may pay it.
    let mut s = subscribed().await;
    let one_time = draft("1", s.w.clock.now_ms());
    s.request = request_from(&mut s.shop, s.w.alice_id(), one_time).await;
    s.wallet.receive(None).await.unwrap();
    s.phone.receive(None).await.unwrap();
    s.unreachable();
    let kept = s.wallet.cancel_request(&s.request, None).await.unwrap_err();
    assert!(kept.kept_batch().is_some(), "{kept:?}");
    assert!(unanswered(&s.wallet).await.is_empty());
    assert_eq!(status(&s.wallet, &s.request).await, RequestStatus::Open);
    s.phone_writes().await;
    s.wallet.receive(None).await.unwrap();
    s.wallet.resume_payments().await.unwrap();
    assert_eq!(status(&s.wallet, &s.request).await, RequestStatus::Open);
    let record = request_record(&s.w, &s.wallet, &s.request).await;
    assert!(record.cancellation.is_none());
    let paid = Box::pin(s.wallet.pay_request(&s.request, PayOptions::default()))
        .await
        .outcome;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}
