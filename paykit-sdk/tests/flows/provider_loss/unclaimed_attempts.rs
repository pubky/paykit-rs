//! A payment handed off before a provider loss whose claim the new service doesn't hold: the
//! user closes it once no own app can bring that claim any more, where the payment method
//! can't tell its outcome, and the payee's receipt closes one a restore brought back (Paykit
//! spec 7.2, 7.3, 8.4; Dispatch spec 12.6).

use std::sync::Arc;

use paykit_sdk::rail::{Behaviour, FAKE_LONGEST_COMPLETION_MS, FAKE_PAYMENT_TIME_TOLERANCE_MS};
use paykit_sdk::{
    AttemptId, NotNowReason, PayOptions, PayOutcome, Paykit, PaykitConfig, PaykitError, Rail,
    RailDeclaration, Refusal, RequestRef, RequestStatus, Resolution, Stage,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_core::claims::{ClaimStatus, RECONCILIATION_MS};

use super::alarm_end::{claim_shown, requested, Requested};
use super::{
    declare_loss, doubt_of, executions, follow_loss, kept_loss, restored_handoff_without_a_claim,
    stage_of, status,
};
use crate::allowance_executor::ForgetfulStore;
use crate::common::{draft, over_hold, request_from, store, World, HOUR_MS};

/// Alice's wallet hands off its payment of a request, which the method leaves pending, and
/// keeps no evidence of the claim. Her phone read that claim. The provider is lost, and the
/// wallet follows it to the new service, which then holds no claim of the request.
async fn handed_off_then_lost(w: &World) -> (Paykit, Paykit, Requested, AttemptId) {
    let kept = Arc::new(ForgetfulStore::default());
    let storage = Arc::clone(&kept) as Arc<dyn StateStore>;
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut phone = w.wallet("phone").await;
    let asked = requested(w, [&mut wallet, &mut phone]).await;
    let attempt = hands_off(w, &mut wallet, &asked.request).await;
    let (shown, _) = claim_shown(&mut phone, &asked).await;
    assert_eq!(shown, ClaimStatus::Attempting);
    kept.forget_claim(&asked.obligation);
    w.clock.advance_ms(60_000);
    declare_loss(w);
    follow_loss(&mut wallet).await;
    assert!(no_claim(&mut wallet, &asked.obligation).await);
    (wallet, phone, asked, attempt)
}

/// The attempt of a payment of `request` the method leaves pending.
async fn hands_off(w: &World, wallet: &mut Paykit, request: &RequestRef) -> AttemptId {
    w.rail.next(Behaviour::Hang);
    let paid = wallet.pay_request(request, PayOptions::default()).await;
    match paid.outcome.unwrap() {
        PayOutcome::Pending { attempt_id, .. } => attempt_id,
        other => panic!("not left pending: {other:?}"),
    }
}

/// Whether the service holds no claim for `obligation`.
async fn no_claim(app: &mut Paykit, obligation: &[u8; 32]) -> bool {
    let read = app.app_mut().read_claim(obligation).await;
    read.unwrap().is_none()
}

/// A method that can't tell what became of a payment handed off to it.
fn method_cannot_tell(w: &World) {
    w.rail.set_declaration(RailDeclaration::new(
        FAKE_LONGEST_COMPLETION_MS,
        FAKE_PAYMENT_TIME_TOLERANCE_MS,
    ));
}

/// The user's resolution of `attempt` as `resolution`.
async fn resolve(
    wallet: &mut Paykit,
    obligation: &[u8; 32],
    attempt: AttemptId,
    resolution: Resolution,
) -> paykit_sdk::Result<()> {
    let confirmed = UserConfirmed::new();
    let resolved = wallet.resolve_attempt(obligation, attempt, resolution, confirmed);
    resolved.await
}

/// Whether a resume tells that nothing knows the outcome of `attempt`.
async fn told_uncertain(wallet: &mut Paykit, attempt: AttemptId) -> bool {
    let told = wallet.resume_payments().await.unwrap();
    told.iter()
        .any(|o| matches!(o, PayOutcome::Uncertain { attempt_id, .. } if *attempt_id == attempt))
}

/// Sets the clock to just before the end of the loss's window, where the attempt stays open
/// whatever the user says of it, and then to that end.
async fn refused_until_the_window_is_over(
    w: &World,
    wallet: &mut Paykit,
    asked: &Requested,
    attempt: AttemptId,
) {
    assert!(told_uncertain(wallet, attempt).await);
    let over_ms = kept_loss(wallet).await.uncertain_until_ms();
    assert!(over_ms > w.clock.now_ms() + 1);
    w.clock.set_ms(over_ms - 1);
    for resolution in [Resolution::Done, Resolution::Failed] {
        let refused = resolve(wallet, &asked.obligation, attempt, resolution).await;
        let refused = refused.unwrap_err();
        assert!(
            matches!(
                refused.refusal(),
                Some(Refusal::NotNow(NotNowReason::ReadAgain(_)))
            ),
            "{resolution:?}: {refused:?}"
        );
    }
    assert_eq!(stage_of(wallet, &attempt).await, Stage::Paying);
    assert!(told_uncertain(wallet, attempt).await);
    w.clock.set_ms(over_ms);
    let unknown = resolve(wallet, &asked.obligation, attempt, Resolution::Unknown).await;
    assert_eq!(unknown.unwrap_err().refusal(), Some(&Refusal::NotFound));
    assert_eq!(stage_of(wallet, &attempt).await, Stage::Paying);
}

/// The user says it was paid: the attempt is over, and nothing pays the request again.
#[tokio::test]
async fn test_unclaimed_attempt_the_user_closes_as_paid_after_the_window() {
    let w = World::new();
    method_cannot_tell(&w);
    let (mut wallet, _phone, asked, attempt) = handed_off_then_lost(&w).await;
    refused_until_the_window_is_over(&w, &mut wallet, &asked, attempt).await;
    let resolved = resolve(&mut wallet, &asked.obligation, attempt, Resolution::Done).await;
    resolved.unwrap();
    assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
    assert!(!told_uncertain(&mut wallet, attempt).await);

    let loss = kept_loss(&wallet).await;
    wallet
        .confirm_not_paid_before_loss(&asked.obligation, &loss, UserConfirmed::new())
        .await
        .unwrap();
    let options = over_hold(&wallet, &asked.request).await;
    let again = wallet.pay_request(&asked.request, options).await.outcome;
    assert_eq!(
        again.as_ref().err().and_then(PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{again:?}"
    );
    assert_eq!(executions(&w), 1);
}

/// The user says it wasn't paid: the request is paid again, once the user confirmed the doubt
/// the loss leaves, as for a restored handoff.
#[tokio::test]
async fn test_unclaimed_attempt_the_user_closes_as_not_paid_after_the_window() {
    let w = World::new();
    method_cannot_tell(&w);
    let (mut wallet, _phone, asked, attempt) = handed_off_then_lost(&w).await;
    refused_until_the_window_is_over(&w, &mut wallet, &asked, attempt).await;
    let options = over_hold(&wallet, &asked.request).await;
    let open = wallet.pay_request(&asked.request, options.clone()).await;
    assert_eq!(
        open.outcome.unwrap_err().refusal(),
        Some(&Refusal::PaymentInProgress)
    );
    let resolved = resolve(&mut wallet, &asked.obligation, attempt, Resolution::Failed).await;
    resolved.unwrap();
    assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
    assert!(!told_uncertain(&mut wallet, attempt).await);

    let refused = wallet
        .pay_request(&asked.request, options.clone())
        .await
        .outcome;
    let doubt = doubt_of(&refused);
    assert!(doubt.before_loss.is_some(), "{refused:?}");
    assert_eq!(executions(&w), 1);
    let options = options.with_may_be_paid_confirmed(doubt);
    let paid = wallet.pay_request(&asked.request, options).await.outcome;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(executions(&w), 2);
}

/// Within the window the phone brings the claim: the attempt is resolved on it at once.
#[tokio::test]
async fn test_unclaimed_attempt_is_closed_on_the_claim_another_app_brings() {
    let w = World::new();
    method_cannot_tell(&w);
    let (mut wallet, mut phone, asked, attempt) = handed_off_then_lost(&w).await;
    let refused = resolve(&mut wallet, &asked.obligation, attempt, Resolution::Done).await;
    assert!(matches!(
        refused.unwrap_err().refusal(),
        Some(Refusal::NotNow(_))
    ));
    follow_loss(&mut phone).await;
    assert_eq!(
        claim_shown(&mut wallet, &asked).await.0,
        ClaimStatus::Attempting
    );
    let resolved = resolve(&mut wallet, &asked.obligation, attempt, Resolution::Done).await;
    resolved.unwrap();
    assert_eq!(
        claim_shown(&mut wallet, &asked).await.0,
        ClaimStatus::Settled
    );
    assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
}

/// The phone settled the claim, and its service deleted it in its own time before the wallet
/// ran again. No loss took it, so the user can't close the attempt on the wallet, whether it
/// was made with no loss or after one.
#[tokio::test]
async fn test_unclaimed_attempt_no_loss_took_the_claim_of_is_not_the_users_to_close() {
    for after_a_loss in [false, true] {
        let w = World::new();
        method_cannot_tell(&w);
        let mut wallet = w.wallet("wallet").await;
        let mut phone = w.wallet("phone").await;
        let mut shop = w.shop().await;
        if after_a_loss {
            declare_loss(&w);
            follow_loss(&mut wallet).await;
            follow_loss(&mut phone).await;
            let over_ms = kept_loss(&wallet).await.uncertain_until_ms();
            w.clock.set_ms(over_ms + HOUR_MS);
            // The invitation was lost with the service.
            wallet.app_mut().invite(&w.bob_id()).await.unwrap();
        }
        let deadline = w.clock.now_ms() + 24 * HOUR_MS;
        let terms = draft("1", w.clock.now_ms()).with_proposal_expires_at_ms(deadline);
        let request = request_from(&mut shop, w.alice_id(), terms).await;
        wallet.receive(None).await.unwrap();
        assert_eq!(status(&wallet, &request).await, RequestStatus::Open);
        let attempt = hands_off(&w, &mut wallet, &request).await;
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        w.clock.advance_ms(2 * HOUR_MS);
        phone.receive(None).await.unwrap();
        let settled = resolve(&mut phone, &obligation, attempt, Resolution::Done).await;
        settled.unwrap();
        w.clock.set_ms(deadline + RECONCILIATION_MS + HOUR_MS);
        assert!(no_claim(&mut wallet, &obligation).await, "{after_a_loss}");
        for resolution in [Resolution::Done, Resolution::Failed] {
            let refused = resolve(&mut wallet, &obligation, attempt, resolution).await;
            assert_eq!(
                refused.unwrap_err().refusal(),
                Some(&Refusal::NotFound),
                "{after_a_loss}, {resolution:?}"
            );
        }
        assert_eq!(stage_of(&wallet, &attempt).await, Stage::Paying);
    }
}

/// A method that knows decides by itself, in the window as after it: nothing waits for the
/// user.
#[tokio::test]
async fn test_unclaimed_attempt_is_decided_by_a_method_that_knows() {
    for paid in [true, false] {
        let w = World::new();
        let (mut wallet, _phone, asked, attempt) = handed_off_then_lost(&w).await;
        w.rail.settle(&attempt, paid);
        let told = wallet.resume_payments().await.unwrap();
        assert!(
            told.iter().any(|outcome| match outcome {
                PayOutcome::Paid { attempt_id, .. } => paid && *attempt_id == attempt,
                PayOutcome::Failed { attempt_id, .. } => !paid && *attempt_id == attempt,
                _ => false,
            }),
            "{paid}: {told:?}"
        );
        assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
        w.clock
            .set_ms(kept_loss(&wallet).await.uncertain_until_ms());
        for resolution in [Resolution::Done, Resolution::Failed] {
            let refused = resolve(&mut wallet, &asked.obligation, attempt, resolution).await;
            assert_eq!(
                refused.unwrap_err().refusal(),
                Some(&Refusal::NotFound),
                "{paid}, {resolution:?}"
            );
        }
        let made = wallet.payments().await.unwrap().remove(0);
        assert_eq!(made.paid_by_method, paid);
    }
}

/// The shop's record of its sale of `request`.
async fn sale_of(shop: &Paykit, request: &RequestRef) -> [u8; 32] {
    let sales = shop.payee_activity().await.unwrap();
    let sale = sales
        .into_iter()
        .find(|sale| sale.request_hash == Some(request.request_hash));
    sale.expect("the sale").record
}

/// The shop credits its sale of `request`, and `payer` receives the receipt.
async fn receipted(w: &World, shop: &mut Paykit, payer: &mut Paykit, request: &RequestRef) {
    let sale = sale_of(shop, request).await;
    let receipt = shop.confirm_payment(&sale).await.unwrap().unwrap();
    w.clock.advance_ms(11 * 60_000);
    payer.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().flush_message(&receipt).await.unwrap();
    payer.receive(None).await.unwrap();
    assert!(payer.request(request).await.unwrap().receipt.is_some());
}

/// The wallet is backed up with a payment in flight, which it then sees made, and its proof
/// sent. After a provider loss it is restored from that backup: no claim and no method tells
/// of the payment, and the payee's receipt of it, which came at the lost service or comes at
/// the new one, ends it at the next resume.
#[tokio::test]
async fn test_unclaimed_attempt_restored_is_finished_by_its_receipt() {
    for receipted_before in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let kept = Arc::new(ForgetfulStore::default());
        let storage = Arc::clone(&kept) as Arc<dyn StateStore>;
        let mut laptop = w.wallet_on("laptop", storage).await;
        let mut shop = w.shop().await;
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let attempt = hands_off(&w, &mut wallet, &request).await;
        let backup = wallet.backup().await.unwrap();
        w.rail.settle(&attempt, true);
        wallet.resume_payments().await.unwrap();
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        shop.receive(None).await.unwrap();
        laptop.receive(None).await.unwrap();
        if receipted_before {
            receipted(&w, &mut shop, &mut laptop, &request).await;
        }
        // The laptop brings the payment's record to the new service, and no claim.
        let claim = laptop.app().claim_evidence(&obligation).await.unwrap();
        if claim.is_some() {
            kept.forget_claim(&obligation);
        }
        method_cannot_tell(&w);
        drop(wallet);
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_loss(&mut laptop).await;
        let mut wallet = Paykit::restore(
            w.env(&w.alice, store()),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        follow_loss(&mut wallet).await;
        wallet.receive(None).await.unwrap();
        assert!(no_claim(&mut wallet, &obligation).await);
        if !receipted_before {
            assert!(told_uncertain(&mut wallet, attempt).await);
            assert_eq!(stage_of(&wallet, &attempt).await, Stage::Paying);
            receipted(&w, &mut shop, &mut wallet, &request).await;
        }
        assert!(
            !told_uncertain(&mut wallet, attempt).await,
            "{receipted_before}"
        );
        assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
        assert_eq!(status(&wallet, &request).await, RequestStatus::Paid);
        assert_eq!(executions(&w), 1);
    }
}

/// The user pays again beside a restored handoff nothing tells of. The payee's receipt of
/// the second payment says nothing of the first, which stays open.
#[tokio::test]
async fn test_unclaimed_attempt_restored_stays_open_at_a_receipt_of_another() {
    let (w, mut wallet, mut shop, request, first) = restored_handoff_without_a_claim(false).await;
    assert!(told_uncertain(&mut wallet, first).await);
    let options = over_hold(&wallet, &request).await;
    let refused = wallet.pay_request(&request, options.clone()).await.outcome;
    let options = options.with_may_be_paid_confirmed(doubt_of(&refused));
    let paid = wallet.pay_request(&request, options).await.outcome;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    shop.receive(None).await.unwrap();
    receipted(&w, &mut shop, &mut wallet, &request).await;
    assert!(told_uncertain(&mut wallet, first).await);
    assert_eq!(stage_of(&wallet, &first).await, Stage::Paying);
}
