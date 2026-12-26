//! A payment handed off before a provider loss whose claim the new service doesn't hold: the
//! user closes it once no own app can bring that claim any more, where the payment method
//! can't tell its outcome, and the payee's receipt closes one a restore brought back (Paykit
//! spec 7.2, 7.3, 8.4; Dispatch spec 12.6).

use std::sync::Arc;

use paykit_lib::derive::natural_key;
use paykit_sdk::rail::{Behaviour, FAKE_LONGEST_COMPLETION_MS, FAKE_PAYMENT_TIME_TOLERANCE_MS};
use paykit_sdk::{
    AppScopes, AttemptId, CommitOutcome, NotNowReason, PayOptions, PayOutcome, Paykit,
    PaykitBackup, PaykitConfig, PaykitError, Rail, RailDeclaration, ReceiptsOf, Refusal,
    RequestRef, RequestStatus, Resolution, Stage,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::transport::Transport;
use pubky_dispatch_core::claims::{ClaimStatus, Outcome, RECONCILIATION_MS};
use pubky_dispatch_core::http::ErrorCode;

use super::alarm_end::{claim_shown, requested, Requested};
use super::billing_periods::{into, pay_over_the_doubt};
use super::{
    declare_loss, doubt_of, executions, follow_loss, kept_loss, restored,
    restored_handoff_without_a_claim, stage_of, status,
};
use crate::allowance_executor::ForgetfulStore;
use crate::common::{
    draft, finish_listing, over_hold, request_from, store, FinishRestore, ReadHook, World, HOUR_MS,
};
use crate::held_request::meanwhile;
use crate::journal_rows::row;
use crate::offline_public::uncertain_with_no_claim;
use crate::period_payments::{
    by_policy, by_user, early, february, january, monthly, natural_target, payer_record,
    period_natural, subscribed_to, write_payer_record,
};
use crate::restore::restored_over;

/// Alice's wallet hands off its payment of a request, which the method leaves pending, and
/// keeps no evidence of the claim. Her phone read that claim. The provider is lost, and the
/// wallet follows it to the new service, which then holds no claim of the request.
async fn handed_off_then_lost(w: &World) -> (Paykit, Paykit, Requested, AttemptId) {
    handed_off_then_lost_beside(w, true).await
}

/// [`handed_off_then_lost`], where the phone read the claim only if `phone_read_it`.
async fn handed_off_then_lost_beside(
    w: &World,
    phone_read_it: bool,
) -> (Paykit, Paykit, Requested, AttemptId) {
    let kept = Arc::new(ForgetfulStore::default());
    let storage = Arc::clone(&kept) as Arc<dyn StateStore>;
    let wallet = w.wallet_on("wallet", storage).await;
    hands_off_and_loses(w, (wallet, &kept), phone_read_it).await
}

/// [`handed_off_then_lost_beside`], by `wallet` on the store `kept`.
async fn hands_off_and_loses(
    w: &World,
    (mut wallet, kept): (Paykit, &ForgetfulStore),
    phone_read_it: bool,
) -> (Paykit, Paykit, Requested, AttemptId) {
    let mut phone = w.wallet("phone").await;
    let asked = requested(w, [&mut wallet, &mut phone]).await;
    let attempt = hands_off(w, &mut wallet, &asked.request).await;
    if phone_read_it {
        let (shown, _) = claim_shown(&mut phone, &asked).await;
        assert_eq!(shown, ClaimStatus::Attempting);
    }
    kept.forget_claim(&asked.obligation);
    w.clock.advance_ms(60_000);
    declare_loss(w);
    follow_loss(&mut wallet).await;
    assert!(no_claim(&mut wallet, &asked.obligation).await);
    (wallet, phone, asked, attempt)
}

/// The attempt of a payment of `request` the method leaves pending.
async fn hands_off(w: &World, wallet: &mut Paykit, request: &RequestRef) -> AttemptId {
    hands_off_with(w, wallet, request, PayOptions::default()).await
}

async fn hands_off_with(
    w: &World,
    wallet: &mut Paykit,
    request: &RequestRef,
    options: PayOptions,
) -> AttemptId {
    w.rail.next(Behaviour::Hang);
    let paid = wallet.pay_request(request, options).await;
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
    assert_eq!(row(wallet, &attempt).await.1, "open");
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

/// The user closes the attempt, and a backup that still shows it open is then restored over the
/// wallet. The attempt stays closed as the user said, with no doubt of its own beside the
/// loss's: one closed as paid is never paid again, and one closed as not paid leaves the
/// request to be paid (Paykit spec 7.2, "What a restore loses").
#[tokio::test]
async fn test_unclaimed_attempt_the_user_closed_stays_closed_at_a_restore_in_place() {
    for resolution in [Resolution::Done, Resolution::Failed] {
        let w = World::new();
        method_cannot_tell(&w);
        let kept = Arc::new(ForgetfulStore::default());
        let storage = Arc::clone(&kept) as Arc<dyn StateStore>;
        let wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
        let (mut wallet, _phone, asked, attempt) =
            hands_off_and_loses(&w, (wallet, &kept), true).await;
        refused_until_the_window_is_over(&w, &mut wallet, &asked, attempt).await;
        let backup = wallet.backup().await.unwrap();
        let resolved = resolve(&mut wallet, &asked.obligation, attempt, resolution).await;
        resolved.unwrap();
        drop(wallet);

        let mut wallet = restored_over(&w, &backup, storage).await.unwrap();
        assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
        finish_listing(&mut wallet).await;
        wallet.reconcile().await.unwrap();
        wallet.finish_restore().await.unwrap();
        assert!(!told_uncertain(&mut wallet, attempt).await);
        assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);

        if resolution == Resolution::Done {
            let loss = kept_loss(&wallet).await;
            wallet
                .confirm_not_paid_before_loss(&asked.obligation, &loss, UserConfirmed::new())
                .await
                .unwrap();
        }
        let options = over_hold(&wallet, &asked.request).await;
        let refused = wallet
            .pay_request(&asked.request, options.clone())
            .await
            .outcome;
        if resolution == Resolution::Done {
            assert_eq!(
                refused.as_ref().err().and_then(PaykitError::refusal),
                Some(&Refusal::AlreadyPaid),
                "{refused:?}"
            );
            assert_eq!(executions(&w), 1);
            continue;
        }
        let doubt = doubt_of(&refused);
        assert!(doubt.before_loss.is_some(), "{doubt:?}");
        assert!(doubt.restored.is_empty(), "{doubt:?}");
        let options = options.with_may_be_paid_confirmed(doubt);
        let paid = wallet.pay_request(&asked.request, options).await.outcome;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        assert_eq!(executions(&w), 2);
    }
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

/// How the user's other attempt ends, or that it is still open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Other {
    Open,
    NotPaid,
    Paid,
}

/// What the user confirms to pay `request` over the doubt the loss leaves.
pub(super) async fn over_the_doubt(app: &mut Paykit, request: &RequestRef) -> PayOptions {
    let options = over_hold(app, request).await;
    let refused = app.pay_request(request, options.clone()).await.outcome;
    options.with_may_be_paid_confirmed(doubt_of(&refused))
}

/// `app` starts to pay `request` over the doubt the loss leaves, and waits before the handoff.
pub(super) async fn waits_before_its_handoff(app: &mut Paykit, request: &RequestRef) -> AttemptId {
    let options = over_the_doubt(app, request).await;
    let staged = app
        .pay_request_staged(request, options, |_| async { CommitOutcome::Pending })
        .await;
    match staged.outcome.unwrap() {
        PayOutcome::Pending { attempt_id, .. } => attempt_id,
        other => panic!("not left waiting: {other:?}"),
    }
}

/// `app`'s waiting attempt ends as `other` says.
async fn ends(app: &mut Paykit, waiting: AttemptId, other: Other) {
    let ended = match other {
        Other::Open => return,
        Other::NotPaid => app.fail_staged_attempt(waiting, "no order".into()).await,
        Other::Paid => app.fund_staged_attempt(waiting).await,
    };
    let ended = ended.unwrap();
    assert!(
        match other {
            Other::Paid => matches!(ended, PayOutcome::Paid { .. }),
            _ => matches!(ended, PayOutcome::Failed { .. }),
        },
        "{other:?}: {ended:?}"
    );
}

/// The user can't say `attempt` was paid while the claim shows another app's open: `wallet`
/// keeps it open, and the request unpaid.
async fn refused_beside_an_open_one(
    wallet: &mut Paykit,
    request: &RequestRef,
    obligation: &[u8; 32],
    attempt: AttemptId,
) {
    let refused = resolve(wallet, obligation, attempt, Resolution::Done).await;
    let refused = refused.unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::NotNow(NotNowReason::ReadAgain(_)))
        ),
        "{refused:?}"
    );
    assert_eq!(stage_of(wallet, &attempt).await, Stage::Paying);
    assert_ne!(status(wallet, request).await, RequestStatus::Paid);
}

