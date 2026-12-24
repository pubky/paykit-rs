//! While a message of the payee waits to be judged, no automatic payment goes to them: it may
//! be their cancellation or `allowance_end` (Paykit spec 8.1, "Messages not judged yet").

use std::sync::Arc;

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AllowanceStatus, AppScopes, NotNowReason, PayOptions, PayOutcome, Paykit, PaykitError, Refusal,
    RequestRef, RequestStatus,
};
use pubky_dispatch_client::app::ParkReason;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;

use crate::allowance_executor::{first_grant_on, repeat_without_method_history};
use crate::common::{day_window, draft, request_from, World};
use crate::period_payments::{by_policy, by_user, january, monthly, request_record};

/// Alice's wallet with an Allowance bob's shop accepted, and the wallet's store.
struct Setup {
    w: World,
    store: Arc<dyn StateStore>,
    wallet: Paykit,
    shop: Paykit,
    allowance: [u8; 32],
}

impl Setup {
    async fn new() -> Self {
        let store = crate::common::store();
        let (w, wallet, shop, allowance) =
            Box::pin(first_grant_on(Arc::clone(&store), day_window())).await;
        w.rail.set_history_payer(wallet.identity());
        Self {
            w,
            store,
            wallet,
            shop,
            allowance,
        }
    }

    /// The wallet reads its feed while no Homeserver answers, past the 10 minutes its copy of
    /// a sender's `identity.json` serves: what came waits. The Homeservers then answer again.
    async fn receive_unjudged(&mut self) {
        self.w.clock.advance_ms(11 * 60_000);
        self.w.homeserver.set_down(true);
        Box::pin(self.wallet.receive(None)).await.unwrap();
        self.w.homeserver.set_down(false);
    }

    /// Whether a message of bob's waits at the wallet.
    async fn waits(&mut self) -> bool {
        let bob = self.w.bob_id();
        self.wallet
            .app_mut()
            .has_undecided_from(&bob)
            .await
            .unwrap()
    }

    async fn receive(&mut self) {
        Box::pin(self.wallet.receive(None)).await.unwrap();
    }

    /// Load the wallet again from its store.
    async fn reload(self) -> Self {
        let app_id = self.wallet.app_id();
        drop(self.wallet);
        let clock = Arc::clone(&self.w.clock);
        let store = Arc::clone(&self.store);
        let signer = &self.w.alice;
        let wallet = Box::pin(self.w.load_with(signer, store, app_id, clock, day_window())).await;
        Self { wallet, ..self }
    }

    /// Bob's request of `draft`, received by the wallet, and the shop's record of it.
    async fn requested(&mut self, draft: paykit_sdk::RequestDraft) -> (RequestRef, [u8; 32]) {
        let request = Box::pin(request_from(&mut self.shop, self.w.alice_id(), draft)).await;
        self.receive().await;
        let sales = self.shop.payee_activity().await.unwrap();
        let sale = sales
            .iter()
            .find(|sale| sale.request_hash == Some(request.request_hash))
            .unwrap();
        (request, sale.record)
    }

    /// A one-time request of bob's that never expires.
    async fn one_time(&mut self, amount: &str) -> (RequestRef, [u8; 32]) {
        let mut draft = draft(amount, self.w.clock.now_ms());
        draft.proposal_expires_at_ms = None;
        self.requested(draft).await
    }

    async fn cancel(&mut self, sale: &[u8; 32]) {
        Box::pin(self.shop.cancel_sent_request(sale, None))
            .await
            .unwrap();
    }

    async fn under_allowance(&mut self, request: &RequestRef) -> paykit_sdk::Result<PayOutcome> {
        Box::pin(self.wallet.pay_under_allowance(request, &self.allowance))
            .await
            .outcome
    }

    /// Whether nothing was ever asked of the payment method and no payment was opened.
    async fn nothing_paid(&self) -> bool {
        self.w.rail.all_pay_calls().is_empty() && self.wallet.payments().await.unwrap().is_empty()
    }
}

