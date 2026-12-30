//! The user's rejection, or cancellation of a one-time request, whose batch got no answer:
//! until the request record settles it, the app pays and accepts nothing automatically on the
//! request, and what the user does by hand goes (Paykit spec 8.1, "Rejecting and cancelling").

use std::sync::Arc;

use paykit_lib::allowances::EntryOutcome;
use paykit_lib::derive::natural_key;
use paykit_lib::periods::PeriodRef;
use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, CommitOutcome, ExecutorDecision, ExecutorPayOptions, HeldForUserReason,
    MessageDelivery, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitError, Rail, Refusal,
    RequestDraft, RequestRef, RequestStatus, Resolution, SentMessage, Stage,
};
use pubky_dispatch_client::app::{
    AppError, AppEvent, ClaimAttempt, KeptBatchStatus, LocalWrite, UserConfirmed,
    KEPT_BATCH_ANSWER_MS,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::http::ErrorCode;

use crate::allowance_executor::{first_grant_on, only_ledger, repeat_without_method_history};
use crate::common::{
    day_window, draft, request_from, store, FailingRecordReads, FinishRestore, World,
};
use crate::divergent::{confirm, set_divergent, shown_paused};
use crate::own_identity::asked;
use crate::period_payments::{
    by_user, january, monthly, natural_target, request_record, write_payer_record,
};
use crate::provider_loss::{declare_loss, follow_loss};

mod full_limits;

const DAY_MS: u64 = 24 * 60 * 60_000;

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
        Self::asked(|now| {
            if recurring {
                monthly()
            } else {
                draft("5", now)
            }
        })
        .await
    }

    /// The same, the request without a proposal expiry.
    async fn lasting(recurring: bool) -> Self {
        Self::asked(|now| {
            let mut asked = if recurring {
                monthly()
            } else {
                draft("5", now)
            };
            asked.proposal_expires_at_ms = None;
            asked
        })
        .await
    }

    /// With the request `ask` makes at the time it is given.
    async fn asked(ask: impl FnOnce(u64) -> RequestDraft) -> Self {
        let store = Arc::new(FailingRecordReads::default());
        let granted = Box::pin(first_grant_on(store.clone(), day_window())).await;
        let (w, mut wallet, mut shop, allowance) = granted;
        w.rail.set_history_payer(wallet.identity());
        let scopes = AppScopes::new().pay().build().unwrap();
        let mut phone = Box::pin(w.join(&w.alice, "phone", scopes)).await;
        let asked = ask(w.clock.now_ms());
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

    /// The batch the wallet sends next to alice's Dispatch applies, and its answer is lost.
    fn lose_answer(&self) {
        self.w.alice.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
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

    /// A payment under the Allowance, of the request or of `period`, left waiting before its
    /// handoff.
    async fn stage(&mut self, period: Option<&PeriodRef>) -> AttemptId {
        let allow = |_ctx| async { ExecutorDecision::Allow(ExecutorPayOptions::default()) };
        let waits = |_staged| async { CommitOutcome::Pending };
        let (wallet, request) = (&mut self.wallet, &self.request);
        let staged = match period {
            Some(period) => {
                Box::pin(wallet.pay_period_under_allowance_staged(request, period, allow, waits))
                    .await
            }
            None => {
                let paid =
                    wallet.pay_under_allowance_staged(request, &self.allowance, allow, waits);
                Box::pin(paid).await
            }
        };
        let staged = staged.outcome.unwrap();
        assert!(matches!(staged, PayOutcome::Pending { .. }), "{staged:?}");
        staged.attempt_id()
    }

    /// Every attempt ended, none handed off.
    async fn all_failed(&self, case: &str) {
        let payments = self.wallet.payments().await.unwrap();
        assert!(
            !payments.is_empty() && payments.iter().all(|paid| paid.stage == Stage::Finished),
            "{case}: {payments:?}"
        );
        assert!(self.w.rail.all_pay_calls().is_empty(), "{case}");
    }

    /// The refusal of an automatic payment of `period`, whose record the wallet doesn't hold. That
    /// record alone is read for it: neither its claim nor the own `identity.json`.
    async fn period_refused_by_its_record(
        &mut self,
        period: &PeriodRef,
        case: &str,
    ) -> PaykitError {
        let alice = self.w.alice_id();
        let from = self.w.router.log().len();
        let identity_reads = self.w.homeserver.identity_reads(&alice);
        let paid = self
            .wallet
            .pay_period_under_allowance(&self.request, period);
        let error = Box::pin(paid).await.outcome.unwrap_err();
        assert_eq!(asked(&self.w, from, "/records/"), 1, "{case}");
        assert_eq!(asked(&self.w, from, "/claims/"), 0, "{case}");
        let read_now = self.w.homeserver.identity_reads(&alice);
        assert_eq!(read_now, identity_reads, "{case}");
        error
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
        let listed = self.wallet.requests().await.unwrap().entries;
        assert!(listed.contains(&view), "{case}: {listed:?}");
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
    // gets no answer either. When the acceptance gets no answer again, the rejection isn't
    // saved behind it, since both write one record.
    for (at_once, answered) in [(true, true), (false, true), (false, false)] {
        let case = format!("at once: {at_once}, answered: {answered}");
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
        } else if answered {
            Stop::Rejection.kept_after(&mut s, 1).await;
            s.receive().await;
        } else {
            s.unanswered(0);
            let error = Stop::Rejection.send(&mut s).await.unwrap_err();
            assert!(
                matches!(error, PaykitError::Client(AppError::Ahead { .. })),
                "{case}: {error:?}"
            );
            s.receive().await;
        }
        for reload in [false, true] {
            if reload {
                s = s.reload().await;
                // An automatic payment waits for a read of this load (Paykit spec 8.1).
                s.receive().await;
            }
            let error = s.period_refused_by_its_record(&period, &case).await;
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
async fn test_rejection_refused_leaves_a_period_paid_elsewhere_told_first() {
    // The rejection leaves the subscription's periods to the user. The phone has paid january
    // since, or left it unfinished, which the wallet hasn't read: its record is told first.
    for (paid, told) in [(true, Refusal::AlreadyPaid), (false, Refusal::ManualOnly)] {
        let case = format!("paid: {paid}");
        let period = january();
        let mut s = Setup::with(true).await;
        s.unanswered(0);
        s.accept_automatically().await.unwrap();
        let error = Stop::Rejection.send(&mut s).await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::Subscribed), "{case}");
        s.phone.receive(None).await.unwrap();
        if !paid {
            s.w.rail.next(Behaviour::Hang);
        }
        let by_phone = by_user(&mut s.phone, &s.request, period, PayOptions::default());
        let by_phone = Box::pin(by_phone).await.unwrap();
        assert_eq!(
            matches!(by_phone, PayOutcome::Paid { .. }),
            paid,
            "{case}: {by_phone:?}"
        );
        let error = s.period_refused_by_its_record(&period, &case).await;
        assert_eq!(error.refusal(), Some(&told), "{case}");
        assert_eq!(s.kept_answers().await, 1, "{case}");
    }
}

#[tokio::test]
async fn test_answer_behind_a_batch_that_cannot_go_is_saved_behind_it() {
    // Another answer's batch is kept: this one is saved behind it, nothing being sent, and
    // holds automatic payment until both go, once each.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        let asked = draft("5", s.w.clock.now_ms());
        let other = Box::pin(request_from(&mut s.shop, s.w.alice_id(), asked)).await;
        s.receive().await;
        let first = std::mem::replace(&mut s.request, other);
        stop.kept(&mut s).await;
        let other = std::mem::replace(&mut s.request, first);
        s.w.clock.advance_ms(1);
        let error = stop.send(&mut s).await.unwrap_err();
        assert!(error.kept_batch().is_some(), "{case}: {error:?}");
        assert!(s.wallet.kept_to_send(), "{case}");
        assert_eq!(s.kept_answers().await, 2, "{case}");
        let error = s.pay_automatically().await.unwrap_err();
        assert!(left_to_the_user(&error), "{case}: {error:?}");
        crate::common::receive_and_send(&mut s.wallet).await;
        assert_eq!(s.kept_answers().await, 0, "{case}");
        for request in [&other, &s.request] {
            let view = s.wallet.request(request).await.unwrap();
            assert_eq!(view.status, stop.status(), "{case}");
        }
        let told = crate::saved_sends::received(&mut s.shop).await;
        let kind = match stop {
            Stop::Rejection => "paykit.payment_request_rejection",
            Stop::Cancellation => "paykit.payment_request_cancellation",
        };
        assert_eq!(told, [kind, kind], "{case}");
        crate::common::receive_and_send(&mut s.wallet).await;
        assert!(crate::saved_sends::received(&mut s.shop).await.is_empty());
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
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
        // With the restore finished, the kept answer alone leaves the request to the user.
        Box::pin(s.wallet.reconcile()).await.unwrap();
        s.wallet.finish_restore().await.unwrap();
        s.receive().await;
        assert_eq!(s.kept_answers().await, 1, "{case}");
        let error = s.pay_automatically().await.unwrap_err();
        assert!(left_to_the_user(&error), "{case}: {error:?}");
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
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

#[tokio::test]
async fn test_answer_over_an_applied_attempt_whose_answer_was_lost_is_kept() {
    // The journal knows the attempt only as saved, and the claim shows it open.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        s.w.alice.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
        let lost = s.pay_automatically().await.unwrap_err();
        assert!(lost.kept_batch().is_some(), "{case}: {lost:?}");
        let payments = s.wallet.payments().await.unwrap();
        assert!(
            matches!(payments.as_slice(), [paid] if paid.stage == Stage::Recorded),
            "{case}: {payments:?}"
        );
        let error = stop.send(&mut s).await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::PaymentInProgress), "{case}");
        assert_eq!(s.kept_answers().await, 1, "{case}");
        s.receive().await;
        Box::pin(s.wallet.resume_payments()).await.unwrap();
        s.all_failed(&case).await;
        s.only_by_hand(&case).await;
    }
}