/// After the window the phone, which knows of no claim, starts to pay the request too. The
/// user's word that the wallet's attempt was paid would leave that one going, so it counts
/// only once it ended, also when it paid. That it wasn't paid says nothing of the phone's. The
/// wallet made the attempt itself, or was `restored` since.
async fn closed_beside_the_phones(restored_since: bool, other: Other) {
    let w = World::new();
    method_cannot_tell(&w);
    let (mut wallet, mut phone, asked, attempt) = handed_off_then_lost_beside(&w, false).await;
    w.clock
        .set_ms(kept_loss(&wallet).await.uncertain_until_ms());
    if restored_since {
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        wallet = restored(&w, &backup).await;
        wallet.receive(None).await.unwrap();
        wallet.reconcile().await.unwrap();
    }
    assert_eq!(wallet.payments().await.unwrap()[0].restored, restored_since);
    follow_loss(&mut phone).await;
    let waiting = waits_before_its_handoff(&mut phone, &asked.request).await;
    refused_beside_an_open_one(&mut wallet, &asked.request, &asked.obligation, attempt).await;
    ends(&mut phone, waiting, other).await;
    wallet.receive(None).await.unwrap();
    let said = match other {
        Other::Open => Resolution::Failed,
        _ => Resolution::Done,
    };
    let resolved = resolve(&mut wallet, &asked.obligation, attempt, said).await;
    assert!(resolved.is_ok(), "{other:?}: {resolved:?}");
    assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
    let shown = claim_shown(&mut wallet, &asked).await.0;
    assert_eq!(
        shown,
        match other {
            Other::Open => ClaimStatus::Attempting,
            Other::NotPaid => ClaimStatus::Free,
            Other::Paid => ClaimStatus::Settled,
        }
    );
    assert_eq!(executions(&w), 1 + u64::from(other == Other::Paid));
}

