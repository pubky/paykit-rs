//! The JSON of what a payee sent, received and credited.

use paykit_lib::bodies::PaymentDeadline;
use paykit_lib::records::StoredMessage;
use paykit_sdk::{
    ActivityList, PayeeActivity, PayeeStatus, PaymentEndpointPayload, ReceiptDetails,
    RequestDestination, StoppedBy,
};
use pubky_dispatch_client::testing::START_MS;

use super::*;
use crate::input::{bytes, request_draft};
use crate::test_world::draft;
use crate::views::payee::{
    PayeeActivityView, PayeeRequestView, RequestDestinationView, RetainedReceiptView,
    SentRequestView,
};

/// The payee's list in [`World`], which has the one request.
async fn sent(world: &World) -> ActivityList<PayeeActivity> {
    let activity = world.shop.payee_activity().await.unwrap();
    assert_eq!(activity.entries.len(), 1);
    activity
}

fn entry_json(entry: &PayeeActivity) -> Value {
    json_of(PayeeRequestView::from(entry.clone()))
}

#[tokio::test]
async fn test_views_sent_request_names_its_message_and_its_request() {
    let (mut world, wallet, _) = world().await;
    let draft = draft(amount("btc", "0.002", "amount").unwrap());
    let sent = Box::pin(world.shop.send_request(wallet.identity(), draft)).await;
    let mut sent = sent.unwrap();
    sent.delivery = MessageDelivery::Kept { batch_id: [2; 16] };
    let request = sent.request.unwrap();
    let mut expected = json!({
        "messageId": sent.msg_id, "delivery": {"kind": "Kept", "batchId": text::<16>(2)},
        "request": {
            "payee": pubky_id_text(&world.shop.identity()),
            "requestHash": bytes_text(&request.request_hash),
        },
    });
    assert_eq!(json_of(SentRequestView::from(sent.clone())), expected);
    sent.request = None;
    expected["request"] = Value::Null;
    assert_eq!(json_of(SentRequestView::from(sent)), expected);
}

#[tokio::test]
async fn test_views_payee_request_has_every_member() {
    let (world, wallet, _) = world().await;
    let mut entry = sent(&world).await.entries.remove(0);
    (entry.created_at_ms, entry.proposal_expires_at_ms) = (Some(5), Some(6));
    let mut expected = json!({
        "record": bytes_text(&entry.record), "payer": pubky_id_text(&wallet.identity()),
        "requestHash": bytes_text(&world.request.request_hash), "paymentReference": "order-1",
        "destination": {
            "kind": "Endpoints", "endpoints": [{"identifier": BOLT11, "payload": PAYLOAD}],
        },
        "amount": {"asset": "btc", "value": "0.001"}, "label": null, "attemptId": null,
        "status": "Requested", "stopReason": null, "stoppedBy": null, "divergent": false,
        "createdAtMs": 5, "acceptanceCreatedAtMs": null, "proposalExpiresAtMs": 6,
        "paymentDeadlineMs": null, "acceptedEndpointIdentifiers": null, "conversion": null,
        "metadataJson": null,
    });
    assert_eq!(entry_json(&entry), expected);

    entry.label = Some("shop1".into());
    entry.attempt_id = Some(AttemptId::from_bytes([3; 16]));
    entry.status = PayeeStatus::Cancelled;
    entry.stop_reason = Some("too late".into());
    entry.stopped_by = Some(StoppedBy::Payer);
    entry.divergent = true;
    entry.acceptance_created_at_ms = Some(7);
    entry.payment_deadline = Some(PaymentDeadline::At(8));
    entry.accepted_endpoint_identifiers =
        Some(vec![PaymentEndpointIdentifier::new(BOLT11).unwrap()]);
    entry.conversion = Some(Conversion::Fixed(vec![]));
    entry.metadata = Some(metadata());
    for (member, value) in [
        ("label", json!("shop1")),
        ("attemptId", json!(attempt(3))),
        ("status", json!("Cancelled")),
        ("stopReason", json!("too late")),
        ("stoppedBy", json!("Payer")),
        ("divergent", json!(true)),
        ("acceptanceCreatedAtMs", json!(7)),
        ("paymentDeadlineMs", json!(8)),
        ("acceptedEndpointIdentifiers", json!([BOLT11])),
        ("conversion", json!({"kind": "Fixed", "rates": []})),
        ("metadataJson", json!(METADATA)),
    ] {
        expected[member] = value;
    }
    assert_eq!(entry_json(&entry), expected);

    for (status, name) in [
        (PayeeStatus::Requested, "Requested"),
        (PayeeStatus::Accepted, "Accepted"),
        (PayeeStatus::Rejected, "Rejected"),
        (PayeeStatus::ProofReceived, "ProofReceived"),
        (PayeeStatus::Receipted, "Receipted"),
    ] {
        entry.status = status;
        assert_eq!(entry_json(&entry)["status"], name);
    }
}

