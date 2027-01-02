use std::sync::Arc;

use paykit_sdk::rail::FakeRail;
use paykit_sdk::{BlockedPayment, Paykit, PaymentDoubt, Refusal};
use serde_json::json;

use super::*;
use crate::input::{amount, bytes_text, pubky_id_text};
use crate::test_world::{World, PAYLOAD};
use crate::testing::NoWait;
use crate::views::refusal::RefusalView;

const ATTEMPT: [u8; 16] = [7; 16];

/// A payment to a private destination as the user was shown it, and the choices it gives.
fn shown_destination() -> (Value, PayOptions) {
    let payload = PaymentEndpointPayload::new(PAYLOAD).unwrap();
    let hash = payload_hash(&payload);
    let given = json!({ "destination": {
        "appId": bytes_text(&[1; 16]), "identifier": "btc-lightning-bolt11", "payload": PAYLOAD,
        "payloadHash": bytes_text(&hash), "amount": {"asset": "btc", "value": "0.001"},
        "publicEndpoints": false, "confirmations": [],
    } });
    let choices = PayOptions::default()
        .with_list_app([1; 16])
        .with_endpoint(PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap())
        .with_expected_payload_hash(hash)
        .with_expected_amount(amount("btc", "0.001", "amount").unwrap());
    (given, choices)
}

/// `given` with `member` set to `value`.
fn with(given: &Value, member: &str, value: Value) -> Value {
    let mut given = given.clone();
    given[member] = value;
    given
}

/// `given` with `member` of its destination set to `value`.
fn shown_with(given: &Value, member: &str, value: Value) -> Value {
    let shown = with(&given["destination"], member, value);
    with(given, "destination", shown)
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

async fn world() -> (World, Paykit) {
    World::new(Arc::new(FakeRail::new()), Arc::new(NoWait)).await
}

/// A refusal to pay a blocked payee, and the payment that its confirmation names.
async fn blocked() -> (Refusal, BlockedPayment) {
    let (world, mut wallet) = world().await;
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
        ("appId", json!("not an app")),
        ("appId", json!(bytes_text(&[1; 32]))),
        ("identifier", json!("not/an/endpoint")),
        ("identifier", json!("private")),
        ("payload", json!("")),
        ("payloadHash", json!(bytes_text(&[2; 16]))),
    ] {
        let other = shown_with(&given, member, value);
        assert_eq!(refused(pay(&other)), member, "{other}");
    }
}

#[test]
fn test_payment_options_refuse_a_payload_of_another_hash() {
    let (given, _) = shown_destination();
    for (member, value) in [
        ("payload", json!("lnbc1another")),
        ("payloadHash", json!(bytes_text(&[2; 32]))),
    ] {
        assert_eq!(refused(pay(&shown_with(&given, member, value))), "payload");
    }
}

#[test]
fn test_payment_options_refuse_a_destination_with_a_member_left_out() {
    let (private, _) = shown_destination();
    let public = shown_with(&private, "publicEndpoints", json!(true));
    for given in [private, public] {
        let members = given["destination"].as_object().unwrap();
        assert_eq!(members.len(), 7);
        for member in members.keys() {
            assert_eq!(
                refused(pay(&shown_with(&given, member, json!(null)))),
                member
            );
            let mut without = given.clone();
            let shown = without["destination"].as_object_mut().unwrap();
            shown.remove(member);
            assert_eq!(refused(pay(&without)), member);
        }
    }
    for none in [json!({}), json!({ "destination": null })] {
        assert_eq!(refused(pay(&none)), "destination");
    }
}

#[test]
fn test_payment_options_refuse_a_destination_of_another_form() {
    let (given, _) = shown_destination();
    for (member, value) in [
        ("listApp", json!(bytes_text(&[1; 16]))),
        ("confirmed", json!([])),
        ("appId", json!(1)),
        ("amount", json!(["btc", "1"])),
        ("amount", json!("1")),
        ("publicEndpoints", json!("false")),
        ("confirmations", json!("none")),
    ] {
        let other = shown_with(&given, member, value);
        assert_eq!(refused(pay(&other)), "destination", "{other}");
    }
    for other in [json!([given["destination"]]), json!("the first")] {
        let other = with(&given, "destination", other);
        assert_eq!(refused(pay(&other)), "options", "{other}");
    }
}

