//! Payments of the SDK's own wallet, with a payment method that answers late, at the Dispatch
//! client's scripted Dispatch.

use super::*;
use crate::flights::IN_FLIGHT_MS;
use crate::test_world::World as Requested;
use crate::testing::refused;
use paykit_sdk::{AppEnv, PayOptions, PaykitConfig, RequestStatus};
use std::sync::atomic::Ordering;

/// A wallet with a request to pay, and its payment method.
pub(super) struct Payer {
    pub(super) host: TestHost,
    pub(super) world: Requested,
    pub(super) app: AppId,
    pub(super) driver: Driver,
}

impl Payer {
    pub(super) async fn new() -> Self {
        Self::at(TestHost::default()).await
    }

    async fn at(host: TestHost) -> Self {
        let rail = host.rail();
        let timer = Arc::new(host.runtime.clone());
        let (world, wallet) = Requested::new(Arc::clone(&rail) as Arc<_>, timer).await;
        Self {
            host,
            world,
            app: wallet.app_id(),
            driver: Driver::start(wallet, rail),
        }
    }

    /// Load the wallet again from its store, in the same worker.
    async fn reopen(&mut self) {
        self.reopen_on(self.world.env()).await;
    }

    /// As [`Self::reopen`], on `env`.
    pub(super) async fn reopen_on(&mut self, env: AppEnv) {
        self.driver.close().await.unwrap();
        let rail = self.host.rail();
        let loaded = Paykit::load(
            env,
            PaykitConfig::default(),
            self.app,
            Arc::clone(&rail) as Arc<_>,
            Arc::new(self.host.runtime.clone()),
        );
        self.driver = Driver::start(Box::pin(loaded).await.unwrap(), rail);
    }

    /// Start to pay the request.
    pub(super) async fn pay(&self) -> Paying {
        let request = self.world.request;
        let call = self.driver.pay(move |wallet| {
            Box::pin(async move {
                let paid = wallet.pay_request(&request, PayOptions::default()).await;
                Ok(paid.into())
            })
        });
        let call = tokio::spawn(call);
        self.host.runtime.settled().await;
        call
    }

    /// The payment, which the wallet stopped waiting for.
    async fn left_paying(&self) -> AttemptId {
        let call = self.pay().await;
        self.host.runtime.pass(PAY_LIMIT_MS).await;
        match told(call).await {
            PayOutcome::Pending { attempt_id, .. } => attempt_id,
            other => panic!("{other:?}"),
        }
    }

    async fn resume(&self) {
        let call = self.driver.call(|wallet| Wallet::resume_payments(wallet));
        call.await.unwrap();
    }

    pub(super) async fn status(&self) -> RequestStatus {
        let request = self.world.request;
        let call = self
            .driver
            .read(move |wallet| Box::pin(async move { Ok(wallet.request(&request).await?) }));
        call.await.unwrap().status
    }

    async fn journaled(&self, attempt: AttemptId) -> Option<Entry> {
        let call = self.driver.read(move |wallet| wallet.journaled(attempt));
        call.await.unwrap()
    }
}

#[tokio::test]
async fn test_driver_payment_answered_in_time_is_paid() {
    let p = Payer::new().await;
    let call = p.pay().await;
    p.host.answer(Ok(paid())).await;
    let outcome = told(call).await;
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(p.status().await, RequestStatus::Paid);
}

#[tokio::test]
async fn test_driver_payment_that_gave_way_is_made_once_and_told_paid() {
    let p = Payer::new().await;
    let call = p.pay().await;
    // No time passes here. Neither a resume nor another payment of the request pays again.
    assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
    p.resume().await;
    let again = p.pay().await.await.unwrap().unwrap().outcome;
    assert!(!matches!(again, Ok(PayOutcome::Paid { .. })), "{again:?}");
    assert!(!call.is_finished());
    p.host.answer(Ok(paid())).await;
    let outcome = told(call).await;
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(p.status().await, RequestStatus::Paid);
    assert_eq!(p.host.method.paid_for(), [attempt_id]);
    assert_eq!(p.host.flights.late_of(&p.app), []);
}