#[tokio::test]
async fn test_views_payment_without_a_request_has_nothing_requested() {
    let (world, _wallet, _) = world().await;
    let mut activity = sent(&world).await;
    let entry = &mut activity.entries[0];
    (entry.request_hash, entry.payment_reference) = (None, None);
    (entry.destination, entry.created_at_ms) = (None, None);
    entry.proposal_expires_at_ms = None;
    let view = json_of(PayeeActivityView::from(activity));
    assert_eq!(view["recurringLeftOut"], 0);
    assert_eq!(view["entries"].as_array().unwrap().len(), 1);
    let view = &view["entries"][0];
    for member in [
        "requestHash",
        "paymentReference",
        "destination",
        "createdAtMs",
        "proposalExpiresAtMs",
    ] {
        assert_eq!(view[member], Value::Null, "{member}");
    }
    // What the payer says they paid.
    assert_eq!(view["amount"], json!({"asset": "btc", "value": "0.001"}));
}

#[tokio::test]
async fn test_views_payee_activity_counts_what_it_leaves_out() {
    let (world, _wallet, _) = world().await;
    let mut activity = sent(&world).await;
    let shown = entry_json(&activity.entries[0]);
    let mut recurring = activity.entries[0].clone();
    recurring.recurring = true;
    activity.entries.insert(0, recurring.clone());
    activity.entries.push(recurring);
    (activity.left_out, activity.not_loaded) = (4, 3);
    for complete in [true, false] {
        activity.complete = complete;
        let expected = json!({
            "entries": [shown], "leftOut": 4, "notLoaded": 3, "complete": complete,
            "recurringLeftOut": 2,
        });
        let view = PayeeActivityView::from(activity.clone());
        assert_eq!(json_of(view), expected);
    }
}

#[test]
fn test_views_request_destination_is_taken_back_by_a_draft() {
    let endpoint = |id, payload| {
        let id = PaymentEndpointIdentifier::new(id).unwrap();
        (id, PaymentEndpointPayload::new(payload).unwrap())
    };
    let endpoints = [
        endpoint(BOLT11, PAYLOAD),
        endpoint("btc-bitcoin-p2wpkh", "bc1q"),
    ];
    for destination in [
        RequestDestination::Endpoints(endpoints.into()),
        RequestDestination::RequiredApp([1; 16]),
        RequestDestination::Any,
    ] {
        let view = json_of(RequestDestinationView::from(destination.clone()));
        let given = json!({
            "amount": {"asset": "btc", "value": "0.001"}, "paymentReference": "order-1",
            "destination": view,
        });
        let draft = request_draft(&given.to_string()).unwrap();
        assert_eq!(draft.destination, destination);
    }
}

#[tokio::test]
async fn test_views_retained_receipt_has_what_its_signature_is_checked_by() {
    let (mut world, mut wallet, _) = world().await;
    let paid = Box::pin(wallet.pay_request(&world.request, PayOptions::default())).await;
    let attempt = paid.outcome.unwrap().attempt_id();
    let proof = wallet.payments().await.unwrap().remove(0).proof.unwrap();
    let details = ReceiptDetails::new().with_metadata(metadata());
    let proof = proof.into_members();
    world.confirm_payment(&attempt, proof, details).await;

    let mut retained = world.shop.retained_payee_receipts().await.unwrap();
    assert_eq!(retained.len(), 1);
    let mut retained = retained.remove(0);
    let receipt = &retained.receipt;
    let (sender, plaintext) = (receipt.sender(), receipt.plaintext().clone());
    let certificate = receipt.cert().signed();
    let accepted = StoredMessage::new(
        sender,
        certificate,
        plaintext,
        Some(START_MS),
        &wallet.identity(),
    );
    assert_eq!(
        json_of(RetainedReceiptView::from(retained.clone()))["receipt"]["acceptedAtMs"],
        Value::Null
    );
    retained.receipt = accepted.unwrap();
    let receipt = retained.receipt.clone();
    let view = json_of(RetainedReceiptView::from(retained));
    let certificate = receipt.cert().signed();
    let expected = json!({
        "record": bytes_text(&sent(&world).await.entries[0].record),
        "receipt": {
            "messageId": receipt.message().msg_id,
            "sender": pubky_id_text(&world.shop.identity()),
            "certificateBody": certificate.body, "certificateSignature": certificate.sig,
            "plaintext": view["receipt"]["plaintext"], "acceptedAtMs": START_MS,
        },
    });
    assert_eq!(view, expected);
    let plaintext = bytes(view["receipt"]["plaintext"].as_str().unwrap(), "plaintext").unwrap();
    assert_eq!(plaintext, receipt.plaintext().encode());
}