#[test]
fn test_payment_options_pay_as_the_destination_was_previewed() {
    let (given, choices) = shown_destination();
    let public = pay(&shown_with(&given, "publicEndpoints", json!(true)));
    let mode = PaymentMode::Public(UserConfirmed::new());
    assert_eq!(public.unwrap(), choices.with_mode(mode));
    // The choice is the destination's alone.
    let beside = with(&given, "publicEndpoints", json!(true));
    assert_eq!(refused(pay(&beside)), "options");
}

#[test]
fn test_payment_options_take_an_amount_of_decimal_text_alone() {
    let (given, _) = shown_destination();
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
        let read = pay(&shown_with(&given, "amount", amount.clone()));
        assert_eq!(refused(read), "amount", "{amount}");
    }
}

#[test]
fn test_options_take_each_choice_only_when_it_is_true() {
    let (given, choices) = shown_destination();
    let unconfirmed =
        |options: PayOptions| options.with_unconfirmed_identity_confirmed(UserConfirmed::new());
    let member = "unconfirmedIdentity";
    let read = pay(&with(&given, member, json!(true)));
    assert_eq!(read.unwrap(), unconfirmed(choices.clone()));
    let public = PayOptions::default().with_mode(PaymentMode::Public(UserConfirmed::new()));
    for (member, chosen) in [
        ("publicEndpoints", public),
        (member, unconfirmed(PayOptions::default())),
    ] {
        assert_eq!(preview(&json!({ member: true })).unwrap(), chosen);
    }
    for not_chosen in [json!(false), Value::Null] {
        let read = pay(&with(&given, member, not_chosen.clone()));
        assert_eq!(read.unwrap(), choices);
        for member in ["publicEndpoints", member] {
            let read = preview(&json!({ member: not_chosen }));
            assert_eq!(read.unwrap(), PayOptions::default());
        }
    }
}

