//! The failures a host branches on, with the cases and the codes of the Swift and Kotlin
//! bindings (the host guide's "Wallet errors" section).
//!
//! No text an error shows comes from the SDK, the network, the payment method, the store or a
//! document: a failure's `context` is its code and fixed words. Of the service, only its error
//! code is passed on, as `service_code`.
//!
//! A code that only some call of the other bindings gives, such as one of a backup or a swap, has
//! no counterpart here, since this crate has no such call.

mod dispatch;
mod refusal;

use paykit_sdk::{PaykitError, Refusal};
use pubky_dispatch_client::app::{AppError, Refusal as AppRefusal};
use pubky_dispatch_client::error::StoreError;

use dispatch::client_failure;
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) use dispatch::QUOTA_LIMITS;
use refusal::refusal_case;

/// A failed call, by what the host does about it.
#[derive(Clone, Debug, thiserror::Error)]
pub enum WalletError {
    /// An input supplied by the host failed validation.
    #[error("invalid {field}")]
    InvalidInput {
        /// Name of the invalid field, without its contents.
        field: &'static str,
    },
    /// The store has no installed wallet under this App ID.
    #[error("no wallet with this app id")]
    NotJoined,
    /// This enrollment reference has no pending request for the operation.
    #[error("the enrollment is absent or already complete")]
    EnrollmentUnavailable,
    /// The reference already belongs to another authentication request or approval.
    #[error("the enrollment is bound to another approval or authentication request")]
    EnrollmentConflict,
    /// The approval failed verification against the chosen identity and authentication request.
    /// The causes aren't told apart.
    #[error("approval verification failed")]
    ApprovalRefused,
    /// The secure random generator could not produce the required key material.
    #[error("secure randomness unavailable")]
    RandomUnavailable,
    /// The store failed or another writer owns it.
    #[error("storage: {failure}")]
    Storage {
        /// The original storage failure, including an unknown commit outcome.
        failure: StorageError,
    },
    /// The wallet was closed.
    #[error("the wallet is closed")]
    Closed,
    /// A wallet call was made from inside a host callback the wallet waits for.
    #[error("a wallet call from inside a host callback")]
    Reentrant,
    /// The payment method can't look up a payment by its attempt ID, so a payment the wallet
    /// stopped waiting for could never be settled: paying is refused. Every other call works.
    #[error("the payment method can't look up a payment by its attempt ID")]
    PaymentMethodWithoutLookup,
    /// The user must see this and decide.
    #[error("needs the user: {}", failure.code)]
    NeedsUser {
        /// What failed and the refusal to show.
        failure: Box<WalletFailure>,
    },
    /// Nothing is wrong that waiting won't fix: the network, the service, or a call that can't
    /// run now. Try again later, after `failure.retry_after_ms` when it is set.
    #[error("retry later: {}", failure.code)]
    RetryLater {
        /// What failed.
        failure: Box<WalletFailure>,
    },
    /// The call may have taken effect. Reconcile before trying again; `failure.kept_batch`
    /// names a Dispatch batch kept for this call.
    #[error("outcome unknown: {}", failure.code)]
    OutcomeUnknown {
        /// What failed.
        failure: Box<WalletFailure>,
    },
    /// No payment was made and no message went out: the call is safe to make again once its
    /// cause is fixed. An attempt's own writes may have happened.
    #[error("not sent: {}", failure.code)]
    NotSent {
        /// What failed.
        failure: Box<WalletFailure>,
    },
    /// The answer is final: trying again gives the same answer, and it is never confirmed.
    #[error("permanent: {}", failure.code)]
    Permanent {
        /// What failed.
        failure: Box<WalletFailure>,
    },
    /// The wallet as a whole stopped for a recovery. A hold on one record is `NeedsUser`, never
    /// this.
    #[error("recovery: {}", failure.code)]
    Recovery {
        /// What failed.
        failure: Box<WalletFailure>,
    },
}

