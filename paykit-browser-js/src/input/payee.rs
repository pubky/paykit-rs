//! What a page passes to the calls of a payee: a request to send, the options of a receipt, and the
//! endpoints of a Private Payment List.

use std::collections::BTreeMap;

use paykit_lib::bodies::{Conversion, ListEndpoint};
use paykit_lib::{opaque, Rate};
use paykit_sdk::{
    PaymentEndpointIdentifier, PaymentEndpointPayload, PaymentReference, ReceiptDetails,
    RequestDestination, RequestDraft, UserConfirmed,
};
use pubky_dispatch_core::time::MAX_TIME_MS;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

use super::object::{amount, invalid, members, object, required};
use super::{fixed_bytes, whole_number};
use crate::error::WalletError;

/// A one-time request to send.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Draft {
    amount: Option<Map<String, Value>>,
    destination: Option<Map<String, Value>>,
    payment_reference: Option<String>,
    #[serde(default, deserialize_with = "null_included")]
    proposal_expires_at_ms: Option<Value>,
    #[serde(default, deserialize_with = "null_included")]
    payment_deadline_ms: Option<Value>,
    accepted_endpoint_identifiers: Option<Vec<String>>,
    conversion: Option<Map<String, Value>>,
    metadata_json: Option<String>,
    invite_code: Option<String>,
}

/// Where a request is paid, as
/// [`RequestDestinationView`](crate::views::payee::RequestDestinationView) writes it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Destination {
    kind: Option<String>,
    endpoints: Option<Vec<Map<String, Value>>>,
    app_id: Option<String>,
}

/// The rates of a request, as [`ConversionView`](crate::views::request::ConversionView) writes them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FixedRates {
    kind: Option<String>,
    rates: Option<Vec<Map<String, Value>>>,
}

/// An endpoint of a request or of a list.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Endpoint {
    identifier: Option<String>,
    payload: Option<String>,
    /// Of a list only.
    single_use: Option<bool>,
}

/// The choices of a credit.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptOptions {
    store_only: Option<bool>,
    metadata_json: Option<String>,
    payment_reference: Option<String>,
    unmarked_credit_confirmed: Option<bool>,
    maybe_credited_confirmed: Option<bool>,
}

/// The one-time request that the JSON text of an object writes:
///
/// - `amount`: `{ asset, value }`, what the payer is asked for;
/// - `destination`: where it is paid. `{ kind: "Endpoints", endpoints: [{ identifier, payload }] }`
///   names endpoints of this app, `{ kind: "RequiredApp", appId }` takes those of one app of the
///   user, and `{ kind: "Any" }` those of any. For Bitcoin, a payload is the bare address, BOLT11
///   invoice or LNURL, never a payment URI. Nothing checks it here;
/// - `paymentReference`: the host's own text for the order, which it can look the request up by.
///
/// The others may be left out:
///
/// - `proposalExpiresAtMs`: until when the payer may start to pay, in Unix milliseconds;
/// - `paymentDeadlineMs`: the payment deadline. A payment dated later isn't credited;
/// - `acceptedEndpointIdentifiers`: the only Payment Endpoint Identifiers to pay by;
/// - `conversion`: `{ kind: "Fixed", rates: [{ asset, value }] }`, how much of each asset one unit of
///   the amount's asset costs;
/// - `metadataJson`: the text of a JSON object that the payer gets with the request. One with a number
///   that can't be signed with the same digits, such as an integer above 2^64, is refused: write it
///   as a string;
/// - `inviteCode`: an invite code of the payer.
///
/// What only a recurring request has is refused as a name it doesn't know.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming the member that is missing or wrong, `endpoints` for no
/// endpoint or one of another form, and `identifier` or `payload` for a wrong one and for an
/// identifier that comes twice. A time is named also where it is `null`. `destination` or `draft` is
/// for a name that object can't have and for anything else of another form.
pub fn request_draft(json: &str) -> Result<RequestDraft, WalletError> {
    let given: Draft = object(json).ok_or(invalid("draft"))?;
    let mut draft = RequestDraft::new(
        amount(required(given.amount, "amount")?, "amount")?,
        payment_reference(&required(given.payment_reference, "paymentReference")?)?,
        destination(required(given.destination, "destination")?)?,
    );
    draft.proposal_expires_at_ms = time(given.proposal_expires_at_ms, "proposalExpiresAtMs")?;
    draft.payment_deadline_ms = time(given.payment_deadline_ms, "paymentDeadlineMs")?;
    if let Some(accepted) = given.accepted_endpoint_identifiers {
        let accepted = accepted
            .iter()
            .map(|id| PaymentEndpointIdentifier::new(id))
            .collect::<Result<_, _>>()
            .map_err(|_| invalid("acceptedEndpointIdentifiers"))?;
        draft = draft.with_accepted_endpoint_identifiers(accepted);
    }
    draft.conversion = given.conversion.map(fixed_rates).transpose()?;
    draft.metadata = given.metadata_json.as_deref().map(metadata).transpose()?;
    draft.invite_code = given.invite_code;
    Ok(draft)
}

