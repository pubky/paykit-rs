//! What the user gets as a payee: the requests they sent, the payments they received, and the
//! receipts they issued.

use paykit_sdk::{
    ActivityList, PayeeActivity, PayeeStatus, RequestDestination, RetainedPayeeReceipt, SentRequest,
};
use serde::Serialize;

use super::delivery::MessageDeliveryView;
use super::request::{deadline_ms, side_name, ConversionView};
use super::{case_name, identifiers, json_text, ActivityListView, AmountView, RequestIdView};
use crate::input::{bytes_text, pubky_id_text, WholeNumber};

/// A Payment Request that was sent. Never send a second one for it, whatever its `delivery`: a
/// `Queued` message is tried right after the call. If the payer can't be reached then, a later `flush`
/// tries it again. A `Kept` request is recorded by the next read of the feed that reaches the
/// Dispatch, and its message goes with a `flush` after that.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SentRequestView {
    /// The ID of its message.
    pub message_id: String,
    /// Where the message stands: `Queued`, or `Kept` while the Dispatch hasn't answered.
    pub delivery: MessageDeliveryView,
    /// The request. Keep its `requestHash`: the entries of [`PayeeActivityView`] have it too.
    pub request: Option<RequestIdView>,
}

impl From<SentRequest> for SentRequestView {
    fn from(sent: SentRequest) -> Self {
        Self {
            message_id: sent.msg_id,
            delivery: sent.delivery.into(),
            request: sent.request.map(Into::into),
        }
    }
}

/// The one-time requests the user sent and the payments they received without a request.
///
/// A request or a payment that isn't among the `entries` may exist all the same:
///
/// - while `complete` is `false`, decide nothing by the list. Read the feed, and list again;
/// - while `leftOut` isn't 0, don't conclude that a request was never sent, or that nothing was
///   received. The wallet has a record it can't open, which may be that one;
/// - while `recurringLeftOut` isn't 0, don't show the entries as all the user received;
/// - while `notLoaded` isn't 0, don't show them as the user's whole history. No open request is
///   among those.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PayeeActivityView {
    /// The entries, and how much of the read they show.
    #[serde(flatten)]
    pub list: ActivityListView<PayeeRequestView>,
    /// How many recurring requests are left out, which only another app of the user can have sent.
    /// This package can't show them, nor the payments received for their Billing Periods. That app
    /// shows both.
    pub recurring_left_out: WholeNumber,
}

impl From<ActivityList<PayeeActivity>> for PayeeActivityView {
    fn from(mut activity: ActivityList<PayeeActivity>) -> Self {
        let all = activity.entries.len();
        activity.entries.retain(|entry| !entry.recurring);
        Self {
            recurring_left_out: (all - activity.entries.len()).into(),
            list: ActivityListView::new(activity, Into::into),
        }
    }
}

/// A one-time request the user sent, or a payment they received without a request. Of such a payment
/// the members that say what was requested are `null`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PayeeRequestView {
    /// The key of its activity record, which names it in the payee's calls.
    pub record: String,
    /// The payer's Pubky ID.
    pub payer: String,
    /// The request hash, `null` for a payment without a request.
    pub request_hash: Option<String>,
    /// The request's Payment Reference.
    pub payment_reference: Option<String>,
    /// Where the request is paid.
    pub destination: Option<RequestDestinationView>,
    /// The amount requested. For a payment without a request, what the payer says they paid.
    pub amount: Option<AmountView>,
    /// The label of the selling scope.
    pub label: Option<String>,
    /// The attempt that the payer's proof reports.
    pub attempt_id: Option<String>,
    /// Where it stands: the name of a case of [`PayeeStatus`], or `Other`. Only `Receipted` says that
    /// the user has credited the payment. `ProofReceived` is only the payer's word that they paid.
    pub status: &'static str,
    /// Why the payer rejected or cancelled the request, in the payer's words. It proves no payment.
    pub stop_reason: Option<String>,
    /// Who rejected or cancelled the request, `Payer` or `Payee`.
    pub stopped_by: Option<&'static str>,
    /// Whether the wallet has seen two versions of its record.
    pub divergent: bool,
    /// When the app that sent the request made it, by that app's clock.
    pub created_at_ms: Option<WholeNumber>,
    /// When the payer's app accepted the request, by that app's clock.
    pub acceptance_created_at_ms: Option<WholeNumber>,
    /// Until when the payer may start to pay, in Unix milliseconds. A payment can still be credited
    /// after it.
    pub proposal_expires_at_ms: Option<WholeNumber>,
    /// The payment deadline in Unix milliseconds. A payment dated later isn't credited.
    pub payment_deadline_ms: Option<WholeNumber>,
    /// The only Payment Endpoint Identifiers the payer may use, `null` for no limit.
    pub accepted_endpoint_identifiers: Option<Vec<String>>,
    /// How the request prices endpoints in other assets.
    pub conversion: Option<ConversionView>,
    /// The request's metadata, as the text of a JSON object. Anything may be in it.
    pub metadata_json: Option<String>,
}

