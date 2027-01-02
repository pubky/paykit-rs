//! What a page passes to the calls about requests and payments: which request or attempt, the
//! choices of a payment and of its preview, a hold to release, and an outcome to acknowledge.

use paykit_sdk::{
    payload_hash, AttemptId, HeldRequest, PayOptions, PayOutcome, PaymentAmount,
    PaymentEndpointIdentifier, PaymentEndpointPayload, PaymentMode, Refusal, RequestRef,
    UserConfirmed,
};
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::object::{members, object};
use super::{amount, fixed_bytes, pubky_id};
use crate::error::WalletError;
use crate::refusals::Refusals;
use crate::views::payment::{PaymentOutcomeCase, PaymentOutcomeView};
use crate::views::{AmountView, RequestIdView};

/// The choices of a payment made by hand.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PaymentOptions {
    destination: Option<Map<String, Value>>,
    unconfirmed_identity: Option<bool>,
    confirmed: Option<Vec<String>>,
}

/// The destination the user was shown, as
/// [`ShownDestinationView`](crate::views::payment::ShownDestinationView) writes it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Destination {
    app_id: Option<String>,
    identifier: Option<String>,
    payload: Option<String>,
    payload_hash: Option<String>,
    amount: Option<Map<String, Value>>,
    public_endpoints: Option<bool>,
    /// Never read: they are what the user was asked, and no answer.
    confirmations: Option<Vec<IgnoredAny>>,
}

/// The choices of a preview.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreviewOptions {
    public_endpoints: Option<bool>,
    unconfirmed_identity: Option<bool>,
    confirmed: Option<Vec<String>>,
}

/// The request named by the JSON text of an object `{ payee, requestHash }`, such as the `id` of a
/// listed one.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `payee` or `requestHash` for a text that is none, and `id`
/// for anything else of another form.
pub fn request_id(json: &str) -> Result<RequestRef, WalletError> {
    let id: RequestIdView = object(json).ok_or(invalid("id"))?;
    Ok(RequestRef {
        payee: pubky_id(&id.payee, "payee")?,
        request_hash: fixed_bytes(&id.request_hash, "requestHash")?,
    })
}

/// The ID of a payment's attempt.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `attemptId`, for a text that is none.
pub fn attempt_id(text: &str) -> Result<AttemptId, WalletError> {
    AttemptId::parse(text).map_err(|_| invalid("attemptId"))
}

/// The choices of a payment, from the JSON text of the `options` of `payRequest`, whose docs say what
/// each member is.
///
/// `null` is as good as left out. Every member of the destination must be there. Its
/// `confirmations` confirm nothing, and only the references in `confirmed` do. Nothing confirms every
/// refusal, and a reference confirms only its own: of two refusals of the same kind, the later
/// counts.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming the member that is missing or wrong, `payload` for one that
/// isn't the payload of the `payloadHash`, and `destination` or `options` for a name that object
/// can't have and for anything else of another form.
pub fn payment_options(json: &str, refusals: &Refusals) -> Result<PayOptions, WalletError> {
    let given: PaymentOptions = object(json).ok_or(invalid("options"))?;
    let shown = required(given.destination, "destination")?;
    let shown: Destination = members(shown).ok_or(invalid("destination"))?;
    let app_id = required(shown.app_id, "appId")?;
    let identifier = required(shown.identifier, "identifier")?;
    let payload = required(shown.payload, "payload")?;
    let hash = required(shown.payload_hash, "payloadHash")?;
    let amount = required(shown.amount, "amount")?;
    let public_endpoints = required(shown.public_endpoints, "publicEndpoints")?;
    required(shown.confirmations, "confirmations")?;

    let payload = PaymentEndpointPayload::new(&payload).map_err(|_| invalid("payload"))?;
    let hash = fixed_bytes(&hash, "payloadHash")?;
    // The payment is held to the hash. With the payload of another, the page mixed two destinations
    // up, and the user may have seen either.
    if payload_hash(&payload) != hash {
        return Err(invalid("payload"));
    }
    let options = choices(
        public_endpoints,
        given.unconfirmed_identity,
        given.confirmed,
        refusals,
    )?;
    Ok(options
        .with_list_app(fixed_bytes(&app_id, "appId")?)
        .with_endpoint(
            PaymentEndpointIdentifier::new(&identifier).map_err(|_| invalid("identifier"))?,
        )
        .with_expected_payload_hash(hash)
        .with_expected_amount(shown_amount(amount)?))
}

