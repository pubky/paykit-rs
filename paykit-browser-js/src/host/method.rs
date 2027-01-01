//! The host's payment method in JavaScript.

use std::sync::Arc;

use js_sys::Array;
use paykit_sdk::rail::ProofCheck;
use paykit_sdk::{
    AttemptId, CandidateId, EndpointSelection, EndpointSource, PaidFor, PaymentAmount,
    PaymentEndpointCandidate, PaymentEndpointIdentifier, PaymentEndpointPayload, RailDeclaration,
    RailError, RailOutcome, RailPaid, RailPayment,
};
use pubky_dispatch_client::transport::BoxFuture;
use serde_json::{Map, Value};
use wasm_bindgen::{JsCast, JsValue};

use super::{has_code, member, object, Callback, Given, WorkerRuntime};
use crate::error::WalletError;
use crate::input::{self, bytes_text, pubky_id_text};
use crate::method::{EndpointSupport, HostRail, PaymentMethod};

/// The rail of one wallet on the host's payment method `method`, an object whose `declaration`
/// and `endpoints` are read here, once:
///
/// - `declaration`: `idempotent`, `history` and `historySurvivesRestore`, true or false;
///   `longestCompletionMs` and `paymentTimeToleranceMs`; and `idempotencyRetentionMs` and
///   `historyRetentionMs`, left out or null for no limit (Paykit spec 7.2, "What a payment
///   method declares");
/// - `endpoints`: for each, `identifier`, `fractionDigits` (left out or null for none) and
///   `statesPayer`, true or false.
///
/// Its functions, where an amount is `{ asset, value }` and a payload is the text the payee gave:
///
/// - `selectEndpoints(candidates, requestedAmount)`, for candidates of `id`, `identifier`,
///   `payload`, `source` and `paidFor`: `{ payable, undecided }`, two lists of IDs;
/// - `transfer(identifier, payload, amount)`: the amount it would send, or null;
/// - `settlementId(identifier, proofJson)`: a base64url text, or null for a proof that names
///   none;
/// - `pay(payment)`: an outcome, `{ status: "Paid", proofJson, paidAtMs }`,
///   `{ status: "Failed" }` or `{ status: "Pending" }`. `proofJson` is the text of a JSON object.
///   It is decoded before it is signed, so a number can lose its spelling, and a large one its
///   value. Write any number that must survive exactly as a string, such as `{"fee":"1.50"}`;
/// - `payment(attemptId)`: an outcome, or null only when `pay` was never called with this ID, on
///   any start of the page. That lets the payment be made again;
/// - `verify(proof)`: the payment's verified time in Unix milliseconds, or null;
/// - `paidBy(proof, sender)`: true or false. Needed only for an endpoint with `statesPayer`.
///
/// The first three answer at once, never with a promise. The call that pays waits 30 seconds for
/// `pay`, which goes on after that. No other call of the wallet waits for `pay`, so its promise may
/// itself await one. The wallet waits 10 seconds for the others, and no longer once it closes.
///
/// An error with the `code` `"NotSubmitted"` says that nothing was and nothing will be submitted,
/// and one with `"InvalidSelection"` that the endpoints can't be chosen from. Every other error,
/// and every answer of another form, `undefined` included, means that the outcome is unknown.
/// There are two exceptions. An answer of `selectEndpoints` without both lists, or with anything
/// but IDs in one, counts as `"InvalidSelection"`. A `Paid` whose `paidAtMs` can't be read still
/// counts as paid, with no time.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming the member that is missing or wrong.
pub fn host_rail(method: &JsValue) -> Result<HostRail, WalletError> {
    let declaration = declaration(&required(method, "declaration")?)?;
    let endpoints = list(&required(method, "endpoints")?)
        .ok_or(WalletError::InvalidInput { field: "endpoints" })?;
    let mut states_payer = false;
    let mut supported = Vec::with_capacity(endpoints.len());
    for endpoint in &endpoints {
        let states = flag(endpoint, "statesPayer")?;
        states_payer |= states;
        supported.push(EndpointSupport::new(
            &text(endpoint, "identifier").unwrap_or_default(),
            fraction_digits(endpoint)?,
            states,
        )?);
    }
    let method = JsMethod {
        select_endpoints: Callback::of(method, "selectEndpoints")?,
        transfer: Callback::of(method, "transfer")?,
        settlement_id: Callback::of(method, "settlementId")?,
        pay: Callback::of(method, "pay")?,
        payment: Callback::of(method, "payment")?,
        verify: Callback::of(method, "verify")?,
        paid_by: states_payer
            .then(|| Callback::of(method, "paidBy"))
            .transpose()?,
    };
    HostRail::new(
        Arc::new(method),
        declaration,
        supported,
        Arc::new(WorkerRuntime),
    )
}