/// Whether `error` is the temporary refusal while a message of the payee waits.
fn refused_unjudged(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::NotNow(NotNowReason::ReadAgain(reason)))
            if reason.contains("waits to be judged")
    )
}

/// What a payment pays.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Pays {
    /// A one-time request under the Allowance.
    RequestUnderAllowance,
    /// A one-time request the user pays.
    RequestByHand,
    /// January of a subscription by the app's own policy.
    PeriodByPolicy,
    /// January of a subscription under the Allowance.
    PeriodUnderAllowance,
    /// January of a subscription the user pays.
    PeriodByHand,
}

impl Pays {
    const AUTOMATIC: [Self; 3] = [
        Self::RequestUnderAllowance,
        Self::PeriodByPolicy,
        Self::PeriodUnderAllowance,
    ];

    /// Bob's request for this payment, accepted when it is a subscription, and the shop's
    /// record of it.
    async fn request(self, s: &mut Setup) -> (RequestRef, [u8; 32]) {
        if matches!(self, Self::RequestUnderAllowance | Self::RequestByHand) {
            return s.one_time("5").await;
        }
        let (request, sale) = s.requested(monthly()).await;
        if self == Self::PeriodUnderAllowance {
            Box::pin(
                s.wallet
                    .accept_subscription_under_allowance(&request, &s.allowance),
            )
            .await
            .unwrap();
        } else {
            Box::pin(s.wallet.accept_subscription(&request))
                .await
                .unwrap();
        }
        Box::pin(s.shop.receive(None)).await.unwrap();
        (request, sale)
    }