#[tokio::test]
async fn test_unclaimed_attempt_is_not_closed_as_paid_beside_an_open_one() {
    for other in [Other::Open, Other::NotPaid, Other::Paid] {
        closed_beside_the_phones(false, other).await;
    }
}

/// The phone starts its payment right after the wallet read the claim, so nothing is open when
/// the wallet judges the user's word. The record's update goes only on the claim as it was
/// read: nothing is written, and the next call finds the phone's payment open.
#[tokio::test]
async fn test_unclaimed_attempt_is_not_closed_as_paid_over_one_opened_since_the_read() {
    let w = World::new();
    method_cannot_tell(&w);
    let kept = Arc::new(ForgetfulStore::default());
    let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    let mut wallet = w
        .join_through(
            &w.alice,
            "wallet",
            AppScopes::new().pay().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&kept) as Arc<dyn StateStore>,
            Arc::clone(&reads) as Arc<dyn Transport>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let (mut wallet, mut phone, asked, attempt) =
        hands_off_and_loses(&w, (wallet, &kept), false).await;
    w.clock
        .set_ms(kept_loss(&wallet).await.uncertain_until_ms());
    follow_loss(&mut phone).await;
    wallet.receive(None).await.unwrap();
    let request = asked.request;
    reads.after_read("/claims/", move || {
        meanwhile(async move {
            waits_before_its_handoff(&mut phone, &request).await;
        })
    });
    let refused = resolve(&mut wallet, &asked.obligation, attempt, Resolution::Done).await;
    assert!(reads.fired());
    assert!(
        matches!(&refused, Err(PaykitError::Client(e)) if e.code() == Some(ErrorCode::Conflict)),
        "{refused:?}"
    );
    refused_beside_an_open_one(&mut wallet, &asked.request, &asked.obligation, attempt).await;
}

#[tokio::test]
async fn test_unclaimed_attempt_restored_is_not_closed_as_paid_beside_an_open_one() {
    for other in [Other::Open, Other::NotPaid, Other::Paid] {
        closed_beside_the_phones(true, other).await;
    }
}

