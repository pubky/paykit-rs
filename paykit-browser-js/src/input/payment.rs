//! What a page passes to the calls about requests and payments: which request or attempt, the
//! choices of a payment and of its preview, and an outcome to acknowledge.

use paykit_sdk::{
    AttemptId, PayOptions, PayOutcome, PaymentAmount, PaymentEndpointIdentifier, PaymentMode,
    Refusal, RequestRef, UserConfirmed,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::object::{members, object};
use super::{amount, fixed_bytes, pubky_id};
use crate::error::WalletError;
use crate::refusals::Refusals;
use crate::views::payment::PaymentOutcomeView;
use crate::views::{AmountView, RequestIdView};

/// The choices of a payment made by hand.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PaymentOptions {
    list_app: Option<String>,
    endpoint: Option<String>,
    expected_payload_hash: Option<String>,
    expected_amount: Option<Map<String, Value>>,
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
/// `null` is as good as left out. Every member of the destination must be there, but for
/// `expectedAmount` with `publicEndpoints`. Nothing confirms every refusal, and a reference confirms
/// only its own: of two refusals of the same kind, the later counts.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming the member that is missing or wrong, or `options` for a
/// name it doesn't know and for anything else of another form.
pub fn payment_options(json: &str, refusals: &Refusals) -> Result<PayOptions, WalletError> {
    let given = read(json)?;
    let list_app = shown(&given.list_app, "listApp")?;
    let endpoint = shown(&given.endpoint, "endpoint")?;
    let hash = shown(&given.expected_payload_hash, "expectedPayloadHash")?;
    let mut options = given
        .choices(refusals, |_| true)?
        .with_list_app(fixed_bytes(list_app, "listApp")?)
        .with_endpoint(PaymentEndpointIdentifier::new(endpoint).map_err(|_| invalid("endpoint"))?)
        .with_expected_payload_hash(fixed_bytes(hash, "expectedPayloadHash")?);
    options.expected_amount = given.expected_amount.map(shown_amount).transpose()?;
    // The user may choose a public endpoint without a preview, which alone shows the amount.
    if options.expected_amount.is_none() && options.mode == PaymentMode::Private {
        return Err(invalid("expectedAmount"));
    }
    Ok(options)
}

/// The choices of a preview, from the JSON text of the `options` of `requestDestinationPreview`,
/// which has the `publicEndpoints`, `unconfirmedIdentity` and `confirmed` of [`payment_options`]. A
/// preview lists every destination, so it takes none, and confirms only what holds the payment
/// wherever it goes: `held_after_restore` and `may_be_paid`. Each destination lists the other
/// refusals to confirm.
///
/// # Errors
///
/// As [`payment_options`], and [`WalletError::InvalidInput`] naming the member of a destination
/// that is given, or `confirmed` for any other refusal.
pub fn preview_options(json: &str, refusals: &Refusals) -> Result<PayOptions, WalletError> {
    let given = read(json)?;
    for (named, field) in [
        (given.list_app.is_some(), "listApp"),
        (given.endpoint.is_some(), "endpoint"),
        (given.expected_payload_hash.is_some(), "expectedPayloadHash"),
        (given.expected_amount.is_some(), "expectedAmount"),
    ] {
        if named {
            return Err(invalid(field));
        }
    }
    given.choices(refusals, |refusal| {
        matches!(
            refusal,
            Refusal::HeldAfterRestore { .. } | Refusal::MayBePaid { .. }
        )
    })
}

/// The outcome of a payment to acknowledge, from the JSON text of one the page was given
/// ([`PaymentOutcomeView`]).
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `attemptId` or `record` for a text that is none, and
/// `outcome` for anything else no wallet gives, and for `Other`, which doesn't say what to
/// acknowledge.
pub fn payment_outcome(json: &str) -> Result<PayOutcome, WalletError> {
    use PaymentOutcomeView as View;
    let id = |text: String| attempt_id(&text);
    Ok(match object(json).ok_or(invalid("outcome"))? {
        View::Paid {
            attempt_id,
            proof_message_id,
        } => PayOutcome::paid(id(attempt_id)?, proof_message_id),
        View::PaidUnreported { attempt_id } => PayOutcome::paid_unreported(id(attempt_id)?),
        View::Failed { attempt_id, reason } => PayOutcome::failed(id(attempt_id)?, reason),
        View::Pending { attempt_id } => PayOutcome::pending(id(attempt_id)?),
        View::Uncertain { attempt_id } => PayOutcome::uncertain(id(attempt_id)?),
        View::PaidOutcomeUnwritten { attempt_id } => {
            PayOutcome::paid_outcome_unwritten(id(attempt_id)?)
        }
        View::RecordHeld { attempt_id } => PayOutcome::record_held(id(attempt_id)?),
        View::RecordDivergent { attempt_id, record } => {
            PayOutcome::record_divergent(id(attempt_id)?, fixed_bytes(&record, "record")?)
        }
        View::Resolved { attempt_id } => PayOutcome::resolved(id(attempt_id)?),
        View::Other { .. } => return Err(invalid("outcome")),
    })
}

impl PaymentOptions {
    /// The choices that name no destination, with each refusal of `confirmed`, which `takes` must
    /// allow.
    fn choices(
        &self,
        refusals: &Refusals,
        takes: impl Fn(&Refusal) -> bool,
    ) -> Result<PayOptions, WalletError> {
        let mut options = PayOptions::default();
        if self.public_endpoints == Some(true) {
            options.mode = PaymentMode::Public(UserConfirmed::new());
        }
        if self.unconfirmed_identity == Some(true) {
            options.unconfirmed_identity_confirmed = Some(UserConfirmed::new());
        }
        for reference in self.confirmed.iter().flatten() {
            let refusal = refusals.get(reference, "confirmed")?;
            if !takes(refusal) || !options.confirm_refusal(refusal) {
                return Err(invalid("confirmed"));
            }
        }
        Ok(options)
    }
}

fn read(json: &str) -> Result<PaymentOptions, WalletError> {
    object(json).ok_or(invalid("options"))
}

/// The member `field` of the destination the user was shown, which every payment names.
fn shown<'a>(given: &'a Option<String>, field: &'static str) -> Result<&'a str, WalletError> {
    given.as_deref().ok_or(invalid(field))
}

fn shown_amount(given: Map<String, Value>) -> Result<PaymentAmount, WalletError> {
    let field = "expectedAmount";
    let given: AmountView = members(given).ok_or(invalid(field))?;
    amount(&given.asset, &given.value, field)
}

fn invalid(field: &'static str) -> WalletError {
    WalletError::InvalidInput { field }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
