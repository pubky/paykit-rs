//! A failed attempt its payment method still reports pending makes its claim doubtful: no
//! new attempt is made automatically, and a user makes one only over the doubt shown
//! (Paykit spec 7.1, No automatic payment of doubtful claims; 8.3, Pending holds a failure).

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, PaymentDoubt, RailDeclaration, Refusal, RequestRef, Resolution,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;

use crate::common::{draft, request_from, World};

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

#[tokio::test]
async fn test_doubtful_retry_attempting_claim_deleted_unseen_makes_no_automatic_attempt() {
    // Another own app attempted the request under a pinned deadline earlier than the
    // request's, which this wallet saw open (`ATTEMPTING`); the other app alone recorded it
    // `done`, and the service deleted the claim past its reconciliation window. This wallet
    // never saw the outcome. An automatic payment, made with no read in between, reaches
    // neither the method nor an execution: the claim read's `404` on a claim the wallet saw
    // open, and never saw finish, stops the app (Dispatch spec 6.3, 10.2; Paykit spec 7.1).
    use pubky_dispatch_client::app::{Alarm, AppError, ClaimOp, OpBatch};
    use pubky_dispatch_core::claims::{Basis, ClaimStatus, RECONCILIATION_MS};

    let w = World::new();
    let now = w.clock.now_ms();
    let hour_ms = 60 * 60 * 1_000;
    let mut shop = w.shop().await;
    let mut wallet = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let request = request_from(
        &mut shop,
        w.alice_id(),
        draft("3", now).with_proposal_expires_at_ms(now + 90 * 24 * hour_ms),
    )
    .await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let obligation = paykit_lib::derive::request_obligation_blinded(
        &wallet.app().blind(&request.payee),
        &wallet.app().blind(&request.request_hash),
        0,
    );
    let pinned = now + hour_ms;
    let attempt = [7u8; 16];
    phone
        .app_mut()
        .submit_batch(
            OpBatch::new().op(ClaimOp::attempt(obligation, 0, attempt, 300, Some(pinned)).kind()),
        )
        .await
        .unwrap();
    let seen = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .expect("the claim with the phone's attempt open");
    assert_eq!(seen.view.status, ClaimStatus::Attempting);
    phone
        .app_mut()
        .submit_batch(
            OpBatch::new().op(
                ClaimOp::done(obligation, 1, attempt, Basis::Owner, Some([3; 32]))
                    .unwrap()
                    .kind(),
            ),
        )
        .await
        .unwrap();
    w.clock.set_ms(pinned + RECONCILIATION_MS + 1_000);
    let outcome = wallet
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome;
    assert!(
        w.rail.all_pay_calls().is_empty(),
        "a pay call: {:?}",
        w.rail.all_pay_calls()
    );
    assert!(
        w.rail.all_executions().is_empty(),
        "an execution: {:?}",
        w.rail.all_executions()
    );
    let error = outcome.unwrap_err();
    assert!(
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Alarm(Alarm::Rollback { .. }))
        ),
        "{error:?}"
    );
    // The claim really is gone at the service: an own app that never read it finds none.
    let mut tablet = w.wallet("tablet").await;
    let read = tablet.app_mut().read_claim(&obligation).await;
    assert!(read.unwrap().is_none());
}
