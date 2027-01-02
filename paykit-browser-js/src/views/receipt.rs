//! The receipts of payees for the user's payments.

use paykit_sdk::{ActivityList, ReceivedReceipt};
use serde::Serialize;

use super::{json_text, ActivityListView, BillingPeriodView};
use crate::input::{bytes_text, pubky_id_text, WholeNumber};

/// A payee's receipt, which the payer's activity record holds (Paykit wire 4.11, 5.3).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptView {
    /// The key of the record that holds it.
    pub record: String,
    /// The payee's Pubky ID.
    pub payee: String,
    /// The request paid, `null` for a payment without one.
    pub request_hash: Option<String>,
    /// The Billing Period paid, for a recurring request.
    pub period: Option<BillingPeriodView>,
    /// The attempt it confirms.
    pub attempt_id: String,
    /// The receipt's message ID.
    pub message_id: String,
    /// When the user's inbox accepted it, in Unix milliseconds of the service; `null` when the
    /// record doesn't say.
    pub accepted_at_ms: Option<WholeNumber>,
    /// The request's Payment Reference or, for a payment without a request, the one the payee gave.
    pub payment_reference: Option<String>,
    /// The payee's metadata, as the text of a JSON object. Anything may be in it.
    pub metadata_json: Option<String>,
}

impl From<ReceivedReceipt> for ReceiptView {
    fn from(receipt: ReceivedReceipt) -> Self {
        Self {
            record: bytes_text(&receipt.record),
            payee: pubky_id_text(&receipt.payee),
            request_hash: receipt.request_hash.map(|hash| bytes_text(&hash)),
            period: receipt.billing_period.map(Into::into),
            attempt_id: receipt.attempt_id.to_text(),
            message_id: receipt.msg_id,
            accepted_at_ms: receipt.accepted_at_ms.map(Into::into),
            payment_reference: receipt.payment_reference,
            metadata_json: receipt.metadata.map(json_text),
        }
    }
}

impl From<ActivityList<ReceivedReceipt>> for ActivityListView<ReceiptView> {
    fn from(receipts: ActivityList<ReceivedReceipt>) -> Self {
        Self::new(receipts, |receipt| Some(receipt.into()))
    }
}
