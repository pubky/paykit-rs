//! Payments: where one can be made to, what a call that pays answers, and the journal.

use paykit_sdk::app_records::{PublicAppFailure, PublicAppFailureReason};
use paykit_sdk::{PayOutcome, PaymentMode, PaymentView, ShownDestination, Stage, WasPaid};
use serde::{Deserialize, Serialize};

use super::error::ErrorView;
use super::receipt::ReceiptView;
use super::refusal::RefusalView;
use super::{case_names, json_text, AmountView, BillingPeriodView};
use crate::error::WalletError;
use crate::input::{bytes_text, pubky_id_text};
use crate::payment::PaymentResult;
use crate::refusals::Refusals;

/// A destination a payment can be made to now (Paykit spec 8.1, "Showing the destination"). To pay
/// it, the page passes it back as it is ([`payment_options`](crate::input::payment_options)).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShownDestinationView {
    /// The App ID of the payee's app whose endpoint it is.
    pub app_id: String,
    /// The Payment Endpoint Identifier.
    pub identifier: String,
    /// The Payment Endpoint Payload, such as an address. Only the payment method can read it.
    pub payload: String,
    /// The hash of the payload, which the payment is held to.
    pub payload_hash: String,
    /// What the payment moves, without the method's fee.
    pub amount: AmountView,
    /// Whether the preview was made with the option `publicEndpoints`. The payment is made the same
    /// way.
    pub public_endpoints: bool,
    /// What the user must confirm before this destination is paid. Show each, then pass the `ref`
    /// of each that the user confirmed in `confirmed`: passing them back in here confirms none. One
    /// whose `ref` is `null` can't be confirmed, so this destination can't be paid now.
    pub confirmations: Vec<RefusalView>,
}

impl ShownDestinationView {
    /// The view of `destination`, which a preview made in `mode` gave, and whose confirmations
    /// `refusals` keeps.
    pub fn new(destination: ShownDestination, mode: PaymentMode, refusals: &mut Refusals) -> Self {
        Self {
            app_id: bytes_text(&destination.app_id),
            identifier: destination.endpoint_id.as_str().to_owned(),
            payload: destination.payload.as_str().to_owned(),
            payload_hash: bytes_text(&destination.payload_hash),
            amount: (&destination.amount).into(),
            public_endpoints: matches!(mode, PaymentMode::Public(_)),
            confirmations: destination
                .confirmations
                .into_iter()
                .map(|refusal| RefusalView::new(&refusal.into(), refusals))
                .collect(),
        }
    }
}

/// What a payment came to. The page offers to pay again only when `paid` is `"No"`.
///
/// The page passes it back as it is to acknowledge it
/// ([`payment_outcome`](crate::input::payment_outcome)).
#[derive(Serialize)]
pub struct PaymentOutcomeView {
    /// What to show. Its members are this object's own.
    #[serde(flatten)]
    pub case: PaymentOutcomeCase,
    /// Whether the payment was made: `"Yes"`, `"Maybe"` or `"No"` ([`PayOutcome::was_paid`]).
    pub paid: &'static str,
}

impl PaymentOutcomeView {
    /// The view of `case`, of whose outcome the SDK says `was_paid`. One this version doesn't know
    /// may be paid, whatever the SDK says.
    pub(super) fn new(case: PaymentOutcomeCase, was_paid: WasPaid) -> Self {
        let paid = match (&case, was_paid) {
            (PaymentOutcomeCase::Other { .. }, _) | (_, WasPaid::Maybe) => "Maybe",
            (_, WasPaid::Yes) => "Yes",
            (_, WasPaid::No) => "No",
        };
        Self { case, paid }
    }
}

impl From<PayOutcome> for PaymentOutcomeView {
    fn from(outcome: PayOutcome) -> Self {
        let was_paid = outcome.was_paid();
        Self::new(outcome.into(), was_paid)
    }
}