#[tokio::test]
async fn test_answer_refused_at_once_after_a_refused_attempt_keeps_nothing() {
    // The attempt's batch gets no answer. Sent again before the answer's own, it is refused
    // over the phone's write, and so is the answer: no attempt was ever opened.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        s.unanswered(0);
        let kept = s.pay_automatically().await.unwrap_err();
        assert!(kept.kept_batch().is_some(), "{case}: {kept:?}");
        s.phone_writes().await;
        let error = stop.send(&mut s).await.unwrap_err();
        assert!(error.kept_batch().is_none(), "{case}: {error:?}");
        let payments = s.wallet.payments().await.unwrap();
        assert!(
            matches!(payments.as_slice(), [paid] if paid.stage == Stage::Recorded),
            "{case}: {payments:?}"
        );
        assert_eq!(s.kept_answers().await, 0, "{case}");
        s.receive().await;
        Box::pin(s.wallet.resume_payments()).await.unwrap();
        let paid = s.pay_automatically().await.unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}: {paid:?}");
    }
}

#[tokio::test]
async fn test_answer_over_an_attempt_whose_dropped_batch_applied_is_kept() {
    // The attempt's batch applied and its answer was lost. Past the time a resend can tell,
    // the client drops it: only the claim shows the attempt open.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::new().await;
        s.w.alice.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        });
        s.pay_automatically().await.unwrap_err();
        s.w.clock.advance_ms(KEPT_BATCH_ANSWER_MS);
        s.receive().await;
        let payments = s.wallet.payments().await.unwrap();
        assert!(
            matches!(payments.as_slice(), [paid] if paid.stage == Stage::Recorded),
            "{case}: {payments:?}"
        );
        let attempt = ClaimAttempt {
            claim_key: payments[0].obligation,
            attempt_id: payments[0].attempt_id.to_bytes(),
        };
        let kept = s.wallet.app().kept_attempt(attempt).await.unwrap();
        assert!(
            matches!(
                &kept,
                Some(kept) if matches!(kept.status, KeptBatchStatus::Dropped { .. })
            ),
            "{case}: {kept:?}"
        );
        let error = stop.send(&mut s).await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::PaymentInProgress), "{case}");
        assert_eq!(s.kept_answers().await, 1, "{case}");
        Box::pin(s.wallet.resume_payments()).await.unwrap();
        s.all_failed(&case).await;
        assert!(s.wallet.request(&s.request).await.unwrap().manual_only);
    }
}

