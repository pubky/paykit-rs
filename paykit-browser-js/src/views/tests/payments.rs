//! The JSON of requests, destinations, payments, their outcomes and their receipts.

use paykit_lib::bodies::PaymentDeadline;
use paykit_sdk::app_records::PublicAppFailureReason;
use paykit_sdk::{
    PayOutcome, PaykitError, PaymentMode, PaymentView, ReceiptDetails, ReceiptsOf, RequestStatus,
    RequestView, Stage, StoppedBy, UserConfirmed, WasPaid,
};

use super::*;
use crate::input::payment_options;
use crate::payment::PaymentResult;
use crate::test_world::pay_unreadable_payee;
use crate::views::payment::{
    payment_answer, PaymentEntryView, PaymentOutcomeCase, PaymentOutcomeView, PublicFailureView,
    ShownDestinationView,
};
use crate::views::receipt::ReceiptView;
use crate::views::request::{ConversionView, OneTimeRequestView};

/// The request of [`World`], as the wallet lists it.
async fn listed(wallet: &Paykit) -> RequestView {
    let mut requests = wallet.requests().await.unwrap();
    assert_eq!(requests.entries.len(), 1);
    requests.entries.remove(0)
}

fn request_json(request: RequestView) -> Value {
    json_of(OneTimeRequestView::new(request, |_| None).unwrap())
}

fn object(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}

/// A world whose request is paid, with the payee's receipt received. With it, the payment as the
/// journal has it, whose proof stands for the text of the method's proof.
async fn with_receipt() -> (World, Paykit, PaymentView) {
    let (mut world, mut wallet, _) = world().await;
    let paid = Box::pin(wallet.pay_request(&world.request, PayOptions::default())).await;
    let attempt = paid.outcome.unwrap().attempt_id();
    let payment = wallet.payments().await.unwrap().remove(0);
    let proof = payment.proof.clone().unwrap().into_members();
    let details = ReceiptDetails::new().with_metadata(object(metadata()));
    world.confirm_payment(&attempt, proof, details).await;
    Box::pin(wallet.receive(None)).await.unwrap();
    let payment = wallet.payments().await.unwrap().remove(0);
    (world, wallet, payment)
}

/// Metadata with a number that JavaScript would round.
fn metadata() -> Value {
    json!({"order": 9_007_199_254_740_993_u64})
}

const METADATA: &str = r#"{"order":9007199254740993}"#;

fn period() -> PeriodRef {
    PeriodRef {
        starts_at: 1,
        ends_at: 2,
    }
}

#[tokio::test]
async fn test_views_request_has_every_member() {
    let (world, wallet, _) = world().await;
    let id = world.request;
    let mut request = listed(&wallet).await;
    request.created_at_ms = 5;
    request.proposal_expires_at_ms = Some(6);
    let mut expected = json!({
        "id": {
            "payee": pubky_id_text(&id.payee), "requestHash": bytes_text(&id.request_hash),
        },
        "record": bytes_text(&request.record), "amount": {"asset": "btc", "value": "0.001"},
        "paymentReference": "order-1", "label": null, "proposalExpiresAtMs": 6, "createdAtMs": 5,
        "paymentDeadlineMs": null, "acceptedEndpointIdentifiers": null, "conversion": null,
        "metadataJson": null, "status": "Open", "stopReason": null, "stoppedBy": null,
        "held": null, "manualOnly": false, "divergent": false, "receipt": null,
        "allowance": null, "proofJson": null,
    });
    assert_eq!(request_json(request.clone()), expected);

    request.label = Some("shop1".into());
    request.proposal_expires_at_ms = None;
    request.payment_deadline = Some(PaymentDeadline::At(7));
    request.accepted_endpoint_identifiers =
        Some(vec![PaymentEndpointIdentifier::new(BOLT11).unwrap()]);
    request.conversion = Some(Conversion::PerPeriod);
    request.metadata = Some(object(metadata()));
    request.status = RequestStatus::Cancelled;
    request.stop_reason = Some("sold out".into());
    request.stopped_by = Some(StoppedBy::Payee);
    request.allowance = Some([3; 32]);
    for (member, value) in [
        ("label", json!("shop1")),
        ("proposalExpiresAtMs", Value::Null),
        ("paymentDeadlineMs", json!(7)),
        ("acceptedEndpointIdentifiers", json!([BOLT11])),
        ("conversion", json!({"kind": "PerPeriod"})),
        ("metadataJson", json!(METADATA)),
        ("status", json!("Cancelled")),
        ("stopReason", json!("sold out")),
        ("stoppedBy", json!("Payee")),
        ("allowance", json!(text::<32>(3))),
    ] {
        expected[member] = value;
    }
    assert_eq!(request_json(request.clone()), expected);

    request.stopped_by = Some(StoppedBy::Payer);
    assert_eq!(request_json(request.clone())["stoppedBy"], "Payer");
    request.payment_deadline = Some(PaymentDeadline::PeriodStart { seconds: 60 });
    let shown = request_json(request.clone());
    assert_eq!(shown["paymentDeadlineMs"], Value::Null);
    let flags: [Flag<RequestView>; 2] = [
        (|request| &mut request.manual_only, "manualOnly"),
        (|request| &mut request.divergent, "divergent"),
    ];
    for (flag, member) in flags {
        let mut request = request.clone();
        *flag(&mut request) = true;
        let view = request_json(request);
        for (_, other) in flags {
            assert_eq!(view[other], other == member, "{other}");
        }
    }
}

