use paykit_sdk::{BlockedPayment, PaymentDoubt};
use serde_json::json;

use super::*;
use crate::input::{amount, bytes_text, pubky_id_text};

const ATTEMPT: [u8; 16] = [7; 16];

/// A payment to a private destination with what the user was shown of it, and the choices it gives.
fn shown_destination() -> (Value, PayOptions) {
    let given = json!({
        "listApp": bytes_text(&[1; 16]), "endpoint": "btc-lightning-bolt11",
        "expectedPayloadHash": bytes_text(&[2; 32]),
        "expectedAmount": {"asset": "btc", "value": "0.001"},
    });
    let choices = PayOptions::default()
        .with_list_app([1; 16])
        .with_endpoint(PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap())
        .with_expected_payload_hash([2; 32])
        .with_expected_amount(amount("btc", "0.001", "amount").unwrap());
    (given, choices)
}

/// `given` with `member` set to `value`.
fn with(given: &Value, member: &str, value: Value) -> Value {
    let mut given = given.clone();
    given[member] = value;
    given
}

fn pay(given: &Value) -> Result<PayOptions, WalletError> {
    payment_options(&given.to_string(), &Refusals::default())
}

fn preview(given: &Value) -> Result<PayOptions, WalletError> {
    preview_options(&given.to_string(), &Refusals::default())
}

/// The field that `read` is refused for.
#[track_caller]
fn refused<T: std::fmt::Debug>(read: Result<T, WalletError>) -> &'static str {
    match read.unwrap_err() {
        WalletError::InvalidInput { field } => field,
        other => panic!("{other:?}"),
    }
}

fn doubt(n: u8) -> PaymentDoubt {
    let mut doubt = PaymentDoubt::default();
    doubt.obligation = [n; 32];
    doubt
}

fn may_be_paid(doubt: PaymentDoubt) -> Refusal {
    Refusal::MayBePaid {
        reason: "outside text".into(),
        doubt: Some(Box::new(doubt)),
    }
}

/// A refusal to pay a blocked payee, and the choices that confirm it.
async fn blocked() -> (Refusal, BlockedPayment) {
    use crate::test_world::World;
    let rail = std::sync::Arc::new(paykit_sdk::rail::FakeRail::new());
    let timer = std::sync::Arc::new(crate::testing::NoWait);
    let (world, mut wallet) = World::new(rail, timer).await;
    wallet.block(&world.request.payee).await.unwrap();
    let paid = Box::pin(wallet.pay_request(&world.request, PayOptions::default())).await;
    let refusal = paid.outcome.unwrap_err().refusal().unwrap().clone();
    let Refusal::Blocked { payment } = &refusal else {
        panic!("{refusal:?}");
    };
    let payment = *payment.clone();
    (refusal, payment)
}

#[test]
fn test_request_id_is_taken_as_a_request_shows_it() {
    let request = RequestRef {
        payee: [3; 32],
        request_hash: [4; 32],
    };
    let shown = serde_json::to_value(RequestIdView::from(request)).unwrap();
    assert_eq!(request_id(&shown.to_string()).unwrap(), request);
    for (member, value) in [
        // Each is a text of the other's form.
        ("payee", json!(bytes_text(&[3; 32]))),
        ("requestHash", json!(pubky_id_text(&[4; 32]))),
        ("requestHash", json!(bytes_text(&[4; 16]))),
    ] {
        let other = with(&shown, member, value).to_string();
        assert_eq!(refused(request_id(&other)), member);
    }
    for (member, value) in [
        ("payee", Value::Null),
        ("requestHash", json!(4)),
        ("period", Value::Null),
    ] {
        let other = with(&shown, member, value).to_string();
        assert_eq!(refused(request_id(&other)), "id", "{other}");
    }
    let list = json!([shown["payee"], shown["requestHash"]]);
    for other in ["", "null", "{}", &list.to_string()] {
        assert_eq!(refused(request_id(other)), "id", "{other}");
    }
}

#[test]
fn test_attempt_id_is_the_text_a_payment_shows() {
    let attempt = AttemptId::from_bytes(ATTEMPT);
    assert_eq!(attempt_id(&attempt.to_text()).unwrap(), attempt);
    for other in ["", "hidden", &bytes_text(&[7; 32])] {
        assert_eq!(refused(attempt_id(other)), "attemptId");
    }
}