#[tokio::test]
async fn test_answer_over_an_attempt_shown_unknown_is_kept() {
    // The attempt's batch applied and its answer was lost. Its owner silent past
    // `orphan_after`, the user marks it `unknown` on the phone, which is no end: the wallet
    // then writes it `failed`, and nothing automatic may follow the user's answer.
    for stop in Stop::BOTH {
        let case = format!("{stop:?}");
        let mut s = Setup::lasting(false).await;
        s.lose_answer();
        s.pay_automatically().await.unwrap_err();
        let paid = s.wallet.payments().await.unwrap().remove(0);
        s.w.clock.advance_ms(KEPT_BATCH_ANSWER_MS.max(2 * DAY_MS));
        Box::pin(s.phone.receive(None)).await.unwrap();
        let marked = s.phone.resolve_attempt(
            &paid.obligation,
            paid.attempt_id,
            Resolution::Unknown,
            UserConfirmed::new(),
        );
        Box::pin(marked).await.unwrap();
        s.receive().await;
        let error = stop.send(&mut s).await.unwrap_err();
        assert!(
            matches!(error.refusal(), Some(Refusal::MayBePaid { .. })),
            "{case}: {error:?}"
        );
        assert_eq!(s.kept_answers().await, 1, "{case}");
        Box::pin(s.wallet.resume_payments()).await.unwrap();
        s.receive().await;
        let error = s.pay_automatically().await.unwrap_err();
        assert!(left_to_the_user(&error), "{case}: {error:?}");
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn test_rejection_over_an_attempt_the_claim_held_does_not_show_is_kept() {
    // The first payment failed, so the record holds the acceptance, which refuses a rejection
    // with no read of the claim. The second attempt applied, its answer was lost and its batch
    // is dropped: the claim held is older than it and says nothing of it.
    let mut s = Setup::lasting(false).await;
    s.w.rail.next(Behaviour::Hang);
    let first = s.pay_automatically().await.unwrap().attempt_id();
    s.w.rail.settle(&first, false);
    Box::pin(s.wallet.resume_payments()).await.unwrap();
    s.lose_answer();
    s.pay_automatically().await.unwrap_err();
    s.w.clock.advance_ms(KEPT_BATCH_ANSWER_MS);
    s.wallet.flush().await.unwrap();
    let error = Stop::Rejection.send(&mut s).await.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::AlreadyAccepted));
    assert_eq!(s.kept_answers().await, 1);
    Box::pin(s.wallet.resume_payments()).await.unwrap();
    s.receive().await;
    let error = s.pay_automatically().await.unwrap_err();
    assert!(left_to_the_user(&error), "{error:?}");
    assert_eq!(s.w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_rejection_refused_over_a_record_that_cannot_be_read_again_is_kept() {
    // The acceptance under the Allowance applied, its answer was lost and its batch is
    // dropped: only the record the Dispatch holds shows it. The refusal says nothing of that
    // record, as one for another condition of the batch does, and reading it fails, or gets an
    // answer that says nothing of the record and leaves the copy from before the acceptance.
    // The client reads it once on the refusal, the wallet once more.
    let period = january();
    let unanswered = || Fault::Unreachable {
        path: "/records/".into(),
        after: 0,
    };
    let not_hosted = || Fault::Error {
        path: "/records/".into(),
        code: ErrorCode::NotFound,
        current: pubky_dispatch_core::http::not_hosted_current(),
    };
    for faults in [
        vec![unanswered()],
        vec![unanswered(), unanswered()],
        vec![not_hosted(), not_hosted()],
    ] {
        let case = format!("reads: {faults:?}");
        let mut s = Setup::lasting(true).await;
        s.lose_answer();
        s.accept_automatically().await.unwrap();
        s.w.clock.advance_ms(KEPT_BATCH_ANSWER_MS);
        s.w.alice.dispatch().fail_next(Fault::Error {
            path: "/ops".into(),
            code: ErrorCode::Conflict,
            current: serde_json::json!({}),
        });
        for fault in faults {
            s.w.alice.dispatch().fail_next(fault);
        }
        let error = Stop::Rejection.send(&mut s).await.unwrap_err();
        assert!(error.kept_batch().is_none(), "{case}: {error:?}");
        assert_eq!(s.kept_answers().await, 1, "{case}: {error:?}");
        s.receive().await;
        let paid = s.wallet.pay_period_under_allowance(&s.request, &period);
        let error = Box::pin(paid).await.outcome.unwrap_err();
        assert!(left_to_the_user(&error), "{case}: {error:?}");
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn test_rejection_of_a_subscription_refused_at_once_keeps_nothing() {
    // The record, read again, shows no acceptance: the rejection stopped nothing.
    let mut s = Setup::with(true).await;
    s.phone_writes().await;
    let error = Stop::Rejection.send(&mut s).await.unwrap_err();
    assert!(error.kept_batch().is_none(), "{error:?}");
    assert_eq!(s.kept_answers().await, 0);
}

#[tokio::test]
async fn test_answer_over_an_automatic_attempt_before_its_handoff_is_kept() {
    // The attempt stands when the user answers: it waits before its handoff, or its call got
    // no answer and its batch applied since. It is never handed off, whether the host funds
    // it or a resume meets it first.
    for stop in Stop::BOTH {
        for (staged, funds) in [(true, true), (true, false), (false, false)] {
            let case = format!("{stop:?}, staged: {staged}, funds: {funds}");
            let mut s = Setup::new().await;
            let mut attempt = None;
            if staged {
                attempt = Some(s.stage(None).await);
            } else {
                s.unanswered(0);
                let kept = s.pay_automatically().await.unwrap_err();
                assert!(kept.kept_batch().is_some(), "{case}: {kept:?}");
                s.wallet.flush().await.unwrap();
            }
            let error = stop.send(&mut s).await.unwrap_err();
            assert_eq!(error.refusal(), Some(&Refusal::PaymentInProgress), "{case}");
            assert_eq!(s.kept_answers().await, 1, "{case}");
            // Paid only by hand at once, the attempt not ended yet.
            let view = s.wallet.request(&s.request).await.unwrap();
            assert_eq!(view.status, RequestStatus::BeingPaidHere, "{case}");
            assert!(view.manual_only, "{case}");
            let listed = s.wallet.requests().await.unwrap().entries;
            assert!(listed.contains(&view), "{case}: {listed:?}");
            if let Some(attempt) = attempt.filter(|_| funds) {
                let funded = Box::pin(s.wallet.fund_staged_attempt(attempt)).await;
                assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
            } else {
                Box::pin(s.wallet.resume_payments()).await.unwrap();
            }
            s.all_failed(&case).await;
            s.receive().await;
            s.only_by_hand(&case).await;
        }
    }
}

#[tokio::test]
async fn test_rejection_of_a_subscription_accepted_automatically_is_kept() {
    // The record holds this app's own acceptance under the Allowance when the user rejects,
    // and the first Billing Period's payment may wait before its handoff.
    let period = january();
    for (staged, funds) in [(false, false), (true, true), (true, false)] {
        let case = format!("staged: {staged}, funds: {funds}");
        let mut s = Setup::with(true).await;
        s.accept_automatically().await.unwrap();
        let mut attempt = None;
        if staged {
            attempt = Some(s.stage(Some(&period)).await);
        }
        let error = Stop::Rejection.send(&mut s).await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::Subscribed), "{case}");
        assert_eq!(s.kept_answers().await, 1, "{case}");
        if let Some(attempt) = attempt {
            if funds {
                let funded = Box::pin(s.wallet.fund_staged_attempt(attempt)).await;
                assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
            } else {
                Box::pin(s.wallet.resume_payments()).await.unwrap();
            }
            s.all_failed(&case).await;
        }
        s.receive().await;
        let paid = s.wallet.pay_period_under_allowance(&s.request, &period);
        let error = Box::pin(paid).await.outcome.unwrap_err();
        assert!(left_to_the_user(&error), "{case}: {error:?}");
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
        let view = s.wallet.request(&s.request).await.unwrap();
        assert_eq!(view.status, RequestStatus::Subscribed, "{case}");
        assert!(view.manual_only, "{case}");
        // The user's own payment goes, one that waits before its handoff too.
        let staged = s.wallet.pay_period_staged(
            &s.request,
            &period,
            PayOptions::default(),
            |_staged| async { CommitOutcome::Pending },
        );
        let staged = Box::pin(staged).await.outcome.unwrap();
        let funded = Box::pin(s.wallet.fund_staged_attempt(staged.attempt_id())).await;
        assert!(
            matches!(funded, Ok(PayOutcome::Paid { .. })),
            "{case}: {funded:?}"
        );
        Stop::Cancellation.send(&mut s).await.unwrap();
        s.receive().await;
        assert_eq!(s.kept_answers().await, 0, "{case}");
    }
}

/// How an attempt whose repeat is withheld ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// The method's history shows the payment made.
    Paid,
    /// The method's history shows it failed.
    Failed,
    /// The user says it wasn't made.
    ByUser,
}

/// `attempt`, handed off under the Allowance and never answered, isn't handed off again: it
/// may have paid, so it stays open with its amount reserved, over a restart too, until `end`.
async fn withheld_until(mut s: Setup, attempt: AttemptId, end: End, case: &str) {
    for _ in 0..2 {
        let resumed = Box::pin(s.wallet.resume_payments()).await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Uncertain { attempt_id, .. }]
                if *attempt_id == attempt),
            "{case}: {resumed:?}"
        );
        assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{case}");
        assert_eq!(reservation(&s, &attempt).await, None, "{case}");
        s = s.reload().await;
    }
    if end == End::ByUser {
        let obligation = s.wallet.payments().await.unwrap()[0].obligation;
        let failed = Resolution::Failed;
        let settled = s
            .wallet
            .resolve_attempt(&obligation, attempt, failed, UserConfirmed::new());
        Box::pin(settled).await.unwrap();
    } else {
        let method = s.w.rail.declaration();
        s.w.rail.set_declaration(
            method
                .with_history(true)
                .with_history_survives_restore(true),
        );
        s.w.rail.settle(&attempt, end == End::Paid);
        s.w.rail.remember_history(&attempt);
    }
    Box::pin(s.wallet.resume_payments()).await.unwrap();
    let payments = s.wallet.payments().await.unwrap();
    assert!(
        matches!(payments.as_slice(), [paid] if paid.stage == Stage::Finished),
        "{case}: {payments:?}"
    );
    let ended = match end {
        End::Paid => EntryOutcome::Done,
        End::Failed | End::ByUser => EntryOutcome::Failed,
    };
    assert_eq!(reservation(&s, &attempt).await, Some(ended), "{case}");
    assert_eq!(s.w.rail.pay_calls(&attempt), 1, "{case}");
}