#[tokio::test]
async fn test_views_request_has_a_name_for_each_status() {
    let (_world, wallet, _) = world().await;
    let request = listed(&wallet).await;
    for (status, name) in [
        (RequestStatus::Open, "Open"),
        (RequestStatus::BeingPaidHere, "BeingPaidHere"),
        (
            RequestStatus::BeingHandledByOtherWallet,
            "BeingHandledByOtherWallet",
        ),
        (RequestStatus::MayBePaid, "MayBePaid"),
        (RequestStatus::Paid, "Paid"),
        (RequestStatus::Rejected, "Rejected"),
        (RequestStatus::Cancelled, "Cancelled"),
        (RequestStatus::Expired, "Expired"),
        (RequestStatus::Held, "Held"),
        (RequestStatus::Unrecorded, "Unrecorded"),
        (RequestStatus::Blocked, "Blocked"),
        (RequestStatus::Divergent, "Divergent"),
        // Only a recurring request has it.
        (RequestStatus::Ended, "Other"),
    ] {
        let mut request = request.clone();
        request.status = status;
        assert_eq!(request_json(request)["status"], name);
    }
}

#[tokio::test]
async fn test_views_request_shows_the_rates_it_fixes() {
    let rate =
        |asset, value| Rate::new(Asset::new(asset).unwrap(), Decimal::new(value).unwrap()).unwrap();
    let rates = vec![rate("btc", "0.00001"), rate("usdt", "1.01")];
    assert_eq!(
        json_of(ConversionView::from(Conversion::Fixed(rates))),
        json!({"kind": "Fixed", "rates": [
            {"asset": "btc", "value": "0.00001"}, {"asset": "usdt", "value": "1.01"},
        ]})
    );
}

#[tokio::test]
async fn test_views_request_held_gives_the_refusal_to_confirm() {
    let (world, mut wallet, _) = world().await;
    world.miss_a_message();
    Box::pin(wallet.receive(None)).await.unwrap();
    let request = listed(&wallet).await;
    let held = Box::new(request.held.clone().unwrap());
    let mut refusals = Refusals::default();
    let keep = |refusal: &Refusal| refusals.keep(refusal);
    let view = json_of(OneTimeRequestView::new(request, keep).unwrap());
    assert_eq!(view["status"], "Held");
    assert_eq!(view["held"]["code"], "held_after_restore");
    let evidence = json!({"kind": "HeldAfterRestore", "record": view["record"]});
    assert_eq!(view["held"]["evidence"], evidence);
    let reference = view["held"]["ref"].as_str().unwrap();
    let refusal = refusals.get(reference, "confirmed").unwrap();
    assert_eq!(refusal, &Refusal::HeldAfterRestore { held });
}

#[tokio::test]
async fn test_views_request_list_keeps_its_holds_until_the_next_list() {
    let (world, mut wallet, _) = world().await;
    world.miss_a_message();
    Box::pin(wallet.receive(None)).await.unwrap();
    let mut requests = wallet.requests().await.unwrap();
    let mut refusals = Refusals::default();
    let view = json_of(ActivityListView::one_time(requests.clone(), &mut refusals));
    let reference = view["entries"][0]["held"]["ref"].as_str().unwrap();
    assert!(refusals.get(reference, "confirmed").is_ok());
    requests.entries.clear();
    ActivityListView::one_time(requests, &mut refusals);
    assert!(refusals.get(reference, "confirmed").is_err());
}

