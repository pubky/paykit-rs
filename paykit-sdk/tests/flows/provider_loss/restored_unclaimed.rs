//! A payment a restore left open whose claim the new service doesn't hold after a provider
//! loss: the user may pay the same again over that doubt, but the payment method is asked
//! about it first, so nothing is paid twice that the method shows paid (Paykit spec 7.1, "No
//! new attempt once paid"; 7.2, "What a restore loses").

use std::sync::Arc;

use paykit_sdk::rail::{Behaviour, FAKE_LONGEST_COMPLETION_MS, FAKE_PAYMENT_TIME_TOLERANCE_MS};
use paykit_sdk::{
    AttemptId, PayOptions, PayOutcome, Paykit, PaykitError, RailDeclaration, Refusal, RequestRef,
    RequestStatus, Stage,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;

use super::billing_periods::with_allowances_on;
use super::floor_rewrite::allowance;
use super::unclaimed_attempts::{over_the_doubt, restored_with_no_claim, waits_before_its_handoff};
use super::{doubt_of, stage_of, status};
use crate::allowance_executor::ForgetfulStore;
use crate::common::{draft, finish_listing, over_hold, request_from, store, FinishRestore, World};
use crate::finish_reconcile::{pending, reported};
use crate::period_payments::{by_user, january, monthly, subscribed_to};

/// What the payment left open pays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Of {
    Request,
    Period,
    /// A request, paid automatically under an Allowance.
    UnderAllowance,
}

/// Why the method can't answer for a payment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Silent {
    /// For now, as while its node syncs.
    Unavailable,
    /// It refuses the lookup.
    Refused,
}

/// Alice's wallet, restored at the service that follows a provider loss from a backup that
/// shows a payment open, which no claim there lists.
struct LeftOpen {
    w: World,
    wallet: Paykit,
    of: Of,
    request: RequestRef,
    attempt: AttemptId,
    /// Another request of the shop's from before the loss, not paid.
    other: RequestRef,
}

impl LeftOpen {
    /// The restore is over, though the method couldn't answer for the payment meanwhile. The
    /// method's history survives a restore, and shows the payment still running.
    async fn after_a_restore(of: Of, silent: Silent) -> Self {
        let w = World::new();
        w.rail.set_history_payer(w.alice_id());
        let (mut wallet, mut shop) = with_allowances_on(&w, store()).await;
        let kept = Arc::new(ForgetfulStore::default());
        let storage = Arc::clone(&kept) as Arc<dyn StateStore>;
        let mut laptop = w.wallet_on("laptop", storage).await;
        let now = w.clock.now_ms();
        let (request, paid) = match of {
            Of::Request => {
                let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
                wallet.receive(None).await.unwrap();
                w.rail.next(Behaviour::Hang);
                let paid = wallet.pay_request(&request, PayOptions::default()).await;
                (request, paid.outcome)
            }
            Of::Period => {
                let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
                w.rail.next(Behaviour::Hang);
                let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
                (request, paid)
            }
            Of::UnderAllowance => {
                let key = Box::pin(allowance(&mut wallet, &mut shop)).await;
                let request = request_from(&mut shop, w.alice_id(), draft("1", now)).await;
                wallet.receive(None).await.unwrap();
                w.rail.next(Behaviour::Hang);
                let paid = Box::pin(wallet.pay_under_allowance(&request, &key)).await;
                (request, paid.outcome)
            }
        };
        let attempt = pending(paid);
        let other = request_from(&mut shop, w.alice_id(), draft("2", now)).await;
        wallet.receive(None).await.unwrap();
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        let backup = wallet.backup().await.unwrap();
        laptop.receive(None).await.unwrap();
        drop(wallet);
        let wallet = restored_with_no_claim(&w, (&mut laptop, &kept), &obligation, &backup).await;
        w.rail.set_declaration(
            RailDeclaration::new(FAKE_LONGEST_COMPLETION_MS, FAKE_PAYMENT_TIME_TOLERANCE_MS)
                .with_idempotent(true)
                .with_history(true)
                .with_history_survives_restore(true),
        );
        let mut open = Self {
            w,
            wallet,
            of,
            request,
            attempt,
            other,
        };
        finish_listing(&mut open.wallet).await;
        open.answers(silent, false);
        let report = open.wallet.reconcile().await.unwrap();
        assert!(reported(&report, attempt), "{of:?}, {silent:?}: {report:?}");
        open.wallet.finish_restore().await.unwrap();
        open.answers(silent, true);
        assert_eq!(stage_of(&open.wallet, &attempt).await, Stage::Paying);
        open
    }