/// The choices of a credit, from the JSON text of an object. Each may be left out:
///
/// - `storeOnly`: `true` keeps the receipt without sending it to the payer;
/// - `metadataJson`: the text of a JSON object that the payer gets with the receipt, as that of a
///   request;
/// - `paymentReference`: the user's reference for a payment without a request. A receipt of a request
///   has the request's, and refuses one here;
/// - `maybeCreditedConfirmed`: `true` once the user confirmed what `maybe_credited` says, that this
///   payment may be credited already;
/// - `unmarkedCreditConfirmed`: `true` once the user confirmed what `settlement_bucket_full` says,
///   that the credit can't be marked, so the payment may be credited again later.
///
/// Each confirmation lifts only the check of its own refusal, and holds for the one record it is
/// given with. One credit can need both. Nothing confirms both at once.
///
/// They are members of their own, and no `ref` of a refusal: neither refusal names the record it is
/// about, so a `ref` could be passed with another payment.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `metadataJson` or `paymentReference` for a wrong one, and
/// `options` for a name it doesn't know and for anything else of another form.
pub fn receipt_options(json: &str) -> Result<ReceiptDetails, WalletError> {
    let given: ReceiptOptions = object(json).ok_or(invalid("options"))?;
    let confirmed = |given: Option<bool>| (given == Some(true)).then(UserConfirmed::new);
    let mut details = ReceiptDetails::new();
    details.store_only = given.store_only == Some(true);
    details.metadata = given.metadata_json.as_deref().map(metadata).transpose()?;
    details.payment_reference = given
        .payment_reference
        .as_deref()
        .map(payment_reference)
        .transpose()?;
    details.unmarked_credit_confirmed = confirmed(given.unmarked_credit_confirmed);
    details.maybe_credited_confirmed = confirmed(given.maybe_credited_confirmed);
    Ok(details)
}

/// The endpoints of a Private Payment List, from the JSON text of an array of
/// `{ identifier, payload, singleUse }`.
///
/// `singleUse` is always there, `true` for a payload that can be paid only once, such as an address
/// or an invoice made for this counterparty. Left out, it is refused: a payload wrongly taken for a
/// reusable one would be offered again after it was paid.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming the member that is missing or wrong, `identifier` for one that
/// comes twice, and `endpoints` for an empty array and for anything else of another form.
pub fn private_list(
    json: &str,
) -> Result<BTreeMap<PaymentEndpointIdentifier, ListEndpoint>, WalletError> {
    let given = serde_json::from_str(json).map_err(|_| invalid("endpoints"))?;
    endpoints(given, |payload, single_use| {
        let single_use = required(single_use, "singleUse")?;
        Ok(ListEndpoint {
            payload,
            single_use,
        })
    })
}

/// A member that is there, `null` included, which an `Option` would take for one left out.
fn null_included<'de, D: Deserializer<'de>>(member: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(member).map(Some)
}

/// A time in Unix milliseconds that a message can carry.
fn time(given: Option<Value>, field: &'static str) -> Result<Option<u64>, WalletError> {
    let Some(given) = given else {
        return Ok(None);
    };
    let time = whole_number(required(given.as_f64(), field)?, field)?;
    // No message can carry a later one.
    if time > MAX_TIME_MS {
        return Err(invalid(field));
    }
    Ok(Some(time))
}

/// The metadata of a message, from the JSON text of an object.
fn metadata(json: &str) -> Result<Map<String, Value>, WalletError> {
    opaque::metadata(json.as_bytes()).map_err(|_| invalid("metadataJson"))
}

fn payment_reference(text: &str) -> Result<PaymentReference, WalletError> {
    PaymentReference::new(text).map_err(|_| invalid("paymentReference"))
}

fn destination(given: Map<String, Value>) -> Result<RequestDestination, WalletError> {
    let given: Destination = members(given).ok_or(invalid("destination"))?;
    match (given.kind.as_deref(), given.endpoints, given.app_id) {
        (Some("Endpoints"), Some(given), None) => {
            let endpoints = endpoints(given, |payload, single_use| match single_use {
                None => Ok(payload),
                Some(_) => Err(invalid("endpoints")),
            })?;
            Ok(RequestDestination::Endpoints(endpoints))
        }
        (Some("RequiredApp"), None, Some(app_id)) => Ok(RequestDestination::RequiredApp(
            fixed_bytes(&app_id, "appId")?,
        )),
        (Some("Any"), None, None) => Ok(RequestDestination::Any),
        _ => Err(invalid("destination")),
    }
}

/// The endpoints `given`, at least one and each identifier once, each as `offer` makes it of its
/// payload and its `singleUse`.
fn endpoints<T>(
    given: Vec<Map<String, Value>>,
    offer: impl Fn(PaymentEndpointPayload, Option<bool>) -> Result<T, WalletError>,
) -> Result<BTreeMap<PaymentEndpointIdentifier, T>, WalletError> {
    let mut endpoints = BTreeMap::new();
    for endpoint in given {
        let given: Endpoint = members(endpoint).ok_or(invalid("endpoints"))?;
        let identifier = required(given.identifier, "identifier")?;
        let identifier =
            PaymentEndpointIdentifier::new(&identifier).map_err(|_| invalid("identifier"))?;
        let payload = required(given.payload, "payload")?;
        let payload = PaymentEndpointPayload::new(&payload).map_err(|_| invalid("payload"))?;
        let offered = offer(payload, given.single_use)?;
        if endpoints.insert(identifier, offered).is_some() {
            return Err(invalid("identifier"));
        }
    }
    if endpoints.is_empty() {
        return Err(invalid("endpoints"));
    }
    Ok(endpoints)
}

/// The rates `given` for a whole request. Rates that come with each Billing Period are for a
/// recurring one only.
fn fixed_rates(given: Map<String, Value>) -> Result<Conversion, WalletError> {
    let given: FixedRates = members(given).ok_or(invalid("conversion"))?;
    let (Some("Fixed"), Some(rates)) = (given.kind.as_deref(), given.rates) else {
        return Err(invalid("conversion"));
    };
    let rates = rates.into_iter().map(|rate| {
        let rate = amount(rate, "conversion")?;
        Rate::new(rate.asset, rate.value).map_err(|_| invalid("conversion"))
    });
    Ok(Conversion::Fixed(rates.collect::<Result<_, _>>()?))
}

#[cfg(test)]
mod tests;