impl WalletError {
    /// The name of the case, such as `NotSent`.
    pub fn case(&self) -> &'static str {
        match self {
            Self::InvalidInput { .. } => "InvalidInput",
            Self::NotJoined => "NotJoined",
            Self::EnrollmentUnavailable => "EnrollmentUnavailable",
            Self::EnrollmentConflict => "EnrollmentConflict",
            Self::ApprovalRefused => "ApprovalRefused",
            Self::RandomUnavailable => "RandomUnavailable",
            Self::Storage { .. } => "Storage",
            Self::Closed => "Closed",
            Self::Reentrant => "Reentrant",
            Self::PaymentMethodWithoutLookup => "PaymentMethodWithoutLookup",
            Self::NeedsUser { .. } => "NeedsUser",
            Self::RetryLater { .. } => "RetryLater",
            Self::OutcomeUnknown { .. } => "OutcomeUnknown",
            Self::NotSent { .. } => "NotSent",
            Self::Permanent { .. } => "Permanent",
            Self::Recovery { .. } => "Recovery",
        }
    }

    /// The failure of the six cases a code sorts; `None` for the input, enrollment, store and
    /// wallet answers.
    pub fn failure(&self) -> Option<&WalletFailure> {
        match self {
            Self::NeedsUser { failure }
            | Self::RetryLater { failure }
            | Self::OutcomeUnknown { failure }
            | Self::NotSent { failure }
            | Self::Permanent { failure }
            | Self::Recovery { failure } => Some(failure),
            _ => None,
        }
    }

    /// Whether the failure says that this app was removed, or that the Dispatch or its client no
    /// longer takes it, as after a removal, but also for other reasons (Dispatch wire 7.2).
    pub fn refuses_app(&self) -> bool {
        self.failure().is_some_and(|failure| {
            matches!(
                failure.code.as_str(),
                "app_removed"
                    | "gone"
                    | "not_current"
                    | "dispatch_not_current"
                    | "dispatch_cert_expired"
            )
        })
    }

    /// Whether the identity's signer removed this app.
    pub(crate) fn is_app_removed(&self) -> bool {
        self.failure()
            .is_some_and(|failure| failure.code == "app_removed")
    }

    /// This error of a step before the call wrote, sent or kept anything, such as a read: one
    /// that leaves open what that step's own request did comes as `NotSent`, since the call did
    /// nothing.
    #[must_use]
    pub fn before_the_call_wrote(self) -> Self {
        match self {
            Self::OutcomeUnknown { failure } if failure.kept_batch.is_none() => {
                into_error((Category::NotSent, *failure))
            }
            other => other,
        }
    }
}

/// What failed, for a host that branches on `code` and shows or reports the rest.
#[derive(Clone)]
#[non_exhaustive]
pub struct WalletFailure {
    /// What failed, as a stable snake_case name.
    pub code: String,
    /// A fixed explanation for logs and support: the code and what its case means.
    pub context: String,
    /// The Dispatch service's error code, when it answered with one, also one this version
    /// doesn't know (Dispatch wire 7.6): for logs and support, never a case to branch on.
    pub service_code: Option<String>,
    /// When to try again, in milliseconds, when the service said.
    pub retry_after_ms: Option<u64>,
    /// The budget a full quota names (Dispatch wire 9.3), such as `storage`; `None` for a name
    /// this version doesn't know.
    pub quota_limit: Option<&'static str>,
    /// For `settlement_warning_unsaved`, the settlement bucket whose record slot the Dispatch
    /// refused: the host shows that bucket's warning if it has yet to.
    pub settlement_bucket: Option<u16>,
    /// For `settlement_warning_unsaved`, what this call did to the bucket's warning in the
    /// store.
    pub settlement_warning: Option<SettlementWarningOutcome>,
    /// The ID of a Dispatch batch kept for this call, which the wallet sends again by itself.
    pub kept_batch: Option<[u8; 16]>,
    /// The Dispatch rule that held this call or a batch ahead of it.
    pub dispatch_refusal: Option<DispatchRefusal>,
    /// The payment refusal behind the failure, with its evidence.
    pub refusal: Option<PaymentRefusal>,
}

/// The fields a host may log; the refusals show only their codes.
impl std::fmt::Debug for WalletFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalletFailure")
            .field("code", &self.code)
            .field("service_code", &self.service_code)
            .field("retry_after_ms", &self.retry_after_ms)
            .field("quota_limit", &self.quota_limit)
            .field("settlement_bucket", &self.settlement_bucket)
            .field("settlement_warning", &self.settlement_warning)
            .field("kept_batch", &self.kept_batch.is_some())
            .field("dispatch_refusal", &self.dispatch_refusal)
            .field("refusal", &self.refusal)
            .finish()
    }
}

/// A store failure. `Unknown` means a write or an acquisition may have applied; every other one
/// applied nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StorageError {
    /// Another owner holds a namespace.
    #[error("the namespace is busy")]
    InUse,
    /// The writer no longer owns its namespace.
    #[error("the writer no longer owns the namespace")]
    NotOwner,
    /// The call may be retried.
    #[error("storage is unavailable")]
    Unavailable,
    /// The write may have applied: read the state again before going on.
    #[error("the storage outcome is unknown")]
    Unknown,
    /// The store is out of space.
    #[error("storage is full")]
    Full,
    /// A stored value failed its own checks.
    #[error("stored data is corrupt")]
    Corrupt,
    /// A write over the store's working sizes, refused before the store saw it.
    #[error("the batch exceeds the size limit")]
    TooLarge {
        /// The size in bytes of the value or the batch.
        size: u64,
        /// The cap.
        cap: u64,
    },
    /// Any other failure.
    #[error("other storage failure")]
    Other,
}