#[tokio::test]
async fn test_driver_payment_made_but_not_recorded_yet_is_told_paid_unreported() {
    let p = Payer::new().await;
    let call = p.pay().await;
    assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
    // The store takes no write as the wallet records the answer.
    p.world.store.fail_put_once(b"");
    p.host.answer(Ok(paid())).await;
    let [attempt] = p.host.method.paid_for()[..] else {
        panic!("one handoff");
    };
    assert_eq!(told(call).await, PayOutcome::paid_unreported(attempt));
    assert_eq!(p.journaled(attempt).await, Some(OPEN));
    p.host.runtime.pass(SETTLE_RETRY_MS).await;
    assert_eq!(p.journaled(attempt).await, Some(PAID));
    assert_eq!(p.host.method.paid_for(), [attempt]);
}

#[tokio::test]
async fn test_driver_payment_that_gave_way_and_was_not_made_is_never_told_paid() {
    let being_paid = RequestStatus::BeingPaidHere;
    for (answer, history, pending, status) in [
        (Ok(RailOutcome::Failed), None, false, RequestStatus::Open),
        (Err(refused()), None, false, RequestStatus::Open),
        (
            Ok(RailOutcome::Pending),
            Some(RailOutcome::Pending),
            true,
            being_paid,
        ),
    ] {
        let p = Payer::new().await;
        *p.host.method.history.lock().unwrap() = history;
        let call = p.pay().await;
        assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
        p.host.answer(answer).await;
        let outcome = told(call).await;
        let as_expected = match &outcome {
            PayOutcome::Pending { .. } => pending,
            PayOutcome::Failed { .. } => !pending,
            _ => false,
        };
        assert!(as_expected, "{outcome:?}");
        assert_eq!(p.status().await, status);
    }
}

#[tokio::test]
async fn test_driver_payment_still_running_is_made_once_and_recorded_late() {
    let p = Payer::new().await;
    let attempt = p.left_paying().await;
    assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
    // The history has nothing of the payment, first while the call counts as in flight, then
    // after. Neither a resume nor another payment of the request pays again meanwhile.
    for ms in [0, IN_FLIGHT_MS] {
        p.host.runtime.pass(ms).await;
        p.resume().await;
        let again = p.pay().await;
        assert!(again.is_finished(), "no `pay` is waited for");
        let again = again.await.unwrap().unwrap().outcome;
        assert!(!matches!(again, Ok(PayOutcome::Paid { .. })), "{again:?}");
        assert_eq!(p.host.method.paid_for(), [attempt]);
        assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
    }
    p.host.answer(Ok(paid())).await;
    assert_eq!(p.journaled(attempt).await, Some(PAID));
    assert_eq!(p.status().await, RequestStatus::Paid);
    assert_eq!(p.host.flights.late_of(&p.app), []);
    assert_eq!(p.host.method.paid_for(), [attempt]);
}

#[tokio::test]
async fn test_driver_payment_refused_late_can_be_made_again() {
    let p = Payer::new().await;
    let attempt = p.left_paying().await;
    p.host.answer(Err(refused())).await;
    assert_eq!(p.status().await, RequestStatus::Open);
    let again = p.pay().await;
    p.host.answer(Ok(paid())).await;
    let again = told(again).await;
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
    let paid_for = p.host.method.paid_for();
    assert_eq!(paid_for.len(), 2);
    assert_ne!(paid_for[1], attempt);
}