    /// Whether the method answers for the payment.
    fn answers(&self, silent: Silent, answers: bool) {
        match silent {
            Silent::Unavailable => self.w.rail.set_lookup_unavailable(&self.attempt, !answers),
            Silent::Refused => self.w.rail.set_lookup_refused(&self.attempt, !answers),
        }
    }

    /// The user pays the same again.
    async fn pays_again(&mut self, options: PayOptions) -> paykit_sdk::Result<PayOutcome> {
        let (wallet, request) = (&mut self.wallet, &self.request);
        match self.of {
            Of::Period => by_user(wallet, request, january(), options).await,
            Of::Request | Of::UnderAllowance => {
                Box::pin(wallet.pay_request(request, options)).await.outcome
            }
        }
    }

    /// What the user confirms to pay the same again, once shown that it may be paid.
    async fn confirmed(&mut self) -> PayOptions {
        let options = over_hold(&self.wallet, &self.request).await;
        let shown = doubt_of(&self.pays_again(options.clone()).await);
        assert_eq!(shown.restored, [self.attempt], "{:?}", self.of);
        options.with_may_be_paid_confirmed(shown)
    }

    /// How many payments the method was given.
    fn handed_off(&self) -> usize {
        self.w.rail.all_pay_calls().len()
    }

    /// The payment is over, told once as paid, and nothing pays the same again.
    async fn ends_as_paid(&mut self) {
        let of_attempt = |outcomes: &[PayOutcome], id: AttemptId| {
            let paid = |o: &&PayOutcome| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == id);
            outcomes.iter().filter(paid).count()
        };
        let before = self.handed_off();
        let told = self.wallet.resume_payments().await.unwrap();
        assert_eq!(
            of_attempt(&told, self.attempt),
            1,
            "{:?}: {told:?}",
            self.of
        );
        assert_eq!(stage_of(&self.wallet, &self.attempt).await, Stage::Finished);
        for outcome in &told {
            let told = self.wallet.acknowledge_payment_outcome(outcome).await;
            told.unwrap();
        }
        let told = self.wallet.resume_payments().await.unwrap();
        assert_eq!(
            of_attempt(&told, self.attempt),
            0,
            "{:?}: {told:?}",
            self.of
        );
        if self.of != Of::Period {
            let shown = status(&self.wallet, &self.request).await;
            assert_eq!(shown, RequestStatus::Paid, "{:?}", self.of);
        }
        let options = over_hold(&self.wallet, &self.request).await;
        assert_already_paid(&self.pays_again(options).await);
        assert_eq!(self.handed_off(), before, "{:?}", self.of);
    }
}

fn assert_already_paid(paid: &paykit_sdk::Result<PayOutcome>) {
    let refusal = paid.as_ref().err().and_then(PaykitError::refusal);
    assert_eq!(refusal, Some(&Refusal::AlreadyPaid), "{paid:?}");
}

/// The method couldn't answer while the wallet was restored. It then shows the payment paid,
/// which the wallet hasn't read yet when the user, shown that it may be paid, confirms and pays
/// the same again: the payment is found paid, and no second one goes out.
async fn found_paid_is_not_made_again(of: Of) {
    for silent in [Silent::Unavailable, Silent::Refused] {
        let mut open = LeftOpen::after_a_restore(of, silent).await;
        let confirmed = open.confirmed().await;
        open.w.rail.settle(&open.attempt, true);
        assert_already_paid(&open.pays_again(confirmed).await);
        assert_eq!(open.handed_off(), 1, "{of:?}, {silent:?}");
        open.ends_as_paid().await;
    }
}

