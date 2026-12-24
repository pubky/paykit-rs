//! The user's rejection, or cancellation of a one-time request, whose batch got no answer:
//! until the request record settles it, the app pays and accepts nothing automatically on the
//! request, and what the user does by hand goes (Paykit spec 8.1, "Rejecting and cancelling").

use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_sdk::{
    AppScopes, HeldForUserReason, MessageDelivery, PayOptions, PayOutcome, Paykit, PaykitBackup,
    PaykitError, Rail, Refusal, RequestRef, RequestStatus, SentMessage, Stage,
};
use pubky_dispatch_client::app::AppError;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::Fault;

use crate::allowance_executor::first_grant_on;
use crate::common::{
    day_window, draft, request_from, store, FailingRecordReads, FinishRestore, World,
};
use crate::period_payments::{
    january, monthly, natural_target, request_record, write_payer_record,
};

/// Alice's wallet with an Allowance bob's shop accepted, her phone, and a request of bob's
/// that both hold.
struct Setup {
    w: World,
    store: Arc<FailingRecordReads>,
    wallet: Paykit,
    phone: Paykit,
    shop: Paykit,
    request: RequestRef,
    allowance: [u8; 32],
}

/// What the user answers.
#[derive(Clone, Copy, Debug)]
enum Stop {
    Rejection,
    Cancellation,
}

impl Stop {
    const BOTH: [Self; 2] = [Self::Rejection, Self::Cancellation];

    async fn send(self, s: &mut Setup) -> paykit_sdk::Result<String> {
        match self {
            Self::Rejection => Box::pin(s.wallet.reject_request(&s.request, None)).await,
            Self::Cancellation => Box::pin(s.wallet.cancel_request(&s.request, None)).await,
        }
    }

    /// The answer's batch gets no answer, and the client keeps it.
    async fn kept(self, s: &mut Setup) {
        self.kept_after(s, 0).await;
    }

    /// The same, `earlier` batches the client keeps going through first.
    async fn kept_after(self, s: &mut Setup, earlier: usize) {
        s.unanswered(earlier);
        let error = self.send(s).await.unwrap_err();
        assert!(error.kept_batch().is_some(), "{self:?}: {error:?}");
    }

    fn status(self) -> RequestStatus {
        match self {
            Self::Rejection => RequestStatus::Rejected,
            Self::Cancellation => RequestStatus::Cancelled,
        }
    }
}

impl Setup {
    /// With a one-time request.
    async fn new() -> Self {
        Self::with(false).await
    }

    async fn with(recurring: bool) -> Self {
        let store = Arc::new(FailingRecordReads::default());
        let granted = Box::pin(first_grant_on(store.clone(), day_window())).await;
        let (w, mut wallet, mut shop, allowance) = granted;
        w.rail.set_history_payer(wallet.identity());
        let scopes = AppScopes::new().pay().build().unwrap();
        let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
        let asked = if recurring {
            monthly()
        } else {
            draft("5", w.clock.now_ms())
        };
        let request = Box::pin(request_from(&mut shop, w.alice_id(), asked)).await;
        Box::pin(wallet.receive(None)).await.unwrap();
        Box::pin(phone.receive(None)).await.unwrap();
        Self {
            w,
            store,
            wallet,
            phone,
            shop,
            request,
            allowance,
        }
    }

    /// The batch to alice's Dispatch after the next `after` is taken, not applied and never
    /// answered.
    fn unanswered(&self, after: usize) {
        self.w.alice.dispatch().fail_next(Fault::Unanswered {
            path: "/ops".into(),
            after,
        });
    }

    /// The phone writes the request record again, its value the same: a batch kept before is
    /// refused, and nothing the record holds refuses a payment.
    async fn phone_writes(&mut self) {
        let record = request_record(&self.w, &self.phone, &self.request).await;
        let natural = natural_key::request_record(&self.request.payee, &self.request.request_hash);
        write_payer_record(&mut self.phone, &natural, &record).await;
    }

    async fn receive(&mut self) {
        Box::pin(self.wallet.receive(None)).await.unwrap();
    }

    /// The wallet, loaded again from its store.
    async fn reload(self) -> Self {
        let app_id = self.wallet.app_id();
        drop(self.wallet);
        let (store, clock) = (self.store.clone(), Arc::clone(&self.w.clock));
        let load = self
            .w
            .load_with(&self.w.alice, store, app_id, clock, day_window());
        let wallet = Box::pin(load).await;
        Self { wallet, ..self }
    }