/// Beside a second attempt the wallet itself started, the user's word is taken at once, as it
/// ends that attempt: it still waited for its handoff, and pays nothing.
#[tokio::test]
async fn test_unclaimed_attempt_closed_as_paid_ends_the_wait_of_the_wallets_other_one() {
    let (w, mut wallet, _shop, request, first) = restored_handoff_without_a_claim(false).await;
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let waiting = waits_before_its_handoff(&mut wallet, &request).await;
    let resolved = resolve(&mut wallet, &obligation, first, Resolution::Done).await;
    resolved.unwrap();
    let refused = wallet.fund_staged_attempt(waiting).await.unwrap_err();
    assert!(
        matches!(
            refused.refusal(),
            Some(Refusal::AttemptFailed(why)) if **why == Refusal::AlreadyPaid
        ),
        "{refused:?}"
    );
    assert_eq!(executions(&w), 1);
    assert_eq!(status(&wallet, &request).await, RequestStatus::Paid);
}

/// The wallet's second attempt was handed off already when the user says the first one paid.
/// What the method tells of it later is still recorded and told, so the user sees both
/// payments if both were made.
#[tokio::test]
async fn test_unclaimed_attempt_closed_as_paid_leaves_the_other_ones_outcome_to_be_told() {
    for paid in [true, false] {
        let (w, mut wallet, _shop, request, first) = restored_handoff_without_a_claim(false).await;
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        let options = over_the_doubt(&mut wallet, &request).await;
        let second = hands_off_with(&w, &mut wallet, &request, options).await;
        let resolved = resolve(&mut wallet, &obligation, first, Resolution::Done).await;
        resolved.unwrap();
        assert_eq!(stage_of(&wallet, &second).await, Stage::Paying);

        w.rail.settle(&second, paid);
        let told = wallet.resume_payments().await.unwrap();
        assert!(
            told.iter().any(|outcome| match outcome {
                PayOutcome::Paid { attempt_id, .. } => paid && *attempt_id == second,
                PayOutcome::Failed { attempt_id, .. } => !paid && *attempt_id == second,
                _ => false,
            }),
            "{paid}: {told:?}"
        );
        let claim = wallet.app_mut().read_claim(&obligation).await.unwrap();
        let shown = claim
            .unwrap()
            .view
            .attempt(&second.to_bytes())
            .unwrap()
            .outcome;
        assert_eq!(shown, if paid { Outcome::Done } else { Outcome::Failed });
        let payments = wallet.payments().await.unwrap();
        assert_eq!(payments.len(), 2);
        assert!(payments.iter().all(|p| p.stage == Stage::Finished));
        let made = payments.iter().find(|p| p.attempt_id == second).unwrap();
        assert_eq!(made.paid_by_method, paid);
        assert_eq!(status(&wallet, &request).await, RequestStatus::Paid);
        assert_eq!(w.rail.pay_calls(&second), 1);
    }
}

/// The phone settled the claim, and its service deleted it in its own time before the wallet
/// ran again. No loss took it, so no app can bring it back: the user closes the attempt on the
/// wallet too, whether it was made with no loss or after one.
#[tokio::test]
async fn test_unclaimed_attempt_no_loss_took_the_claim_of_is_the_users_to_close() {
    for (after_a_loss, resolution) in [
        (false, Resolution::Done),
        (false, Resolution::Failed),
        (true, Resolution::Done),
        (true, Resolution::Failed),
    ] {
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
        wallet.receive(None).await.unwrap();
        assert!(no_claim(&mut wallet, &obligation).await, "{after_a_loss}");
        let resolved = resolve(&mut wallet, &obligation, attempt, resolution).await;
        assert!(
            resolved.is_ok(),
            "{after_a_loss}, {resolution:?}: {resolved:?}"
        );
        assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
        assert_eq!(executions(&w), 1);
    }
}