/// The kind of an outcome. Each names its attempt.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum PaymentOutcomeCase {
    /// Paid and recorded, and the payee is told.
    Paid {
        /// The attempt.
        attempt_id: String,
        /// The message ID of the payment's proof, if its delivery is recorded.
        proof_message_id: Option<String>,
    },
    /// Paid, but the wallet stopped before it recorded that. Show it as paid. The wallet records it
    /// later.
    PaidUnreported {
        /// The attempt.
        attempt_id: String,
    },
    /// Not paid, for good. Another payment is a new attempt.
    Failed {
        /// The attempt.
        attempt_id: String,
        /// Why, without content.
        reason: String,
    },
    /// Not known yet: the payment method hasn't said. It may still be paid.
    Pending {
        /// The attempt.
        attempt_id: String,
    },
    /// The payment method can't tell. It may be paid: only a receipt or the user can say.
    Uncertain {
        /// The attempt.
        attempt_id: String,
    },
    /// Paid, but the Dispatch didn't take the record of it. The wallet records it later.
    PaidOutcomeUnwritten {
        /// The attempt.
        attempt_id: String,
    },
    /// Paid, but not recorded while the payment's activity record can't be read.
    RecordHeld {
        /// The attempt.
        attempt_id: String,
    },
    /// Paid, but not recorded while the payment's activity record diverges.
    RecordDivergent {
        /// The attempt.
        attempt_id: String,
        /// The key of the record.
        record: String,
    },
    /// Over, settled by the user or by another of the user's apps. It may be paid: the request's
    /// status and receipts say more.
    Resolved {
        /// The attempt.
        attempt_id: String,
    },
    /// An outcome this version doesn't know. It may be paid. It can't be passed back.
    Other {
        /// The attempt.
        attempt_id: String,
    },
}

impl From<PayOutcome> for PaymentOutcomeCase {
    fn from(outcome: PayOutcome) -> Self {
        let attempt_id = outcome.attempt_id().to_text();
        match outcome {
            PayOutcome::Paid { proof_msg_id, .. } => Self::Paid {
                attempt_id,
                proof_message_id: proof_msg_id,
            },
            PayOutcome::PaidUnreported { .. } => Self::PaidUnreported { attempt_id },
            PayOutcome::Failed { reason, .. } => Self::Failed { attempt_id, reason },
            PayOutcome::Pending { .. } => Self::Pending { attempt_id },
            PayOutcome::Uncertain { .. } => Self::Uncertain { attempt_id },
            PayOutcome::PaidOutcomeUnwritten { .. } => Self::PaidOutcomeUnwritten { attempt_id },
            PayOutcome::RecordHeld { .. } => Self::RecordHeld { attempt_id },
            PayOutcome::RecordDivergent { record, .. } => Self::RecordDivergent {
                attempt_id,
                record: bytes_text(&record),
            },
            PayOutcome::Resolved { .. } => Self::Resolved { attempt_id },
            _ => Self::Other { attempt_id },
        }
    }
}

/// What the promise of a payment resolves with.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentResultView {
    /// What the payment came to. It isn't always paid.
    pub outcome: PaymentOutcomeView,
    /// The payee's apps whose public endpoints couldn't be used.
    pub public_failures: Vec<PublicFailureView>,
}

/// What the promise of a payment rejects with: an error, with the same failed apps as an outcome
/// has.
///
/// The call then gave the payment method nothing, or nothing new: a payment that may have been made
/// is always an outcome. But an earlier attempt may have paid, which a `code` such as `may_be_paid`
/// or `already_paid` says.
///
/// A page logs of it only what [`ErrorView`] allows, and never `publicFailures`: they name the
/// payee's apps.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentErrorView {
    /// The error. Its members are this object's own.
    #[serde(flatten)]
    pub error: ErrorView,
    /// The payee's apps whose public endpoints couldn't be used.
    pub public_failures: Vec<PublicFailureView>,
}

/// The answer of a call that pays, as its promise tells it. `refusals` keeps the refusal behind an
/// error that a user may confirm.
///
/// The Swift and Kotlin bindings return both an outcome and an error as a value. A promise has a
/// rejection for errors, as every call of this package. An outcome is never one, also where nothing
/// was paid: a page that handles a rejection as "not paid" must not meet a payment there.
///
/// # Errors
///
/// What the promise rejects with.
pub fn payment_answer(
    told: Result<PaymentResult, WalletError>,
    refusals: &mut Refusals,
) -> Result<PaymentResultView, Box<PaymentErrorView>> {
    let told = told.unwrap_or_else(PaymentResult::refused);
    let public_failures = told.public_failures.into_iter().map(Into::into).collect();
    match told.outcome {
        Ok(outcome) => Ok(PaymentResultView {
            outcome: outcome.into(),
            public_failures,
        }),
        Err(error) => Err(Box::new(PaymentErrorView {
            error: ErrorView::new(&error, refusals),
            public_failures,
        })),
    }
}