    async fn pay(self, s: &mut Setup, request: &RequestRef) -> paykit_sdk::Result<PayOutcome> {
        let options = PayOptions::default();
        match self {
            Self::RequestUnderAllowance => s.under_allowance(request).await,
            Self::RequestByHand => {
                Box::pin(s.wallet.pay_request(request, options))
                    .await
                    .outcome
            }
            Self::PeriodByPolicy => by_policy(&mut s.wallet, request, january()).await,
            Self::PeriodUnderAllowance => {
                Box::pin(s.wallet.pay_period_under_allowance(request, &january()))
                    .await
                    .outcome
            }
            Self::PeriodByHand => by_user(&mut s.wallet, request, january(), options).await,
        }
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_holds_an_automatic_payment_until_it_is_recorded() {
    for pays in Pays::AUTOMATIC {
        for reload in [false, true] {
            let mut s = Setup::new().await;
            let (request, sale) = pays.request(&mut s).await;
            s.cancel(&sale).await;
            s.receive_unjudged().await;
            if reload {
                s = s.reload().await;
            }
            assert!(s.waits().await);
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert!(refused_unjudged(&error), "{pays:?}: {error:?}");
            assert!(s.nothing_paid().await);

            s.receive().await;
            assert!(!s.waits().await);
            let view = s.wallet.request(&request).await.unwrap();
            assert_eq!(view.status, RequestStatus::Cancelled, "{pays:?}");
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{pays:?}");
            assert!(s.nothing_paid().await);
        }
    }
}

#[tokio::test]
async fn test_unjudged_allowance_end_holds_an_automatic_payment_until_it_is_recorded() {
    for pays in [Pays::RequestUnderAllowance, Pays::PeriodUnderAllowance] {
        for reload in [false, true] {
            let mut s = Setup::new().await;
            let (request, _) = pays.request(&mut s).await;
            let accepted = s.shop.allowances().await.unwrap().entries.pop().unwrap();
            Box::pin(s.shop.end_allowance(&accepted.record))
                .await
                .unwrap();
            s.receive_unjudged().await;
            if reload {
                s = s.reload().await;
            }
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert!(refused_unjudged(&error), "{pays:?}: {error:?}");
            assert!(s.nothing_paid().await);

            s.receive().await;
            let ended = s.wallet.allowance(&s.allowance).await.unwrap();
            assert_eq!(ended.status, AllowanceStatus::Ended);
            let error = pays.pay(&mut s, &request).await.unwrap_err();
            assert!(error.refusal().is_some(), "{pays:?}: {error:?}");
            assert!(!refused_unjudged(&error), "{pays:?}: {error:?}");
            assert!(s.nothing_paid().await);
        }
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_stored_locally_holds_until_the_next_receive_judges_it() {
    // Past the bounded wait the cancellation is stored and the feed goes on (Dispatch spec
    // 8.2). The receive after bob's Homeserver answers again judges the stored one.
    let mut s = Setup::new().await;
    let (request, sale) = s.one_time("5").await;
    s.cancel(&sale).await;
    s.receive_unjudged().await;
    s.w.clock
        .advance_ms(pubky_dispatch_client::app::DEFAULT_PARK_AFTER_MS + 1);
    s.receive_unjudged().await;
    let stored = s.wallet.app_mut().parked_entries().await.unwrap();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(stored[0].reason, ParkReason::Unverifiable);
    let mut s = s.reload().await;
    let error = s.under_allowance(&request).await.unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");

    s.receive().await;
    assert!(!s.waits().await);
    assert!(s
        .wallet
        .app_mut()
        .parked_entries()
        .await
        .unwrap()
        .is_empty());
    let view = s.wallet.request(&request).await.unwrap();
    assert_eq!(view.status, RequestStatus::Cancelled);
    let error = s.under_allowance(&request).await.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::Cancelled));
    assert!(s.nothing_paid().await);
}

#[tokio::test]
async fn test_unjudged_message_leaves_payments_by_hand_and_ends_when_harmless() {
    // Bob cancels one request: the wallet can't tell which while the message waits. The user
    // still pays another by hand, and a third is paid automatically once it is judged.
    let mut s = Setup::new().await;
    let (_, cancelled) = s.one_time("1").await;
    let (by_hand, _) = s.one_time("2").await;
    let (automatic, _) = s.one_time("3").await;
    s.cancel(&cancelled).await;
    s.receive_unjudged().await;
    let error = s.under_allowance(&automatic).await.unwrap_err();
    assert!(refused_unjudged(&error), "{error:?}");
    assert!(s.nothing_paid().await);
    let paid = Pays::RequestByHand.pay(&mut s, &by_hand).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert!(s.waits().await);
    s.receive().await;
    let paid = s.under_allowance(&automatic).await.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(s.w.rail.all_executions().len(), 2);
}

#[tokio::test]
async fn test_unjudged_message_of_another_contact_holds_nothing() {
    for pays in Pays::AUTOMATIC {
        let mut s = Setup::new().await;
        let (request, _) = pays.request(&mut s).await;
        let scopes = AppScopes::new().request().build().unwrap();
        let mut carol = Box::pin(s.w.join(&s.w.carol, "carol", scopes)).await;
        let carol_id = s.w.carol_id();
        s.wallet.app_mut().invite(&carol_id).await.unwrap();
        let theirs = draft("1", s.w.clock.now_ms());
        Box::pin(request_from(&mut carol, s.w.alice_id(), theirs)).await;
        s.receive_unjudged().await;
        let app = s.wallet.app_mut();
        assert!(app.has_undecided_from(&carol_id).await.unwrap());
        assert!(!s.waits().await);
        let paid = pays.pay(&mut s, &request).await.unwrap();
        assert!(
            matches!(paid, PayOutcome::Paid { .. }),
            "{pays:?}: {paid:?}"
        );
    }
}

#[tokio::test]
async fn test_unjudged_cancellation_between_the_plan_and_the_last_check_holds_the_handoff() {
    // The payment waits for its funding when bob's cancellation comes: the last check before
    // the handoff keeps it waiting, and the cancellation, once recorded, ends it.
    let mut s = Setup::new().await;
    let (request, sale) = s.one_time("5").await;
    let staged = Box::pin(s.wallet.pay_under_allowance_staged(
        &request,
        &s.allowance,
        |_ctx| async {
            paykit_sdk::ExecutorDecision::Allow(paykit_sdk::ExecutorPayOptions::default())
        },
        |_staged| async { paykit_sdk::CommitOutcome::Pending },
    ))
    .await
    .outcome
    .unwrap();
    let attempt = staged.attempt_id();
    s.cancel(&sale).await;
    s.receive_unjudged().await;
    let held = Box::pin(s.wallet.fund_staged_attempt(attempt))
        .await
        .unwrap();
    assert!(matches!(held, PayOutcome::Pending { .. }), "{held:?}");
    let payments = s.wallet.payments().await.unwrap();
    assert_eq!(payments.len(), 1);
    assert_eq!(payments[0].stage, paykit_sdk::Stage::Attempted);
    assert!(s.w.rail.all_pay_calls().is_empty());

    s.receive().await;
    let ended = Box::pin(s.wallet.fund_staged_attempt(attempt))
        .await
        .unwrap_err();
    assert!(
        matches!(ended.refusal(), Some(Refusal::AttemptFailed(inner))
            if **inner == Refusal::Cancelled),
        "{ended:?}"
    );
    assert!(s.w.rail.all_pay_calls().is_empty());
}

/// What the message that waits turns out to be.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Waiting {
    Cancellation,
    /// Another request of bob's.
    Harmless,
}

#[tokio::test]
async fn test_unjudged_message_withholds_every_repeat_until_it_is_judged() {
    // A handoff left in flight at an idempotent method without history, which a resume would
    // repeat, whoever started it. While bob's message waits the attempt stays as it is.
    for pays in [
        Pays::RequestUnderAllowance,
        Pays::RequestByHand,
        Pays::PeriodByPolicy,
        Pays::PeriodUnderAllowance,
        Pays::PeriodByHand,
    ] {
        for waiting in [Waiting::Cancellation, Waiting::Harmless] {
            let case = format!("{pays:?} {waiting:?}");
            let mut s = Setup::new().await;
            let (request, sale) = pays.request(&mut s).await;
            s.w.rail.next(Behaviour::Hang);
            let first = pays.pay(&mut s, &request).await.unwrap();
            assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
            let attempt = first.attempt_id();
            s.w.rail.forget_history(&attempt);
            repeat_without_method_history(&s.w);
            match waiting {
                Waiting::Cancellation => s.cancel(&sale).await,
                Waiting::Harmless => {
                    let other = draft("9", s.w.clock.now_ms());
                    Box::pin(request_from(&mut s.shop, s.w.alice_id(), other)).await;
                }
            }
            s.receive_unjudged().await;
            let before = s.wallet.payments().await.unwrap();
            let resumed = Box::pin(s.wallet.resume_payments()).await.unwrap();
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }]
                    if *attempt_id == attempt),
                "{case}: {resumed:?}"
            );
            assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{case}");
            assert_eq!(s.wallet.payments().await.unwrap(), before, "{case}");

            s.receive().await;
            assert!(!s.waits().await);
            let resumed = Box::pin(s.wallet.resume_payments()).await.unwrap();
            let record = request_record(&s.w, &s.wallet, &request).await;
            if waiting == Waiting::Cancellation {
                assert!(record.cancellation.is_some(), "{case}");
                assert!(
                    matches!(resumed.as_slice(), [PayOutcome::Uncertain { .. }]),
                    "{case}: {resumed:?}"
                );
                assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{case}");
            } else {
                assert!(record.cancellation.is_none(), "{case}");
                assert_eq!(s.w.rail.pay_calls(&attempt), 2, "{case}");
            }
            assert_eq!(s.w.rail.executions(&attempt), 1, "{case}");
        }
    }
}