/// What became of a settlement bucket's warning when the wallet couldn't save or check it
/// (`settlement_warning_unsaved`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettlementWarningOutcome {
    /// This call wrote no warning.
    Failed,
    /// The store can't tell the outcome of this call's lookup or write of the warning: it may
    /// be saved, by this call or an earlier one.
    OutcomeUnknown,
}

impl SettlementWarningOutcome {
    /// The outcome of the warning's store write that failed with `storage`.
    fn of(storage: &PaykitError) -> Self {
        match storage {
            PaykitError::Client(error)
                if matches!(error.unkept(), AppError::Store(StoreError::Unknown)) =>
            {
                Self::OutcomeUnknown
            }
            _ => Self::Failed,
        }
    }
}

/// The exact payment refusal of the SDK, with the evidence the user confirms.
#[derive(Clone)]
pub struct PaymentRefusal(Refusal);

impl PaymentRefusal {
    /// The SDK's refusal, for its evidence. Its text can quote what the Dispatch or the network
    /// said: show [`PaymentRefusal::reason`] instead.
    pub fn sdk(&self) -> &Refusal {
        &self.0
    }

    /// What was refused, as a stable snake_case name: the code of the failure it comes as.
    pub fn code(&self) -> &'static str {
        refusal_case(&self.0).1
    }

    /// A fixed description for display: the refusal's code and what its case means.
    pub fn reason(&self) -> String {
        let (category, code) = refusal_case(&self.0);
        format!("{code}: {}", category.meaning())
    }

    /// For a failed attempt, the refusal that failed it.
    pub fn attempted_failure(&self) -> Option<Self> {
        match &self.0 {
            Refusal::AttemptFailed(cause) => Some(Self((**cause).clone())),
            _ => None,
        }
    }
}

impl From<Refusal> for PaymentRefusal {
    fn from(refusal: Refusal) -> Self {
        Self(refusal)
    }
}

/// Only the code: the SDK's refusal text can quote what the Dispatch or the network said.
impl std::fmt::Debug for PaymentRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PaymentRefusal").field(&self.code()).finish()
    }
}

/// The Dispatch rule that held the operation, including an earlier batch waiting for an answer.
#[derive(Clone)]
pub struct DispatchRefusal(AppRefusal);

impl DispatchRefusal {
    fn of(error: &AppError) -> Option<Self> {
        match error {
            AppError::Refused(rule) => Some(Self(rule.clone())),
            AppError::Kept { error, .. } => Self::of(error),
            // The earlier batch blocks this write even if its resend failed in transport.
            AppError::Ahead { ahead, .. } => Some(Self(AppRefusal::KeptBatchesAhead(*ahead))),
            _ => None,
        }
    }

    /// The Dispatch client's refusal, for its evidence. Its text can carry what a counterparty
    /// or the service gave: never show it.
    pub fn client(&self) -> &AppRefusal {
        &self.0
    }
}

/// No text: the client's refusal can carry what a counterparty or the service gave.
impl std::fmt::Debug for DispatchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchRefusal").finish_non_exhaustive()
    }
}

/// The action a failure calls for: the `WalletError` case it comes as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Category {
    NeedsUser,
    RetryLater,
    OutcomeUnknown,
    NotSent,
    Permanent,
    Recovery,
}

impl Category {
    /// What the case tells the host, in fixed words.
    fn meaning(self) -> &'static str {
        match self {
            Self::NeedsUser => "the user must see this and decide",
            Self::RetryLater => "a later call can succeed",
            Self::OutcomeUnknown => "the call may have taken effect",
            Self::NotSent => "no payment or message went out",
            Self::Permanent => "the answer is final",
            Self::Recovery => "the wallet stopped for a recovery",
        }
    }
}

fn failure(category: Category, code: impl Into<String>) -> (Category, WalletFailure) {
    (
        category,
        WalletFailure {
            code: code.into(),
            context: String::new(),
            service_code: None,
            retry_after_ms: None,
            quota_limit: None,
            settlement_bucket: None,
            settlement_warning: None,
            kept_batch: None,
            dispatch_refusal: None,
            refusal: None,
        },
    )
}