fn declaration(given: &JsValue) -> Result<RailDeclaration, WalletError> {
    let required_ms = |name| count(given, name)?.ok_or(WalletError::InvalidInput { field: name });
    let mut declaration = RailDeclaration::new(
        required_ms("longestCompletionMs")?,
        required_ms("paymentTimeToleranceMs")?,
    )
    .with_idempotent(flag(given, "idempotent")?)
    .with_history(flag(given, "history")?)
    .with_history_survives_restore(flag(given, "historySurvivesRestore")?);
    declaration.idempotency_retention_ms = count(given, "idempotencyRetentionMs")?;
    declaration.history_retention_ms = count(given, "historyRetentionMs")?;
    Ok(declaration)
}

fn fraction_digits(endpoint: &JsValue) -> Result<Option<u32>, WalletError> {
    let field = "fractionDigits";
    let digits = count(endpoint, field)?.map(u32::try_from).transpose();
    digits.map_err(|_| WalletError::InvalidInput { field })
}

/// The member `name`, `None` when it is left out or null.
fn optional(object: &JsValue, name: &str) -> Option<JsValue> {
    member(object, name).filter(|value| !value.is_null() && !value.is_undefined())
}

fn required(object: &JsValue, name: &'static str) -> Result<JsValue, WalletError> {
    optional(object, name).ok_or(WalletError::InvalidInput { field: name })
}

fn flag(object: &JsValue, name: &'static str) -> Result<bool, WalletError> {
    let value = required(object, name)?.as_bool();
    value.ok_or(WalletError::InvalidInput { field: name })
}

/// The whole number `name`, `None` when it is left out or null.
fn count(object: &JsValue, name: &'static str) -> Result<Option<u64>, WalletError> {
    let value = optional(object, name);
    value
        .map(|value| input::whole_number(value.as_f64().unwrap_or(f64::NAN), name))
        .transpose()
}

fn text(object: &JsValue, name: &str) -> Option<String> {
    member(object, name)?.as_string()
}

fn list(value: &JsValue) -> Option<Vec<JsValue>> {
    Some(value.dyn_ref::<Array>()?.to_vec())
}

/// The host's payment method.
struct JsMethod {
    select_endpoints: Callback,
    transfer: Callback,
    settlement_id: Callback,
    pay: Callback,
    payment: Callback,
    verify: Callback,
    /// `None` when no endpoint states who paid.
    paid_by: Option<Callback>,
}

impl PaymentMethod for JsMethod {
    fn select_endpoints(
        &self,
        candidates: &[PaymentEndpointCandidate],
        requested_amount: Option<&PaymentAmount>,
    ) -> Result<EndpointSelection, RailError> {
        let candidates: Array = candidates.iter().map(candidate).collect();
        let requested = requested_amount.map_or(JsValue::NULL, amount);
        self.select_endpoints
            .call(&[candidates.into(), requested], |given| {
                let given = given.map_err(failure)?;
                let ids = |name| member(&given, name).as_ref().and_then(candidate_ids);
                let (Some(payable), Some(undecided)) = (ids("payable"), ids("undecided")) else {
                    return Err(invalid_selection());
                };
                let selection = EndpointSelection::new(payable);
                Ok(undecided.into_iter().fold(selection, |selection, id| {
                    selection.with_undecided(id, unknown())
                }))
            })
    }

    fn transfer(
        &self,
        endpoint: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        requested: &PaymentAmount,
    ) -> Result<Option<PaymentAmount>, RailError> {
        let arguments = [
            endpoint.as_str().into(),
            payload.as_str().into(),
            amount(requested),
        ];
        self.transfer.call(&arguments, |given| {
            nullable(given, |given| {
                let (asset, value) = (text(given, "asset")?, text(given, "value")?);
                input::amount(&asset, &value, "amount").ok()
            })
        })
    }

    fn pay(&self, payment: RailPayment) -> BoxFuture<'static, Result<RailOutcome, RailError>> {
        let allowance = payment.allowance_record_key;
        let payment = object([
            ("payer", pubky_id_text(&payment.payer).into()),
            ("payee", pubky_id_text(&payment.payee).into()),
            ("identifier", payment.endpoint_id.as_str().into()),
            ("payload", payment.payload.as_str().into()),
            ("amount", amount(&payment.amount)),
            ("attemptId", payment.idempotency_key.to_text().into()),
            ("paymentReference", or_null(payment.payment_reference)),
            ("userStarted", payment.user_started.into()),
            (
                "allowanceRecordKey",
                or_null(allowance.map(|key| bytes_text(&key))),
            ),
        ]);
        self.pay.call_async(vec![payment], |given| {
            let given = given.map_err(failure)?;
            outcome(&given).ok_or_else(unknown)
        })
    }

    fn payment(
        &self,
        attempt: AttemptId,
    ) -> BoxFuture<'static, Result<Option<RailOutcome>, RailError>> {
        self.payment
            .call_async(vec![attempt.to_text().into()], |given| {
                nullable(given, outcome)
            })
    }

    fn verify(&self, check: ProofCheck) -> BoxFuture<'static, Result<Option<u64>, RailError>> {
        self.verify.call_async(vec![proof(check)], |given| {
            nullable(given, |given| {
                input::whole_number(given.as_f64()?, "paidAtMs").ok()
            })
        })
    }

    fn paid_by(
        &self,
        check: ProofCheck,
        sender: [u8; 32],
    ) -> BoxFuture<'static, Result<bool, RailError>> {
        let Some(paid_by) = &self.paid_by else {
            return Box::pin(async { Err(unknown()) });
        };
        let arguments = vec![proof(check), pubky_id_text(&sender).into()];
        paid_by.call_async(arguments, |given| {
            let given = given.map_err(failure)?;
            given.as_bool().ok_or_else(unknown)
        })
    }

    fn settlement_id(
        &self,
        endpoint: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> Result<Option<Vec<u8>>, RailError> {
        let arguments = [endpoint.as_str().into(), proof_json(proof)];
        self.settlement_id.call(&arguments, |given| {
            nullable(given, |given| {
                input::bytes(&given.as_string()?, "settlementId").ok()
            })
        })
    }
}