/// The choices of a preview, from the JSON text of the `options` of `requestDestinationPreview`. A
/// preview lists every destination, so it takes none, and confirms only what holds the payment
/// wherever it goes: `held_after_restore` and `may_be_paid`. Each destination lists the other
/// refusals to confirm.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `confirmed` for any other refusal and for a reference that
/// names none, and `options` for a name it doesn't know and for anything else of another form.
pub fn preview_options(json: &str, refusals: &Refusals) -> Result<PayOptions, WalletError> {
    let given: PreviewOptions = object(json).ok_or(invalid("options"))?;
    let options = choices(
        given.public_endpoints == Some(true),
        given.unconfirmed_identity,
        given.confirmed,
        refusals,
    )?;
    if options.decides_destination() {
        return Err(invalid("confirmed"));
    }
    Ok(options)
}

/// The hold that the user lets a payment go on over, by the `reference` of its refusal.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `ref`, for a text that names no refusal kept in `refusals`
/// and for any refusal but [`Refusal::HeldAfterRestore`].
pub fn held_request(reference: &str, refusals: &Refusals) -> Result<HeldRequest, WalletError> {
    match refusals.get(reference, "ref")? {
        Refusal::HeldAfterRestore { held } => Ok((**held).clone()),
        _ => Err(invalid("ref")),
    }
}

/// The outcome of a payment to acknowledge, from the JSON text of one the page was given
/// ([`PaymentOutcomeView`]).
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `attemptId` or `record` for a text that is none, and
/// `outcome` for anything else no wallet writes, such as a member left out, a `paid` that doesn't
/// fit the `kind` or a failure with an empty `reason`, and for `Other`, which doesn't say what to
/// acknowledge.
pub fn payment_outcome(json: &str) -> Result<PayOutcome, WalletError> {
    use PaymentOutcomeCase as Case;
    let id = |text: String| attempt_id(&text);
    let given: Value = serde_json::from_str(json).map_err(|_| invalid("outcome"))?;
    let case = Case::deserialize(&given).map_err(|_| invalid("outcome"))?;
    let outcome = match case {
        Case::Paid {
            attempt_id,
            proof_message_id,
        } => PayOutcome::paid(id(attempt_id)?, proof_message_id),
        Case::PaidUnreported { attempt_id } => PayOutcome::paid_unreported(id(attempt_id)?),
        Case::Failed { reason, .. } if reason.is_empty() => return Err(invalid("outcome")),
        Case::Failed { attempt_id, reason } => PayOutcome::failed(id(attempt_id)?, reason),
        Case::Pending { attempt_id } => PayOutcome::pending(id(attempt_id)?),
        Case::Uncertain { attempt_id } => PayOutcome::uncertain(id(attempt_id)?),
        Case::PaidOutcomeUnwritten { attempt_id } => {
            PayOutcome::paid_outcome_unwritten(id(attempt_id)?)
        }
        Case::RecordHeld { attempt_id } => PayOutcome::record_held(id(attempt_id)?),
        Case::RecordDivergent { attempt_id, record } => {
            PayOutcome::record_divergent(id(attempt_id)?, fixed_bytes(&record, "record")?)
        }
        Case::Resolved { attempt_id } => PayOutcome::resolved(id(attempt_id)?),
        Case::Other { .. } => return Err(invalid("outcome")),
    };
    // The wallet can't tell that it gave no such outcome. It would acknowledge nothing, or keep this
    // one as acknowledged, if it says more than the one it has of the attempt. That could hide how
    // the payment really ended.
    let as_given = serde_json::to_value(PaymentOutcomeView::from(outcome.clone()));
    if as_given.ok() != Some(given) {
        return Err(invalid("outcome"));
    }
    Ok(outcome)
}

/// The choices that a preview and a payment share, with each refusal of `confirmed`.
fn choices(
    public_endpoints: bool,
    unconfirmed_identity: Option<bool>,
    confirmed: Option<Vec<String>>,
    refusals: &Refusals,
) -> Result<PayOptions, WalletError> {
    let mut options = PayOptions::default();
    if public_endpoints {
        options.mode = PaymentMode::Public(UserConfirmed::new());
    }
    if unconfirmed_identity == Some(true) {
        options.unconfirmed_identity_confirmed = Some(UserConfirmed::new());
    }
    for reference in confirmed.iter().flatten() {
        let refusal = refusals.get(reference, "confirmed")?;
        if !options.confirm_refusal(refusal) {
            return Err(invalid("confirmed"));
        }
    }
    Ok(options)
}

/// The member `field` of an object, which has to be there.
fn required<T>(given: Option<T>, field: &'static str) -> Result<T, WalletError> {
    given.ok_or(invalid(field))
}

fn shown_amount(given: Map<String, Value>) -> Result<PaymentAmount, WalletError> {
    let given: AmountView = members(given).ok_or(invalid("amount"))?;
    amount(&given.asset, &given.value, "amount")
}

fn invalid(field: &'static str) -> WalletError {
    WalletError::InvalidInput { field }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
