//! A `failed` attempt another own app made holds its obligation for a warned user: only
//! the app that made an attempt answers for it from its payment-method history, and no
//! answer of that app reaches another in this release. So whatever else the paying app's
//! history says of it, no attempt is made automatically, and a user makes one only over the
//! doubt shown; a Paid answer from the paying app's history still shows it paid (Paykit spec
//! 7.1, No automatic payment of doubtful claims, No new attempt once paid; 8.3, Pending
//! holds a failure).

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, PaymentDoubt, Refusal, RequestRef, RequestStatus, Resolution,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::enc::b64;

use crate::common::{draft, request_from, World};
use paykit_lib::records::{ActivityRecord, ActivitySide};
use pubky_dispatch_core::claims::ClaimStatus;
use pubky_dispatch_core::records::RemovedApp;

/// A request the wallet "first" pays by hand, its method leaving the payment pending, then
/// confirmed failed by its user; and the wallet "second", which made no attempt, having
/// received the request.
async fn failed_by_another_app(w: &World) -> (Paykit, Paykit, RequestRef, AttemptId) {
    let (first, second, request, attempt, _shop) = failed_by_another_app_with_shop(w).await;
    (first, second, request, attempt)
}

/// [`failed_by_another_app`], with the payee's app.
async fn failed_by_another_app_with_shop(
    w: &World,
) -> (Paykit, Paykit, RequestRef, AttemptId, Paykit) {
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
    (first, second, request, attempt, shop)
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
async fn test_other_app_failed_attempt_is_asked_about_with_its_maker() {
    // The method learns which own app made the attempt it is asked about: the app that
    // made it, never the app asking.
    let w = World::new();
    let (first, mut second, request, attempt) = failed_by_another_app(&w).await;
    held_automatically(&w, &mut second, &request, attempt).await;
    let makers = w.rail.makers_asked(&attempt);
    assert!(!makers.is_empty(), "the history was asked");
    assert!(makers.iter().all(|m| *m == first.app_id()), "{makers:?}");
    assert!(!makers.contains(&second.app_id()), "{makers:?}");
    assert_eq!(makers.len(), w.rail.lookups_asked(&attempt));
}

#[tokio::test]
async fn test_own_pending_attempt_is_asked_about_with_this_apps_id() {
    // Resuming its own pending payment, an app names itself as the attempt's maker.
    let w = World::new();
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
    let attempt = made.attempt_id();
    first.resume_payments().await.unwrap();
    let makers = w.rail.makers_asked(&attempt);
    assert!(!makers.is_empty(), "the history was asked");
    assert!(makers.iter().all(|m| *m == first.app_id()), "{makers:?}");
    // Every lookup named the maker: none went through `payment` alone.
    assert_eq!(makers.len(), w.rail.lookups_asked(&attempt));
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

/// The history here shows the other app's payment running: the attempt is held as that
/// app's, and no doubt is kept for it here, where no reader consults it: only its maker's
/// history answers for it (Paykit spec 7.2).
#[tokio::test]
async fn test_other_app_failed_attempt_answered_pending_here_is_held_as_another_apps() {
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    held_automatically(&w, &mut second, &request, attempt).await;
    let facts = format!("jf/{}", attempt.to_text());
    assert!(crate::local_state::held(&second, &facts).await.is_none());
}

/// The payment of `request` by `app` fails with the method's error, automatically and by
/// hand over `doubt`, and no second payment reaches the method.
async fn lookup_error(w: &World, app: &mut Paykit, request: &RequestRef, doubt: PaymentDoubt) {
    let automatic = app
        .pay_request_automatically(request, PayOptions::default())
        .await
        .outcome;
    let by_hand = app
        .pay_request(
            request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome;
    for outcome in [automatic, by_hand] {
        let error = outcome.unwrap_err();
        assert!(
            matches!(error, paykit_sdk::PaykitError::Rail(_)),
            "{error:?}"
        );
    }
    assert_eq!(w.rail.all_pay_calls().len(), 1, "no second payment");
}

/// The doubt `app` is shown for `request`, held on another own app's failed `attempt`.
async fn shown_doubt(app: &mut Paykit, request: &RequestRef, attempt: AttemptId) -> PaymentDoubt {
    other_app_doubt(
        app.pay_request(request, PayOptions::default())
            .await
            .outcome,
        attempt,
    )
}

#[tokio::test]
async fn test_other_app_failed_attempt_unreadable_here_fails_the_payment() {
    // A lookup that fails may hide a Paid answer, so it fails the payment, automatically
    // and over the doubt the user saw, as for this app's own attempts.
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    let doubt = shown_doubt(&mut second, &request, attempt).await;
    w.rail.set_lookup_unavailable(&attempt, true);
    lookup_error(&w, &mut second, &request, doubt).await;
}

#[tokio::test]
async fn test_other_app_failed_attempt_paid_answer_unreadable_here_is_never_paid() {
    // The method's history holds the attempt paid, but its answer can't be read here, as
    // the bindings report a Paid answer whose proof doesn't read: an error on the first
    // call and on one over the confirmed doubt, never a payment. Once it reads, the
    // obligation is paid.
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    let doubt = shown_doubt(&mut second, &request, attempt).await;
    w.rail.complete_after_failure(&attempt);
    w.rail.set_lookup_unavailable(&attempt, true);
    lookup_error(&w, &mut second, &request, doubt.clone()).await;
    w.rail.set_lookup_unavailable(&attempt, false);
    let refused = second
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_other_app_failed_attempt_method_without_history_holds_unasked() {
    // A method that declares no history isn't asked: the attempt holds all the same. Its
    // lookup would fail if asked.
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    w.rail.set_lookup_unavailable(&attempt, true);
    held_automatically(&w, &mut second, &request, attempt).await;
}

#[tokio::test]
async fn test_other_app_failed_attempt_written_failed_by_a_third_app_holds() {
    // The failure is written by an app that neither made the attempt nor pays now, once the
    // maker is removed (Dispatch spec 10.2 row 5): the attempt is still its maker's, and
    // holds whoever wrote the failure.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut first = w.wallet("first").await;
    let mut third = w.wallet("third").await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    first.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = first
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = first.payments().await.unwrap()[0].obligation;
    let orphan_after_s = first
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    let maker = first.app_id();
    let now = w.clock.now_ms();
    w.alice
        .next_doc(|body| {
            body.apps.retain(|a| a.app_id != maker);
            body.removed.push(RemovedApp {
                app_id: maker,
                distrust_from: now,
            });
        })
        .unwrap();
    w.clock.advance_ms(1000);
    third.receive(None).await.unwrap();
    for resolution in [Resolution::Unknown, Resolution::Failed] {
        third
            .resolve_attempt(&obligation, attempt, resolution, UserConfirmed::new())
            .await
            .unwrap();
    }
    w.rail.settle(&attempt, false);
    let mut second = w.wallet("second").await;
    second.receive(None).await.unwrap();
    held_automatically(&w, &mut second, &request, attempt).await;
    // The method is asked about the attempt with its maker's ID, not the ID of the app that
    // wrote the failure.
    let makers = w.rail.makers_asked(&attempt);
    assert!(!makers.is_empty(), "the history was asked");
    assert!(makers.iter().all(|m| *m == maker), "{makers:?}");
    assert!(!makers.contains(&third.app_id()), "{makers:?}");
    assert_eq!(makers.len(), w.rail.lookups_asked(&attempt));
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
async fn test_other_app_failed_attempt_held_until_its_claim_settles_alone() {
    // The making app finds its payment made after all; the payee's receipt settles the
    // claim by evidence. The paying app reads the claim SETTLED while its copy of the
    // payer record doesn't hold the proof yet: the hold ends with the obligation paid.
    let w = World::new();
    let (mut first, mut second, request, attempt, mut shop) =
        failed_by_another_app_with_shop(&w).await;
    w.rail.settle(&attempt, false);
    held_automatically(&w, &mut second, &request, attempt).await;
    w.rail.complete_after_failure(&attempt);
    first.resume_payments().await.unwrap();
    first.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    first.receive(None).await.unwrap();
    let obligation = first.payments().await.unwrap()[0].obligation;
    let claim = second
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
    let view = second.requests().await.unwrap().entries.remove(0);
    let held = second
        .app()
        .shared_record(&view.record)
        .await
        .unwrap()
        .unwrap();
    let kept = ActivityRecord::read(
        held.content.value().unwrap(),
        &w.alice_id(),
        ActivitySide::Payer,
    )
    .unwrap();
    assert!(
        kept.proof.is_none(),
        "the payer record here holds no proof yet"
    );
    w.rail.forget_history(&attempt);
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
async fn test_other_app_failed_attempt_held_until_a_payer_record_holds_its_proof() {
    // The making app finds its payment made after all and puts its proof on the payer
    // record: the hold ends with the obligation paid.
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

/// A request the wallet "first" pays, its method leaving the payment pending, the attempt
/// then orphaned and resolved `unknown` by the wallet "second", which pays now.
async fn unknown_by_another_app(w: &World) -> (Paykit, RequestRef, AttemptId) {
    let mut shop = w.shop().await;
    let mut first = w.wallet("first").await;
    let mut second = w.wallet("second").await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    first.receive(None).await.unwrap();
    second.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = first
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = first.payments().await.unwrap()[0].obligation;
    let orphan_after_s = first
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    second.receive(None).await.unwrap();
    second
        .resolve_attempt(
            &obligation,
            attempt,
            Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    (second, request, attempt)
}

/// The `unknown` doubt a refusal shows, naming `attempt` only.
fn unknown_doubt(outcome: paykit_sdk::Result<PayOutcome>, attempt: AttemptId) -> PaymentDoubt {
    let error = outcome.unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = error.refusal()
    else {
        panic!("{error:?}");
    };
    assert_eq!(doubt.unknown, vec![attempt], "{doubt:?}");
    assert!(doubt.other_app_failed.is_empty(), "{doubt:?}");
    assert!(doubt.pending_at_method.is_empty(), "{doubt:?}");
    (**doubt).clone()
}

#[tokio::test]
async fn test_other_app_unknown_attempt_answered_paid_here_is_paid() {
    // The claim shows the attempt `unknown`, and this app's method's history shows it paid:
    // the obligation is paid, whatever the user confirms, and the answer is kept (Paykit
    // spec 7.1, No new attempt once paid).
    let w = World::new();
    let (mut second, request, attempt) = unknown_by_another_app(&w).await;
    let doubt = unknown_doubt(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
        attempt,
    );
    w.rail.settle(&attempt, true);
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
    assert!(crate::paid_after_failure::holds(&second, &format!("jf/{}", attempt.to_text())).await);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_other_app_unknown_attempt_answered_otherwise_keeps_its_doubt() {
    // Any answer but Paid leaves the `unknown` doubt as it is: shown, and passed by the
    // user's confirmation of it.
    let w = World::new();
    let (mut second, request, attempt) = unknown_by_another_app(&w).await;
    let doubt = unknown_doubt(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
        attempt,
    );
    for answer in [Some(false), None] {
        match answer {
            Some(paid) => w.rail.settle(&attempt, paid),
            None => w.rail.forget_history(&attempt),
        }
        let shown = unknown_doubt(
            second
                .pay_request(&request, PayOptions::default())
                .await
                .outcome,
            attempt,
        );
        assert_eq!(shown, doubt);
    }
    let paid = second
        .pay_request(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome
        .unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert_eq!(w.rail.all_pay_calls().len(), 2);
}

#[tokio::test]
async fn test_other_app_failed_attempt_confirmed_doubt_never_pays_automatically() {
    // An automatic payment is refused over a doubtful claim even carrying the very doubt
    // shown: only a user pays over it (Paykit spec 7.1, No automatic payment of doubtful
    // claims).
    let w = World::new();
    let (_first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    let doubt = shown_doubt(&mut second, &request, attempt).await;
    let held = second
        .pay_request_automatically(
            &request,
            PayOptions::default().with_may_be_paid_confirmed(doubt),
        )
        .await
        .outcome;
    other_app_doubt(held, attempt);
    assert_eq!(w.rail.all_pay_calls().len(), 1, "no second payment");
}

#[tokio::test]
async fn test_other_app_failed_attempt_request_reads_may_be_paid() {
    // Once this app has read the claim, here as an automatic payment refused, the request
    // shows the hold as the payment would, from the claim evidence kept; the app that made
    // the attempt, whose own history answered it failed, reads it open.
    let w = World::new();
    let (mut first, mut second, request, attempt) = failed_by_another_app(&w).await;
    w.rail.settle(&attempt, false);
    held_automatically(&w, &mut second, &request, attempt).await;
    assert_eq!(
        second.request(&request).await.unwrap().status,
        RequestStatus::MayBePaid
    );
    let obligation = first.payments().await.unwrap()[0].obligation;
    first.app_mut().read_claim(&obligation).await.unwrap();
    assert_eq!(
        first.request(&request).await.unwrap().status,
        RequestStatus::Open
    );
}

#[tokio::test]
async fn test_other_app_unknown_attempt_this_apps_own_answered_paid_is_written_done() {
    // This app's own attempt, orphaned and resolved `unknown` by its user, then shown paid
    // by its method: the payment is refused as paid, the entry learns the proof, and the
    // next resume writes the attempt `done` as its owner, settling the claim (Dispatch spec
    // 10.2 row 2).
    let w = World::new();
    let mut shop = w.shop().await;
    let mut first = w.wallet("first").await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    first.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = first
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = first.payments().await.unwrap()[0].obligation;
    let orphan_after_s = first
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    first
        .resolve_attempt(
            &obligation,
            attempt,
            Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail.settle(&attempt, true);
    let refused = first
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::AlreadyPaid),
        "{refused:?}"
    );
    let resumed = first.resume_payments().await.unwrap();
    assert!(
        resumed
            .iter()
            .any(|o| matches!(o, PayOutcome::Paid { attempt_id, .. } if *attempt_id == attempt)),
        "{resumed:?}"
    );
    let claim = first
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.view.status, ClaimStatus::Settled);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

/// The wallet "first" pays, its method leaving the payment running; the attempt is orphaned
/// and resolved `unknown` by the wallet "second". The method's own answer to "first"'s
/// handoff is then `Failed`, while its history shows the payment paid (`history_paid`) or
/// still running. "first"'s resume writes no `failed` over the `unknown`: paid history goes
/// the paid way, running history holds (Paykit spec 7.1, 7.2, 7.3).
async fn own_paying_entry_over_unknown_by_another_app(history_paid: bool) {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut first = w.wallet("first").await;
    let mut second = w.wallet("second").await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    first.receive(None).await.unwrap();
    second.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = first
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = first.payments().await.unwrap()[0].obligation;
    let orphan_after_s = first
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    second.receive(None).await.unwrap();
    second
        .resolve_attempt(
            &obligation,
            attempt,
            Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    if history_paid {
        w.rail.settle(&attempt, true);
    }
    w.rail
        .keep_handoff_answer(&attempt, paykit_sdk::rail::RailOutcome::Failed);
    let outcomes = first.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let shown = first
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .outcome;
    let expected = if history_paid {
        pubky_dispatch_core::claims::Outcome::Done
    } else {
        pubky_dispatch_core::claims::Outcome::Unknown
    };
    assert_eq!(shown, expected);
    assert_eq!(w.rail.pay_calls(&attempt), 1);
}

#[tokio::test]
async fn test_other_app_unknown_over_own_paying_entry_kept_failed_paid_history_is_done() {
    own_paying_entry_over_unknown_by_another_app(true).await;
}

#[tokio::test]
async fn test_other_app_unknown_over_own_paying_entry_kept_failed_pending_history_holds() {
    own_paying_entry_over_unknown_by_another_app(false).await;
}

/// The case above with the method's history limited to a day: once the history has shown the
/// payment running, the silence it shows past its retention is no evidence the payment
/// failed, and the method's own `Failed`, which that showing stood over, none either: no
/// `failed` goes over the other app's `unknown` (Paykit spec 7.2, 7.3).
#[tokio::test]
async fn test_other_app_unknown_over_own_paying_entry_pending_then_past_history_holds() {
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_history(true)
        .with_history_retention_ms(pubky_dispatch_core::records::DAY_MS),
    );
    let mut shop = w.shop().await;
    let mut first = w.wallet("first").await;
    let mut second = w.wallet("second").await;
    let request = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    first.receive(None).await.unwrap();
    second.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let attempt = first
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap()
        .attempt_id();
    let obligation = first.payments().await.unwrap()[0].obligation;
    let orphan_after_s = first
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .orphan_after;
    w.clock.advance_ms((orphan_after_s + 1) * 1000);
    second.receive(None).await.unwrap();
    second
        .resolve_attempt(
            &obligation,
            attempt,
            Resolution::Unknown,
            UserConfirmed::new(),
        )
        .await
        .unwrap();
    w.rail
        .keep_handoff_answer(&attempt, paykit_sdk::rail::RailOutcome::Failed);
    // The history shows the payment running.
    first.resume_payments().await.unwrap();
    // Past the history's retention it shows nothing of it.
    w.clock.advance_ms(pubky_dispatch_core::records::DAY_MS + 1);
    w.rail.forget_history(&attempt);
    let outcomes = first.resume_payments().await.unwrap();
    assert!(
        !outcomes
            .iter()
            .any(|outcome| matches!(outcome, PayOutcome::Failed { .. })),
        "{outcomes:?}"
    );
    let now = first
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view
        .attempt(&attempt.to_bytes())
        .unwrap()
        .outcome;
    assert_eq!(now, pubky_dispatch_core::claims::Outcome::Unknown);
    assert_eq!(w.rail.pay_calls(&attempt), 1);
}
