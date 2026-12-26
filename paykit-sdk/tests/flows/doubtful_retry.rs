//! A failed attempt its payment method still reports pending makes its claim doubtful: no
//! new attempt is made automatically, and a user makes one only over the doubt shown
//! (Paykit spec 7.1, No automatic payment of doubtful claims; 8.3, Pending holds a failure).

use std::sync::Arc;

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, PaymentDoubt, RailDeclaration, Refusal, RequestRef, Resolution,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;

use crate::certificate;
use crate::common::{draft, request_from, store, World};

/// A request paid by hand whose method leaves the payment pending, and the user's
/// confirmation that it failed: the claim shows `failed` while the method still reports
/// the payment pending.
pub(crate) async fn failed_while_pending(w: &World) -> (Paykit, RequestRef, AttemptId) {
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let request = wallet.requests().await.unwrap()[0].request;
    w.rail.next(Behaviour::Hang);
    let first = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
    let attempt = first.attempt_id();
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    wallet
        .resolve_attempt(
            &obligation,
            attempt,
            Resolution::Failed,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    (wallet, request, attempt)
}

/// The doubt a refusal shows, which must name `attempt` as pending at the method.
pub(crate) fn pending_doubt(
    outcome: paykit_sdk::Result<PayOutcome>,
    attempt: AttemptId,
) -> PaymentDoubt {
    let error = outcome.unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = error.refusal()
    else {
        panic!("{error:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt], "{doubt:?}");
    (**doubt).clone()
}

#[tokio::test]
async fn test_doubtful_retry_no_automatic_attempt_while_the_failed_one_is_pending() {
    let w = World::new();
    let (mut wallet, request, attempt) = failed_while_pending(&w).await;
    let held = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    pending_doubt(held, attempt);
    assert_eq!(
        w.rail.all_pay_calls().len(),
        1,
        "no second attempt reaches the method"
    );
    // Once the method says the payment failed, the obligation is paid again automatically.
    w.rail.settle(&attempt, false);
    let paid = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert_ne!(paid.attempt_id(), attempt);
}

#[tokio::test]
async fn test_doubtful_retry_by_hand_only_over_the_doubt_shown() {
    let w = World::new();
    let (mut wallet, request, attempt) = failed_while_pending(&w).await;
    let held = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome;
    let doubt = pending_doubt(held, attempt);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    // The user, warned that the payment may already have gone through, pays it again.
    let paid = wallet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap();
    assert_ne!(paid.attempt_id(), attempt);
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

#[tokio::test]
async fn test_doubtful_retry_a_history_that_cant_be_read_makes_no_attempt() {
    let w = World::new();
    let (mut wallet, request, attempt) = failed_while_pending(&w).await;
    w.rail.set_lookup_unavailable(&attempt, true);
    let error = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(error, paykit_sdk::PaykitError::Rail(_)),
        "{error:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_doubtful_retry_by_hand_a_history_that_cant_be_read_makes_no_attempt() {
    // A user is shown no doubt to confirm while the method's history may still report the
    // failed attempt pending: the payment stops (Paykit spec 7.1).
    let w = World::new();
    let (mut wallet, request, attempt) = failed_while_pending(&w).await;
    w.rail.set_lookup_unavailable(&attempt, true);
    let error = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(error, paykit_sdk::PaykitError::Rail(_)),
        "{error:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_doubtful_retry_a_method_without_history_is_not_asked() {
    // A method that declares no history reports nothing pending (Paykit spec 7.2, What a
    // payment method declares), so a failed attempt raises no doubt of its own and the
    // method isn't asked, even when asking it would fail.
    let w = World::new();
    w.rail.set_declaration(RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    ));
    let (mut wallet, request, attempt) = failed_while_pending(&w).await;
    w.rail.set_lookup_unavailable(&attempt, true);
    let paid = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert_ne!(paid.attempt_id(), attempt);
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

/// An attempt of another own app on a request of `terms`, pinned to `pinned`, that the wallet
/// last saw open. While the wallet is closed for `away_ms` the other app records it `done`, the
/// Dispatch deletes the claim, and the certificates are renewed. The wallet reopened makes no
/// automatic payment, before its first receive or after it, or once loaded again: it never
/// learned how the attempt ended. Returns the doubt the wallet shows, and its request
/// (Dispatch spec 6.3, 10.2; Dispatch wire 6.8; Paykit spec 7.1).
async fn doubt_after_long_away(
    w: &World,
    terms: paykit_sdk::RequestDraft,
    pinned: Option<u64>,
    away_ms: u64,
) -> (Paykit, RequestRef, PaymentDoubt) {
    use pubky_dispatch_client::app::{ClaimOp, OpBatch};
    use pubky_dispatch_core::claims::{Basis, ClaimStatus};

    let base = store();
    let mut shop = w.shop().await;
    let mut wallet = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    let mut phone = w.wallet("phone").await;
    let request = request_from(&mut shop, w.alice_id(), terms).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let obligation = paykit_lib::derive::request_obligation_blinded(
        &wallet.app().blind(&request.payee),
        &wallet.app().blind(&request.request_hash),
        0,
    );
    let attempt = AttemptId::from_bytes([7; 16]);
    let opened = ClaimOp::attempt(obligation, 0, attempt.to_bytes(), 300, pinned);
    phone
        .app_mut()
        .submit_batch(OpBatch::new().op(opened.kind()))
        .await
        .unwrap();
    let seen = wallet.app_mut().read_claim(&obligation).await.unwrap();
    let seen = seen.expect("the claim with the phone's attempt open");
    assert_eq!(seen.view.status, ClaimStatus::Attempting);
    let old = [wallet.app().cert().clone(), shop.app().cert().clone()];
    drop(wallet);
    let done = ClaimOp::done(
        obligation,
        1,
        attempt.to_bytes(),
        Basis::Owner,
        Some([3; 32]),
    );
    phone
        .app_mut()
        .submit_batch(OpBatch::new().op(done.unwrap().kind()))
        .await
        .unwrap();
    w.clock.advance_ms(away_ms);
    // The claim really is gone at the service: an own app that never read it finds none.
    let mut tablet = w.wallet("tablet").await;
    let read = tablet.app_mut().read_claim(&obligation).await;
    assert!(read.unwrap().is_none());

    let pay = paykit_sdk::AppScopes::new().pay().build().unwrap();
    let renewed = certificate::renew(w, app_id, &pay, 1_000);
    certificate::list(w, app_id, &old[0], &renewed);
    let sell = paykit_sdk::AppScopes::new().request().build().unwrap();
    let renewed = certificate::renew_for(w, &w.bob, "shop", shop.app_id(), &sell, 1_000);
    certificate::list_for(&w.bob, shop.app_id(), &old[1], &renewed);

    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
        .await;
    let mut shown = Vec::new();
    for reopened in [false, true] {
        if reopened {
            drop(wallet);
            w.clock.advance_ms(24 * 60 * 60 * 1_000);
            wallet = w
                .load_on_clock(&w.alice, Arc::clone(&base), app_id, Arc::clone(&w.clock))
                .await;
        }
        for received in [false, true] {
            if received {
                // The first one can end at the expired certificate and take the renewed one.
                let _ = wallet.receive(None).await;
                wallet.receive(None).await.unwrap();
            }
            // Before a read of this load only the user can pay (Paykit spec 8.1).
            let options = PayOptions::default();
            let paid = if received {
                wallet.pay_request_automatically(&request, options).await
            } else {
                wallet.pay_request(&request, options).await
            };
            let error = paid.outcome.unwrap_err();
            let Some(Refusal::MayBePaid {
                doubt: Some(doubt), ..
            }) = error.refusal()
            else {
                panic!("reopened {reopened}, received {received}: {error:?}");
            };
            assert_eq!(doubt.orphaned, vec![attempt], "{doubt:?}");
            assert_eq!(doubt.step, None, "no claim is left: {doubt:?}");
            shown.push((**doubt).clone());
        }
    }
    assert!(
        w.rail.all_pay_calls().is_empty() && w.rail.all_executions().is_empty(),
        "{:?} {:?}",
        w.rail.all_pay_calls(),
        w.rail.all_executions()
    );
    let doubt = shown.pop().unwrap();
    (wallet, request, doubt)
}

#[tokio::test]
async fn test_doubtful_retry_attempt_last_seen_open_deleted_while_away_stays_in_doubt() {
    // No deadline: the Dispatch keeps the claim until its age, and the attempt nobody saw end
    // is all the doubt there is. The user, shown it, still pays by hand over it.
    let w = World::new();
    let away_ms = pubky_dispatch_core::claims::MAX_CLAIM_AGE_MS + 60 * 60 * 1_000;
    let (mut wallet, request, doubt) =
        doubt_after_long_away(&w, crate::paid_after_failure::undated(), None, away_ms).await;
    let held = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert!(
        matches!(held.refusal(), Some(Refusal::MayBePaid { .. })),
        "{held:?}"
    );
    assert!(w.rail.all_pay_calls().is_empty());
    let paid = wallet
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_doubtful_retry_attempt_pinned_early_deleted_while_away_stays_in_doubt() {
    // A pin earlier than the request's own deadline lets the Dispatch delete the claim while
    // the request can still be paid: 30 days after the pin.
    let w = World::new();
    let now = w.clock.now_ms();
    let hour_ms = 60 * 60 * 1_000;
    let terms = draft("3", now).with_proposal_expires_at_ms(now + 90 * 24 * hour_ms);
    let away_ms = hour_ms + pubky_dispatch_core::claims::RECONCILIATION_MS + 1_000;
    doubt_after_long_away(&w, terms, Some(now + hour_ms), away_ms).await;
}