    /// The wallet, restored from `backup` over its own store or into a fresh one.
    async fn restore(self, in_place: bool, backup: &PaykitBackup) -> Self {
        drop(self.wallet);
        let store: Arc<dyn StateStore> = if in_place {
            self.store.clone()
        } else {
            store()
        };
        let wallet = Box::pin(Paykit::restore(
            self.w.env(&self.w.alice, store),
            day_window(),
            backup,
            Arc::clone(&self.w.rail) as Arc<dyn Rail>,
            self.w.timer(),
        ))
        .await
        .unwrap();
        Self { wallet, ..self }
    }

    async fn pay_automatically(&mut self) -> paykit_sdk::Result<PayOutcome> {
        let paid = self
            .wallet
            .pay_under_allowance(&self.request, &self.allowance);
        Box::pin(paid).await.outcome
    }

    async fn accept_automatically(&mut self) -> paykit_sdk::Result<SentMessage> {
        let accepted = self
            .wallet
            .accept_subscription_under_allowance(&self.request, &self.allowance);
        Box::pin(accepted).await
    }

    async fn pay_by_hand(&mut self) -> paykit_sdk::Result<PayOutcome> {
        let paid = self
            .wallet
            .pay_request(&self.request, PayOptions::default());
        Box::pin(paid).await.outcome
    }

    /// How many answers the wallet keeps that no record settled.
    async fn kept_answers(&self) -> usize {
        let kept = self.wallet.app().protocol_scan("paykit", b"us/").await;
        kept.unwrap().len()
    }

    /// The request is open for the user, no automatic payment of it goes, and none went.
    async fn only_by_hand(&mut self, case: &str) {
        let error = self.pay_automatically().await.unwrap_err();
        assert!(left_to_the_user(&error), "{case}: {error:?}");
        assert!(self.w.rail.all_pay_calls().is_empty(), "{case}");
        let view = self.wallet.request(&self.request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Open, "{case}");
        assert!(view.manual_only, "{case}");
        assert_eq!(self.kept_answers().await, 1, "{case}");
    }
}

/// Whether `error` leaves the request to the user, no automatic payment going.
fn left_to_the_user(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::HeldForUser(HeldForUserReason::HeldFromAutomatic))
    )
}

#[tokio::test]
async fn test_answer_refused_after_it_was_kept_holds_automatic_payment() {
    for stop in Stop::BOTH {
        for reads in [false, true] {
            for reload in [false, true] {
                let case = format!("{stop:?}, reads: {reads}, reload: {reload}");
                let mut s = Setup::new().await;
                stop.kept(&mut s).await;
                s.phone_writes().await;
                if reads {
                    s.receive().await;
                } else {
                    s.wallet.flush().await.unwrap();
                }
                if reload {
                    s = s.reload().await;
                }
                for _ in 0..2 {
                    s.only_by_hand(&case).await;
                }
            }
        }
    }
}