fn into_error((category, mut failure): (Category, WalletFailure)) -> WalletError {
    // Set last, from the final code and case alone.
    failure.context = format!("{}: {}", failure.code, category.meaning());
    let failure = Box::new(failure);
    match category {
        Category::NeedsUser => WalletError::NeedsUser { failure },
        Category::RetryLater => WalletError::RetryLater { failure },
        Category::OutcomeUnknown => WalletError::OutcomeUnknown { failure },
        Category::NotSent => WalletError::NotSent { failure },
        Category::Permanent => WalletError::Permanent { failure },
        Category::Recovery => WalletError::Recovery { failure },
    }
}

impl From<StoreError> for WalletError {
    fn from(error: StoreError) -> Self {
        let failure = match error {
            StoreError::InUse => StorageError::InUse,
            StoreError::NotOwner => StorageError::NotOwner,
            StoreError::Unavailable => StorageError::Unavailable,
            StoreError::Unknown => StorageError::Unknown,
            StoreError::Full => StorageError::Full,
            StoreError::Corrupt => StorageError::Corrupt,
            StoreError::TooLarge { size, cap } => StorageError::TooLarge { size, cap },
            _ => StorageError::Other,
        };
        Self::Storage { failure }
    }
}

impl From<AppError> for WalletError {
    fn from(error: AppError) -> Self {
        PaykitError::Client(error).into()
    }
}

impl From<PaykitError> for WalletError {
    fn from(error: PaykitError) -> Self {
        use Category::*;
        let categorized = match &error {
            PaykitError::Refused(refusal) => {
                let (category, code) = refusal_case(refusal);
                let (category, mut failure) = failure(category, code);
                failure.refusal = Some(PaymentRefusal(refusal.clone()));
                (category, failure)
            }
            // A store failure keeps its own case only bare: after a batch was kept it may have
            // applied.
            PaykitError::Client(AppError::Store(error)) => return error.clone().into(),
            PaykitError::Client(AppError::Protocol(failure)) => {
                return failure.error().clone().into()
            }
            PaykitError::Client(error) => match error.unkept() {
                AppError::Refused(AppRefusal::NotJoined) => return Self::NotJoined,
                _ => client_failure(error),
            },
            // The edit is saved and published once what stopped its signing clears, so "not
            // sent" and "final" are untrue: a recovery and an unknown outcome stay what they
            // are, a wait stays one, and anything else needs the user or another own app.
            PaykitError::PublicEndpointChangePending(error) => {
                let (category, mut failure) = client_failure(error);
                failure.code = "public_endpoint_change_pending".into();
                let category = match category {
                    Recovery => Recovery,
                    OutcomeUnknown => OutcomeUnknown,
                    // The client's refusal for now of its own record may last until someone
                    // acts.
                    RetryLater if matches!(error, AppError::Refused(AppRefusal::NotNow(_))) => {
                        NeedsUser
                    }
                    RetryLater => RetryLater,
                    NeedsUser | NotSent | Permanent => NeedsUser,
                };
                (category, failure)
            }
            // The request may be recorded and may still go out: the host looks for it first.
            PaykitError::MaybeSent(_) => failure(OutcomeUnknown, "maybe_sent"),
            PaykitError::Rail(error) => match error {
                paykit_sdk::RailError::Unavailable(_) => failure(RetryLater, "method_unknown"),
                paykit_sdk::RailError::Refused(_) => failure(NotSent, "method_not_submitted"),
                paykit_sdk::RailError::InvalidSelection(_) => {
                    failure(Permanent, "method_invalid_selection")
                }
                _ => failure(OutcomeUnknown, "method_unclassified"),
            },
            // A value the caller gave, against data from the network or the store.
            PaykitError::Lib(paykit_lib::Error::Validation(_)) => failure(NotSent, "invalid_input"),
            PaykitError::Lib(_) => failure(Permanent, "invalid_protocol_data"),
            // Nothing applied: read the current state, decide again, then redo.
            PaykitError::Conflict(_) => failure(NotSent, "conflict"),
            PaykitError::Homeserver(_) => failure(RetryLater, "homeserver"),
            // The Dispatch refused a new settlement bucket for lack of a record slot, and its
            // warning couldn't be saved or checked. Nothing was credited and no batch is kept.
            PaykitError::SettlementNoticeUnavailable {
                bucket,
                submission,
                storage,
            } => {
                let (_, mut failure) = client_failure(submission);
                failure.code = "settlement_warning_unsaved".into();
                failure.settlement_bucket = Some(*bucket);
                failure.settlement_warning = Some(SettlementWarningOutcome::of(storage));
                (NeedsUser, failure)
            }
            _ => failure(OutcomeUnknown, "unclassified"),
        };
        into_error(categorized)
    }
}

#[cfg(test)]
mod tests;