#[tokio::test]
async fn test_views_request_list_leaves_recurring_requests_out() {
    let (_world, wallet, _) = world().await;
    let mut requests = wallet.requests().await.unwrap();
    let mut recurring = requests.entries[0].clone();
    recurring.recurring = true;
    assert!(OneTimeRequestView::new(recurring.clone(), |_| None).is_none());
    let one_time = request_json(requests.entries[0].clone());
    requests.entries.insert(0, recurring);
    (requests.left_out, requests.not_loaded) = (2, 3);
    for complete in [true, false] {
        requests.complete = complete;
        let view = ActivityListView::one_time(requests.clone(), &mut Refusals::default());
        let expected = json!({
            "entries": [one_time], "leftOut": 2, "notLoaded": 3, "complete": complete,
        });
        assert_eq!(json_of(view), expected);
    }
}

#[tokio::test]
async fn test_views_receipt_is_shown_alone_and_with_what_it_is_for() {
    let (world, wallet, payment) = with_receipt().await;
    let mut receipts = wallet.receipts(ReceiptsOf::All).await.unwrap();
    let receipt = &mut receipts.entries[0];
    let request = listed(&wallet).await;
    let mut expected = json!({
        "record": bytes_text(&request.record), "payee": pubky_id_text(&world.request.payee),
        "requestHash": bytes_text(&world.request.request_hash), "period": null,
        "attemptId": payment.attempt_id.to_text(), "messageId": receipt.msg_id,
        "acceptedAtMs": receipt.accepted_at_ms.unwrap(), "paymentReference": "order-1",
        "metadataJson": METADATA,
    });
    assert_eq!(json_of(ReceiptView::from(receipt.clone())), expected);
    let request = request_json(request);
    assert_eq!(request["receipt"], expected);
    assert_eq!(request["status"], "Paid");
    let proof = Value::Object(payment.proof.clone().unwrap().into_members());
    assert_eq!(request["proofJson"], proof.to_string());
    assert_eq!(
        json_of(PaymentEntryView::from(payment))["receipt"],
        expected
    );

    receipt.billing_period = Some(period());
    (receipt.request_hash, receipt.accepted_at_ms) = (None, None);
    (receipt.metadata, receipt.payment_reference) = (None, None);
    expected["period"] = json!({"startsAt": 1, "endsAt": 2});
    for member in [
        "requestHash",
        "acceptedAtMs",
        "metadataJson",
        "paymentReference",
    ] {
        expected[member] = Value::Null;
    }
    (receipts.left_out, receipts.not_loaded, receipts.complete) = (2, 3, false);
    let list = ActivityListView::<ReceiptView>::from(receipts);
    let expected = json!({
        "entries": [expected], "leftOut": 2, "notLoaded": 3, "complete": false,
    });
    assert_eq!(json_of(list), expected);
}