/// What the Allowance's ledger shows of `attempt`'s reservation: `None` while it counts and
/// nothing settled it.
async fn reservation(s: &Setup, attempt: &AttemptId) -> Option<EntryOutcome> {
    let (ledger, _) = only_ledger(&s.wallet).await;
    let mut entries = ledger.entries.iter();
    let held = entries.find(|entry| entry.attempt_id == *attempt).unwrap();
    held.outcome
}

#[tokio::test]
async fn test_rejection_kept_withholds_the_repeat_of_an_automatic_period_payment() {
    for end in [End::Paid, End::Failed, End::ByUser] {
        let case = format!("{end:?}");
        let mut s = Setup::with(true).await;
        s.accept_automatically().await.unwrap();
        s.w.rail.next(Behaviour::Hang);
        let period = january();
        let paid = s.wallet.pay_period_under_allowance(&s.request, &period);
        let attempt = Box::pin(paid).await.outcome.unwrap().attempt_id();
        s.w.rail.forget_history(&attempt);
        repeat_without_method_history(&s.w);
        let error = Stop::Rejection.send(&mut s).await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::Subscribed), "{case}");
        assert_eq!(s.kept_answers().await, 1, "{case}");
        withheld_until(s, attempt, end, &case).await;
    }
}

#[tokio::test]
async fn test_answer_kept_withholds_the_repeat_of_an_automatic_one_time_payment() {
    // An answer refused over an attempt that was handed off keeps nothing, so the row is put
    // beside the attempt here: the repeat asks for it as a new attempt does.
    for end in [End::Paid, End::Failed, End::ByUser] {
        let case = format!("{end:?}");
        let mut s = Setup::new().await;
        s.w.rail.next(Behaviour::Hang);
        let attempt = s.pay_automatically().await.unwrap().attempt_id();
        s.w.rail.forget_history(&attempt);
        repeat_without_method_history(&s.w);
        let natural = natural_key::request_record(&s.request.payee, &s.request.request_hash);
        let target = natural_target(&natural);
        let record = s.wallet.app().record_key(&target).unwrap();
        let b64 = pubky_dispatch_core::enc::b64;
        let entries = s.wallet.app().protocol_scan("paykit", b"j/").await.unwrap();
        let mut answer: serde_json::Value = serde_json::from_slice(&entries[0].1).unwrap();
        answer["d"] = serde_json::json!({
            "payee": b64(&s.request.payee),
            "request_hash": b64(&s.request.request_hash),
        });
        let row = LocalWrite::Put {
            key: format!("us/{}", b64(&record)).into_bytes(),
            value: serde_json::to_vec(&answer).unwrap(),
        };
        let app = s.wallet.app_mut();
        app.protocol_commit("paykit", &[row]).await.unwrap();
        withheld_until(s, attempt, end, &case).await;
    }
}

