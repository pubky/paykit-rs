//! A `failed` attempt another own app made holds its obligation for a warned user: only
//! the app that made an attempt answers for it from its payment-method history, and no
//! answer of that app reaches another in this release. So whatever else the paying app's
//! history says of it, no attempt is made automatically, and a user makes one only over the
//! doubt shown; a Paid answer from the paying app's history still shows it paid (Paykit spec
//! 7.1, No automatic payment of doubtful claims, No new attempt once paid; 8.3, Pending
//! holds a failure).

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{PayOptions, PayOutcome, Paykit, PaymentDoubt, Refusal, RequestRef, Resolution};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::enc::b64;

use crate::common::{draft, request_from, World};

/// A request the wallet "first" pays by hand, its method leaving the payment pending, then
/// confirmed failed by its user; and the wallet "second", which made no attempt, having
/// received the request.
async fn failed_by_another_app(w: &World) -> (Paykit, Paykit, RequestRef, AttemptId) {
    let mut shop = w.shop().await;
    let mut first = w.wallet("first").await;
    request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    first.receive(None).await.unwrap();
    let request = first.requests().await.unwrap()[0].request;
    w.rail.next(Behaviour::Hang);
    let made = first
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(made, PayOutcome::Pending { .. }), "{made:?}");
    let attempt = made.attempt_id();
    let obligation = first.payments().await.unwrap()[0].obligation;
    first
        .resolve_attempt(
            &obligation,
            attempt,
            Resolution::Failed,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    let mut second = w.wallet("second").await;
    second.receive(None).await.unwrap();
    (first, second, request, attempt)
}

/// The doubt a refusal shows, which must name `attempt` as another own app's failed
/// attempt, and nothing as pending at this app's method.
fn other_app_doubt(outcome: paykit_sdk::Result<PayOutcome>, attempt: AttemptId) -> PaymentDoubt {
    let error = outcome.unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = error.refusal()
    else {
        panic!("{error:?}");
    };
    assert_eq!(doubt.other_app_failed, vec![attempt], "{doubt:?}");
    assert!(doubt.pending_at_method.is_empty(), "{doubt:?}");
    (**doubt).clone()
}

/// No automatic payment of `request` by `app`: held on another own app's `failed`
/// `attempt`, and no second payment reaches the method.
async fn held_automatically(w: &World, app: &mut Paykit, request: &RequestRef, attempt: AttemptId) {
    let held = app
        .pay_request_automatically(request, PayOptions::default())
        .await
        .outcome;
    other_app_doubt(held, attempt);
    assert_eq!(w.rail.all_pay_calls().len(), 1, "no second payment");
}

#[tokio::test]
async fn test_other_app_failed_attempt_not_listed_here_holds_automatic_payment() {
    // The paying app's history doesn't list the attempt: that is no answer for an attempt
    // another own app made, not "Not listed".
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.forget_history(&attempt);
    held_automatically(&w, &mut second, &request, attempt).await;
}

#[tokio::test]
async fn test_other_app_failed_attempt_answered_failed_here_still_holds() {
    // Only the making app's own answer clears it: a Failed answer from the paying app's
    // history doesn't.
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    held_automatically(&w, &mut second, &request, attempt).await;
}

#[tokio::test]
async fn test_other_app_failed_attempt_answered_pending_here_is_held_as_another_apps() {
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    held_automatically(&w, &mut second, &request, attempt).await;
}

#[tokio::test]
async fn test_other_app_failed_attempt_unreadable_here_holds_without_failing() {
    // A lookup that fails for another app's attempt is no answer: it holds, as the doubt,
    // rather than failing the payment.
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.set_lookup_unavailable(&attempt, true);
    held_automatically(&w, &mut second, &request, attempt).await;
}

#[tokio::test]
async fn test_other_app_failed_attempt_paid_by_hand_only_over_the_doubt_shown() {
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    let doubt = other_app_doubt(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
        attempt,
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    // A doubt other than the one shown passes nothing.
    let mut stale = doubt.clone();
    stale.other_app_failed.clear();
    other_app_doubt(
        second
            .pay_request(
                &request,
                PayOptions::default().with_may_be_paid_confirmed(stale),
            )
            .await
            .outcome,
        attempt,
    );
    // The user has seen the doubt: one payment goes.
    let paid = second
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_ne!(paid.attempt_id(), attempt);
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

#[tokio::test]
async fn test_other_app_failed_attempt_answered_paid_here_is_paid() {
    // The paying app's history answers Paid for the attempt another own app made: the
    // obligation is paid, whatever is confirmed, and the answer is kept with the record of
    // the obligation seen paid.
    let w = World::new();
    let (first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    let doubt = other_app_doubt(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
        attempt,
    );
    w.rail.complete_after_failure(&attempt);
    for options in [
        PayOptions::default(),
        PayOptions::default().with_may_be_paid_confirmed(doubt),
    ] {
        let refused = second
            .pay_request(&request, options)
            .await
            .outcome
            .unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&Refusal::AlreadyPaid),
            "{refused:?}"
        );
    }
    let obligation = first.payments().await.unwrap()[0].obligation;
    assert!(crate::paid_after_failure::holds(&second, &format!("ps/{}", b64(&obligation))).await);
    assert!(crate::paid_after_failure::holds(&second, &format!("jf/{}", attempt.to_text())).await);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_other_app_failed_attempt_held_until_its_claim_settles() {
    // The making app finds its payment made after all and settles the claim: the hold ends
    // with the obligation paid.
    let w = World::new();
    let (mut first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    held_automatically(&w, &mut second, &request, attempt).await;
    w.rail.complete_after_failure(&attempt);
    first.resume_payments().await.unwrap();
    // The paying app's history no longer says anything of it: only the claim decides.
    w.rail.forget_history(&attempt);
    second.receive(None).await.unwrap();
    for automatic in [true, false] {
        let outcome = if automatic {
            second
                .pay_request_automatically(&request, PayOptions::default())
                .await
        } else {
            second.pay_request(&request, PayOptions::default()).await
        };
        let refused = outcome.outcome.unwrap_err();
        assert_eq!(
            refused.refusal(),
            Some(&Refusal::AlreadyPaid),
            "{refused:?}"
        );
    }
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_other_app_failed_attempt_this_apps_own_failure_answered_failed_is_paid_again() {
    // This app's own failed attempt, its history answering Failed: no hold, and the
    // obligation is paid again automatically. Only another app's attempt holds.
    let w = World::new();
    let (mut first, _second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    let paid = first
        .pay_request_automatically(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert_ne!(paid.attempt_id(), attempt);
}
