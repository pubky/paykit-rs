//! Payments of an obligation without a deadline whose earlier claim the Dispatch may have
//! deleted by its age (Paykit spec 7.2, "A claim deleted by age"): one the user settled without
//! a proof shows nowhere once its claim is gone, so it may already be paid. It is never paid
//! automatically then, and by hand only over that doubt.

use paykit_lib::derive::natural_key;
use paykit_lib::periods::{AnchoredRule, PeriodRef, Recurrence, Unit};
use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, PaymentDoubt, Refusal, RequestRef, RequestStatus, Resolution,
};
use pubky_dispatch_client::app::{ClaimOp, OpBatch, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS;

use crate::common::{request_from, World, HOUR_MS};
use crate::paid_after_failure::{renew_all, undated};
use crate::period_payments::{
    by_policy, by_user, details, monthly, request_record, subscribed_to, write_payer_record,
};
use crate::provider_loss::doubt_of;

const DAY_MS: u64 = 24 * HOUR_MS;

/// What was paid, and by whom.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Payment {
    /// A one-time request, by hand.
    Request,
    /// A Billing Period, by hand: its record is marked for payments by hand.
    PeriodByHand,
    /// A Billing Period, by the wallet's policy: its record holds no mark.
    PeriodByPolicy,
}

const PAYMENTS: [Payment; 3] = [
    Payment::Request,
    Payment::PeriodByHand,
    Payment::PeriodByPolicy,
];

/// A subscription of `every` years whose first Billing Period starts `ago_ms` before now.
fn yearly(w: &World, every: u64, ago_ms: u64) -> (paykit_sdk::RequestDraft, PeriodRef) {
    let start = (w.clock.now_ms() - ago_ms) / 1_000 * 1_000;
    let rule = AnchoredRule::new(start, every, Unit::Year).unwrap();
    let schedule = Recurrence::new(rule, start, None).unwrap();
    let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
    (monthly().with_recurrence(schedule), period)
}

async fn pay_by_hand(
    app: &mut Paykit,
    request: &RequestRef,
    period: Option<PeriodRef>,
    options: PayOptions,
) -> paykit_sdk::Result<PayOutcome> {
    match period {
        Some(period) => by_user(app, request, period, options).await,
        None => Box::pin(app.pay_request(request, options)).await.outcome,
    }
}

async fn pay_automatically(
    app: &mut Paykit,
    request: &RequestRef,
    period: Option<PeriodRef>,
) -> paykit_sdk::Result<PayOutcome> {
    match period {
        Some(period) => by_policy(app, request, period).await,
        None => {
            Box::pin(app.pay_request_automatically(request, PayOptions::default()))
                .await
                .outcome
        }
    }
}

/// The refusal of a preview of the payment, or `None` where it lists destinations.
async fn previewed(
    app: &mut Paykit,
    request: &RequestRef,
    period: Option<PeriodRef>,
    options: PayOptions,
) -> Option<paykit_sdk::PaykitError> {
    let shown = match period {
        Some(period) => Box::pin(app.period_destination_preview(request, &period, options)).await,
        None => Box::pin(app.request_destination_preview(request, options)).await,
    };
    match shown {
        Ok(listed) => {
            assert!(!listed.is_empty());
            None
        }
        Err(refused) => Some(refused),
    }
}

/// The doubt of a claim that may have been deleted by its age, and no other.
fn deleted_by_age(obligation: [u8; 32], step: Option<u64>) -> PaymentDoubt {
    let mut doubt = PaymentDoubt::default();
    doubt.obligation = obligation;
    doubt.step = step;
    doubt.claim_deleted_by_age = true;
    doubt
}

/// Bob's shop renews its certificate halfway, and the claim's age passes since now.
async fn age_passes(w: &World, wallets: &mut [(&str, &mut Paykit)], shop: &mut Paykit) {
    let start = w.clock.now_ms();
    w.clock.set_ms(start + 200 * DAY_MS);
    Box::pin(renew_all(w, wallets, shop)).await;
    w.clock.set_ms(start + MAX_CLAIM_AGE_MS + DAY_MS);
}

