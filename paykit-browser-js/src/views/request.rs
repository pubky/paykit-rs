//! The Payment Requests the user received.

use paykit_lib::bodies::{Conversion, PaymentDeadline};
use paykit_sdk::{ActivityList, Refusal, RequestStatus, RequestView, StoppedBy};
use serde::Serialize;

use super::receipt::ReceiptView;
use super::refusal::RefusalView;
use super::{case_name, identifiers, json_text, ActivityListView, AmountView, RequestIdView};
use crate::input::{bytes_text, WholeNumber};
use crate::refusals::Refusals;

/// A one-time Payment Request the user received. Its texts are the payee's: show them as such.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OneTimeRequestView {
    /// The request.
    pub id: RequestIdView,
    /// The key of its activity record.
    pub record: String,
    /// The amount requested.
    pub amount: AmountView,
    /// The Payment Reference.
    pub payment_reference: String,
    /// The label of the selling scope it was sent under.
    pub label: Option<String>,
    /// Until when it can be paid, in Unix milliseconds: no attempt starts later.
    pub proposal_expires_at_ms: Option<WholeNumber>,
    /// When the payee's app made it, by that app's clock.
    pub created_at_ms: WholeNumber,
    /// The payment deadline in Unix milliseconds: no attempt starts later, and the payee credits no
    /// payment dated later.
    pub payment_deadline_ms: Option<WholeNumber>,
    /// The only Payment Endpoint Identifiers it may be paid by, `null` for no limit.
    pub accepted_endpoint_identifiers: Option<Vec<String>>,
    /// How it prices endpoints in other assets.
    pub conversion: Option<ConversionView>,
    /// The payee's metadata, as the text of a JSON object. Anything may be in it.
    pub metadata_json: Option<String>,
    /// What the user sees: the name of a case of [`RequestStatus`], or `Other`. Only `Paid` says
    /// that it is paid. `MayBePaid` and `BeingPaidHere` never mean that it isn't.
    pub status: &'static str,
    /// Why the payee cancelled it, in the payee's words. It proves no payment.
    pub stop_reason: Option<String>,
    /// Who rejected or cancelled it, `Payer` or `Payee`.
    pub stopped_by: Option<&'static str>,
    /// Set while the payee may have cancelled it unseen. Show the user that. Once they want it paid
    /// anyway, where the `ref` in here goes depends on the payment:
    ///
    /// - a new one takes it in `confirmed`, of `requestDestinationPreview` and of `payRequest`;
    /// - one that was started before, as the `status` `BeingPaidHere` says, goes on only after
    ///   `confirmPossiblyCancelled` with it, and then `resumePayments`.
    pub held: Option<RefusalView>,
    /// Whether it is paid only by hand.
    pub manual_only: bool,
    /// Whether its record diverges, whatever the status.
    pub divergent: bool,
    /// The payee's receipt.
    pub receipt: Option<ReceiptView>,
    /// The key of the Allowance it was paid under, `null` for a payment by hand.
    pub allowance: Option<String>,
    /// The payment method's proof of the payment, as the text of a JSON object, which only the
    /// method can read. Keep it out of logs.
    pub proof_json: Option<String>,
}

impl OneTimeRequestView {
    /// The view of `request`, a one-time one, whose hold `keep` keeps for the user to confirm, and
    /// gives its reference.
    pub fn new(request: RequestView, keep: impl FnOnce(&Refusal) -> Option<String>) -> Self {
        Self {
            id: request.request.into(),
            record: bytes_text(&request.record),
            amount: (&request.amount).into(),
            payment_reference: request.payment_reference,
            label: request.label,
            proposal_expires_at_ms: request.proposal_expires_at_ms.map(Into::into),
            created_at_ms: request.created_at_ms.into(),
            payment_deadline_ms: request.payment_deadline.and_then(deadline_ms),
            accepted_endpoint_identifiers: request
                .accepted_endpoint_identifiers
                .as_deref()
                .map(identifiers),
            conversion: request.conversion.map(Into::into),
            metadata_json: request.metadata.map(json_text),
            status: case_name!(
                request.status,
                RequestStatus {
                    Open,
                    BeingPaidHere,
                    BeingHandledByOtherWallet,
                    MayBePaid,
                    Paid,
                    Rejected,
                    Cancelled,
                    Expired,
                    Held,
                    Unrecorded,
                    Blocked,
                    Divergent,
                }
            ),
            stop_reason: request.stop_reason,
            stopped_by: request.stopped_by.map(side_name),
            held: request.held.map(|held| {
                let held = Box::new(held);
                RefusalView::kept_by(&Refusal::HeldAfterRestore { held }.into(), keep)
            }),
            manual_only: request.manual_only,
            divergent: request.divergent,
            receipt: request.receipt.map(Into::into),
            allowance: request.allowance.map(|record| bytes_text(&record)),
            proof_json: request.proof.map(|proof| json_text(proof.into_members())),
        }
    }
}

impl ActivityListView<OneTimeRequestView> {
    /// The view of `requests`, all one-time ones. `refusals` keeps the holds for the user to confirm,
    /// in place of those of the list before.
    pub fn one_time(requests: ActivityList<RequestView>, refusals: &mut Refusals) -> Self {
        refusals.list(|keep| {
            Self::new(requests, |request| {
                OneTimeRequestView::new(request, &mut *keep)
            })
        })
    }
}

/// The payment deadline of a one-time request, in Unix milliseconds.
pub(super) fn deadline_ms(deadline: PaymentDeadline) -> Option<WholeNumber> {
    match deadline {
        PaymentDeadline::At(ms) => Some(ms.into()),
        // Only a recurring request's deadline counts from a period's start.
        PaymentDeadline::PeriodStart { .. } => None,
    }
}

/// The side that stopped a request.
pub(super) fn side_name(side: StoppedBy) -> &'static str {
    match side {
        StoppedBy::Payer => "Payer",
        StoppedBy::Payee => "Payee",
    }
}

/// How a request prices endpoints in other assets (Paykit wire 4.4).
#[derive(Serialize)]
#[serde(tag = "kind")]
pub enum ConversionView {
    /// At fixed rates.
    Fixed {
        /// How much of each asset one unit of the requested asset costs. An asset may name a rail
        /// too.
        rates: Vec<AmountView>,
    },
    /// At rates that come with each Billing Period.
    PerPeriod,
}

impl From<Conversion> for ConversionView {
    fn from(conversion: Conversion) -> Self {
        match conversion {
            Conversion::Fixed(rates) => Self::Fixed {
                rates: rates.iter().map(Into::into).collect(),
            },
            Conversion::PerPeriod => Self::PerPeriod,
        }
    }
}