#[tokio::test]
async fn test_rejection_kept_leaves_the_users_own_payment_its_repeat() {
    let mut s = Setup::with(true).await;
    s.accept_automatically().await.unwrap();
    Stop::Rejection.send(&mut s).await.unwrap_err();
    assert_eq!(s.kept_answers().await, 1);
    s.w.rail.next(Behaviour::Hang);
    let options = PayOptions::default();
    let paid = by_user(&mut s.wallet, &s.request, january(), options).await;
    let attempt = paid.unwrap().attempt_id();
    s.w.rail.forget_history(&attempt);
    repeat_without_method_history(&s.w);
    Box::pin(s.wallet.resume_payments()).await.unwrap();
    assert_eq!(s.w.rail.pay_calls(&attempt), 2);
    assert_eq!(s.w.rail.executions(&attempt), 1);
}

#[tokio::test]
async fn test_cancellation_refused_at_once_after_a_failed_payment_keeps_nothing() {
    // The record holds the wallet's acceptance under the Allowance, whose payment failed: no
    // attempt of it stands, so the refused cancellation leaves nothing.
    let mut s = Setup::new().await;
    s.w.rail.next(Behaviour::Hang);
    let paid = s.pay_automatically().await.unwrap();
    assert!(matches!(paid, PayOutcome::Pending { .. }), "{paid:?}");
    s.w.rail.settle(&paid.attempt_id(), false);
    Box::pin(s.wallet.resume_payments()).await.unwrap();
    let record = request_record(&s.w, &s.wallet, &s.request).await;
    assert!(record.response.is_some() && record.allowance_id.is_some());
    Box::pin(s.phone.receive(None)).await.unwrap();
    s.phone_writes().await;
    let error = Stop::Cancellation.send(&mut s).await.unwrap_err();
    assert!(error.kept_batch().is_none(), "{error:?}");
    assert_eq!(s.kept_answers().await, 0);
}