/// Another wallet of alice's paid `payment`, and the user marked it paid, or the method proved
/// it: `proven`. Once its claim is gone a new wallet joins. Returns that wallet, the request, its
/// Billing Period, if any, and the claim key.
async fn paid_before_joining(
    w: &World,
    payment: Payment,
    proven: bool,
) -> (Paykit, RequestRef, Option<PeriodRef>, [u8; 32]) {
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, period) = if payment == Payment::Request {
        let request = request_from(&mut shop, w.alice_id(), undated()).await;
        wallet.receive(None).await.unwrap();
        (request, None)
    } else {
        // Its first period is still under way once the claim is gone.
        let (draft, period) = yearly(w, 2, 0);
        let (request, _) = subscribed_to(w, &mut shop, &mut wallet, draft).await;
        (request, Some(period))
    };
    w.rail.next(Behaviour::Hang);
    let paid = if payment == Payment::PeriodByPolicy {
        pay_automatically(&mut wallet, &request, period).await
    } else {
        pay_by_hand(&mut wallet, &request, period, PayOptions::default()).await
    };
    let attempt = paid.unwrap().attempt_id();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    if proven {
        w.rail.settle(&attempt, true);
        let resumed = wallet.resume_payments().await.unwrap();
        assert!(
            matches!(resumed.as_slice(), [PayOutcome::Paid { .. }]),
            "{resumed:?}"
        );
    } else {
        wallet
            .resolve_attempt(&obligation, attempt, Resolution::Done, UserConfirmed::new())
            .await
            .unwrap();
    }
    drop(wallet);

    age_passes(w, &mut [], &mut shop).await;
    let mut later = w.wallet("later-wallet").await;
    later.receive(None).await.unwrap();
    (later, request, period, obligation)
}

/// How `app` lists the payment: paid, or maybe paid.
async fn listed(app: &Paykit, request: &RequestRef, period: Option<PeriodRef>) -> (bool, bool) {
    let view = app.request(request).await.unwrap();
    match period {
        Some(period) => {
            let shown = view.periods.iter().find(|p| p.billing_period == period);
            let shown = shown.expect("the period has a record");
            (shown.paid, shown.may_be_paid)
        }
        None => (
            view.status == RequestStatus::Paid,
            view.status == RequestStatus::MayBePaid,
        ),
    }
}

#[tokio::test]
async fn test_aged_claims_payment_marked_paid_without_a_proof_may_be_paid() {
    // The user marked a payment paid whose proof never came, and its claim, with no deadline,
    // is deleted by its age: a wallet that joins then finds nothing of it. It lists the payment
    // as maybe paid, pays it neither automatically nor by hand without the user's consent to
    // that doubt, and each new attempt needs a consent of its own.
    for payment in PAYMENTS {
        let w = World::new();
        let (mut later, request, period, obligation) =
            Box::pin(paid_before_joining(&w, payment, false)).await;
        assert_eq!(
            listed(&later, &request, period).await,
            (false, true),
            "{payment:?}"
        );
        let shown = later.request(&request).await.unwrap();
        let mut of_periods = shown.periods.iter().map(|period| &period.proof);
        assert!(shown.proof.is_none() && of_periods.all(Option::is_none));
        let automatic = pay_automatically(&mut later, &request, period).await;
        let automatic = automatic.unwrap_err();
        if payment == Payment::PeriodByHand {
            // Its record's mark refuses it first.
            assert_eq!(automatic.refusal(), Some(&Refusal::ManualOnly));
        } else {
            assert_eq!(
                doubt_of(&Err(automatic)),
                deleted_by_age(obligation, None),
                "{payment:?}"
            );
        }
        let refused = previewed(&mut later, &request, period, PayOptions::default()).await;
        let doubt = doubt_of(&Err(refused.expect("the preview shows the doubt")));
        assert_eq!(doubt, deleted_by_age(obligation, None), "{payment:?}");
        let refused = pay_by_hand(&mut later, &request, period, PayOptions::default()).await;
        assert_eq!(doubt_of(&refused), doubt, "{payment:?}");
        assert_eq!(w.rail.all_pay_calls().len(), 1, "{payment:?}");

        // The user's consent goes for one attempt, which the method refuses.
        let over = |doubt| PayOptions::default().with_may_be_paid_confirmed(doubt);
        let listed_again = previewed(&mut later, &request, period, over(doubt.clone())).await;
        assert!(listed_again.is_none(), "{payment:?}: {listed_again:?}");
        w.rail.next(Behaviour::Refuse);
        let failed = pay_by_hand(&mut later, &request, period, over(doubt)).await;
        assert!(
            matches!(failed, Ok(PayOutcome::Failed { .. })),
            "{payment:?}: {failed:?}"
        );
        let refused = pay_by_hand(&mut later, &request, period, PayOptions::default()).await;
        let doubt = doubt_of(&refused);
        assert_eq!(doubt, deleted_by_age(obligation, Some(2)), "{payment:?}");
        let paid = pay_by_hand(&mut later, &request, period, over(doubt)).await;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{payment:?}: {paid:?}"
        );
        let again = pay_by_hand(&mut later, &request, period, PayOptions::default()).await;
        assert_eq!(
            again.unwrap_err().refusal(),
            Some(&Refusal::AlreadyPaid),
            "{payment:?}"
        );
    }
}

