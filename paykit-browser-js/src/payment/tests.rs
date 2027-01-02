use super::*;
use crate::test_world::pay_unreadable_payee;
use paykit_sdk::AttemptId;

fn attempt() -> AttemptId {
    AttemptId::from_bytes([7; 16])
}

#[tokio::test]
async fn test_payment_result_keeps_the_outcome_and_the_failed_apps() {
    let mut refused = pay_unreadable_payee().await;
    let failures = refused.public_failures.clone();
    assert_eq!(failures.len(), 1);
    refused.outcome = Ok(PayOutcome::pending(attempt()));
    let result = PaymentResult::from(refused);
    assert_eq!(result.outcome.unwrap(), PayOutcome::pending(attempt()));
    assert_eq!(result.public_failures, failures);

    let refused = pay_unreadable_payee().await;
    let failures = refused.public_failures.clone();
    let result = PaymentResult::from(refused);
    let error = result.outcome.unwrap_err();
    assert_eq!(error.failure().unwrap().code, "no_destination");
    assert_eq!(result.public_failures, failures);
}

/// Whether the SDK's docs of `outcome` say that the method paid. Once the SDK has an outcome that
/// isn't listed here, Clippy refuses the last arm.
#[deny(clippy::wildcard_enum_match_arm)]
fn made(outcome: &PayOutcome) -> bool {
    match outcome {
        PayOutcome::Paid { .. }
        | PayOutcome::PaidUnreported { .. }
        | PayOutcome::PaidOutcomeUnwritten { .. }
        | PayOutcome::RecordHeld { .. }
        | PayOutcome::RecordDivergent { .. } => true,
        PayOutcome::Failed { .. }
        | PayOutcome::Pending { .. }
        | PayOutcome::Uncertain { .. }
        | PayOutcome::Resolved { .. } => false,
        _ => panic!("is it paid? {outcome:?}"),
    }
}

#[test]
fn test_payment_is_paid_for_every_outcome_that_says_so() {
    for outcome in [
        PayOutcome::paid(attempt(), None),
        PayOutcome::paid_unreported(attempt()),
        PayOutcome::paid_outcome_unwritten(attempt()),
        PayOutcome::record_held(attempt()),
        PayOutcome::record_divergent(attempt(), [1; 32]),
        PayOutcome::failed(attempt(), "not sent".into()),
        PayOutcome::pending(attempt()),
        PayOutcome::uncertain(attempt()),
        PayOutcome::resolved(attempt()),
    ] {
        assert_eq!(is_paid(&outcome), made(&outcome), "{outcome:?}");
    }
}