#[tokio::test]
async fn test_views_payment_entry_has_every_member() {
    let (world, _wallet, mut payment) = with_receipt().await;
    payment.receipt = None;
    let proof = Value::Object(payment.proof.clone().unwrap().into_members());
    let mut expected = json!({
        "attemptId": payment.attempt_id.to_text(), "obligation": bytes_text(&payment.obligation),
        "payee": pubky_id_text(&world.request.payee),
        "requestHash": bytes_text(&world.request.request_hash), "period": null,
        "allowance": null, "amount": {"asset": "btc", "value": "0.001"}, "endpoint": BOLT11,
        "stage": "Finished", "commitPending": false, "restored": false, "paidByMethod": true,
        "proofJson": proof.to_string(), "recordHeld": false,
        "paid": {"asset": "btc", "value": "0.001"}, "rate": null, "receipt": null,
    });
    let shown = |payment: &PaymentView| json_of(PaymentEntryView::from(payment.clone()));
    assert_eq!(shown(&payment), expected);

    payment.billing_period = Some(period());
    payment.allowance = Some([3; 32]);
    payment.paid = Some(amount("usdt", "9", "amount").unwrap());
    let rate = Rate::new(Asset::new("usdt").unwrap(), Decimal::new("9000").unwrap());
    payment.rate = Some(rate.unwrap());
    (payment.request_hash, payment.proof) = (None, None);
    for (member, value) in [
        ("period", json!({"startsAt": 1, "endsAt": 2})),
        ("allowance", json!(text::<32>(3))),
        ("paid", json!({"asset": "usdt", "value": "9"})),
        ("rate", json!({"asset": "usdt", "value": "9000"})),
        ("requestHash", Value::Null),
        ("proofJson", Value::Null),
    ] {
        expected[member] = value;
    }
    assert_eq!(shown(&payment), expected);
    payment.paid = None;
    assert_eq!(shown(&payment)["paid"], Value::Null);

    payment.paid_by_method = false;
    let flags: [Flag<PaymentView>; 4] = [
        (|payment| &mut payment.commit_pending, "commitPending"),
        (|payment| &mut payment.restored, "restored"),
        (|payment| &mut payment.paid_by_method, "paidByMethod"),
        (|payment| &mut payment.record_held, "recordHeld"),
    ];
    for (flag, member) in flags {
        let mut payment = payment.clone();
        *flag(&mut payment) = true;
        let view = shown(&payment);
        for (_, other) in flags {
            assert_eq!(view[other], other == member, "{other}");
        }
    }
    for (stage, name) in [
        (Stage::Recorded, "Recorded"),
        (Stage::Attempted, "Attempted"),
        (Stage::Paying, "Paying"),
        (Stage::RailPaid, "RailPaid"),
        (Stage::RailFailed, "RailFailed"),
        (Stage::AcceptanceOwed, "AcceptanceOwed"),
        (Stage::Finished, "Finished"),
        (Stage::Abandoned, "Abandoned"),
    ] {
        payment.stage = stage;
        assert_eq!(shown(&payment)["stage"], name);
    }
}

/// The one destination the preview of `request` shows, and the options of a payment to it.
async fn previewed(
    wallet: &mut Paykit,
    request: RequestRef,
    refusals: &mut Refusals,
) -> (Value, Value) {
    let shown = wallet.request_destination_preview(&request, PayOptions::default());
    let mut shown = Box::pin(shown).await.unwrap();
    assert_eq!(shown.len(), 1);
    let shown = shown.remove(0);
    let payload_hash = bytes_text(&shown.payload_hash);
    let public = PaymentMode::Public(UserConfirmed::new());
    let as_public = ShownDestinationView::new(shown.clone(), public, refusals);
    assert_eq!(json_of(as_public)["publicEndpoints"], true);
    let view = json_of(ShownDestinationView::new(
        shown,
        PaymentMode::Private,
        refusals,
    ));
    assert_eq!(view["payloadHash"], payload_hash);
    let named = json!({ "destination": view });
    (view, named)
}

#[tokio::test]
async fn test_views_shown_destination_is_paid_as_the_page_passes_it_back() {
    let (world, mut wallet, _) = world().await;
    let mut refusals = Refusals::default();
    let (view, named) = previewed(&mut wallet, world.request, &mut refusals).await;
    let expected = json!({
        "appId": bytes_text(&world.shop.app_id()), "identifier": BOLT11, "payload": PAYLOAD,
        "payloadHash": view["payloadHash"],
        "amount": {"asset": "btc", "value": "0.001"}, "publicEndpoints": false,
        "confirmations": [],
    });
    assert_eq!(view, expected);
    let options = payment_options(&named.to_string(), &refusals).unwrap();
    let paid = Box::pin(wallet.pay_request(&world.request, options)).await;
    let answer = payment_answer(Ok(paid.into()), &mut refusals).ok().unwrap();
    assert_eq!(json_of(answer)["outcome"]["kind"], "Paid");
}