#[tokio::test]
async fn test_aged_claims_payment_with_its_proof_stays_paid() {
    // The payment's proof is in its record, which outlives the claim: it is paid for the
    // wallet that joins later, whatever the user would confirm.
    for payment in PAYMENTS {
        let w = World::new();
        let (mut later, request, period, obligation) =
            Box::pin(paid_before_joining(&w, payment, true)).await;
        assert_eq!(
            listed(&later, &request, period).await,
            (true, false),
            "{payment:?}"
        );
        let over =
            PayOptions::default().with_may_be_paid_confirmed(deleted_by_age(obligation, None));
        for refused in [
            pay_automatically(&mut later, &request, period).await,
            pay_by_hand(&mut later, &request, period, PayOptions::default()).await,
            pay_by_hand(&mut later, &request, period, over).await,
        ] {
            assert_eq!(
                refused.unwrap_err().refusal(),
                Some(&Refusal::AlreadyPaid),
                "{payment:?}"
            );
        }
        assert_eq!(w.rail.all_pay_calls().len(), 1, "{payment:?}");
    }
}

/// The wallet holds an undated request sent at the world's start, its record marked for
/// payments by hand, as an attempt leaves it.
async fn marked_request(w: &World) -> (Paykit, Paykit, RequestRef, [u8; 32]) {
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = request_from(&mut shop, w.alice_id(), undated()).await;
    wallet.receive(None).await.unwrap();
    let mut record = request_record(w, &wallet, &request).await;
    record.manual_only = true;
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    write_payer_record(&mut wallet, &natural, &record).await;
    let app = wallet.app();
    let (payee, hash) = (app.blind(&request.payee), app.blind(&request.request_hash));
    let obligation = paykit_lib::derive::request_obligation_blinded(&payee, &hash, 0);
    (wallet, shop, request, obligation)
}

/// Halfway to the claim's age since `start`, the apps renew their certificates.
async fn renewed_halfway(w: &World, start: u64, wallet: &mut Paykit, shop: &mut Paykit) {
    w.clock.set_ms(start + 200 * DAY_MS);
    Box::pin(renew_all(w, &mut [("wallet", wallet)], shop)).await;
}

#[tokio::test]
async fn test_aged_claims_doubt_begins_with_the_claims_age() {
    // An attempt was made on the request as its record's mark says, and the Dispatch shows no
    // claim. No claim can have aged out a millisecond before the age has passed since the
    // request, so it is paid without a warning then; from the age on it may be paid.
    for (before_ms, doubtful) in [(1, false), (0, true)] {
        let w = World::new();
        let start = w.clock.now_ms();
        let (mut wallet, mut shop, request, obligation) = marked_request(&w).await;
        renewed_halfway(&w, start, &mut wallet, &mut shop).await;
        w.clock.set_ms(start + MAX_CLAIM_AGE_MS - before_ms);
        wallet.receive(None).await.unwrap();
        assert_eq!(
            listed(&wallet, &request, None).await,
            (false, doubtful),
            "{before_ms} ms before"
        );
        let refused = previewed(&mut wallet, &request, None, PayOptions::default()).await;
        assert_eq!(refused.is_some(), doubtful, "{before_ms} ms before");
        let paid = pay_by_hand(&mut wallet, &request, None, PayOptions::default()).await;
        if doubtful {
            assert_eq!(doubt_of(&paid), deleted_by_age(obligation, None));
        } else {
            assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        }
    }
}