#[test]
fn test_payment_options_name_the_destination_the_user_was_shown() {
    let (given, choices) = shown_destination();
    assert_eq!(pay(&given).unwrap(), choices);
    for (member, value) in [
        ("listApp", json!("not an app")),
        ("listApp", json!(bytes_text(&[1; 32]))),
        ("endpoint", json!("not/an/endpoint")),
        ("endpoint", json!("private")),
        ("expectedPayloadHash", json!(bytes_text(&[2; 16]))),
    ] {
        assert_eq!(refused(pay(&with(&given, member, value))), member);
    }
}

#[test]
fn test_payment_options_refuse_a_destination_with_a_member_left_out() {
    let (given, _) = shown_destination();
    for member in [
        "listApp",
        "endpoint",
        "expectedPayloadHash",
        "expectedAmount",
    ] {
        assert_eq!(refused(pay(&with(&given, member, Value::Null))), member);
        let mut without = given.clone();
        without.as_object_mut().unwrap().remove(member);
        assert_eq!(refused(pay(&without)), member);
        // Only the amount of a public endpoint may be unknown.
        let public = pay(&with(&without, "publicEndpoints", json!(true)));
        if member == "expectedAmount" {
            assert_eq!(public.unwrap().expected_amount, None);
        } else {
            assert_eq!(refused(public), member);
        }
        let private = pay(&with(&without, "publicEndpoints", json!(false)));
        assert_eq!(refused(private), member);
    }
}

#[test]
fn test_payment_options_take_an_amount_of_decimal_text_alone() {
    let (given, _) = shown_destination();
    let public = with(&given, "publicEndpoints", json!(true));
    for amount in [
        json!({"asset": "btc", "value": "1e3"}),
        json!({"asset": "", "value": "1"}),
        json!({"asset": "btc", "value": 1}),
        json!({"asset": "btc", "value": null}),
        json!({"asset": "btc"}),
        json!({"value": "1"}),
        json!({"asset": "btc", "value": "1", "fee": null}),
        json!({}),
    ] {
        for given in [&given, &public] {
            let read = pay(&with(given, "expectedAmount", amount.clone()));
            assert_eq!(refused(read), "expectedAmount", "{amount}");
        }
    }
    // Of another form than an object.
    for amount in [json!(["btc", "1"]), json!("1"), json!(1)] {
        let read = pay(&with(&given, "expectedAmount", amount));
        assert_eq!(refused(read), "options");
    }
}

#[test]
fn test_payment_options_take_each_choice_only_when_it_is_true() {
    let confirmed = UserConfirmed::new;
    let (given, choices) = shown_destination();
    let public = choices.clone().with_mode(PaymentMode::Public(confirmed()));
    let unconfirmed = choices
        .clone()
        .with_unconfirmed_identity_confirmed(confirmed());
    for (member, chosen) in [
        ("publicEndpoints", public),
        ("unconfirmedIdentity", unconfirmed),
    ] {
        assert_eq!(pay(&with(&given, member, json!(true))).unwrap(), chosen);
        for not_chosen in [json!(false), Value::Null] {
            let read = pay(&with(&given, member, not_chosen));
            assert_eq!(read.unwrap(), choices);
        }
        let alone = json!({ member: true });
        let (mode, identity) = (chosen.mode, chosen.unconfirmed_identity_confirmed);
        let read = preview(&alone).unwrap();
        assert_eq!(
            (read.mode, read.unconfirmed_identity_confirmed),
            (mode, identity)
        );
    }
}

#[test]
fn test_options_refuse_another_form_and_a_name_they_do_not_know() {
    let (given, _) = shown_destination();
    let refusals = Refusals::default();
    for (member, value) in [
        ("expectedAmmount", json!({"asset": "btc", "value": "1"})),
        ("expectedAmmount", Value::Null),
        ("earlyPayment", json!(true)),
        ("confirmAll", json!(true)),
        ("publicEndpoints", json!("true")),
        ("publicEndpoints", json!(1)),
        ("unconfirmedIdentity", json!("yes")),
        ("confirmed", json!(true)),
        ("confirmed", json!("all")),
        ("confirmed", json!([null])),
        ("listApp", json!(1)),
    ] {
        assert_eq!(
            refused(pay(&with(&given, member, value.clone()))),
            "options"
        );
        let alone = json!({ member: value });
        assert_eq!(refused(preview(&alone)), "options", "{alone}");
    }
    for text in [
        "",
        "null",
        "[]",
        "true",
        "{",
        r#"[null,null,null,null,null,null,null]"#,
    ] {
        assert_eq!(refused(payment_options(text, &refusals)), "options");
        assert_eq!(refused(preview_options(text, &refusals)), "options");
    }
}

