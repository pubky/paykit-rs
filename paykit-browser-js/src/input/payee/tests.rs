use paykit_sdk::PaymentAmount;
use serde_json::json;

use super::*;
use crate::input::{amount, bytes_text, MAX_SAFE_INTEGER};

const IDENTIFIER: &str = "btc-lightning-bolt11";
const OTHER: &str = "btc-bitcoin-p2wpkh";

/// The least a request needs, and the draft it gives.
fn least() -> (Value, RequestDraft) {
    let given = json!({
        "amount": {"asset": "btc", "value": "0.001"}, "destination": {"kind": "Any"},
        "paymentReference": "order-1",
    });
    (given, draft_to(RequestDestination::Any))
}

fn draft_to(destination: RequestDestination) -> RequestDraft {
    RequestDraft::new(
        btc("0.001"),
        PaymentReference::new("order-1").unwrap(),
        destination,
    )
}

fn btc(value: &str) -> PaymentAmount {
    amount("btc", value, "amount").unwrap()
}

fn id(text: &str) -> PaymentEndpointIdentifier {
    PaymentEndpointIdentifier::new(text).unwrap()
}

fn payload(text: &str) -> PaymentEndpointPayload {
    PaymentEndpointPayload::new(text).unwrap()
}

/// `given` with `member` set to `value`.
fn with(given: &Value, member: &str, value: Value) -> Value {
    let mut given = given.clone();
    given[member] = value;
    given
}

/// `given` with no `member`.
fn without(given: &Value, member: &str) -> Value {
    let mut given = given.clone();
    given.as_object_mut().unwrap().remove(member).unwrap();
    given
}

fn draft(given: &Value) -> Result<RequestDraft, WalletError> {
    request_draft(&given.to_string())
}

/// The draft whose `member` is `value`.
fn draft_with(member: &str, value: Value) -> Result<RequestDraft, WalletError> {
    draft(&with(&least().0, member, value))
}

fn options(given: Value) -> Result<ReceiptDetails, WalletError> {
    receipt_options(&given.to_string())
}

/// The field that `read` is refused for.
#[track_caller]
fn refused<T>(read: Result<T, WalletError>) -> &'static str {
    match read.err().unwrap() {
        WalletError::InvalidInput { field } => field,
        other => panic!("{other:?}"),
    }
}

#[test]
fn test_request_draft_needs_an_amount_a_reference_and_a_destination() {
    let (given, expected) = least();
    assert_eq!(draft(&given).unwrap(), expected);
    for member in ["amount", "paymentReference", "destination"] {
        assert_eq!(refused(draft(&without(&given, member))), member);
        assert_eq!(refused(draft_with(member, Value::Null)), member);
    }
    for wrong in [
        json!({"asset": "btc", "value": "-1"}),
        json!({"asset": "", "value": "1"}),
        json!({"asset": "btc", "value": 1}),
        json!({"asset": "btc"}),
        json!({"asset": "btc", "value": "1", "unit": "sat"}),
    ] {
        let read = draft_with("amount", wrong.clone());
        assert_eq!(refused(read), "amount", "{wrong}");
    }
    let empty = draft_with("paymentReference", json!(""));
    assert_eq!(refused(empty), "paymentReference");
}