#[tokio::test]
async fn test_aged_claims_claim_first_opened_past_the_age_may_be_a_new_one() {
    // The Dispatch shows a claim whose only attempt failed. One opened before the age had
    // passed since the request is the first there was, so it decides alone. One opened from
    // then on can stand where an earlier claim was deleted.
    for (before_ms, doubtful) in [(1, false), (0, true)] {
        let w = World::new();
        let start = w.clock.now_ms();
        let (mut wallet, mut shop, request, obligation) = marked_request(&w).await;
        renewed_halfway(&w, start, &mut wallet, &mut shop).await;
        w.clock.set_ms(start + MAX_CLAIM_AGE_MS - before_ms);
        let attempt = AttemptId::from_bytes([51; 16]).to_bytes();
        for op in [
            ClaimOp::attempt(obligation, 0, attempt, 300, None),
            ClaimOp::failed(obligation, 1, attempt),
        ] {
            let batch = OpBatch::new().op(op.kind());
            wallet.app_mut().submit_batch(batch).await.unwrap();
        }
        w.clock.advance_ms(HOUR_MS);
        let paid = pay_by_hand(&mut wallet, &request, None, PayOptions::default()).await;
        if doubtful {
            assert_eq!(doubt_of(&paid), deleted_by_age(obligation, Some(2)));
        } else {
            assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        }
    }
}

#[tokio::test]
async fn test_aged_claims_request_never_attempted_is_paid_without_a_warning() {
    // Every attempt on a one-time request marks its record. One without a mark was never
    // attempted, however old it is.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let request = request_from(&mut shop, w.alice_id(), undated()).await;
    wallet.receive(None).await.unwrap();
    age_passes(&w, &mut [("wallet", &mut wallet)], &mut shop).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(listed(&wallet, &request, None).await, (false, false));
    let paid = pay_by_hand(&mut wallet, &request, None, PayOptions::default()).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}

#[tokio::test]
async fn test_aged_claims_new_period_of_an_old_subscription_is_paid_automatically() {
    // Automatic payments start with the period, and only one by hand before it, which marks
    // the period's record. The record of a new period holds its details alone, so nothing was
    // paid earlier, although the subscription is older than a claim gets.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    age_passes(&w, &mut [("wallet", &mut wallet)], &mut shop).await;
    let now = w.clock.now_ms();
    let schedule = wallet.request(&request).await.unwrap().recurrence.unwrap();
    let period = PeriodRef::from(schedule.lookup(now).unwrap().unwrap());
    paid_automatically_on_its_details(&w, &mut shop, &mut wallet, request, sale, period).await;
}

#[tokio::test]
async fn test_aged_claims_period_older_than_its_subscription_is_paid_automatically() {
    // A subscription made now, whose Billing Period under way began longer ago than a claim
    // gets: nothing can have been paid before it was requested.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let (draft, period) = yearly(&w, 2, MAX_CLAIM_AGE_MS + 50 * DAY_MS);
    let (request, sale) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
    paid_automatically_on_its_details(&w, &mut shop, &mut wallet, request, sale, period).await;
}

async fn paid_automatically_on_its_details(
    w: &World,
    shop: &mut Paykit,
    wallet: &mut Paykit,
    request: RequestRef,
    sale: [u8; 32],
    period: PeriodRef,
) {
    let sent = details(period, "lnbc1details", w.clock.now_ms() + DAY_MS);
    shop.send_period_details(&sale, sent).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(listed(wallet, &request, Some(period)).await, (false, false));
    let paid = pay_automatically(wallet, &request, Some(period)).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}