/// A payment made offline and never recorded had no claim at the lost service that another app
/// could bring: the user closes it within the loss's window too.
#[tokio::test]
async fn test_unclaimed_attempt_made_offline_is_closed_within_the_window() {
    for resolution in [Resolution::Done, Resolution::Failed] {
        let (w, mut wallet, entry) = uncertain_with_no_claim().await;
        w.clock.advance_ms(60_000);
        declare_loss(&w);
        follow_loss(&mut wallet).await;
        assert!(told_uncertain(&mut wallet, entry.attempt_id).await);
        assert!(w.clock.now_ms() < kept_loss(&wallet).await.uncertain_until_ms());
        let resolved = resolve(&mut wallet, &entry.obligation, entry.attempt_id, resolution).await;
        assert!(resolved.is_ok(), "{resolution:?}: {resolved:?}");
        assert_eq!(
            stage_of(&wallet, &entry.attempt_id).await,
            Stage::Finished,
            "{resolution:?}"
        );
        assert_eq!(executions(&w), 1);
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
    credits(w, shop, payer, &sale).await;
    assert!(payer.request(request).await.unwrap().receipt.is_some());
}

/// The shop credits the payment of `sale`, its record, and `payer` receives the receipt.
async fn credits(w: &World, shop: &mut Paykit, payer: &mut Paykit, sale: &[u8; 32]) {
    let receipt = shop.confirm_payment(sale).await.unwrap().unwrap();
    w.clock.advance_ms(11 * 60_000);
    payer.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().flush_message(&receipt).await.unwrap();
    payer.receive(None).await.unwrap();
}

/// The payer's record of `request`.
fn request_natural(request: &RequestRef) -> Vec<u8> {
    natural_key::request_record(&request.payee, &request.request_hash)
}

/// The payer's record at `natural` as an own app that never saw the proof writes it: the
/// payee's receipt is all it holds of the payment (Paykit wire 4.11), beside the
/// `manual_only` of a payment made by hand, which no later write drops (Paykit wire 5.3).
async fn holds_the_receipt_alone(w: &World, app: &mut Paykit, natural: &[u8]) {
    let mut record = payer_record(w, app, natural).await.unwrap();
    assert!(record.receipt.is_some() && record.proof.is_some());
    assert!(record.manual_only);
    record.proof = None;
    record.status = None;
    write_payer_record(app, natural, &record).await;
}

/// The provider is lost, and the method can't tell what became of any payment. The laptop, on
/// `kept`, brings its records to the new service and no claim of `obligation`. Alice's wallet
/// is restored there from `backup`.
pub(super) async fn restored_with_no_claim(
    w: &World,
    laptop: (&mut Paykit, &ForgetfulStore),
    obligation: &[u8; 32],
    backup: &PaykitBackup,
) -> Paykit {
    restored_with_no_claim_on(w, laptop, obligation, backup, store()).await
}

/// [`restored_with_no_claim`], where the wallet is restored into `storage`.
async fn restored_with_no_claim_on(
    w: &World,
    (laptop, kept): (&mut Paykit, &ForgetfulStore),
    obligation: &[u8; 32],
    backup: &PaykitBackup,
    storage: Arc<dyn StateStore>,
) -> Paykit {
    let claim = laptop.app().claim_evidence(obligation).await.unwrap();
    if claim.is_some() {
        kept.forget_claim(obligation);
    }
    method_cannot_tell(w);
    w.clock.advance_ms(60_000);
    declare_loss(w);
    follow_loss(laptop).await;
    let mut wallet = restored_over(w, backup, storage).await.unwrap();
    follow_loss(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    assert!(no_claim(&mut wallet, obligation).await);
    wallet
}

/// The wallet is backed up with a payment in flight, which it then sees made, and its proof
/// sent. After a provider loss it is restored from that backup: no claim and no method tells
/// of the payment, and the payee's receipt of it, which came at the lost service or comes at
/// the new one, ends it at the next resume. The method may still answer that it was made: the
/// next resume then takes its proof, and only after that does none read the payment again.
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
        let made = w.rail.payment(attempt).await.unwrap().unwrap();
        wallet.resume_payments().await.unwrap();
        let obligation = wallet.payments().await.unwrap()[0].obligation;
        shop.receive(None).await.unwrap();
        laptop.receive(None).await.unwrap();
        if receipted_before {
            receipted(&w, &mut shop, &mut laptop, &request).await;
        }
        drop(wallet);
        let mut wallet =
            restored_with_no_claim(&w, (&mut laptop, &kept), &obligation, &backup).await;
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
        assert_eq!(row(&wallet, &attempt).await.1, "open");
        w.rail.keep_handoff_answer(&attempt, made);
        let told = wallet.resume_payments().await.unwrap();
        assert!(
            told.iter().any(
                |o| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == attempt)
            ),
            "{receipted_before}: {told:?}"
        );
        assert!(row(&wallet, &attempt).await.1["over"].is_object());
        assert_eq!(executions(&w), 1);
    }
}

