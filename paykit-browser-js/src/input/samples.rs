//! Samples of every object a page passes, as the TypeScript of `paykit-browser-npm/test/inputs.gen.ts`.
//! The compiler checks there that the package's types take them, and have the members that the
//! parsers here know, each left out or `null` only where its parser takes that.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::fs;
use std::path::Path;

use paykit_sdk::{payload_hash, AttemptId, PayOutcome, PaymentDoubt, PaymentEndpointPayload};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use super::*;
use crate::refusals::Refusals;
use crate::test_world::{may_be_paid, BOLT11, PAYLOAD};
use crate::testing::{assert_written, SampleFile, ONCHAIN};
use crate::views::payment::PaymentOutcomeView;
use crate::views::refusal::RefusalView;
use crate::views::{AmountView, RequestIdView};

/// The names `T` knows, as its own refusal of another one lists them.
fn names<T: DeserializeOwned>() -> Vec<String> {
    let refusal = serde_json::from_str::<T>(r#"{"":null}"#).err().unwrap();
    let refusal = refusal.to_string();
    let (_, known) = refusal.split_once("expected").unwrap();
    known
        .split('`')
        .skip(1)
        .step_by(2)
        .map(Into::into)
        .collect()
}

/// An object of which each member is there, and whether the crate takes another in its place.
struct Input<'a> {
    full: Value,
    takes: &'a dyn Fn(&Value) -> bool,
}

impl<'a> Input<'a> {
    /// An object whose members are `names`.
    fn new(names: Vec<String>, full: Value, takes: &'a dyn Fn(&Value) -> bool) -> Self {
        let input = Self { full, takes };
        assert_eq!(input.members(), names.into_iter().collect(), "its members");
        input
    }

    fn members(&self) -> BTreeSet<String> {
        self.full.as_object().unwrap().keys().cloned().collect()
    }

    /// The object after `change` was made to each member, as far as the crate takes that.
    fn changed(&self, change: fn(&mut Value, &str)) -> Value {
        let mut given = self.full.clone();
        for member in self.members() {
            if self.takes_change(&member, change) {
                change(&mut given, &member);
            }
        }
        given
    }

    fn takes_change(&self, member: &str, change: fn(&mut Value, &str)) -> bool {
        let mut given = self.full.clone();
        change(&mut given, member);
        (self.takes)(&given)
    }

    /// Each form the crate takes: with every member, with the other answer to each yes or no, with
    /// the least members, and with `null` wherever it can be.
    fn samples(&self) -> Vec<Value> {
        let mut samples = vec![self.full.clone()];
        for change in [decline, leave_out, set_null] {
            let changed = self.changed(change);
            if !samples.contains(&changed) {
                samples.push(changed);
            }
        }
        for sample in &samples {
            assert!((self.takes)(sample), "{sample}");
        }
        samples
    }
}

fn decline(given: &mut Value, member: &str) {
    if let Some(answer) = given[member].as_bool() {
        given[member] = json!(!answer);
    }
}

fn leave_out(given: &mut Value, member: &str) {
    given.as_object_mut().unwrap().remove(member).unwrap();
}

fn set_null(given: &mut Value, member: &str) {
    given[member] = Value::Null;
}

/// `given` with `member` set to `value`.
fn with(given: &Value, member: &str, value: &Value) -> Value {
    let mut given = given.clone();
    given[member] = value.clone();
    given
}

/// The TypeScript file with the samples, and what the crate says of the members of each object.
#[derive(Default)]
struct File {
    samples: SampleFile,
    members: String,
}

impl File {
    /// Add the samples of `input` and then `more` as the list `name`, whose entries have the
    /// `type_name` of the package.
    fn object(&mut self, name: &str, type_name: &str, input: &Input, more: Vec<Value>) {
        let samples = [input.samples(), more].concat();
        self.samples.list(name, type_name, samples);
        writeln!(self.members, "  {name}: {{").unwrap();
        for member in input.members() {
            let left_out = input.takes_change(&member, leave_out);
            let null = input.takes_change(&member, set_null);
            let takes = format!("{{ leftOut: {left_out}; null: {null} }}");
            writeln!(self.members, "    {member}: {takes};").unwrap();
        }
        writeln!(self.members, "  }};").unwrap();
    }