impl From<PayeeActivity> for PayeeRequestView {
    fn from(entry: PayeeActivity) -> Self {
        Self {
            record: bytes_text(&entry.record),
            payer: pubky_id_text(&entry.payer),
            request_hash: entry.request_hash.map(|hash| bytes_text(&hash)),
            payment_reference: entry.payment_reference.map(|text| text.as_str().to_owned()),
            destination: entry.destination.map(Into::into),
            amount: entry.amount.as_ref().map(Into::into),
            label: entry.label,
            attempt_id: entry.attempt_id.map(|attempt| attempt.to_text()),
            status: case_name!(
                entry.status,
                PayeeStatus {
                    Requested,
                    Accepted,
                    Rejected,
                    Cancelled,
                    ProofReceived,
                    Receipted,
                }
            ),
            stop_reason: entry.stop_reason,
            stopped_by: entry.stopped_by.map(side_name),
            divergent: entry.divergent,
            created_at_ms: entry.created_at_ms.map(Into::into),
            acceptance_created_at_ms: entry.acceptance_created_at_ms.map(Into::into),
            proposal_expires_at_ms: entry.proposal_expires_at_ms.map(Into::into),
            payment_deadline_ms: entry.payment_deadline.and_then(deadline_ms),
            accepted_endpoint_identifiers: entry
                .accepted_endpoint_identifiers
                .as_deref()
                .map(identifiers),
            conversion: entry.conversion.map(Into::into),
            metadata_json: entry.metadata.map(json_text),
        }
    }
}

/// Where a request is paid (Paykit wire 4.5). A draft takes it back as it is
/// ([`request_draft`](crate::input::request_draft)).
#[derive(Serialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum RequestDestinationView {
    /// To endpoints that the request names.
    Endpoints {
        /// The endpoints.
        endpoints: Vec<RequestEndpointView>,
    },
    /// To the endpoints of one app of the payee.
    RequiredApp {
        /// Its App ID.
        app_id: String,
    },
    /// To the endpoints of any app of the payee.
    Any,
}

impl From<RequestDestination> for RequestDestinationView {
    fn from(destination: RequestDestination) -> Self {
        match destination {
            RequestDestination::Endpoints(endpoints) => Self::Endpoints {
                endpoints: endpoints
                    .iter()
                    .map(|(identifier, payload)| RequestEndpointView {
                        identifier: identifier.as_str().to_owned(),
                        payload: payload.as_str().to_owned(),
                    })
                    .collect(),
            },
            RequestDestination::RequiredApp(app_id) => Self::RequiredApp {
                app_id: bytes_text(&app_id),
            },
            RequestDestination::Any => Self::Any,
        }
    }
}

/// A Payment Endpoint of a request.
#[derive(Serialize)]
pub struct RequestEndpointView {
    /// The Payment Endpoint Identifier.
    pub identifier: String,
    /// The Payment Endpoint Payload.
    pub payload: String,
}

/// A receipt the user issued, as the wallet keeps it (Paykit spec 6, "Verified receipts").
#[derive(Serialize)]
pub struct RetainedReceiptView {
    /// The key of the activity record it was credited in.
    pub record: String,
    /// The receipt.
    pub receipt: SignedReceiptView,
}

/// A Payment Receipt with all it takes to check its signature (Paykit wire 4.11, 5.2).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedReceiptView {
    /// Its message ID.
    pub message_id: String,
    /// The Pubky ID of the payee, who certified the app that signed it.
    pub sender: String,
    /// The body of that app's certificate.
    pub certificate_body: String,
    /// The signature of the certificate.
    pub certificate_signature: String,
    /// The signed message, with the receipt in it. What the payer and the payee wrote is in there, so
    /// keep it out of logs.
    pub plaintext: String,
    /// When an inbox of the user accepted it, in Unix milliseconds of the service; `null` when the
    /// record doesn't say.
    pub accepted_at_ms: Option<WholeNumber>,
}

impl From<RetainedPayeeReceipt> for RetainedReceiptView {
    fn from(retained: RetainedPayeeReceipt) -> Self {
        let receipt = retained.receipt;
        let certificate = receipt.cert().signed();
        Self {
            record: bytes_text(&retained.record),
            receipt: SignedReceiptView {
                message_id: receipt.message().msg_id.clone(),
                sender: pubky_id_text(&receipt.sender()),
                certificate_body: certificate.body.clone(),
                certificate_signature: certificate.sig.clone(),
                plaintext: bytes_text(&receipt.plaintext().encode()),
                accepted_at_ms: receipt.accepted_at().map(Into::into),
            },
        }
    }
}