#[tokio::test]
async fn test_payment_options_confirm_the_refusals_of_their_references() {
    let (blocked, payment) = blocked().await;
    let mut refusals = Refusals::default();
    let blocked = refusals.keep(&blocked).unwrap();
    let in_doubt = [1, 2].map(|n| refusals.keep(&may_be_paid(doubt(n))).unwrap());
    let (given, choices) = shown_destination();
    let pay =
        |refs: Value| payment_options(&with(&given, "confirmed", refs).to_string(), &refusals);
    for none in [json!([]), Value::Null] {
        assert_eq!(pay(none).unwrap(), choices);
    }
    let one = pay(json!([blocked]));
    let blocked_confirmed = choices.with_blocked_confirmed(payment);
    assert_eq!(one.unwrap(), blocked_confirmed);
    // Each of its own kind, and the later one of two of the same kind.
    let each = pay(json!([in_doubt[0], blocked, in_doubt[1]]));
    let confirmed = blocked_confirmed.with_may_be_paid_confirmed(doubt(2));
    assert_eq!(each.unwrap(), confirmed);
}

#[test]
fn test_options_refuse_a_reference_the_wallet_does_not_know() {
    let mut refusals = Refusals::default();
    let known = refusals.keep(&may_be_paid(doubt(1))).unwrap();
    let (given, _) = shown_destination();
    let unknown = bytes_text(&[9; 16]);
    for refs in [
        json!([unknown]),
        json!([known, unknown]),
        json!(["may_be_paid"]),
        json!([""]),
    ] {
        let paying = with(&given, "confirmed", refs.clone()).to_string();
        assert_eq!(refused(payment_options(&paying, &refusals)), "confirmed");
        let shown = json!({ "confirmed": refs }).to_string();
        assert_eq!(refused(preview_options(&shown, &refusals)), "confirmed");
    }
}

#[test]
fn test_options_refuse_a_refusal_no_confirmation_lifts() {
    let mut refusals = Refusals::default();
    let lacks_doubt = Refusal::MayBePaid {
        reason: String::new(),
        doubt: None,
    };
    let (given, _) = shown_destination();
    for refusal in [lacks_doubt, Refusal::AlreadyPaid] {
        let confirmed = json!([refusals.keep(&refusal).unwrap()]);
        let paying = with(&given, "confirmed", confirmed.clone()).to_string();
        assert_eq!(refused(payment_options(&paying, &refusals)), "confirmed");
        let shown = json!({ "confirmed": confirmed }).to_string();
        assert_eq!(refused(preview_options(&shown, &refusals)), "confirmed");
    }
}

#[tokio::test]
async fn test_preview_options_confirm_only_what_holds_every_destination() {
    let (blocked, _) = blocked().await;
    let mut refusals = Refusals::default();
    let blocked = refusals.keep(&blocked).unwrap();
    let in_doubt = refusals.keep(&may_be_paid(doubt(1))).unwrap();
    let preview =
        |refs: Value| preview_options(&json!({ "confirmed": refs }).to_string(), &refusals);
    let confirmed = PayOptions::default().with_may_be_paid_confirmed(doubt(1));
    assert_eq!(preview(json!([in_doubt])).unwrap(), confirmed);
    for refs in [json!([blocked]), json!([in_doubt, blocked])] {
        assert_eq!(refused(preview(refs)), "confirmed");
    }
}