    fn text(&self) -> String {
        format!(
            "{}\n/** Whether each member of an object may be left out, and whether it may be `null`. */\n\
             export interface InputMembers {{\n{}}}\n",
            self.samples.text(),
            self.members
        )
    }
}

/// An outcome of each kind that can be acknowledged, as the page gets it.
fn outcomes() -> Vec<Value> {
    let attempt = AttemptId::from_bytes([1; 16]);
    let outcomes = [
        PayOutcome::paid(attempt, Some("message-1".into())),
        PayOutcome::paid(attempt, None),
        PayOutcome::paid_unreported(attempt),
        PayOutcome::failed(attempt, "not sent".into()),
        PayOutcome::pending(attempt),
        PayOutcome::uncertain(attempt),
        PayOutcome::paid_outcome_unwritten(attempt),
        PayOutcome::record_held(attempt),
        PayOutcome::record_divergent(attempt, [2; 32]),
        PayOutcome::resolved(attempt),
    ];
    let given = outcomes.map(|outcome| {
        let given = serde_json::to_value(PaymentOutcomeView::from(outcome.clone())).unwrap();
        assert_eq!(payment_outcome(&given.to_string()).unwrap(), outcome);
        given
    });
    given.into()
}

#[test]
fn test_inputs_have_the_types_of_the_npm_package() {
    let mut file = File::default();
    let amount = json!({"asset": "btc", "value": "0.001"});
    let app_id = bytes_text(&[1; 16]);

    let all_scopes = json!({
        "pay": true, "request": true, "requestLabels": ["shop1"], "allowance": true,
        "allowanceExecute": true, "contacts": true, "manageContacts": true, "recovery": true,
        "extensions": ["paykit-cap"],
    });
    let takes = |given: &Value| scopes(&given.to_string()).is_ok();
    let input = Input::new(names::<scopes::WalletScopes>(), all_scopes, &takes);
    file.object("walletScopes", "WalletScopes", &input, vec![]);

    let id = json!({"payee": pubky_id_text(&[3; 32]), "requestHash": bytes_text(&[4; 32])});
    let takes = |given: &Value| request_id(&given.to_string()).is_ok();
    let input = Input::new(names::<RequestIdView>(), id, &takes);
    file.object("requestIds", "RequestId", &input, vec![]);

    let mut refusals = Refusals::default();
    let refusal = may_be_paid(PaymentDoubt::default()).into();
    let refusal = RefusalView::new(&refusal, &mut refusals);
    let reference = refusal.reference.clone().unwrap();
    let options = json!({
        "publicEndpoints": true, "unconfirmedIdentity": true, "confirmed": [reference],
    });
    let takes = |given: &Value| preview_options(&given.to_string(), &refusals).is_ok();
    let input = Input::new(names::<payment::PreviewOptions>(), options, &takes);
    file.object("previewOptions", "PreviewOptions", &input, vec![]);

    let hash = payload_hash(&PaymentEndpointPayload::new(PAYLOAD).unwrap());
    let shown = json!({
        "appId": app_id, "identifier": BOLT11, "payload": PAYLOAD,
        "payloadHash": bytes_text(&hash), "amount": amount, "publicEndpoints": false,
        "confirmations": [refusal],
    });
    let options = json!({
        "destination": shown, "unconfirmedIdentity": true, "confirmed": [reference],
    });
    let takes = |given: &Value| payment_options(&given.to_string(), &refusals).is_ok();
    let input = Input::new(names::<payment::PaymentOptions>(), options.clone(), &takes);
    file.object("paymentOptions", "PaymentOptions", &input, vec![]);
    let takes_shown = |given: &Value| takes(&with(&options, "destination", given));
    let input = Input::new(names::<payment::Destination>(), shown, &takes_shown);
    file.object("shownDestinations", "ShownDestination", &input, vec![]);

    let list = &mut file.samples;
    list.list("paymentOutcomes", "KnownPaymentOutcome", outcomes());

    let endpoint = json!({"identifier": BOLT11, "payload": PAYLOAD});
    let destinations = [
        json!({"kind": "Endpoints", "endpoints": [endpoint]}),
        json!({"kind": "RequiredApp", "appId": app_id}),
        json!({"kind": "Any"}),
    ];
    let conversion = json!({"kind": "Fixed", "rates": [{"asset": "usdt", "value": "9000"}]});
    let draft = json!({
        "amount": amount, "destination": destinations[0], "paymentReference": "order-1",
        "proposalExpiresAtMs": 1_767_225_600_000_u64, "paymentDeadlineMs": 1_767_229_200_000_u64,
        "acceptedEndpointIdentifiers": [BOLT11, ONCHAIN], "conversion": conversion,
        "metadataJson": r#"{"order":"1"}"#, "inviteCode": "invite-1",
    });
    let takes = |given: &Value| request_draft(&given.to_string()).is_ok();
    let takes_in = |member: &str, given: &Value| takes(&with(&draft, member, given));
    let to_others = destinations[1..].iter();
    let to_others: Vec<_> = to_others
        .map(|to| with(&draft, "destination", to))
        .collect();
    assert!(to_others.iter().all(takes));
    let input = Input::new(names::<payee::Draft>(), draft.clone(), &takes);
    file.object("requestDrafts", "RequestDraft", &input, to_others);

    let takes_amount = |given: &Value| takes_in("amount", given);
    let input = Input::new(names::<AmountView>(), amount, &takes_amount);
    file.object("amounts", "Amount", &input, vec![]);

    let takes_conversion = |given: &Value| takes_in("conversion", given);
    let input = Input::new(names::<payee::FixedRates>(), conversion, &takes_conversion);
    file.object("fixedConversions", "FixedConversion", &input, vec![]);

    // Each kind has members of its own. Together they have all there are.
    let members = destinations.iter().flat_map(|to| to.as_object().unwrap());
    let members: BTreeSet<_> = members.map(|(member, _)| member.clone()).collect();
    assert_eq!(members, names::<payee::Destination>().into_iter().collect());
    let list = &mut file.samples;
    list.list(
        "requestDestinations",
        "RequestDestination",
        destinations.into(),
    );

    let mut of_request = names::<payee::Endpoint>();
    of_request.retain(|member| member != "singleUse");
    let takes_endpoint = |given: &Value| {
        let to = json!({"kind": "Endpoints", "endpoints": [given]});
        takes_in("destination", &to)
    };
    let input = Input::new(of_request, endpoint.clone(), &takes_endpoint);
    file.object("requestEndpoints", "RequestEndpoint", &input, vec![]);

    let endpoint = with(&endpoint, "singleUse", &json!(true));
    let takes = |given: &Value| private_list(&json!([given]).to_string()).is_ok();
    let input = Input::new(names::<payee::Endpoint>(), endpoint, &takes);
    file.object(
        "privateListEndpoints",
        "PrivateListEndpoint",
        &input,
        vec![],
    );

    let options = json!({
        "storeOnly": true, "metadataJson": r#"{"sale":"1"}"#, "paymentReference": "sale-1",
        "unmarkedCreditConfirmed": true, "maybeCreditedConfirmed": true,
    });
    let takes = |given: &Value| receipt_options(&given.to_string()).is_ok();
    let input = Input::new(names::<payee::ReceiptOptions>(), options, &takes);
    file.object("receiptOptions", "ReceiptOptions", &input, vec![]);

    // The reference of a refusal is random.
    let text = file.text().replace(&reference, &bytes_text(&[9; 16]));
    assert_written("inputs.gen.ts", &text);
}

#[test]
fn test_inputs_have_samples_of_every_object() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/input");
    let mut checked = Vec::new();
    for module in ["payee", "payment", "scopes"] {
        let source = fs::read_to_string(folder.join(format!("{module}.rs"))).unwrap();
        for line in source.lines() {
            let Some((_, name)) = line.split_once("struct ") else {
                continue;
            };
            let name = name.split(' ').next().unwrap();
            checked.push(format!("names::<{module}::{name}>()"));
        }
    }
    assert!(checked.contains(&"names::<payee::Draft>()".to_owned()));
    for object in checked {
        assert!(include_str!("samples.rs").contains(&object), "{object}");
    }
}