#[tokio::test]
async fn test_driver_payment_refused_late_is_over_whichever_call_made_it() {
    let p = Payer::new().await;
    let request = p.world.request;
    let call = p.driver.call(move |wallet| {
        Box::pin(async move {
            let paid = wallet.pay_request(&request, PayOptions::default()).await;
            Ok(paid.outcome?)
        })
    });
    let call = tokio::spawn(call);
    p.host.runtime.pass(PAY_LIMIT_MS).await;
    let outcome = call.await.unwrap().unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    // The refusal of a first handoff is the method's own word, so its history isn't asked.
    *p.host.method.history.lock().unwrap() = Some(RailOutcome::Pending);
    p.host.answer(Err(refused())).await;
    assert_eq!(p.status().await, RequestStatus::Open);
    assert_eq!(p.host.method.lookups.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_driver_payment_repeated_and_refused_late_stays_open() {
    // The history forgets at once, so a resume hands the attempt off again.
    let p = Payer::at(TestHost {
        history_retention_ms: Some(0),
        ..TestHost::default()
    })
    .await;
    let attempt = p.left_paying().await;
    let lost = RailError::Unavailable("the answer was lost".into());
    p.host.answer(Err(lost)).await;
    assert_eq!(p.host.method.paid_for(), [attempt, attempt]);
    p.host.runtime.pass(PAY_LIMIT_MS).await;
    p.host.answer(Err(refused())).await;
    // The refusal says nothing of the first handoff, which may have paid (Paykit spec 7.2).
    assert_eq!(p.host.flights.late_of(&p.app), []);
    assert_eq!(p.journaled(attempt).await, Some(OPEN));
    assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
}

#[tokio::test]
async fn test_driver_settle_that_gave_way_leaves_no_wait_and_its_late_answer_is_recorded() {
    // The history forgets at once, so the settle hands the attempt off again.
    let p = Payer::at(TestHost {
        history_retention_ms: Some(0),
        ..TestHost::default()
    })
    .await;
    let attempt = p.left_paying().await;
    let lost = RailError::Unavailable("the answer was lost".into());
    p.host.answer(Err(lost)).await;
    assert_eq!(p.host.method.paid_for(), [attempt, attempt]);
    // No time passes here. The settle gives way to this call.
    assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
    let rail = &p.driver.shared.rail;
    assert!(rail.handoff_running(attempt));
    assert!(rail.left_paying().is_none());
    p.host.answer(Ok(paid())).await;
    assert_eq!(p.journaled(attempt).await, Some(PAID));
    assert_eq!(p.host.method.paid_for(), [attempt, attempt]);
}

#[tokio::test]
async fn test_driver_payment_left_by_a_closed_wallet_is_recorded_once_it_is_open() {
    let mut p = Payer::new().await;
    let call = p.pay().await;
    // Closing waits for no answer of the method.
    p.reopen().await;
    let outcome = told(call).await;
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    p.driver.receive().await.unwrap();
    p.resume().await;
    let attempt = p.host.method.paid_for()[0];
    assert_eq!(p.journaled(attempt).await, Some(OPEN));
    p.host.answer(Ok(paid())).await;
    assert_eq!(p.journaled(attempt).await, Some(PAID));
    assert_eq!(p.host.method.paid_for(), [attempt]);
}

#[tokio::test]
async fn test_driver_close_ends_a_resume_that_looks_a_payment_up() {
    let mut p = Payer::new().await;
    let attempt = p.left_paying().await;
    p.host.runtime.pass(IN_FLIGHT_MS).await;
    let (_never, gate) = oneshot::channel();
    *p.host.method.lookup_gate.lock().unwrap() = Some(gate);
    let resume = p.driver.call(|wallet| Wallet::resume_payments(wallet));
    let resume = tokio::spawn(resume);
    p.host.runtime.settled().await;
    assert_eq!(p.host.method.lookups.load(Ordering::SeqCst), 1);
    assert!(!resume.is_finished());
    // No time passes here. A lookup without an answer isn't one that there is no such payment.
    p.reopen().await;
    resume.await.unwrap().unwrap();
    assert_eq!(p.journaled(attempt).await, Some(OPEN));
    assert_eq!(p.host.method.paid_for(), [attempt]);
}