#[test]
fn test_request_draft_takes_every_choice() {
    let (mut given, expected) = least();
    for (member, value) in [
        ("proposalExpiresAtMs", json!(5)),
        ("paymentDeadlineMs", json!(6)),
        ("acceptedEndpointIdentifiers", json!([IDENTIFIER, OTHER])),
        (
            "conversion",
            json!({"kind": "Fixed", "rates": [{"asset": "usdt", "value": "9000"}]}),
        ),
        ("metadataJson", json!(r#"{"order":18446744073709551615}"#)),
        ("inviteCode", json!("invite-1")),
    ] {
        given[member] = value;
    }
    let usdt = amount("usdt", "9000", "amount").unwrap();
    let rate = Rate::new(usdt.asset, usdt.value).unwrap();
    let metadata = json!({"order": u64::MAX}).as_object().unwrap().clone();
    let expected = expected
        .with_proposal_expires_at_ms(5)
        .with_payment_deadline_ms(6)
        .with_accepted_endpoint_identifiers(vec![id(IDENTIFIER), id(OTHER)])
        .with_conversion(Conversion::Fixed(vec![rate]))
        .with_metadata(metadata)
        .with_invite_code("invite-1".into());
    assert_eq!(draft(&given).unwrap(), expected);
}

#[test]
fn test_request_draft_takes_null_for_a_choice_left_out_but_for_a_time() {
    let (mut given, expected) = least();
    for member in [
        "acceptedEndpointIdentifiers",
        "conversion",
        "metadataJson",
        "inviteCode",
    ] {
        given[member] = Value::Null;
    }
    assert_eq!(draft(&given).unwrap(), expected);
}

#[test]
fn test_request_draft_refuses_a_time_that_is_none() {
    for member in ["proposalExpiresAtMs", "paymentDeadlineMs"] {
        let last = draft_with(member, json!(MAX_TIME_MS)).unwrap();
        let times = [last.proposal_expires_at_ms, last.payment_deadline_ms];
        assert!(times.contains(&Some(MAX_TIME_MS)) && times.contains(&None));
        for wrong in [
            // As JSON writes `NaN`.
            Value::Null,
            json!(MAX_TIME_MS + 1),
            json!(MAX_SAFE_INTEGER + 1),
            json!(-1),
            json!(1.5),
            json!("2026-01-01T00:00:00.000Z"),
            json!(true),
        ] {
            let read = draft_with(member, wrong.clone());
            assert_eq!(refused(read), member, "{wrong}");
        }
    }
}

#[test]
fn test_request_draft_refuses_what_a_one_time_request_has_not() {
    for member in [
        "recurrence",
        "periodDeadlineS",
        "perPeriodEndpoints",
        "deadline",
    ] {
        for value in [Value::Null, json!(1)] {
            assert_eq!(refused(draft_with(member, value)), "draft", "{member}");
        }
    }
    for conversion in [
        json!({"kind": "PerPeriod"}),
        json!({"kind": "PerPeriod", "rates": []}),
        json!({"kind": "Fixed"}),
        json!({"rates": []}),
        json!({"kind": "Fixed", "rates": [], "period": null}),
        json!({"kind": "Fixed", "rates": [{"asset": "usdt"}]}),
        json!({"kind": "Fixed", "rates": [{"asset": "usdt", "value": "0"}]}),
    ] {
        let read = draft_with("conversion", conversion.clone());
        assert_eq!(refused(read), "conversion", "{conversion}");
    }
    for other in ["", "null", "[]", "{", r#""draft""#] {
        assert_eq!(refused(request_draft(other)), "draft", "{other}");
    }
}

#[test]
fn test_request_draft_names_a_wrong_choice() {
    for (member, wrong) in [
        ("acceptedEndpointIdentifiers", json!(["not/an/endpoint"])),
        ("metadataJson", json!("[]")),
        ("metadataJson", json!(r#"{"n":1e2}"#)),
    ] {
        assert_eq!(refused(draft_with(member, wrong)), member);
    }
}

#[test]
fn test_request_draft_is_paid_to_one_kind_of_destination() {
    let app_id = bytes_text(&[1; 16]);
    let endpoint = json!({"identifier": IDENTIFIER, "payload": "lnbc1invoice"});
    let named = BTreeMap::from([(id(IDENTIFIER), payload("lnbc1invoice"))]);
    for (given, destination) in [
        (json!({"kind": "Any"}), RequestDestination::Any),
        (
            json!({"kind": "RequiredApp", "appId": app_id}),
            RequestDestination::RequiredApp([1; 16]),
        ),
        (
            json!({"kind": "Endpoints", "endpoints": [endpoint]}),
            RequestDestination::Endpoints(named),
        ),
    ] {
        let read = draft_with("destination", given);
        assert_eq!(read.unwrap(), draft_to(destination));
    }
    for wrong in [
        json!({}),
        json!({"kind": "any"}),
        json!({"kind": "Any", "appId": app_id}),
        json!({"kind": "Any", "endpoints": [endpoint]}),
        json!({"kind": "Any", "label": null}),
        json!({"kind": "RequiredApp"}),
        json!({"kind": "RequiredApp", "appId": app_id, "endpoints": [endpoint]}),
        json!({"kind": "Endpoints"}),
        json!({"kind": "Endpoints", "endpoints": [endpoint], "appId": app_id}),
    ] {
        let read = draft_with("destination", wrong.clone());
        assert_eq!(refused(read), "destination", "{wrong}");
    }
    let other = json!({"kind": "RequiredApp", "appId": bytes_text(&[1; 32])});
    assert_eq!(refused(draft_with("destination", other)), "appId");
    // Only a list says which of its endpoints are single-use.
    let marked = with(&endpoint, "singleUse", json!(true));
    let marked = json!({"kind": "Endpoints", "endpoints": [marked]});
    assert_eq!(refused(draft_with("destination", marked)), "endpoints");
}

#[test]
fn test_private_list_keeps_the_mark_of_each_endpoint() {
    let given = json!([
        {"identifier": IDENTIFIER, "payload": "lnbc1invoice", "singleUse": true},
        {"identifier": OTHER, "payload": "bc1qaddress", "singleUse": false},
    ]);
    let offered = |text, single_use| ListEndpoint {
        payload: payload(text),
        single_use,
    };
    let expected = BTreeMap::from([
        (id(IDENTIFIER), offered("lnbc1invoice", true)),
        (id(OTHER), offered("bc1qaddress", false)),
    ]);
    assert_eq!(private_list(&given.to_string()).unwrap(), expected);
}

#[test]
fn test_private_list_refuses_an_endpoint_that_is_none() {
    let endpoint = json!({"identifier": IDENTIFIER, "payload": "lnbc1", "singleUse": false});
    let list = |endpoints: Value| private_list(&endpoints.to_string());
    assert!(list(json!([endpoint])).is_ok());
    for member in ["identifier", "payload", "singleUse"] {
        for wrong in [
            without(&endpoint, member),
            with(&endpoint, member, Value::Null),
        ] {
            assert_eq!(refused(list(json!([wrong]))), member, "{wrong}");
        }
    }
    for (member, wrong) in [("identifier", "private"), ("payload", "")] {
        let wrong = with(&endpoint, member, json!(wrong));
        assert_eq!(refused(list(json!([wrong]))), member);
    }
    let again = with(&endpoint, "payload", json!("lnbc2"));
    assert_eq!(refused(list(json!([endpoint, again]))), "identifier");
    for wrong in [
        json!([]),
        json!(null),
        endpoint.clone(),
        json!([[IDENTIFIER, "lnbc1", false]]),
        json!([with(&endpoint, "singleUse", json!("no"))]),
        json!([with(&endpoint, "label", Value::Null)]),
    ] {
        assert_eq!(refused(list(wrong.clone())), "endpoints", "{wrong}");
    }
    assert_eq!(refused(private_list("")), "endpoints");
}

#[test]
fn test_receipt_options_choose_nothing_by_themselves() {
    let nothing = json!({
        "storeOnly": null, "metadataJson": null, "paymentReference": null,
        "unmarkedCreditConfirmed": null, "maybeCreditedConfirmed": null,
    });
    let declined = json!({
        "storeOnly": false, "unmarkedCreditConfirmed": false, "maybeCreditedConfirmed": false,
    });
    for given in [json!({}), nothing, declined] {
        assert_eq!(options(given).unwrap(), ReceiptDetails::new());
    }
}

#[test]
fn test_receipt_options_take_each_choice_alone() {
    let metadata = json!({"n": 1}).as_object().unwrap().clone();
    let reference = PaymentReference::new("sale-1").unwrap();
    let (none, yes) = (ReceiptDetails::new, UserConfirmed::new);
    for (given, expected) in [
        (json!({"storeOnly": true}), none().store_only()),
        (
            json!({"metadataJson": r#"{"n":1}"#}),
            none().with_metadata(metadata),
        ),
        (
            json!({"paymentReference": "sale-1"}),
            none().with_payment_reference(reference),
        ),
        (
            json!({"unmarkedCreditConfirmed": true}),
            none().with_unmarked_credit_confirmed(yes()),
        ),
        (
            json!({"maybeCreditedConfirmed": true}),
            none().with_maybe_credited_confirmed(yes()),
        ),
        (
            json!({"unmarkedCreditConfirmed": true, "maybeCreditedConfirmed": true}),
            none()
                .with_unmarked_credit_confirmed(yes())
                .with_maybe_credited_confirmed(yes()),
        ),
    ] {
        assert_eq!(options(given.clone()).unwrap(), expected, "{given}");
    }
}

#[test]
fn test_receipt_options_refuse_what_they_are_not() {
    for (given, field) in [
        (json!({"metadataJson": "{"}), "metadataJson"),
        (json!({"paymentReference": ""}), "paymentReference"),
        (json!({"maybeCreditedConfirmed": "true"}), "options"),
        (json!({"unmarkedCreditConfirmed": 1}), "options"),
        // Nothing confirms every risk at once, and no reference confirms one.
        (json!({"confirmed": true}), "options"),
        (json!({"confirmed": ["AA"]}), "options"),
        (json!([true]), "options"),
        (Value::Null, "options"),
    ] {
        assert_eq!(refused(options(given.clone())), field, "{given}");
    }
    assert_eq!(refused(receipt_options("")), "options");
}