#[tokio::test]
async fn test_answer_kept_holds_automatic_payment_until_it_is_recorded() {
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        stop.kept(&mut s).await;
        s.only_by_hand(&case).await;
        s.receive().await;
        let view = s.wallet.request(&s.request).await.unwrap();
        assert_eq!(view.status, stop.status(), "{case}");
        assert_eq!(s.kept_answers().await, 0, "{case}");
        assert!(s.pay_automatically().await.is_err(), "{case}");
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn test_answer_refused_leaves_the_request_to_the_user() {
    // The user pays it after all, or answers again: either one, recorded, settles the answer.
    for stop in Stop::BOTH {
        for pays in [true, false] {
            let case = format!("{stop:?}, pays: {pays}");
            let mut s = Setup::new().await;
            stop.kept(&mut s).await;
            s.phone_writes().await;
            s.receive().await;
            s.only_by_hand(&case).await;
            let settled = if pays {
                let paid = s.pay_by_hand().await.unwrap();
                assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
                RequestStatus::Paid
            } else {
                stop.send(&mut s).await.unwrap();
                stop.status()
            };
            s.receive().await;
            assert_eq!(s.kept_answers().await, 0, "{case}");
            let view = s.wallet.request(&s.request).await.unwrap();
            assert_eq!(view.status, settled, "{case}");
            assert_eq!(s.w.rail.all_executions().len(), usize::from(pays), "{case}");
        }
    }
}

#[tokio::test]
async fn test_answer_refused_over_an_automatic_attempt_stops_its_handoff() {
    // The attempt's batch gets no answer. The user's call sends it again first, and it
    // applies; the answer's own batch then gets no answer, and is refused over the claim.
    for stop in Stop::BOTH {
        let mut s = Setup::new().await;
        s.unanswered(0);
        let kept = s.pay_automatically().await;
        stop.kept_after(&mut s, 1).await;
        assert!(s.w.rail.all_pay_calls().is_empty(), "{stop:?}: {kept:?}");
        for _ in 0..2 {
            Box::pin(s.wallet.resume_payments()).await.unwrap();
            assert!(s.w.rail.all_pay_calls().is_empty(), "{stop:?}: {kept:?}");
        }
        let payments = s.wallet.payments().await.unwrap();
        assert!(
            payments.iter().all(|paid| paid.stage == Stage::Finished),
            "{stop:?}: {payments:?}"
        );
        s.only_by_hand(&format!("{stop:?}")).await;
    }
}

#[tokio::test]
async fn test_answer_refused_at_once_over_an_automatic_attempt_is_kept() {
    // The attempt's batch gets no answer, and applies as the user's call sends it again: the
    // answer's own batch is refused over the claim before the call ends.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        s.unanswered(0);
        let kept = s.pay_automatically().await.unwrap_err();
        assert!(kept.kept_batch().is_some(), "{case}: {kept:?}");
        let error = stop.send(&mut s).await.unwrap_err();
        assert!(error.kept_batch().is_none(), "{case}: {error:?}");
        assert!(
            matches!(error.refusal(), Some(Refusal::PaymentInProgress)),
            "{case}: {error:?}"
        );
        assert_eq!(s.kept_answers().await, 1, "{case}");
        for _ in 0..2 {
            Box::pin(s.wallet.resume_payments()).await.unwrap();
            assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
        }
        let payments = s.wallet.payments().await.unwrap();
        assert!(
            !payments.is_empty() && payments.iter().all(|paid| paid.stage == Stage::Finished),
            "{case}: {payments:?}"
        );
        s.only_by_hand(&case).await;
    }
}

#[tokio::test]
async fn test_rejection_refused_over_an_automatic_acceptance_holds_every_period() {
    // The acceptance's batch gets no answer, and applies as the user's call sends it again.
    // The rejection is refused over the record then: at once, or later when its own batch
    // gets no answer either.
    for at_once in [true, false] {
        let case = format!("at once: {at_once}");
        let period = january();
        let mut s = Setup::with(true).await;
        s.unanswered(0);
        let kept = s.accept_automatically().await.unwrap().delivery;
        assert!(
            matches!(kept, MessageDelivery::Kept { .. }),
            "{case}: {kept:?}"
        );
        if at_once {
            let error = Stop::Rejection.send(&mut s).await.unwrap_err();
            assert_eq!(error.refusal(), Some(&Refusal::Subscribed), "{case}");
        } else {
            Stop::Rejection.kept_after(&mut s, 1).await;
            s.receive().await;
        }
        for reload in [false, true] {
            if reload {
                s = s.reload().await;
            }
            let paid = s.wallet.pay_period_under_allowance(&s.request, &period);
            let error = Box::pin(paid).await.outcome.unwrap_err();
            assert!(left_to_the_user(&error), "{case}: {error:?}");
            s.receive().await;
            assert_eq!(s.kept_answers().await, 1, "{case}");
            let view = s.wallet.request(&s.request).await.unwrap();
            assert_eq!(view.status, RequestStatus::Subscribed, "{case}");
            assert!(view.manual_only, "{case}");
        }
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
        let options = PayOptions::default();
        let paid = s.wallet.pay_period(&s.request, &period, options);
        let paid = Box::pin(paid).await.outcome.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
        assert_eq!(s.kept_answers().await, 1, "{case}");
        Stop::Cancellation.send(&mut s).await.unwrap();
        s.receive().await;
        assert_eq!(s.kept_answers().await, 0, "{case}");
    }
}