#[tokio::test]
async fn test_rejection_after_an_acceptance_stops_the_attempt_that_waits() {
    // The first payment under the Allowance failed, so the record holds its acceptance, which
    // refuses a rejection. It still stops a second payment that waits before its handoff.
    for funds in [None, Some(true), Some(false)] {
        let case = format!("funds: {funds:?}");
        let mut s = Setup::new().await;
        s.w.rail.next(Behaviour::Hang);
        let first = s.pay_automatically().await.unwrap().attempt_id();
        s.w.rail.settle(&first, false);
        Box::pin(s.wallet.resume_payments()).await.unwrap();
        let second = match funds {
            Some(_) => Some(s.stage(None).await),
            None => None,
        };
        let error = Stop::Rejection.send(&mut s).await.unwrap_err();
        assert_eq!(error.refusal(), Some(&Refusal::AlreadyAccepted), "{case}");
        let Some(second) = second else {
            // Nothing waits: the refused call keeps nothing.
            assert_eq!(s.kept_answers().await, 0, "{case}");
            assert!(!s.wallet.request(&s.request).await.unwrap().manual_only);
            continue;
        };
        assert_eq!(s.kept_answers().await, 1, "{case}");
        if funds == Some(true) {
            let funded = Box::pin(s.wallet.fund_staged_attempt(second)).await;
            assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
        } else {
            Box::pin(s.wallet.resume_payments()).await.unwrap();
        }
        assert_eq!(s.w.rail.pay_calls(&second), 0, "{case}");
        let released = reservation(&s, &second).await;
        assert_eq!(released, Some(EntryOutcome::Failed), "{case}");
        let error = s.pay_automatically().await.unwrap_err();
        assert!(left_to_the_user(&error), "{case}: {error:?}");
        // The user cancels it instead, which settles the answer.
        Stop::Cancellation.send(&mut s).await.unwrap();
        s.receive().await;
        assert_eq!(s.kept_answers().await, 0, "{case}");
    }
}

/// Why the request record can't be judged when the attempt's wait is.
#[derive(Clone, Copy, Debug)]
enum NoRecord {
    /// Its read gets no answer.
    Unanswered,
    /// The Dispatch holds none.
    Gone,
}