#[tokio::test]
async fn test_preview_options_confirm_a_hold() {
    let rail = std::sync::Arc::new(paykit_sdk::rail::FakeRail::new());
    let timer = std::sync::Arc::new(crate::testing::NoWait);
    let (world, mut wallet) = crate::test_world::World::new(rail, timer).await;
    world.miss_a_message();
    Box::pin(wallet.receive(None)).await.unwrap();
    let held = wallet.request(&world.request).await.unwrap().held.unwrap();
    let refusal = Refusal::HeldAfterRestore {
        held: Box::new(held.clone()),
    };
    let mut refusals = Refusals::default();
    let reference = refusals.keep(&refusal).unwrap();
    let given = json!({ "confirmed": [reference] }).to_string();
    let confirmed = PayOptions::default().with_possibly_cancelled_confirmed(held);
    assert_eq!(preview_options(&given, &refusals).unwrap(), confirmed);
}

#[test]
fn test_preview_options_take_no_destination() {
    assert_eq!(preview(&json!({})).unwrap(), PayOptions::default());
    let (given, _) = shown_destination();
    for (member, value) in given.as_object().unwrap() {
        assert_eq!(refused(preview(&json!({ member: value }))), member);
        let none = json!({ member: null });
        assert_eq!(preview(&none).unwrap(), PayOptions::default());
    }
}

/// Every outcome the SDK gives, each with the kind and the other members of its view.
fn outcomes() -> Vec<(PayOutcome, &'static str, Value)> {
    let attempt = AttemptId::from_bytes(ATTEMPT);
    let none = || json!({});
    vec![
        (
            PayOutcome::paid(attempt, Some("proof-1".into())),
            "Paid",
            json!({"proofMessageId": "proof-1"}),
        ),
        (
            PayOutcome::paid(attempt, None),
            "Paid",
            json!({"proofMessageId": null}),
        ),
        (
            PayOutcome::paid_unreported(attempt),
            "PaidUnreported",
            none(),
        ),
        (
            PayOutcome::failed(attempt, "no route".into()),
            "Failed",
            json!({"reason": "no route"}),
        ),
        (PayOutcome::pending(attempt), "Pending", none()),
        (PayOutcome::uncertain(attempt), "Uncertain", none()),
        (
            PayOutcome::paid_outcome_unwritten(attempt),
            "PaidOutcomeUnwritten",
            none(),
        ),
        (PayOutcome::record_held(attempt), "RecordHeld", none()),
        (
            PayOutcome::record_divergent(attempt, [8; 32]),
            "RecordDivergent",
            json!({"record": bytes_text(&[8; 32])}),
        ),
        (PayOutcome::resolved(attempt), "Resolved", none()),
    ]
}

#[test]
fn test_payment_outcome_is_shown_by_its_case_and_taken_back_the_same() {
    for (outcome, kind, mut expected) in outcomes() {
        expected["kind"] = json!(kind);
        expected["attemptId"] = json!(bytes_text(&ATTEMPT));
        let view = PaymentOutcomeView::from(outcome.clone());
        let shown = serde_json::to_value(view).unwrap();
        assert_eq!(shown, expected);
        assert_eq!(payment_outcome(&shown.to_string()).unwrap(), outcome);

        let other = with(&shown, "attemptId", json!("AA"));
        assert_eq!(refused(payment_outcome(&other.to_string())), "attemptId");
        for (member, value) in [("paid", json!(true)), ("attemptId", json!(7))] {
            let other = with(&shown, member, value).to_string();
            assert_eq!(refused(payment_outcome(&other)), "outcome", "{other}");
        }
    }
}

#[test]
fn test_payment_outcome_refuses_what_no_wallet_gives() {
    let attempt = bytes_text(&ATTEMPT);
    for given in [
        json!({"kind": "Other", "attemptId": attempt}),
        json!({"kind": "paid", "attemptId": attempt}),
        json!({"kind": "Refunded", "attemptId": attempt}),
        json!({"kind": "Pending"}),
        json!({"kind": "Failed", "attemptId": attempt}),
        json!({"kind": "RecordDivergent", "attemptId": attempt}),
        json!({"attemptId": attempt}),
        json!(["Pending", attempt]),
        json!("Pending"),
        json!(null),
    ] {
        let read = payment_outcome(&given.to_string());
        assert_eq!(refused(read), "outcome", "{given}");
    }
    let record = json!({"kind": "RecordDivergent", "attemptId": attempt, "record": attempt});
    assert_eq!(refused(payment_outcome(&record.to_string())), "record");
}
