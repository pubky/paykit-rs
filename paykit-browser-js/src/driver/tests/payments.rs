//! Payments of the SDK's own wallet, with a payment method that answers late, at the Dispatch
//! client's scripted Dispatch.

use super::*;
use crate::flights::IN_FLIGHT_MS;
use crate::test_world::World as Requested;
use paykit_sdk::{PayOptions, PayOutcome, PaykitConfig, RequestStatus};

/// A wallet with a request to pay, and its payment method.
struct Payer {
    method: Arc<TestMethod>,
    runtime: TestRuntime,
    flights: Flights,
    world: Requested,
    app: AppId,
    driver: Driver,
}

impl Payer {
    async fn new() -> Self {
        let (method, runtime) = (Arc::new(TestMethod::default()), TestRuntime::default());
        let flights = Flights::default();
        let rail = Arc::new(rail(&method, &runtime, &flights));
        let timer = Arc::new(runtime.clone());
        let (world, wallet) = Requested::new(Arc::clone(&rail) as Arc<_>, timer).await;
        Self {
            method,
            runtime,
            flights,
            world,
            app: wallet.app_id(),
            driver: Driver::start(wallet, rail),
        }
    }

    /// Load the wallet again from its store, in the same worker.
    async fn reopen(&mut self) {
        self.driver.close().await.unwrap();
        let rail = Arc::new(rail(&self.method, &self.runtime, &self.flights));
        let loaded = Paykit::load(
            self.world.env(),
            PaykitConfig::default(),
            self.app,
            Arc::clone(&rail) as Arc<_>,
            Arc::new(self.runtime.clone()),
        );
        self.driver = Driver::start(Box::pin(loaded).await.unwrap(), rail);
    }

    /// Start to pay the request.
    async fn pay(&self) -> JoinHandle<Result<PayOutcome, WalletError>> {
        let request = self.world.request;
        let call = self.driver.pay(move |wallet| {
            Box::pin(async move {
                let paid = wallet.pay_request(&request, PayOptions::default()).await;
                Ok(paid.outcome?)
            })
        });
        let call = tokio::spawn(call);
        self.runtime.settled().await;
        call
    }

    /// The payment, which the wallet stopped waiting for.
    async fn left_paying(&self) -> AttemptId {
        let call = self.pay().await;
        self.runtime.pass(PAY_LIMIT_MS).await;
        match call.await.unwrap().unwrap() {
            PayOutcome::Pending { attempt_id, .. } => attempt_id,
            other => panic!("{other:?}"),
        }
    }

    async fn answer(&self, answer: Answer) {
        self.method.answer(answer);
        self.runtime.settled().await;
    }

    async fn resume(&self) {
        let call = self.driver.call(|wallet| Wallet::resume_payments(wallet));
        call.await.unwrap();
    }

    async fn status(&self) -> RequestStatus {
        let request = self.world.request;
        let call = self
            .driver
            .call(move |wallet| Box::pin(async move { Ok(wallet.request(&request).await?) }));
        call.await.unwrap().status
    }

    async fn journaled(&self, attempt: AttemptId) -> Option<Entry> {
        let call = self.driver.call(move |wallet| wallet.journaled(attempt));
        call.await.unwrap()
    }
}

#[tokio::test]
async fn test_driver_payment_answered_in_time_is_paid() {
    let p = Payer::new().await;
    let call = p.pay().await;
    p.answer(Ok(paid())).await;
    let outcome = call.await.unwrap().unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    assert_eq!(p.status().await, RequestStatus::Paid);
}

#[tokio::test]
async fn test_driver_payment_still_running_is_made_once_and_recorded_late() {
    let p = Payer::new().await;
    let attempt = p.left_paying().await;
    assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
    // The history has nothing of the payment, first while the call counts as in flight, then
    // after. Neither a resume nor another payment of the request pays again meanwhile.
    for ms in [0, IN_FLIGHT_MS] {
        p.runtime.pass(ms).await;
        p.resume().await;
        let again = p.pay().await;
        assert!(again.is_finished(), "no `pay` is waited for");
        let again = again.await.unwrap();
        assert!(!matches!(again, Ok(PayOutcome::Paid { .. })), "{again:?}");
        assert_eq!(p.method.paid_for(), [attempt]);
        assert_eq!(p.status().await, RequestStatus::BeingPaidHere);
    }
    p.answer(Ok(paid())).await;
    assert_eq!(p.journaled(attempt).await, Some(PAID));
    assert_eq!(p.status().await, RequestStatus::Paid);
    assert_eq!(p.flights.late_of(&p.app), []);
    assert_eq!(p.method.paid_for(), [attempt]);
}

#[tokio::test]
async fn test_driver_payment_refused_late_can_be_made_again() {
    let p = Payer::new().await;
    let attempt = p.left_paying().await;
    p.answer(Err(RailError::Refused("not sent".into()))).await;
    assert_eq!(p.status().await, RequestStatus::Open);
    let again = p.pay().await;
    p.answer(Ok(paid())).await;
    let again = again.await.unwrap().unwrap();
    assert!(matches!(again, PayOutcome::Paid { .. }), "{again:?}");
    let paid_for = p.method.paid_for();
    assert_eq!(paid_for.len(), 2);
    assert_ne!(paid_for[1], attempt);
}

#[tokio::test]
async fn test_driver_payment_left_by_a_closed_wallet_is_recorded_once_it_is_open() {
    let mut p = Payer::new().await;
    let call = p.pay().await;
    // Closing waits for no answer of the method.
    p.reopen().await;
    let outcome = call.await.unwrap().unwrap();
    assert!(matches!(outcome, PayOutcome::Pending { .. }), "{outcome:?}");
    p.driver.receive().await.unwrap();
    p.resume().await;
    let attempt = p.method.paid_for()[0];
    assert_eq!(p.journaled(attempt).await, Some(OPEN));
    p.answer(Ok(paid())).await;
    assert_eq!(p.journaled(attempt).await, Some(PAID));
    assert_eq!(p.method.paid_for(), [attempt]);
}