/// An app of the payee whose public endpoints a call couldn't use (Paykit spec 4).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicFailureView {
    /// The app's ID.
    pub app_id: String,
    /// Why: `Homeserver` if the payee's Homeserver didn't give the app's record, `Refused` or
    /// `Expired` for the record itself, `OverBound` for too many endpoints, or `Other`.
    pub kind: &'static str,
}

impl From<PublicAppFailure> for PublicFailureView {
    fn from(failure: PublicAppFailure) -> Self {
        Self {
            app_id: bytes_text(&failure.app_id),
            // Its text can quote what a server said.
            kind: public_failure(failure.reason),
        }
    }
}

case_names! {
    fn public_failure(PublicAppFailureReason) in PUBLIC_FAILURES {
        Homeserver,
        Refused,
        Expired,
        OverBound,
        _ => "Other",
    }
}

/// A payment in the wallet's journal.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentEntryView {
    /// The attempt, which is also the payment method's idempotency key.
    pub attempt_id: String,
    /// The obligation paid.
    pub obligation: String,
    /// The payee's Pubky ID.
    pub payee: String,
    /// The request paid, `null` for a payment without one.
    pub request_hash: Option<String>,
    /// The Billing Period paid, for a recurring request.
    pub period: Option<BillingPeriodView>,
    /// The key of the Allowance it was made under. Show such a payment as automatic.
    pub allowance: Option<String>,
    /// The amount.
    pub amount: AmountView,
    /// The Payment Endpoint Identifier it goes to.
    pub endpoint: String,
    /// Where it stands: the name of a case of [`Stage`], or `Other`. From `Paying` on it may be
    /// paid, and a `restored` one also before that.
    pub stage: &'static str,
    /// Whether it waits for another step of its payment method, with nothing handed off.
    pub commit_pending: bool,
    /// Whether it came back from a backup.
    pub restored: bool,
    /// `true` means that the payment method reported it paid. `false` only means that the journal has
    /// no proof of the method yet, and never that it isn't paid: while the `stage` is `Paying` it
    /// says nothing, and a payment that ended without a proof may have been paid too.
    pub paid_by_method: bool,
    /// The method's proof of it, as the text of a JSON object, which only the method can read. Keep
    /// it out of logs.
    pub proof_json: Option<String>,
    /// Whether it is paid, but not recorded while its activity record can't be read.
    pub record_held: bool,
    /// What it moves, without the method's fee, if known.
    pub paid: Option<AmountView>,
    /// The rate it was priced at: how much of the asset paid one unit of the requested asset costs.
    pub rate: Option<AmountView>,
    /// The payee's receipt.
    pub receipt: Option<ReceiptView>,
}

impl From<PaymentView> for PaymentEntryView {
    fn from(payment: PaymentView) -> Self {
        Self {
            attempt_id: payment.attempt_id.to_text(),
            obligation: bytes_text(&payment.obligation),
            payee: pubky_id_text(&payment.payee),
            request_hash: payment.request_hash.map(|hash| bytes_text(&hash)),
            period: payment.billing_period.map(Into::into),
            allowance: payment.allowance.map(|record| bytes_text(&record)),
            amount: (&payment.amount).into(),
            endpoint: payment.endpoint_id.as_str().to_owned(),
            stage: stage(payment.stage),
            commit_pending: payment.commit_pending,
            restored: payment.restored,
            paid_by_method: payment.paid_by_method,
            proof_json: payment.proof.map(|proof| json_text(proof.into_members())),
            record_held: payment.record_held,
            paid: payment.paid.as_ref().map(Into::into),
            rate: payment.rate.as_ref().map(Into::into),
            receipt: payment.receipt.map(Into::into),
        }
    }
}

case_names! {
    fn stage(Stage) in STAGES {
        Recorded,
        Attempted,
        Paying,
        RailPaid,
        RailFailed,
        AcceptanceOwed,
        Finished,
        Abandoned,
        _ => "Other",
    }
}
