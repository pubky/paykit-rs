//! The JSON of what the host's payment method is given.

use paykit_sdk::rail::handoff_cases::{payment, HandoffKind};
use paykit_sdk::{
    CandidateId, EndpointSource, PaidFor, PaymentEndpointCandidate, PaymentEndpointPayload,
};

use super::payments::with_receipt;
use super::*;
use crate::views::method::{EndpointCandidateView, MethodPaymentView, MethodProofView};

const PAID_FOR: [(PaidFor, &str); 3] = [
    (PaidFor::Request, "Request"),
    (PaidFor::BillingPeriod, "BillingPeriod"),
    (PaidFor::Unrequested, "Unrequested"),
];

#[test]
fn test_views_endpoint_candidate_has_every_member() {
    let mut candidate = PaymentEndpointCandidate::new(
        CandidateId::new(7),
        PaymentEndpointIdentifier::new(BOLT11).unwrap(),
        PaymentEndpointPayload::new(PAYLOAD).unwrap(),
        EndpointSource::Request,
        PaidFor::Request,
    );
    let mut expected = json!({
        "id": 7, "identifier": BOLT11, "payload": PAYLOAD, "source": "Request",
        "paidFor": "Request",
    });
    for (source, name) in [
        (EndpointSource::Request, "Request"),
        (EndpointSource::PeriodDetails, "PeriodDetails"),
        (EndpointSource::PrivatePaymentList, "PrivatePaymentList"),
        (EndpointSource::Public, "Public"),
    ] {
        candidate.source = source;
        expected["source"] = json!(name);
        assert_eq!(json_of(EndpointCandidateView::from(&candidate)), expected);
    }
    for (paid_for, name) in PAID_FOR {
        candidate.paid_for = paid_for;
        expected["paidFor"] = json!(name);
        assert_eq!(json_of(EndpointCandidateView::from(&candidate)), expected);
    }
}

#[test]
fn test_views_method_payment_has_every_member() {
    let mut payment = payment(AttemptId::from_bytes([3; 16]), HandoffKind::First);
    let mut expected = json!({
        "payer": pubky_id_text(&[1; 32]), "payee": pubky_id_text(&[2; 32]),
        "identifier": BOLT11, "payload": "lnbc1", "amount": {"asset": "btc", "value": "1"},
        "attemptId": bytes_text(&[3; 16]), "paymentReference": null, "userStarted": true,
        "allowanceRecordKey": null,
    });
    assert_eq!(json_of(MethodPaymentView::from(payment.clone())), expected);

    payment.payment_reference = Some("order-1".into());
    payment.user_started = false;
    payment.allowance_record_key = Some([4; 32]);
    expected["paymentReference"] = json!("order-1");
    expected["userStarted"] = json!(false);
    expected["allowanceRecordKey"] = json!(text::<32>(4));
    assert_eq!(json_of(MethodPaymentView::from(payment)), expected);
}

#[tokio::test]
async fn test_views_method_proof_has_every_member() {
    let (world, wallet, payment) = with_receipt().await;
    let mut check = world.shop_rail.proof_checks().remove(0);
    check.proof = metadata();
    let mut expected = json!({
        "payer": pubky_id_text(&wallet.identity()), "payee": pubky_id_text(&world.request.payee),
        "identifier": BOLT11, "payload": PAYLOAD, "amount": {"asset": "btc", "value": "0.001"},
        "paidFor": "Request", "attemptId": payment.attempt_id.to_text(), "proofJson": METADATA,
    });
    assert_eq!(json_of(MethodProofView::from(check.clone())), expected);

    check.payload = None;
    expected["payload"] = Value::Null;
    for (paid_for, name) in PAID_FOR {
        check.paid_for = paid_for;
        expected["paidFor"] = json!(name);
        assert_eq!(json_of(MethodProofView::from(check.clone())), expected);
    }
}