/// The record holds the payee's receipt and no proof, so once the receipt has finished the
/// attempt only the wallet's own entry says that the request is paid. The user's word that it
/// wasn't, given before the wallet knew, starts no second payment.
#[tokio::test]
async fn test_unclaimed_attempt_finished_by_a_receipt_alone_is_not_paid_again() {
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
    receipted(&w, &mut shop, &mut laptop, &request).await;
    let natural = request_natural(&request);
    holds_the_receipt_alone(&w, &mut laptop, &natural).await;
    drop(wallet);
    let mut wallet = restored_with_no_claim(&w, (&mut laptop, &kept), &obligation, &backup).await;
    let loss = kept_loss(&wallet).await;
    wallet
        .confirm_not_paid_before_loss(&obligation, &loss, UserConfirmed::new())
        .await
        .unwrap();
    assert!(!told_uncertain(&mut wallet, attempt).await);
    assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
    let record = payer_record(&w, &wallet, &natural).await.unwrap();
    assert!(record.receipt.is_some() && record.proof.is_none());

    let options = over_hold(&wallet, &request).await;
    let again = wallet.pay_request(&request, options).await.outcome;
    assert_eq!(
        again.as_ref().err().and_then(PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{again:?}"
    );
    assert_eq!(executions(&w), 1);
    assert_eq!(status(&wallet, &request).await, RequestStatus::Paid);
}

/// The same once a backup from just before the receipt finished the attempt, which shows it
/// open, is restored over the wallet: the installation's entry, all that says the request is
/// paid, is kept.
#[tokio::test]
async fn test_unclaimed_attempt_finished_by_a_receipt_stays_paid_at_a_restore_in_place() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let kept = Arc::new(ForgetfulStore::default());
    let evidence = Arc::clone(&kept) as Arc<dyn StateStore>;
    let mut laptop = w.wallet_on("laptop", evidence).await;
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
    receipted(&w, &mut shop, &mut laptop, &request).await;
    holds_the_receipt_alone(&w, &mut laptop, &request_natural(&request)).await;
    drop(wallet);
    let storage = store();
    let laptop = (&mut laptop, &*kept);
    let mut wallet =
        restored_with_no_claim_on(&w, laptop, &obligation, &backup, Arc::clone(&storage)).await;
    let open = wallet.backup().await.unwrap();
    assert!(!told_uncertain(&mut wallet, attempt).await);
    assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
    drop(wallet);

    let mut wallet = restored_over(&w, &open, storage).await.unwrap();
    assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
    finish_listing(&mut wallet).await;
    wallet.reconcile().await.unwrap();
    wallet.finish_restore().await.unwrap();
    let loss = kept_loss(&wallet).await;
    wallet
        .confirm_not_paid_before_loss(&obligation, &loss, UserConfirmed::new())
        .await
        .unwrap();
    let options = over_hold(&wallet, &request).await;
    let again = wallet.pay_request(&request, options).await.outcome;
    assert_eq!(
        again.as_ref().err().and_then(PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{again:?}"
    );
    assert_eq!(executions(&w), 1);
}

/// The same for a Billing Period paid early, which starts after the loss's window: once the
/// user has paid the period before it over the loss's doubt, which confirms the
/// subscription, its own turn comes, and neither the app nor the user pays it again.
#[tokio::test]
async fn test_unclaimed_attempt_finished_by_a_receipt_alone_is_not_paid_at_its_period() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let kept = Arc::new(ForgetfulStore::default());
    let storage = Arc::clone(&kept) as Arc<dyn StateStore>;
    let mut laptop = w.wallet_on("laptop", storage).await;
    let mut shop = w.shop().await;
    let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, monthly()).await;
    w.rail.next(Behaviour::Hang);
    let paying = by_user(&mut wallet, &request, february(), early()).await;
    let attempt = match paying.unwrap() {
        PayOutcome::Pending { attempt_id, .. } => attempt_id,
        other => panic!("not left pending: {other:?}"),
    };
    let backup = wallet.backup().await.unwrap();
    w.rail.settle(&attempt, true);
    wallet.resume_payments().await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    shop.receive(None).await.unwrap();
    laptop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].periods[0].record;
    credits(&w, &mut shop, &mut laptop, &sale).await;
    let natural = period_natural(&request, february());
    holds_the_receipt_alone(&w, &mut laptop, &natural).await;
    drop(wallet);
    let mut wallet = restored_with_no_claim(&w, (&mut laptop, &kept), &obligation, &backup).await;
    assert!(february().starts_at >= kept_loss(&wallet).await.uncertain_until_ms());
    assert!(!told_uncertain(&mut wallet, attempt).await);
    assert_eq!(stage_of(&wallet, &attempt).await, Stage::Finished);
    let record = payer_record(&w, &wallet, &natural).await.unwrap();
    assert!(record.receipt.is_some() && record.proof.is_none());

    let options = over_hold(&wallet, &request).await;
    let paid = pay_over_the_doubt(&mut wallet, &request, january(), options).await;
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(executions(&w), 2);
    into(&w, february());
    wallet.receive(None).await.unwrap();
    let automatic = by_policy(&mut wallet, &request, february()).await;
    assert_eq!(
        automatic.as_ref().err().and_then(PaykitError::refusal),
        Some(&Refusal::ManualOnly),
        "{automatic:?}"
    );
    let options = over_hold(&wallet, &request).await;
    let again = by_user(&mut wallet, &request, february(), options).await;
    assert_eq!(
        again.as_ref().err().and_then(PaykitError::refusal),
        Some(&Refusal::AlreadyPaid),
        "{again:?}"
    );
    assert_eq!(executions(&w), 2);
    let periods = wallet.request(&request).await.unwrap().periods;
    let shown = periods.iter().find(|p| p.billing_period == february());
    assert!(shown.is_some_and(|p| p.paid && p.credited), "{periods:?}");
}