impl NoRecord {
    fn set(self, s: &Setup) {
        let dispatch = s.w.alice.dispatch();
        match self {
            Self::Unanswered => dispatch.fail_next(Fault::Unreachable {
                path: "/records/".into(),
                after: 0,
            }),
            Self::Gone => {
                let RequestRef {
                    payee,
                    request_hash,
                } = &s.request;
                let natural = natural_key::request_record(payee, request_hash);
                let key = s.wallet.app().record_key(&natural_target(&natural));
                dispatch.drop_record(&key.unwrap()).unwrap();
            }
        }
    }
}

#[tokio::test]
async fn test_answer_kept_ends_the_attempt_that_waits_without_its_record() {
    // Nothing was handed off, and no record lets the attempt go once the user answered: it
    // ends and frees its amount, whether or not its request record can be read.
    let period = january();
    for no_record in [NoRecord::Gone, NoRecord::Unanswered] {
        for (recurring, funds) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("{no_record:?}, recurring: {recurring}, funds: {funds}");
            let mut s = Setup::with(recurring).await;
            if recurring {
                s.accept_automatically().await.unwrap();
            }
            let attempt = s.stage(recurring.then_some(&period)).await;
            Stop::Rejection.send(&mut s).await.unwrap_err();
            assert_eq!(s.kept_answers().await, 1, "{case}");
            no_record.set(&s);
            if funds {
                let funded = Box::pin(s.wallet.fund_staged_attempt(attempt)).await;
                assert!(!matches!(funded, Ok(PayOutcome::Paid { .. })), "{funded:?}");
            } else {
                Box::pin(s.wallet.resume_payments()).await.unwrap();
            }
            s.all_failed(&case).await;
            let released = reservation(&s, &attempt).await;
            assert_eq!(released, Some(EntryOutcome::Failed), "{case}");
        }
    }
}

#[tokio::test]
async fn test_answer_kept_outlasts_its_request_while_an_automatic_attempt_waits() {
    // The app knows the request record gone before the attempt is met: the answer stays until
    // it ended the attempt.
    let period = january();
    for recurring in [false, true] {
        let case = format!("recurring: {recurring}");
        let mut s = Setup::with(recurring).await;
        if recurring {
            s.accept_automatically().await.unwrap();
        }
        let attempt = s.stage(recurring.then_some(&period)).await;
        Stop::Rejection.send(&mut s).await.unwrap_err();
        NoRecord::Gone.set(&s);
        let natural = natural_key::request_record(&s.request.payee, &s.request.request_hash);
        let record = natural_target(&natural);
        s.wallet.app_mut().read_record(&record).await.unwrap();
        s.receive().await;
        assert_eq!(s.kept_answers().await, 1, "{case}");
        Box::pin(s.wallet.resume_payments()).await.unwrap();
        s.all_failed(&case).await;
        let released = reservation(&s, &attempt).await;
        assert_eq!(released, Some(EntryOutcome::Failed), "{case}");
        s.receive().await;
        // It goes with the request, and stands beside one that came back meanwhile.
        let back = s.wallet.request(&s.request).await.is_ok();
        assert_eq!(s.kept_answers().await, usize::from(back), "{case}");
        assert!(s.pay_automatically().await.is_err(), "{case}");
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
    }
}

#[tokio::test]
async fn test_attempt_that_waits_without_its_record_stays_unless_the_user_stopped_it() {
    // An automatic one with no answer kept, and the user's own beside a kept one.
    for no_record in [NoRecord::Gone, NoRecord::Unanswered] {
        for by_hand in [false, true] {
            let case = format!("{no_record:?}, by hand: {by_hand}");
            let mut s = Setup::with(true).await;
            s.accept_automatically().await.unwrap();
            let period = january();
            let attempt = if by_hand {
                Stop::Rejection.send(&mut s).await.unwrap_err();
                assert_eq!(s.kept_answers().await, 1, "{case}");
                let staged = s.wallet.pay_period_staged(
                    &s.request,
                    &period,
                    PayOptions::default(),
                    |_staged| async { CommitOutcome::Pending },
                );
                Box::pin(staged).await.outcome.unwrap().attempt_id()
            } else {
                s.stage(Some(&period)).await
            };
            no_record.set(&s);
            let resumed = Box::pin(s.wallet.resume_payments()).await.unwrap();
            assert!(
                matches!(resumed.as_slice(), [PayOutcome::Pending { attempt_id, .. }]
                    if *attempt_id == attempt),
                "{case}: {resumed:?}"
            );
            assert_eq!(s.w.rail.pay_calls(&attempt), 0, "{case}");
        }
    }
}

#[tokio::test]
async fn test_answer_kept_is_not_settled_by_a_divergent_record() {
    // The phone's rejection stands in a record paused as divergent: it settles the answer
    // once the user confirmed the record.
    let mut s = Setup::new().await;
    let record = s.wallet.request(&s.request).await.unwrap().record;
    let store: Arc<dyn StateStore> = s.store.clone();
    set_divergent(&store, &s.wallet, &record, true);
    s.receive().await;
    assert!(shown_paused(&s.wallet, &record).await);
    Stop::Rejection.kept(&mut s).await;
    Box::pin(s.phone.reject_request(&s.request, None))
        .await
        .unwrap();
    s.receive().await;
    assert!(shown_paused(&s.wallet, &record).await);
    assert_eq!(s.kept_answers().await, 1);
    confirm(&mut s.wallet, &record).await.unwrap();
    s.receive().await;
    assert_eq!(s.kept_answers().await, 0);
}

