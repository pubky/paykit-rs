//! A failed attempt known paid makes its obligation paid: no new attempt is made for it,
//! automatically or by hand, whatever the user confirms, and the payment's proof is sent
//! (Paykit spec 7.2, "a payment reported failed may still complete", No second execution).

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    PayOptions, PayOutcome, Paykit, RailDeclaration, Refusal, RequestRef, Resolution,
};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_client::clock::Clock;

use crate::common::{draft, request_from, World};

/// A request `wallet` pays by hand, its method leaving the payment pending.
async fn handed_off(w: &World, wallet: &mut Paykit) -> (RequestRef, AttemptId) {
    let mut shop = w.shop().await;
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
    (request, first.attempt_id())
}

/// The user confirms `attempt` failed while its method still has it.
async fn user_resolved_failed(wallet: &mut Paykit, attempt: AttemptId) {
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
}

/// The claim of `wallet`'s first payment, its step and attempts, which a refusal leaves as
/// it is: no attempt is opened on it.
pub(crate) async fn claim_of(wallet: &mut Paykit) -> (u64, Vec<[u8; 16]>) {
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    let view = wallet
        .app_mut()
        .read_claim(&obligation)
        .await
        .unwrap()
        .unwrap()
        .view;
    (
        view.step,
        view.attempts.iter().map(|a| a.attempt_id).collect(),
    )
}

fn already_paid(outcome: paykit_sdk::Result<PayOutcome>) {
    let error = outcome.unwrap_err();
    assert_eq!(error.refusal(), Some(&Refusal::AlreadyPaid), "{error:?}");
}

#[tokio::test]
async fn test_paid_after_failure_method_corrects_its_failure_no_second_payment() {
    // The method reports the payment failed, and its failure is written; it then answers
    // that the payment was made after all. Asked before a resume has learned that, the
    // wallet makes no new attempt, automatically or by hand, and keeps the answer: the next
    // resume reports the payment paid, once, and sends its proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    w.rail.settle(&attempt, false);
    let failed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(failed.as_slice(), [PayOutcome::Failed { attempt_id, .. }] if *attempt_id == attempt),
        "{failed:?}"
    );
    w.rail.complete_after_failure(&attempt);
    let claim = claim_of(&mut wallet).await;
    already_paid(
        wallet
            .pay_request_automatically(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(claim_of(&mut wallet).await, claim);
    // The answer is kept: the next call doesn't pay either.
    assert!(wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .is_err());
    assert_eq!(
        w.rail.all_pay_calls().len(),
        1,
        "one payment reaches the method"
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == attempt
        ),
        "{resumed:?}"
    );
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(w.rail.pay_calls(&attempt), 1);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_user_resolved_failure_the_method_answers_paid() {
    // The user confirms a failure the method later answers paid: the payment by hand is
    // refused as already paid, which no confirmation of a doubt passes, and the answer is
    // kept so the next resume sends the proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    let claim = claim_of(&mut wallet).await;
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(claim_of(&mut wallet).await, claim);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == attempt
        ),
        "{resumed:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_second_wallet_keeps_the_sighting_without_history() {
    // A second wallet of the user, which didn't make the attempt, finds it paid in the
    // method's history and keeps that sighting: once the method keeps no history, the kept
    // sighting still refuses a new attempt.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (_, attempt) = handed_off(&w, &mut wallet).await;
    user_resolved_failed(&mut wallet, attempt).await;
    w.rail.settle(&attempt, true);
    let claim = claim_of(&mut wallet).await;
    let mut second = w.wallet("second").await;
    second.receive(None).await.unwrap();
    let request = second.requests().await.unwrap()[0].request;
    already_paid(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    w.rail.set_declaration(RailDeclaration::new(
        paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
        paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
    ));
    already_paid(
        second
            .pay_request_automatically(&request, PayOptions::default())
            .await
            .outcome,
    );
    already_paid(
        second
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(claim_of(&mut wallet).await, claim);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_a_doubt_confirmed_before_the_payment_completed_passes_nothing() {
    // The user is shown a failed attempt still pending at the method and confirms that
    // doubt; the method then answers that the payment was made. The confirmation given
    // earlier pays nothing: the obligation is paid.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    user_resolved_failed(&mut wallet, attempt).await;
    let shown = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap_err();
    let Some(Refusal::MayBePaid {
        doubt: Some(doubt), ..
    }) = shown.refusal()
    else {
        panic!("{shown:?}");
    };
    assert_eq!(doubt.pending_at_method, vec![attempt]);
    let confirmed = PayOptions::default().with_may_be_paid_confirmed((**doubt).clone());
    w.rail.settle(&attempt, true);
    let claim = claim_of(&mut wallet).await;
    already_paid(wallet.pay_request(&request, confirmed).await.outcome);
    assert_eq!(claim_of(&mut wallet).await, claim);
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}

#[tokio::test]
async fn test_paid_after_failure_resolved_unknown_then_failed_sends_the_proof() {
    // The user resolves the orphaned attempt as unknown, then as failed; the method then
    // answers that it was paid. The claim shows the attempt failed, which the kept answer
    // follows, so the next resume reports the payment paid and sends its proof.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let (request, attempt) = handed_off(&w, &mut wallet).await;
    w.clock.set_ms(w.clock.now_ms() + 3 * 24 * 3_600_000);
    let obligation = wallet.payments().await.unwrap()[0].obligation;
    for resolution in [Resolution::Unknown, Resolution::Failed] {
        wallet
            .resolve_attempt(&obligation, attempt, resolution, UserConfirmed::new())
            .await
            .unwrap();
    }
    w.rail.settle(&attempt, true);
    let claim = claim_of(&mut wallet).await;
    already_paid(
        wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome,
    );
    assert_eq!(claim_of(&mut wallet).await, claim);
    // The kept answer follows the claim, which shows the attempt failed: a receipt that
    // comes once the claim is gone tells the user a payment marked failed was paid.
    let entry =
        crate::local_state::held_json(&wallet, &crate::local_state::journal(&attempt)).await;
    assert_eq!(
        entry["d"]["failed_on_claim"],
        serde_json::json!(true),
        "{entry}"
    );
    let resumed = wallet.resume_payments().await.unwrap();
    assert!(
        matches!(
            resumed.as_slice(),
            [PayOutcome::Paid { attempt_id, proof_msg_id: Some(_), .. }] if *attempt_id == attempt
        ),
        "{resumed:?}"
    );
    assert_eq!(w.rail.all_pay_calls().len(), 1);
}
