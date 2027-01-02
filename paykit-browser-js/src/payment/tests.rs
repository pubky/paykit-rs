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