#[test]
fn test_options_refuse_another_form_and_a_name_they_do_not_know() {
    let (given, _) = shown_destination();
    let refusals = Refusals::default();
    for (member, value) in [
        ("unconfirmedIdentiy", json!(true)),
        ("unconfirmedIdentiy", Value::Null),
        ("earlyPayment", json!(true)),
        ("confirmAll", json!(true)),
        ("unconfirmedIdentity", json!("yes")),
        ("confirmed", json!(true)),
        ("confirmed", json!("all")),
        ("confirmed", json!([null])),
        ("listApp", json!(bytes_text(&[1; 16]))),
    ] {
        assert_eq!(
            refused(pay(&with(&given, member, value.clone()))),
            "options"
        );
        let alone = json!({ member: value });
        assert_eq!(refused(preview(&alone)), "options", "{alone}");
    }
    for value in [json!("true"), json!(1)] {
        let alone = json!({ "publicEndpoints": value });
        assert_eq!(refused(preview(&alone)), "options", "{alone}");
    }
    for text in ["", "null", "[]", "true", "{", "[null,null,null]"] {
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
async fn test_hold_is_taken_by_the_reference_of_its_refusal_alone() {
    let (world, mut wallet) = world().await;
    world.miss_a_message();
    Box::pin(wallet.receive(None)).await.unwrap();
    let held = wallet.request(&world.request).await.unwrap().held.unwrap();
    let refusal = Refusal::HeldAfterRestore {
        held: Box::new(held.clone()),
    };
    let mut refusals = Refusals::default();
    let reference = refusals.keep(&refusal).unwrap();
    let given = json!({ "confirmed": [reference] }).to_string();
    let confirmed = PayOptions::default().with_possibly_cancelled_confirmed(held.clone());
    assert_eq!(preview_options(&given, &refusals).unwrap(), confirmed);

    assert_eq!(held_request(&reference, &refusals).unwrap(), held);
    let of_another = refusals.keep(&may_be_paid(doubt(1))).unwrap();
    for other in [of_another, bytes_text(&[9; 16]), "hidden".to_owned()] {
        assert_eq!(refused(held_request(&other, &refusals)), "ref");
    }
}

#[test]
fn test_preview_options_take_no_destination() {
    assert_eq!(preview(&json!({})).unwrap(), PayOptions::default());
    let (given, _) = shown_destination();
    assert_eq!(refused(preview(&given)), "options");
}

#[test]
fn test_payment_options_take_no_confirmation_from_the_destination() {
    let mut refusals = Refusals::default();
    let refusal = may_be_paid(doubt(1));
    let shown = RefusalView::new(&refusal.into(), &mut refusals);
    let shown = serde_json::to_value(shown).unwrap();
    let (given, choices) = shown_destination();
    let given = shown_with(&given, "confirmations", json!([shown]));
    let pay = |given: &Value| payment_options(&given.to_string(), &refusals);
    assert_eq!(pay(&given).unwrap(), choices);
    let confirmed = pay(&with(&given, "confirmed", json!([shown["ref"]])));
    assert_eq!(
        confirmed.unwrap(),
        choices.with_may_be_paid_confirmed(doubt(1))
    );
}

/// Every outcome the SDK gives, each with its `kind`, its `paid` and the other members of its view.
fn outcomes() -> Vec<(PayOutcome, &'static str, &'static str, Value)> {
    let attempt = AttemptId::from_bytes(ATTEMPT);
    let none = || json!({});
    vec![
        (
            PayOutcome::paid(attempt, Some("proof-1".into())),
            "Paid",
            "Yes",
            json!({"proofMessageId": "proof-1"}),
        ),
        (
            PayOutcome::paid(attempt, None),
            "Paid",
            "Yes",
            json!({"proofMessageId": null}),
        ),
        (
            PayOutcome::paid_unreported(attempt),
            "PaidUnreported",
            "Yes",
            none(),
        ),
        (
            PayOutcome::failed(attempt, "no route".into()),
            "Failed",
            "No",
            json!({"reason": "no route"}),
        ),
        (PayOutcome::pending(attempt), "Pending", "Maybe", none()),
        (PayOutcome::uncertain(attempt), "Uncertain", "Maybe", none()),
        (
            PayOutcome::paid_outcome_unwritten(attempt),
            "PaidOutcomeUnwritten",
            "Yes",
            none(),
        ),
        (
            PayOutcome::record_held(attempt),
            "RecordHeld",
            "Yes",
            none(),
        ),
        (
            PayOutcome::record_divergent(attempt, [8; 32]),
            "RecordDivergent",
            "Yes",
            json!({"record": bytes_text(&[8; 32])}),
        ),
        (PayOutcome::resolved(attempt), "Resolved", "Maybe", none()),
    ]
}

#[test]
fn test_payment_outcome_is_shown_by_its_case_and_taken_back_the_same() {
    for (outcome, kind, paid, mut expected) in outcomes() {
        expected["kind"] = json!(kind);
        expected["paid"] = json!(paid);
        expected["attemptId"] = json!(bytes_text(&ATTEMPT));
        let view = PaymentOutcomeView::from(outcome.clone());
        let shown = serde_json::to_value(view).unwrap();
        assert_eq!(shown, expected);
        assert_eq!(payment_outcome(&shown.to_string()).unwrap(), outcome);

        let other = with(&shown, "attemptId", json!("AA"));
        assert_eq!(refused(payment_outcome(&other.to_string())), "attemptId");
        let mut others = vec![
            with(&shown, "attemptId", json!(7)),
            with(&shown, "confirmed", Value::Null),
        ];
        let unfit = ["Yes", "Maybe", "No"].into_iter().filter(|p| *p != paid);
        let unfit = unfit.map(Value::from).chain([json!(true), Value::Null]);
        others.extend(unfit.map(|paid| with(&shown, "paid", paid)));
        others.extend(shown.as_object().unwrap().keys().map(|member| {
            let mut without = shown.clone();
            without.as_object_mut().unwrap().remove(member);
            without
        }));
        for other in others {
            let read = payment_outcome(&other.to_string());
            assert_eq!(refused(read), "outcome", "{other}");
        }
    }
}

#[test]
fn test_payment_outcome_refuses_what_no_wallet_gives() {
    let attempt = bytes_text(&ATTEMPT);
    let of_kind = |kind| json!({"kind": kind, "attemptId": attempt, "paid": "Maybe"});
    assert!(payment_outcome(&of_kind("Pending").to_string()).is_ok());
    for given in [
        of_kind("Other"),
        of_kind("pending"),
        of_kind("Refunded"),
        json!(["Pending", attempt, "Maybe"]),
        json!("Pending"),
        json!(null),
    ] {
        let read = payment_outcome(&given.to_string());
        assert_eq!(refused(read), "outcome", "{given}");
    }
    assert_eq!(refused(payment_outcome("")), "outcome");
    let mut record = of_kind("RecordDivergent");
    record["record"] = json!(attempt);
    assert_eq!(refused(payment_outcome(&record.to_string())), "record");
}