#[tokio::test]
async fn test_answer_behind_a_batch_that_cannot_go_holds_automatic_payment() {
    // Another answer's batch is kept, and gets no answer again: this one is never sent.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        let asked = draft("5", s.w.clock.now_ms());
        let other = Box::pin(request_from(&mut s.shop, s.w.alice_id(), asked)).await;
        s.receive().await;
        let first = std::mem::replace(&mut s.request, other);
        stop.kept(&mut s).await;
        let other = std::mem::replace(&mut s.request, first);
        s.unanswered(0);
        let error = stop.send(&mut s).await.unwrap_err();
        assert!(
            matches!(error, PaykitError::Client(AppError::Ahead { .. })),
            "{case}: {error:?}"
        );
        // The other answer goes, and settles its own.
        s.receive().await;
        let view = s.wallet.request(&other).await.unwrap();
        assert_eq!(view.status, stop.status(), "{case}");
        s.only_by_hand(&case).await;
    }
}

#[tokio::test]
async fn test_answer_refused_at_once_keeps_nothing() {
    // The call's own error tells the user that nothing was recorded.
    for stop in Stop::BOTH {
        let mut s = Setup::new().await;
        s.phone_writes().await;
        let error = stop.send(&mut s).await.unwrap_err();
        assert!(error.kept_batch().is_none(), "{stop:?}: {error:?}");
        assert_eq!(s.kept_answers().await, 0, "{stop:?}");
        s.receive().await;
        let paid = s.pay_automatically().await.unwrap();
        assert!(
            matches!(paid, PayOutcome::Paid { .. }),
            "{stop:?}: {paid:?}"
        );
    }
}

#[tokio::test]
async fn test_rejection_refused_leaves_accepting_a_subscription_to_the_user() {
    let mut s = Setup::with(true).await;
    Stop::Rejection.kept(&mut s).await;
    s.phone_writes().await;
    s.receive().await;
    let error = s.accept_automatically().await.unwrap_err();
    assert!(left_to_the_user(&error), "{error:?}");
    let record = request_record(&s.w, &s.wallet, &s.request).await;
    assert!(record.response.is_none());
    Box::pin(s.wallet.accept_subscription(&s.request))
        .await
        .unwrap();
    s.receive().await;
    assert_eq!(s.kept_answers().await, 0);
}

#[tokio::test]
async fn test_answer_kept_holds_automatic_payment_after_a_restore() {
    // From the backup made meanwhile, in place or fresh, and over the installation's own copy
    // when the backup is older than the answer. The batch isn't restored: only the request
    // record decides then.
    for (in_place, older) in [(false, false), (true, false), (true, true)] {
        let case = format!("in place: {in_place}, older: {older}");
        let mut s = Setup::new().await;
        let before = s.wallet.backup().await.unwrap();
        Stop::Rejection.kept(&mut s).await;
        let meanwhile = s.wallet.backup().await.unwrap();
        let backup = if older { before } else { meanwhile };
        s = s.restore(in_place, &backup).await;
        for _ in 0..2 {
            s.receive().await;
            assert_eq!(s.kept_answers().await, 1, "{case}");
            assert!(s.pay_automatically().await.is_err(), "{case}");
            assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
        }
        Stop::Rejection.send(&mut s).await.unwrap();
        assert_eq!(s.kept_answers().await, 0, "{case}");
    }
}

#[tokio::test]
async fn test_answer_kept_goes_with_its_request() {
    // The Dispatch lost the request record: the answer goes once the restored app has listed
    // its records, not before, when the absence says nothing.
    let mut s = Setup::new().await;
    Stop::Rejection.kept(&mut s).await;
    let backup = s.wallet.backup().await.unwrap();
    let natural = natural_key::request_record(&s.request.payee, &s.request.request_hash);
    let key = s.wallet.app().record_key(&natural_target(&natural));
    s.w.alice.dispatch().drop_record(&key.unwrap()).unwrap();
    s = s.restore(false, &backup).await;
    assert_eq!(s.kept_answers().await, 1);
    s.receive().await;
    Box::pin(s.wallet.reconcile()).await.unwrap();
    s.wallet.finish_restore().await.unwrap();
    s.receive().await;
    let view = s.wallet.request(&s.request).await;
    assert_eq!(s.kept_answers().await, 0, "{view:?}");
}
