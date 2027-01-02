//! A failed call ([`WalletError`]).

use serde::Serialize;

use super::case_names;
use super::refusal::RefusalView;
use crate::error::{SettlementWarningOutcome, StorageError, WalletError};
use crate::input::{bytes_text, WholeNumber};
use crate::refusals::Refusals;

/// Why a call failed. A page branches on `kind` and `code`.
///
/// A page never logs the whole object: its `refusal` can name who is paid, for what and how much. It
/// logs only `kind`, `code`, `context`, `field`, `serviceCode`, `retryAfterMs`, `quotaLimit`,
/// `settlementBucket`, `settlementWarning` and the `code` of `refusal`.
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorView {
    /// The case, such as `NotSent` ([`WalletError::case`]).
    pub kind: &'static str,
    /// What failed, as a stable snake_case name. `null` where the case says all there is.
    pub code: Option<String>,
    /// A fixed explanation for logs and support, with no content.
    pub context: String,
    /// For `InvalidInput`, the name of the field.
    pub field: Option<&'static str>,
    /// The Dispatch service's error code, when it answered with one: for logs and support.
    pub service_code: Option<String>,
    /// When to try again, in milliseconds, when the service said.
    pub retry_after_ms: Option<WholeNumber>,
    /// The budget a full quota names.
    pub quota_limit: Option<&'static str>,
    /// For `settlement_warning_unsaved`, the settlement bucket to warn of.
    pub settlement_bucket: Option<u16>,
    /// For `settlement_warning_unsaved`, `Failed` if the warning wasn't saved, or `OutcomeUnknown`.
    pub settlement_warning: Option<&'static str>,
    /// The ID of a batch kept for this call, which the wallet sends again by itself.
    pub kept_batch: Option<String>,
    /// The payment refusal behind the failure. All of it but its `code` stays out of logs.
    pub refusal: Option<RefusalView>,
}

impl ErrorView {
    /// The view of `error`, whose refusal `refusals` keeps if a user may confirm it.
    pub fn new(error: &WalletError, refusals: &mut Refusals) -> Self {
        let Some(failure) = error.failure() else {
            return Self::without_failure(error);
        };
        Self {
            code: Some(failure.code.clone()),
            context: failure.context.clone(),
            service_code: failure.service_code.clone(),
            retry_after_ms: failure.retry_after_ms.map(Into::into),
            quota_limit: failure.quota_limit,
            settlement_bucket: failure.settlement_bucket,
            settlement_warning: failure.settlement_warning.map(settlement_warning),
            kept_batch: failure.kept_batch.map(|id| bytes_text(&id)),
            refusal: failure
                .refusal
                .as_ref()
                .map(|refusal| RefusalView::new(refusal, refusals)),
            ..Self::without_failure(error)
        }
    }

    /// The view of the case alone, for an error with no [`WalletError::failure`].
    pub(super) fn without_failure(error: &WalletError) -> Self {
        Self {
            kind: error.case(),
            code: match error {
                WalletError::Storage { failure } => Some(storage_code(*failure).to_owned()),
                _ => None,
            },
            context: error.to_string(),
            field: match error {
                WalletError::InvalidInput { field } => Some(field),
                _ => None,
            },
            ..Self::default()
        }
    }
}

case_names! {
    fn settlement_warning(SettlementWarningOutcome) in SETTLEMENT_WARNINGS {
        Failed,
        OutcomeUnknown,
    }
}

fn storage_code(failure: StorageError) -> &'static str {
    match failure {
        StorageError::InUse => "in_use",
        StorageError::NotOwner => "not_owner",
        StorageError::Unavailable => "unavailable",
        StorageError::Unknown => "unknown",
        StorageError::Full => "full",
        StorageError::Corrupt => "corrupt",
        StorageError::TooLarge { .. } => "too_large",
        StorageError::Other => "other",
    }
}