#[tokio::test]
async fn test_views_shown_destination_is_paid_once_its_confirmations_are_passed_back() {
    let (world, mut wallet, rail) = world().await;
    wallet.block(&world.request.payee).await.unwrap();
    rail.set_transfer_amount(Some(amount("btc", "0.002", "amount").unwrap()));
    let mut refusals = Refusals::default();
    let (view, mut named) = previewed(&mut wallet, world.request, &mut refusals).await;
    assert_eq!(view["amount"], json!({"asset": "btc", "value": "0.002"}));
    let confirmations = view["confirmations"].as_array().unwrap();
    let codes: BTreeSet<&str> = confirmations
        .iter()
        .map(|refusal| refusal["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, BTreeSet::from(["blocked", "transfer"]));
    let references: Vec<&Value> = confirmations
        .iter()
        .map(|refusal| &refusal["ref"])
        .collect();

    for confirmed in [vec![], vec![references[0]], vec![references[1]]] {
        named["confirmed"] = json!(confirmed);
        let options = payment_options(&named.to_string(), &refusals).unwrap();
        let refused = Box::pin(wallet.pay_request(&world.request, options)).await;
        assert!(refused.outcome.unwrap_err().refusal().is_some());
        assert!(rail.all_executions().is_empty());
    }
    named["confirmed"] = json!(references);
    let options = payment_options(&named.to_string(), &refusals).unwrap();
    let paid = Box::pin(wallet.pay_request(&world.request, options)).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
}

#[tokio::test]
async fn test_views_payment_answer_resolves_with_an_outcome_that_paid_nothing() {
    let attempt = AttemptId::from_bytes([7; 16]);
    let mut told = PaymentResult::from(pay_unreadable_payee().await);
    let failed_app = bytes_text(&told.public_failures[0].app_id);
    told.outcome = Ok(PayOutcome::failed(attempt, "no route".into()));
    let answer = payment_answer(Ok(told), &mut Refusals::default());
    let expected = json!({
        "outcome": {
            "kind": "Failed", "attemptId": text::<16>(7), "reason": "no route", "paid": "No",
        },
        "publicFailures": [{"appId": failed_app, "kind": "Homeserver"}],
    });
    assert_eq!(json_of(answer.ok().unwrap()), expected);
}

#[test]
fn test_views_outcome_of_an_unknown_kind_may_be_paid() {
    let attempt_id = || text::<16>(7);
    for was_paid in [WasPaid::Yes, WasPaid::Maybe, WasPaid::No] {
        let case = PaymentOutcomeCase::Other {
            attempt_id: attempt_id(),
        };
        let view = json_of(PaymentOutcomeView::new(case, was_paid));
        let expected = json!({"kind": "Other", "attemptId": attempt_id(), "paid": "Maybe"});
        assert_eq!(view, expected);
    }
}

#[tokio::test]
async fn test_views_payment_answer_rejects_with_the_error_and_the_failed_apps() {
    let mut told = PaymentResult::from(pay_unreadable_payee().await);
    let failed_app = bytes_text(&told.public_failures[0].app_id);
    let refusal = may_be_paid(PaymentDoubt::default());
    let error = || WalletError::from(PaykitError::Refused(refusal.clone()));
    told.outcome = Err(error());
    let mut refusals = Refusals::default();
    let answer = json_of(payment_answer(Ok(told), &mut refusals).err().unwrap());
    let reference = answer["refusal"]["ref"].as_str().unwrap();
    assert_eq!(refusals.get(reference, "confirmed").unwrap(), &refusal);
    let mut expected = error_json(error());
    expected["refusal"]["ref"] = json!(reference);
    expected["publicFailures"] = json!([{"appId": failed_app, "kind": "Homeserver"}]);
    assert_eq!(answer, expected);
}

#[test]
fn test_views_payment_answer_rejects_with_an_error_of_the_wallet() {
    let answer = payment_answer(Err(WalletError::Closed), &mut Refusals::default());
    let mut expected = error_json(WalletError::Closed);
    expected["publicFailures"] = json!([]);
    assert_eq!(json_of(answer.err().unwrap()), expected);
}

#[tokio::test]
async fn test_views_public_failure_quotes_no_server() {
    let mut failure = pay_unreadable_payee().await.public_failures.remove(0);
    failure.app_id = [4; 16];
    let quoted = || "outside text".to_owned();
    for (reason, kind) in [
        (
            PublicAppFailureReason::Homeserver(TransportError::Refused(quoted())),
            "Homeserver",
        ),
        (PublicAppFailureReason::Refused(quoted()), "Refused"),
        (PublicAppFailureReason::Expired(quoted()), "Expired"),
        (PublicAppFailureReason::OverBound, "OverBound"),
    ] {
        failure.reason = reason;
        let view = json_of(PublicFailureView::from(failure.clone()));
        assert_eq!(view, json!({"appId": text::<16>(4), "kind": kind}));
    }
}