/// An error of the method, by its `code` alone.
fn failure(thrown: JsValue) -> RailError {
    if has_code(&thrown, "NotSubmitted") {
        return RailError::Refused("the payment method submitted nothing".into());
    }
    if has_code(&thrown, "InvalidSelection") {
        return invalid_selection();
    }
    unknown()
}

fn unknown() -> RailError {
    RailError::Unavailable("the payment method can't tell".into())
}

fn invalid_selection() -> RailError {
    RailError::InvalidSelection("no list of candidate IDs".into())
}

/// An answer that may be null, and is otherwise read with `read`. One it can't read, and
/// `undefined`, as a function without a `return` gives, says nothing.
fn nullable<T>(
    given: Given,
    read: impl FnOnce(&JsValue) -> Option<T>,
) -> Result<Option<T>, RailError> {
    let given = given.map_err(failure)?;
    if given.is_null() {
        return Ok(None);
    }
    read(&given).map(Some).ok_or_else(unknown)
}

fn outcome(given: &JsValue) -> Option<RailOutcome> {
    match text(given, "status")?.as_str() {
        "Pending" => Some(RailOutcome::Pending),
        "Failed" => Some(RailOutcome::Failed),
        "Paid" => {
            let proof = serde_json::from_str(&text(given, "proofJson")?).ok()?;
            let paid = RailPaid::new(proof);
            // The payment is made: a time that doesn't read is as one the method doesn't know.
            let paid_at_ms = count(given, "paidAtMs").ok().flatten();
            Some(RailOutcome::Paid(match paid_at_ms {
                Some(paid_at_ms) => paid.with_paid_at_ms(paid_at_ms),
                None => paid,
            }))
        }
        _ => None,
    }
}

fn candidate_ids(ids: &JsValue) -> Option<Vec<CandidateId>> {
    let id = |id: &JsValue| {
        let id = input::whole_number(id.as_f64()?, "id").ok()?;
        u32::try_from(id).ok().map(CandidateId::new)
    };
    list(ids)?.iter().map(id).collect()
}

fn candidate(candidate: &PaymentEndpointCandidate) -> JsValue {
    let source = match candidate.source {
        EndpointSource::Request => "Request",
        EndpointSource::PeriodDetails => "PeriodDetails",
        EndpointSource::PrivatePaymentList => "PrivatePaymentList",
        EndpointSource::Public => "Public",
    };
    object([
        ("id", candidate.id.get().into()),
        ("identifier", candidate.endpoint_id.as_str().into()),
        ("payload", candidate.payload.as_str().into()),
        ("source", source.into()),
        ("paidFor", paid_for(candidate.paid_for)),
    ])
}

fn paid_for(paid_for: PaidFor) -> JsValue {
    match paid_for {
        PaidFor::Request => "Request",
        PaidFor::BillingPeriod => "BillingPeriod",
        PaidFor::Unrequested => "Unrequested",
    }
    .into()
}

fn proof(check: ProofCheck) -> JsValue {
    let payload = check.payload.map(|payload| payload.as_str().to_owned());
    object([
        ("payer", pubky_id_text(&check.payer).into()),
        ("payee", pubky_id_text(&check.payee).into()),
        ("identifier", check.endpoint_id.as_str().into()),
        ("payload", or_null(payload)),
        ("amount", amount(&check.amount)),
        ("paidFor", paid_for(check.paid_for)),
        ("attemptId", check.attempt_id.to_text().into()),
        ("proofJson", proof_json(&check.proof)),
    ])
}

/// A proof as JSON text, and not as an object: JavaScript would round its integers above 2^53.
fn proof_json(proof: &Map<String, Value>) -> JsValue {
    // A JSON object always has a text.
    serde_json::to_string(proof).unwrap_or_default().into()
}

fn amount(amount: &PaymentAmount) -> JsValue {
    object([
        ("asset", amount.asset.as_str().into()),
        ("value", amount.value.as_str().into()),
    ])
}

fn or_null(text: Option<String>) -> JsValue {
    text.map_or(JsValue::NULL, Into::into)
}