#[tokio::test]
async fn test_answer_kept_outlasts_an_absent_record_after_a_provider_loss() {
    // The restored wallet lists the new service before the phone uploads the record: its
    // absence says nothing. The record comes back with nothing that settles the answer.
    let mut s = Setup::new().await;
    Stop::Rejection.kept(&mut s).await;
    let backup = s.wallet.backup().await.unwrap();
    let natural = natural_key::request_record(&s.request.payee, &s.request.request_hash);
    declare_loss(&s.w);
    s = s.restore(false, &backup).await;
    follow_loss(&mut s.wallet).await;
    s.receive().await;
    let key = s.wallet.app().record_key(&natural_target(&natural));
    let key = key.unwrap();
    assert!(s.wallet.app().shared_record(&key).await.unwrap().is_none());
    assert_eq!(s.kept_answers().await, 1);
    follow_loss(&mut s.phone).await;
    s.receive().await;
    assert!(s.wallet.app().shared_record(&key).await.unwrap().is_some());
    assert_eq!(s.kept_answers().await, 1);
    // Right after the read that brought the record.
    assert!(s.pay_automatically().await.is_err());
    assert!(s.w.rail.all_pay_calls().is_empty());
    // With the restore finished, the kept answer alone leaves the request to the user.
    Box::pin(s.wallet.reconcile()).await.unwrap();
    s.wallet.finish_restore().await.unwrap();
    s.receive().await;
    assert_eq!(s.kept_answers().await, 1);
    let error = s.pay_automatically().await.unwrap_err();
    assert!(left_to_the_user(&error), "{error:?}");
    assert!(s.w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_answer_kept_is_not_settled_by_a_rejection_that_ended_a_divergence() {
    duty_scans_over_answers(1).await;
}

#[tokio::test]
async fn test_answers_not_recorded_list_duty_events_a_fixed_number_of_times() {
    let scans = duty_scans_over_answers(3).await;
    assert!(scans > 0);
    assert_eq!(duty_scans_over_answers(6).await, scans);
}

async fn duty_scans_over_answers(count: usize) -> usize {
    // After a provider loss, another read shows the request's record divergent, and the
    // phone's rejection ends that before the next receive. The upload may hold the request
    // still open, so the answer stays until the user has confirmed the record (Paykit spec 6).
    let mut s = Setup::new().await;
    let mut requests = vec![s.request];
    for _ in 1..count {
        // Refuse the kept batch before the next answer, leaving its request open.
        Stop::Rejection.kept(&mut s).await;
        s.phone_writes().await;
        let asked = draft("5", s.w.clock.now_ms());
        s.request = Box::pin(request_from(&mut s.shop, s.w.alice_id(), asked)).await;
        requests.push(s.request);
        s.receive().await;
        Box::pin(s.phone.receive(None)).await.unwrap();
    }
    Stop::Rejection.kept(&mut s).await;
    let service = declare_loss(&s.w);
    follow_loss(&mut s.wallet).await;
    follow_loss(&mut s.phone).await;
    s.receive().await;
    Box::pin(s.phone.receive(None)).await.unwrap();
    assert_eq!(s.kept_answers().await, count);

    let mut records = Vec::new();
    for request in requests {
        let natural = natural_key::request_record(&request.payee, &request.request_hash);
        let target = natural_target(&natural);
        let record = s.wallet.app().record_key(&target).unwrap();
        service.make_divergent([0x5a; 16], record, [7; 32]).unwrap();
        for divergent in [true, false] {
            if !divergent {
                Box::pin(s.phone.reject_request(&request, None))
                    .await
                    .unwrap();
            }
            let read = s.wallet.app_mut().read_record_fresh(&target);
            Box::pin(read).await.unwrap();
            let held = s.wallet.app().shared_record(&record).await.unwrap();
            assert_eq!(held.unwrap().divergent, divergent);
        }
        records.push(record);
    }
    // The views are clear. Only the reports still waiting can pause these records.
    let waiting = s.wallet.app_mut().pending_duty_events().await.unwrap();
    for record in &records {
        assert!(waiting.iter().any(|duty| {
            matches!(&duty.event, AppEvent::RecordDivergent { key, .. } if key == record)
        }));
    }
    s.store.take_duty_scans();
    Box::pin(s.wallet.resume_payments()).await.unwrap();
    let scans = s.store.take_duty_scans();
    assert_eq!(s.kept_answers().await, count);
    for record in &records {
        assert!(shown_paused(&s.wallet, record).await);
    }
    s.receive().await;
    assert_eq!(s.kept_answers().await, count);
    for record in records {
        confirm(&mut s.wallet, &record).await.unwrap();
    }
    s.receive().await;
    assert_eq!(s.kept_answers().await, 0);
    scans
}