#[tokio::test]
async fn test_restored_unclaimed_request_found_paid_is_not_paid_again() {
    Box::pin(found_paid_is_not_made_again(Of::Request)).await;
}

#[tokio::test]
async fn test_restored_unclaimed_period_found_paid_is_not_paid_again() {
    Box::pin(found_paid_is_not_made_again(Of::Period)).await;
}

#[tokio::test]
async fn test_restored_unclaimed_allowance_payment_found_paid_is_not_paid_again() {
    Box::pin(found_paid_is_not_made_again(Of::UnderAllowance)).await;
}

/// While the method can't answer, the same isn't paid again, whatever the user confirmed: it
/// may show the payment paid later. Another request is paid meanwhile. Its answer then
/// decides: a payment made isn't made again, and one that failed can be.
async fn waits_for_the_answer(of: Of) {
    for silent in [Silent::Unavailable, Silent::Refused] {
        for paid in [true, false] {
            Box::pin(waits_for_the_methods_answer(of, silent, paid)).await;
        }
    }
}

#[tokio::test]
async fn test_restored_unclaimed_request_waits_for_the_methods_answer() {
    waits_for_the_answer(Of::Request).await;
}

#[tokio::test]
async fn test_restored_unclaimed_period_waits_for_the_methods_answer() {
    waits_for_the_answer(Of::Period).await;
}

#[tokio::test]
async fn test_restored_unclaimed_allowance_payment_waits_for_the_methods_answer() {
    waits_for_the_answer(Of::UnderAllowance).await;
}

async fn waits_for_the_methods_answer(of: Of, silent: Silent, paid: bool) {
    let named = format!("{of:?}, {silent:?}, {paid}");
    let mut open = LeftOpen::after_a_restore(of, silent).await;
    let confirmed = open.confirmed().await;
    open.answers(silent, false);
    let refused = open.pays_again(confirmed.clone()).await;
    assert!(
        matches!(refused, Err(PaykitError::Rail(_))),
        "{named}: {refused:?}"
    );
    assert_eq!(open.handed_off(), 1, "{named}");
    assert_eq!(stage_of(&open.wallet, &open.attempt).await, Stage::Paying);
    let options = over_the_doubt(&mut open.wallet, &open.other).await;
    let other = Box::pin(open.wallet.pay_request(&open.other, options)).await;
    assert!(
        matches!(other.outcome, Ok(PayOutcome::Paid { .. })),
        "{named}: {other:?}"
    );

    open.answers(silent, true);
    open.w.rail.settle(&open.attempt, paid);
    let again = open.pays_again(confirmed).await;
    if paid {
        assert_already_paid(&again);
        assert_eq!(open.handed_off(), 2, "{named}");
        open.ends_as_paid().await;
    } else {
        assert!(
            matches!(again, Ok(PayOutcome::Paid { attempt_id, .. }) if attempt_id != open.attempt),
            "{named}: {again:?}"
        );
        assert_eq!(open.handed_off(), 3, "{named}");
        assert_eq!(open.w.rail.pay_calls(&open.attempt), 1, "{named}");
    }
}

/// The method shows the payment paid only once the user's new one waits before its handoff, as
/// for a swap: that one is never handed off.
#[tokio::test]
async fn test_restored_unclaimed_request_found_paid_stops_a_waiting_one() {
    let mut open = LeftOpen::after_a_restore(Of::Request, Silent::Unavailable).await;
    let waiting = waits_before_its_handoff(&mut open.wallet, &open.request).await;
    open.w.rail.settle(&open.attempt, true);
    let ended = Box::pin(open.wallet.fund_staged_attempt(waiting)).await;
    let refusal = ended.as_ref().err().and_then(PaykitError::refusal);
    assert!(
        matches!(refusal, Some(Refusal::AttemptFailed(reason)) if **reason == Refusal::AlreadyPaid),
        "{ended:?}"
    );
    assert_eq!(open.w.rail.pay_calls(&waiting), 0);
    assert_eq!(stage_of(&open.wallet, &waiting).await, Stage::Finished);
    assert_eq!(open.handed_off(), 1);
    open.ends_as_paid().await;
}