/// As [`test_unclaimed_attempt_restored_is_finished_by_its_receipt`], for a Billing Period of a
/// subscription whose request record isn't at the new service. The wallet shows the payment's
/// receipt by the copy of that record which its backup had. No payment is ended by a copy: this one
/// stays in the doubt the user sees.
#[tokio::test]
async fn test_unclaimed_attempt_restored_isnt_finished_by_a_copy_of_its_request() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (request, _) = Box::pin(subscribed_to(&w, &mut shop, &mut wallet, monthly())).await;
    w.rail.next(Behaviour::Hang);
    let paid = by_user(&mut wallet, &request, january(), PayOptions::default()).await;
    let Ok(PayOutcome::Pending { attempt_id, .. }) = paid else {
        panic!("not left pending: {paid:?}");
    };
    let backup = wallet.backup().await.unwrap();
    w.rail.settle(&attempt_id, true);
    wallet.resume_payments().await.unwrap();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    shop.receive(None).await.unwrap();
    let period = shop.payee_activity().await.unwrap()[0].periods[0].record;
    credits(&w, &mut shop, &mut wallet, &period).await;
    let natural = natural_key::request_record(&request.payee, &request.request_hash);
    let subscription = wallet.app().record_key(&natural_target(&natural)).unwrap();
    drop(wallet);

    // The laptop reads no claim, and the period's record without the subscription's. It uploads
    // what it holds to the new service.
    w.alice.dispatch().drop_record(&subscription).unwrap();
    let mut laptop = w.wallet("laptop").await;
    laptop.receive(None).await.unwrap();
    method_cannot_tell(&w);
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    follow_loss(&mut laptop).await;
    let mut wallet = Box::pin(restored(&w, &backup)).await;
    follow_loss(&mut wallet).await;
    wallet.receive(None).await.unwrap();
    assert!(no_claim(&mut wallet, &obligation).await);
    let held = wallet.app().shared_record(&subscription).await.unwrap();
    assert!(held.is_none());
    let shown = wallet
        .receipts(ReceiptsOf::Period(request, january()))
        .await;
    assert_eq!(shown.unwrap().len(), 1);
    assert!(told_uncertain(&mut wallet, attempt_id).await);
    assert_eq!(stage_of(&wallet, &attempt_id).await, Stage::Paying);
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
