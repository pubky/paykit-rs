use paykit_sdk::{PaykitError, Refusal};
use pubky_dispatch_client::{
    app::{AppError, PushRelayError, Refusal as AppRefusal},
    error::StoreError,
};
use std::sync::Arc;

/// A failure returned to the host without losing the original refusal or storage outcome.
#[derive(Debug, Clone, thiserror::Error, uniffi::Error)]
pub enum WalletError {
    /// An input supplied by the host failed validation.
    #[error("invalid {field}")]
    InvalidInput {
        /// Name of the invalid field, without its contents.
        field: String,
    },
    /// The SDK has no installed wallet under this App ID.
    #[error("no wallet with this app id")]
    NotJoined,
    /// This enrollment reference has no pending request for the operation.
    #[error("the enrollment is absent or already complete")]
    EnrollmentUnavailable,
    /// The reference already belongs to another authentication request or approval.
    #[error("the enrollment is bound to another approval or authentication request")]
    EnrollmentConflict,
    /// This installation holds no signer records for an identity that already has a Dispatch
    /// account, another installation finished the identity's first enrollment before this one,
    /// or its records are behind a newer version it signed itself or no longer read or verify.
    /// A wallet that holds the identity key calls `WalletHost::restore_own_signer` by itself,
    /// whose docs say what confirms it, and then makes the call again (Dispatch spec 12.8).
    #[error("restore the signer before this call")]
    SignerRestoreRequired,
    /// This device isn't the identity's signer (Dispatch spec 4.3). From an approval of the
    /// wallet's own enrollment or a signer restore, another installation signs, which can be
    /// another app or device: `identity.json` names it only by a random number. Show it as a
    /// status, from which the user may start `WalletHost::take_over_signing`; a wallet never
    /// calls that by itself. From `WalletHost::start_account_again` with a saved signer ID it
    /// means the same, and the user starts the account again there instead.
    /// `WalletHost::review_app`, `apps`, `revoke_app` and `resume_app_approvals`, and
    /// `ReviewedApp::approve`, also answer it where this installation holds no signer records for
    /// the identity.
    #[error("this device is not the identity's signer")]
    NotSigner,
    /// A newer version of the signer, in this app or another one, wrote this device's signer
    /// records or what the call would build on, and this version would drop what it doesn't
    /// read (Dispatch spec 12.8). Tell the user to update the app; the updated one makes the
    /// same call. Nothing it wrote was changed, but for `WalletHost::revoke_app`: the Dispatch
    /// may have stopped serving the app already, and `WalletHost::apps` shows whether it has.
    #[error("a newer version of the signer wrote this: update the app")]
    UpdateRequired,
    /// The approval failed verification against the chosen identity and authentication request,
    /// or the identity's signer refuses the app's request or this step. The causes aren't told
    /// apart: `ReviewedApp::approve` lists those of an approval. A selling label another app
    /// holds isn't among them: that is `Permanent` with the code `label_taken`.
    #[error("approval verification failed")]
    ApprovalRefused,
    /// The native secure random generator could not produce the required key material.
    #[error("secure randomness unavailable")]
    RandomUnavailable,
    /// The protected store failed or another writer owns it.
    #[error("storage: {failure}")]
    Storage {
        /// The original storage failure, including an unknown commit outcome.
        failure: crate::StorageError,
    },
    /// The wallet handle was shut down.
    #[error("the wallet is closed")]
    Closed,
    /// A wallet call was made on the thread of a synchronous host callback, which the call
    /// would have waited for. A call from another thread the callback waits on can't be told
    /// apart from any other call: it waits for the callback, and the wallet hangs.
    #[error("a wallet call from inside a host callback")]
    Reentrant,
    /// The payment method can't look up a payment by its attempt ID, so a payment the wallet
    /// stopped waiting for could never be settled: paying is refused. Every other call works.
    #[error("the payment method can't look up a payment by its attempt ID")]
    PaymentMethodWithoutLookup,
    /// The bindings could not start the threads they run wallet work on.
    #[error("the wallet runtime is unavailable")]
    RuntimeUnavailable,
    /// The user must see this and decide. A held, blocked, may-be-paid, transfer or rate
    /// refusal is confirmed by passing the same `failure.refusal` back in
    /// `PaymentOptions.confirmed_refusals`, and an `attempt_failed` one by passing its
    /// `attempted_failure()`; every other code names the call or option that answers it (the
    /// host guide's "Wallet errors" table).
    #[error("needs the user: {}", failure.code)]
    NeedsUser {
        /// What failed and the refusal to show.
        failure: Arc<WalletFailure>,
    },
    /// Nothing is wrong that waiting won't fix: the network, the service, or a call that can't
    /// run now. Try again later, after `failure.retry_after_ms` when it is set.
    #[error("retry later: {}", failure.code)]
    RetryLater {
        /// What failed.
        failure: Arc<WalletFailure>,
    },
    /// The call may have taken effect. Reconcile before trying again; `failure.kept_batch`
    /// names a Dispatch batch kept for this call.
    #[error("outcome unknown: {}", failure.code)]
    OutcomeUnknown {
        /// What failed.
        failure: Arc<WalletFailure>,
    },
    /// No payment was made and no message went out: the call is safe to make again once its
    /// cause is fixed. An attempt's own writes may have happened: an `attempt_failed` stores
    /// its attempt, closed as failed, and may mark a single-use endpoint used, which a retry
    /// then leaves out.
    #[error("not sent: {}", failure.code)]
    NotSent {
        /// What failed.
        failure: Arc<WalletFailure>,
    },
    /// The answer is final: the request was rejected, cancelled or already paid, or the
    /// refusal is one the bindings don't recognize (`unknown`). Trying again gives the same
    /// answer, and none of these is confirmed.
    #[error("permanent: {}", failure.code)]
    Permanent {
        /// What failed.
        failure: Arc<WalletFailure>,
    },
    /// The wallet as a whole stopped for a recovery: an alarm, a recovery notice, a
    /// certificate Paykit refused, or its authority. Show it and follow the recovery steps.
    /// A hold on one record is `NeedsUser`, never this.
    #[error("recovery: {}", failure.code)]
    Recovery {
        /// What failed.
        failure: Arc<WalletFailure>,
    },
}

/// What failed, for a host that branches on `code` and shows or reports the rest. Codes are
/// stable snake_case names, fixed with the first packaged release to a host.
#[derive(Clone, uniffi::Object)]
pub struct WalletFailure {
    pub(crate) code: String,
    pub(crate) context: String,
    pub(crate) service_code: Option<String>,
    pub(crate) retry_after_ms: Option<u64>,
    pub(crate) quota_limit: Option<String>,
    pub(crate) settlement_bucket: Option<u16>,
    pub(crate) settlement_warning: Option<SettlementWarningOutcome>,
    pub(crate) kept_batch: Option<Vec<u8>>,
    pub(crate) dispatch_refusal: Option<Arc<crate::DispatchRefusal>>,
    pub(crate) taken_label: Option<TakenLabel>,
    pub(crate) refusal: Option<Arc<PaymentRefusal>>,
}

/// A selling label another current app of the identity holds, so the signer gives it to no
/// other app (Paykit spec 3.1; Dispatch spec 3.3).
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct TakenLabel {
    /// The label.
    pub label: String,
    /// The 16-byte App ID of the app that holds it, as in `AppSummaryView::app_id`.
    pub app_id: Vec<u8>,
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
            .field("taken_label", &self.taken_label.is_some())
            .field("refusal", &self.refusal)
            .finish()
    }
}

#[uniffi::export]
impl WalletFailure {
    /// What failed, as a stable machine-readable name.
    pub fn code(&self) -> String {
        self.code.clone()
    }
    /// A fixed explanation for logs and support: the code and what its case means, never
    /// text the service, the network, the payment method, the store or a document gave.
    pub fn context(&self) -> String {
        self.context.clone()
    }
    /// The Dispatch service's error code, when it answered with one, also one this version
    /// doesn't know (Dispatch wire 7.6): for logs and support, never a case to branch on.
    pub fn service_code(&self) -> Option<String> {
        self.service_code.clone()
    }
    /// When to try again, in milliseconds, when the service said.
    pub fn retry_after_ms(&self) -> Option<u64> {
        self.retry_after_ms
    }
    /// The budget a full quota names (`quota_exceeded`'s `current.limit`, Dispatch wire 9.3),
    /// such as `storage` or `kept_peers`, so the host can say which one to clear; `None` for a
    /// name these bindings don't know.
    pub fn quota_limit(&self) -> Option<String> {
        self.quota_limit.clone()
    }
    /// For `settlement_warning_unsaved`, the settlement bucket whose record slot the Dispatch
    /// refused: the host shows that bucket's warning if it has yet to.
    pub fn settlement_bucket(&self) -> Option<u16> {
        self.settlement_bucket
    }
    /// For `settlement_warning_unsaved`, what this call did to the bucket's warning in the
    /// store: wrote none, or can't tell the outcome of its lookup or its write. `None` for
    /// every other code.
    pub fn settlement_warning_outcome(&self) -> Option<SettlementWarningOutcome> {
        self.settlement_warning
    }
    /// A Dispatch batch kept for this call, which the wallet sends again by itself.
    pub fn kept_batch(&self) -> Option<Vec<u8>> {
        self.kept_batch.clone()
    }
    /// The Dispatch rule that held this call or a batch ahead of it.
    pub fn dispatch_refusal(&self) -> Option<Arc<crate::DispatchRefusal>> {
        self.dispatch_refusal.clone()
    }
    /// For `label_taken`, the label and the app that holds it; `None` for every other code.
    pub fn taken_label(&self) -> Option<TakenLabel> {
        self.taken_label.clone()
    }
    /// The payment refusal behind the failure, with its evidence.
    pub fn refusal(&self) -> Option<Arc<PaymentRefusal>> {
        self.refusal.clone()
    }
}

impl WalletError {
    pub(crate) fn invalid(s: &str) -> Self {
        Self::InvalidInput { field: s.into() }
    }

    /// Whether the failure says that this app was removed, or that the Dispatch or its client
    /// no longer takes it, as after a removal, but also for other reasons (Dispatch wire 7.2).
    pub(crate) fn refuses_app(&self) -> bool {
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

    /// Whether the failure is an unfinished start of the identity's account
    /// ([`ACCOUNT_START_UNFINISHED`]).
    pub(crate) fn is_unfinished_start(&self) -> bool {
        self.failure()
            .is_some_and(|failure| failure.code == ACCOUNT_START_UNFINISHED.1)
    }

    /// The answer of a call the host ended while it only read.
    pub(crate) fn wait_ended() -> Self {
        PaykitError::from(Refusal::NotNow(paykit_sdk::NotNowReason::WaitEnded)).into()
    }

    pub(crate) fn is_wait_ended(&self) -> bool {
        self.failure()
            .is_some_and(|failure| failure.code == WAIT_ENDED)
    }

    /// Whether the failure is a request without an answer, or the end of the wait for one.
    pub(crate) fn is_no_answer(&self) -> bool {
        let codes = [WAIT_ENDED, NO_ANSWER.1, DISPATCH_UNAVAILABLE];
        self.failure()
            .is_some_and(|failure| codes.contains(&failure.code.as_str()))
    }

    /// Whether the failure is that the identity's signer removed this app.
    pub(crate) fn is_app_removed(&self) -> bool {
        self.failure()
            .is_some_and(|failure| failure.code == "app_removed")
    }

    /// This error of a step before the call wrote, sent or kept anything, such as a read: one that
    /// leaves open what that step's own request did comes as `NotSent`, since the call did nothing.
    pub(crate) fn before_the_call_wrote(self) -> Self {
        match self {
            Self::OutcomeUnknown { failure } if failure.kept_batch.is_none() => {
                into_error((Category::NotSent, WalletFailure::clone(&failure)))
            }
            other => other,
        }
    }

    /// The failure of the six cases; `None` for the enrollment, restore and store answers.
    pub(crate) fn failure(&self) -> Option<&Arc<WalletFailure>> {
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
}

/// The Dispatch client's chain proof failing: handled as a rollback alarm.
const CHAIN: (Category, &str) = (Category::Recovery, "chain");
/// A write kept unsent behind earlier kept batches: the call's own batch is kept, so it may
/// still apply. Inside `AppError::Ahead` nothing of the call is, and it comes as `NotSent`.
const KEPT_BATCHES_AHEAD: (Category, &str) = (Category::OutcomeUnknown, "kept_batches_ahead");
/// A Dispatch client failure these bindings don't know.
const CLIENT_UNCLASSIFIED: (Category, &str) = (Category::OutcomeUnknown, "client_unclassified");
/// A payment method failure these bindings don't know.
const METHOD_UNCLASSIFIED: (Category, &str) = (Category::OutcomeUnknown, "method_unclassified");
/// A Paykit failure these bindings don't know.
const UNCLASSIFIED: (Category, &str) = (Category::OutcomeUnknown, "unclassified");

/// The codes whose failures no test can build: the mapping's own arms, so the host guide's
/// table is checked against them as they are.
#[cfg(test)]
pub(crate) const UNBUILT: [(Category, &str); 5] = [
    CHAIN,
    KEPT_BATCHES_AHEAD,
    CLIENT_UNCLASSIFIED,
    METHOD_UNCLASSIFIED,
    UNCLASSIFIED,
];

/// `rotate_push_key` with no push key at the current service, refused before anything is sent:
/// `register_push` comes first, if the user still wants alerts. It also finishes a
/// registration interrupted before it got one.
pub(crate) const PUSH_NOT_REGISTERED: (Category, &str) = (Category::NotSent, "push_not_registered");
/// The device's clock is off the Dispatch's, and an approval signs times: the user sets it.
pub(crate) const DEVICE_CLOCK_OFF: (Category, &str) = (Category::NeedsUser, "device_clock_off");
/// A start of the identity's account that this device's signer began and hasn't finished:
/// `WalletHost::start_account_again` finishes it (Dispatch spec 12.6).
pub(crate) const ACCOUNT_START_UNFINISHED: (Category, &str) =
    (Category::Recovery, "account_start_unfinished");
/// Another current app of the identity holds the selling label an app asks for (Paykit spec 3.1).
pub(crate) const LABEL_TAKEN: (Category, &str) = (Category::Permanent, "label_taken");
/// A backup older than what the installed wallet keeps of a provider loss.
pub(crate) const BACKUP_OUTDATED: (Category, &str) = (Category::NeedsUser, "backup_outdated");
/// A backup, or the installed state a restore in place builds on, that doesn't verify, doesn't
/// read or is of another version: nothing was written, and the user chooses another.
pub(crate) const BACKUP_UNUSABLE: (Category, &str) = (Category::NeedsUser, "backup_unusable");
/// A swap quote the wallet committed to before: one commit per quote.
pub(crate) const SWAP_QUOTE_USED: (Category, &str) = (Category::Permanent, "swap_quote_used");
/// A swap's record nobody funds on any more, such as one from before a provider loss. The call
/// funded nothing, but the swap may have been funded before.
pub(crate) const SWAP_NOT_FUNDABLE: (Category, &str) = (Category::NeedsUser, "swap_not_fundable");
/// A swap with no contract that the user resolved: the attempt that waits on it stays open.
pub(crate) const SWAP_RESOLVED: (Category, &str) = (Category::NeedsUser, "swap_resolved");
/// A swap's record this build can't read, such as one a newer app wrote.
pub(crate) const SWAP_RECORD_UNREADABLE: (Category, &str) =
    (Category::NeedsUser, "swap_record_unreadable");

/// No app of the provider offers the swap asked for over HTTPS: ask another provider.
pub(crate) const SWAP_NOT_OFFERED: (Category, &str) = (Category::Permanent, "swap_not_offered");
/// The provider couldn't be reached, or gave no answer to a quote request. Nothing was agreed.
pub(crate) const SWAP_QUOTE_UNANSWERED: (Category, &str) =
    (Category::RetryLater, "swap_quote_unanswered");
/// The provider's answer to a quote request fails a check: ask another provider.
pub(crate) const SWAP_QUOTE_INVALID: (Category, &str) = (Category::Permanent, "swap_quote_invalid");

/// The provider signed two bodies of one version of its `identity.json`, so nothing of it is acted
/// on until it publishes a newer version (Dispatch spec 4.3, 11): ask another provider.
pub(crate) const SWAP_PROVIDER_EQUIVOCATED: (Category, &str) =
    (Category::RetryLater, "swap_provider_equivocated");

/// The answers one call gives of its own ([`own_failure`], [`not_now_as`]), for the host guide's table.
#[cfg(test)]
pub(crate) const OF_ONE_CALL: [(Category, &str); 14] = [
    PUSH_NOT_REGISTERED,
    DEVICE_CLOCK_OFF,
    ACCOUNT_START_UNFINISHED,
    LABEL_TAKEN,
    BACKUP_OUTDATED,
    BACKUP_UNUSABLE,
    SWAP_QUOTE_USED,
    SWAP_NOT_FUNDABLE,
    SWAP_RESOLVED,
    SWAP_RECORD_UNREADABLE,
    SWAP_NOT_OFFERED,
    SWAP_QUOTE_UNANSWERED,
    SWAP_QUOTE_INVALID,
    SWAP_PROVIDER_EQUIVOCATED,
];

/// The action a failure calls for: the `WalletError` case it comes as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Category {
    NeedsUser,
    RetryLater,
    OutcomeUnknown,
    NotSent,
    Permanent,
    Recovery,
}

impl Category {
    /// What the case tells the host, in fixed words: a failure's `context` is built from its
    /// code and this alone, never from text the service, the network, the payment method, the
    /// store or a document gave.
    fn meaning(self) -> &'static str {
        match self {
            Category::NeedsUser => "the user must see this and decide",
            Category::RetryLater => "a later call can succeed",
            Category::OutcomeUnknown => "the call may have taken effect",
            Category::NotSent => "no payment or message went out",
            Category::Permanent => "the answer is final",
            Category::Recovery => "the wallet stopped for a recovery",
        }
    }

    /// The `WalletError` case this category comes as.
    #[cfg(test)]
    pub(crate) fn case(self) -> &'static str {
        match self {
            Category::NeedsUser => "NeedsUser",
            Category::RetryLater => "RetryLater",
            Category::OutcomeUnknown => "OutcomeUnknown",
            Category::NotSent => "NotSent",
            Category::Permanent => "Permanent",
            Category::Recovery => "Recovery",
        }
    }
}

fn failure(category: Category, code: &str) -> (Category, WalletFailure) {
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
            taken_label: None,
            refusal: None,
        },
    )
}

fn into_error((category, mut failure): (Category, WalletFailure)) -> WalletError {
    // Set last, from the final code and case alone.
    failure.context = format!("{}: {}", failure.code, category.meaning());
    let failure = Arc::new(failure);
    match category {
        Category::NeedsUser => WalletError::NeedsUser { failure },
        Category::RetryLater => WalletError::RetryLater { failure },
        Category::OutcomeUnknown => WalletError::OutcomeUnknown { failure },
        Category::NotSent => WalletError::NotSent { failure },
        Category::Permanent => WalletError::Permanent { failure },
        Category::Recovery => WalletError::Recovery { failure },
    }
}

/// A failure one call finds itself, with the case and the code it gives of its own.
pub(crate) fn own_failure((category, code): (Category, &str)) -> WalletError {
    into_error(failure(category, code))
}

/// The refusal of a selling label the app `app_id` holds.
pub(crate) fn label_taken(label: String, app_id: [u8; 16]) -> WalletError {
    let (category, mut failure) = failure(LABEL_TAKEN.0, LABEL_TAKEN.1);
    let app_id = app_id.into();
    failure.taken_label = Some(TakenLabel { label, app_id });
    into_error((category, failure))
}

/// `error` as the host gets it, with `own` for the Dispatch client's refusal for now
/// (`NotNow`): for a call where the client gives it for something no wait clears.
pub(crate) fn not_now_as(error: PaykitError, own: (Category, &str)) -> WalletError {
    match &error {
        PaykitError::Client(refused @ AppError::Refused(AppRefusal::NotNow(_))) => {
            client_failure_as(refused, own)
        }
        _ => error.into(),
    }
}

/// A restore's refusal of the backup it was given. The client refuses one for now only when the
/// installed wallet keeps later answers or a later list recovery of a provider loss, which no
/// wait changes; one that can't be used at all it calls invalid, before anything is written.
pub(crate) fn backup_refused(error: PaykitError) -> WalletError {
    match &error {
        PaykitError::Client(unusable @ AppError::InvalidData(_)) => {
            client_failure_as(unusable, BACKUP_UNUSABLE)
        }
        _ => not_now_as(error, BACKUP_OUTDATED),
    }
}

/// `error` with the case and the code a call gives of its own.
fn client_failure_as(error: &AppError, own: (Category, &str)) -> WalletError {
    let (_, mut failure) = client_failure(error);
    failure.code = own.1.into();
    into_error((own.0, failure))
}

/// The action and stable code of each payment refusal, the table of the host guide's
/// "Wallet errors" section. Every kind the bindings show has a case. `Unknown`, a refusal the
/// bindings don't recognize, is final: never retried and never confirmed.
pub(crate) fn refusal_category(kind: &crate::RefusalKind) -> (Category, &'static str) {
    use crate::RefusalKind as K;
    use Category::*;
    match kind {
        // Confirmed by passing the same refusal back (`PaymentOptions.confirmed_refusals`).
        K::HeldAfterRestore { .. } => (NeedsUser, "held_after_restore"),
        K::Blocked { .. } => (NeedsUser, "blocked"),
        K::MayBePaid { doubt: Some(_) } => (NeedsUser, "may_be_paid"),
        // No doubt to confirm: the user settles it with `reconcile` first.
        K::MayBePaid { doubt: None } => (NeedsUser, "may_be_paid_reconcile"),
        K::Transfer { .. } => (NeedsUser, "transfer"),
        K::PricedByRate { .. } => (NeedsUser, "priced_by_rate"),
        // Decided by the user through a call of its own.
        K::LossChanged { .. } => (NeedsUser, "loss_changed"),
        K::ListDeliveryUnknown { .. } => (NeedsUser, "list_delivery_unknown"),
        K::Divergent { .. } => (NeedsUser, "divergent"),
        K::MaybeCredited => (NeedsUser, "maybe_credited"),
        K::SettlementBucketFull { .. } => (NeedsUser, "settlement_bucket_full"),
        K::PeriodNotStarted => (NeedsUser, "period_not_started"),
        K::IdentityUnconfirmed => (NeedsUser, "identity_unconfirmed"),
        K::ScopeMissing { .. } => (NeedsUser, "scope_missing"),
        K::NotSubscribed => (NeedsUser, "not_subscribed"),
        // Confirmed with `confirm_allowance_executor` once the user has seen the Allowance.
        K::AllowanceConfirmationNeeded { .. } => (NeedsUser, "allowance_confirmation_needed"),
        // The user answers first, or is shown a hold on one record; every reason of this
        // refusal comes as `NeedsUser`.
        K::HeldForUser { reason } => (NeedsUser, held_for_user_code(reason)),
        // A wait: every reason of this refusal comes as `RetryLater`.
        K::NotNow { reason } => (RetryLater, not_now_code(reason)),
        // A recovery step of the wallet as a whole: every reason comes as `Recovery`.
        K::RecoveryNeeded { reason } => (Recovery, recovery_code(reason)),
        K::WaitingForList {
            device_clock_behind: false,
        } => (RetryLater, "waiting_for_list"),
        // The list expired only by the service's time: the device clock is behind it, and the
        // user is told so (Paykit spec 8.4), even if a newer list clears it later.
        K::WaitingForList {
            device_clock_behind: true,
        } => (NeedsUser, "waiting_for_list_clock_behind"),
        K::DispatchUnavailable => (RetryLater, DISPATCH_UNAVAILABLE),
        K::PaymentInProgress => (RetryLater, "payment_in_progress"),
        K::BeingHandledByOtherWallet => (RetryLater, "being_handled_by_other_wallet"),
        K::IdentityUnavailable => (RetryLater, "identity_unavailable"),
        K::AttemptedPeriodsFull => (RetryLater, "attempted_periods_full"),
        // Refused before anything was written.
        K::NoDestination => (NotSent, "no_destination"),
        K::UnsupportedEndpoint => (NotSent, "unsupported_endpoint"),
        K::EndpointReused { .. } => (NotSent, "endpoint_reused"),
        K::Destination => (NotSent, "destination"),
        K::Label => (NotSent, "label"),
        K::Recurring => (NotSent, "recurring"),
        K::Usage => (NotSent, "usage"),
        K::MessageTooLarge => (NotSent, "message_too_large"),
        // The answer wasn't recorded or sent: a cancellation or an end is what is left.
        K::AlreadyAccepted => (NotSent, "already_accepted"),
        // The attempt was written and then failed before money moved: it is closed. A
        // failure with its cause comes as the cause's case.
        K::AttemptFailed => (Permanent, "attempt_failed"),
        K::NoPrivateLists => (Permanent, "no_private_lists"),
        K::NotFound => (Permanent, "not_found"),
        K::Rejected => (Permanent, "rejected"),
        K::Cancelled => (Permanent, "cancelled"),
        K::AllowanceEnded => (Permanent, "allowance_ended"),
        K::AllowanceConflicted => (Permanent, "allowance_conflicted"),
        K::AlreadyPaid => (Permanent, "already_paid"),
        K::DeadlinePassed => (Permanent, "deadline_passed"),
        K::PaymentTimeOutside { .. } => (Permanent, "payment_time_outside"),
        K::Subscribed => (Permanent, "subscribed"),
        K::ManualOnly => (Permanent, "manual_only"),
        // Final for automatic paying; the user can still pay by hand.
        K::NotAutomatic => (Permanent, "not_automatic"),
        K::Unknown => (Permanent, "unknown"),
        K::NotCurrent => (Recovery, "not_current"),
        // The user connects again; no recovery step of this wallet brings it back.
        K::AppRemoved => (NeedsUser, "app_removed"),
        // One record is held, not the wallet: shown for that request, with nothing to retry.
        // It reads again or is written again, or, with its payment history lost to a delete,
        // holds that obligation for good; the refusal doesn't say which yet.
        K::RecordHeld => (NeedsUser, "record_held"),
    }
}

/// The code of a call the host ended ([`crate::NotNowKind::WaitEnded`]).
const WAIT_ENDED: &str = "wait_ended";

/// The code of a call for which the own Dispatch can't be read for now.
const DISPATCH_UNAVAILABLE: &str = "dispatch_unavailable";

/// The stable code of each wait.
fn not_now_code(reason: &crate::NotNowKind) -> &'static str {
    use crate::NotNowKind as R;
    match reason {
        R::RecordsUnlisted { .. } => "records_unlisted",
        R::RecordsNotListed => "records_not_listed",
        R::ScopeKeysAwaited => "scope_keys_awaited",
        R::ValueAwaitsKey => "value_awaits_key",
        R::FloorUnreadable => "floor_unreadable",
        R::EndpointChangeUntold => "endpoint_change_untold",
        R::RecordReadOwed => "record_read_owed",
        R::RecordRenewalRefused => "record_renewal_refused",
        R::FloorRaiseWaiting => "floor_raise_waiting",
        R::NoServiceTime => "no_service_time",
        R::ReadAgain => "read_again",
        R::EarlierWriteUnresolved => "earlier_write_unresolved",
        R::CallAgain => "call_again",
        R::WaitEnded => WAIT_ENDED,
        R::AllowanceLimit { .. } => "allowance_limit",
        R::Unknown => "not_now",
    }
}

/// The stable code of each answer the user gives first.
fn held_for_user_code(reason: &crate::HeldForUserKind) -> &'static str {
    use crate::HeldForUserKind as R;
    match reason {
        R::CounterpartyBlocked => "counterparty_blocked",
        R::HeldFromAutomatic => "held_from_automatic",
        R::ActivityBaseChanged => "activity_base_changed",
        R::CancellationOrderUnknown => "cancellation_order_unknown",
        R::PublicationConflict => "publication_conflict",
        R::RecordUnreadable => "record_unreadable",
        R::AllowanceNotResumedAfterRestore => "allowance_not_resumed_after_restore",
        R::AllowanceExecutionHeld => "allowance_execution_held",
        R::AttemptCheck => "attempt_check",
        R::ReloadRequired => "reload_required",
        R::DispatchClient => "dispatch_client_hold",
        R::Unresolved => "held_unresolved",
        R::PendingProposalsFull => "pending_proposals_full",
        R::AllowanceLedgerFull => "allowance_ledger_full",
        R::AnswerOutcomeUnknown => "answer_outcome_unknown",
        R::PublicEndpointChanged => "public_endpoint_changed",
        R::DestinationChanged => "destination_changed",
        R::Unknown => "held_for_user",
    }
}

/// The stable code of each recovery step.
fn recovery_code(reason: &crate::RecoveryNeededKind) -> &'static str {
    use crate::RecoveryNeededKind as R;
    match reason {
        R::PayerPassOwed => "payer_pass_owed",
        R::Unknown => "recovery_needed",
    }
}

/// The action a Dispatch service's error answer calls for, by the Retry column of Dispatch spec
/// 6.4. The code is `dispatch_` and the wire's error code (Dispatch wire 7.6). Every code carries
/// its retry rule on the wire, so a code these bindings don't name takes the case of its rule.
/// An error answer applied nothing: it is `RetryLater` only where the SDK's table counts the
/// same request a wait (`PaykitError::is_wait`, Paykit spec 7.2), and `NotSent` where the
/// app does something first.
fn service_category(code: pubky_dispatch_core::http::ErrorCode) -> (Category, String) {
    use pubky_dispatch_core::http::{ErrorCode as E, Retry as R};
    use Category::*;
    let category = match (code, code.retry()) {
        // The app's certificate or its place in the identity ended: stop and recover.
        (E::NotCurrent | E::CertExpired, _) | (_, R::HeldForNextGeneration) => Recovery,
        // The certificate lacks the permission: the user approves a wider one.
        (E::PermissionMissing, _) => NeedsUser,
        // Nothing applied: the recipient may admit the sender later, or a smaller request
        // fits. The `identity.json` delivered isn't the newest the service holds: the same
        // delivery is refused again, and one after a `receive` reads the current one.
        (E::NotAdmitted | E::TooLarge | E::StaleIdentity, _) => NotSent,
        (_, R::No) => Permanent,
        // The same request passes later as it is: once time passes, with a new timestamp, or
        // after a fresh read of the state it was computed from.
        (_, R::Yes | R::AfterRetryAfter | R::WithNewTimestamp | R::AfterReread) => RetryLater,
        // The app does something first: fetch a key bundle, sign or seal again, deliver or
        // read the newest `identity.json`, go to another service, or wait for a limit to
        // free. Nothing applied.
        (
            _,
            R::AfterKeyBundle
            | R::AfterResigning
            | R::AfterResealing
            | R::AfterDeliveringIdentity
            | R::AtNextService
            | R::WhenLimitFrees,
        ) => NotSent,
    };
    (category, format!("dispatch_{}", code.as_str()))
}

/// A limit name of Dispatch wire 9.3, as the bindings' own text: a name the answer gives that
/// isn't one of them is never passed on, since the answer's text is the service's.
fn known_quota_limit(limit: &str) -> Option<&'static str> {
    [
        "inbox",
        "sender_share",
        "storage",
        "record_keys",
        "claims",
        "claim_share",
        "attempts",
        "open_attempts",
        "kept_peers",
        "reply_peers",
        "deny",
        "invite_codes",
        "connect_requests",
    ]
    .into_iter()
    .find(|known| *known == limit)
}

/// The action a full quota calls for, by the limit the answer names and what frees it
/// (Dispatch wire 9.3).
fn quota_category(limit: Option<&str>) -> (Category, String) {
    use Category::*;
    let (category, code) = match limit {
        // Frees as the recipient's apps read their feed, or as the service deletes old claims;
        // no later call by itself frees it, and nothing applied.
        Some("inbox" | "sender_share" | "claims" | "claim_share") => {
            (NotSent, "dispatch_quota_wait")
        }
        // Frees as this app's open attempts resolve, some only by the user's answer.
        Some("open_attempts") => (NeedsUser, "dispatch_quota_open_attempts"),
        // Frees only after the user removes something, through another app or the signer.
        Some(
            "storage" | "record_keys" | "kept_peers" | "reply_peers" | "deny" | "invite_codes",
        ) => (NeedsUser, "dispatch_quota_full"),
        // Nothing applied; the recipient may answer its pending requests, or never.
        Some("connect_requests") => (NotSent, "dispatch_quota_connect_requests"),
        // Final for this obligation: no more attempts fit its claim.
        Some("attempts") => (Permanent, "dispatch_quota_final"),
        // A limit these bindings don't know: shown, never retried by itself, since what frees
        // a limit differs by limit and only the user can be told which.
        _ => (NeedsUser, "dispatch_quota_exceeded"),
    };
    (category, code.into())
}

/// The action and stable code of a failure of the Dispatch client's base client.
fn dispatch_client_category(e: &pubky_dispatch_client::error::ClientError) -> (Category, String) {
    use pubky_dispatch_client::error::ClientError as C;
    use Category::*;
    let (category, code) = match e {
        C::Dispatch {
            code: pubky_dispatch_core::http::ErrorCode::QuotaExceeded,
            current,
            ..
        } => return quota_category(current.get("limit").and_then(|limit| limit.as_str())),
        C::Dispatch { code, .. } => return service_category(*code),
        // A verified refusal with a code the pinned client doesn't know, read by its status
        // (Dispatch wire 7.6). One that asks for a later try is a wait in the SDK's table too
        // (`PaykitError::is_wait`). Any other is final for nothing: the request went out, so it
        // is never `NotSent`, which says that nothing was paid.
        C::UnknownCode { .. } if e.retry().is_some() => (RetryLater, "dispatch_unknown_wait"),
        C::UnknownCode { .. } => (OutcomeUnknown, "dispatch_unknown_refusal"),
        C::OwnRecoveryRequired { .. } => (Recovery, "own_recovery_required"),
        // Signed by the service and not verifying: evidence handled as a rollback.
        C::Chain(_) => CHAIN,
        // A display read is owed first, and nothing was sent.
        C::DisplayReadPending => (NotSent, "display_read_pending"),
        C::Transport(transport) => transport_category(transport),
        // No answer of the service: the request went out and may have taken effect.
        C::BadServiceSignature { .. } => SENT_UNVERIFIED,
        // A public read outside its window: a read, so calling again is safe.
        C::StaleAnswer { .. } => (RetryLater, "stale_answer"),
        C::BodyUnread { code, .. } => body_unread_category(*code),
        // The call's own answer, verified, doesn't read: the request went out.
        C::InvalidResponse(_) => (OutcomeUnknown, "invalid_response"),
        C::BodyOverCap { .. } => (NotSent, "body_over_cap"),
        C::Unpinned => (NotSent, "unpinned"),
        C::Usage(_) => (NotSent, "client_usage"),
        // A document of an answer to this call that fails a check of the core: the request
        // went out and may have taken effect.
        C::Core(_) => (OutcomeUnknown, "invalid_data"),
        _ => CLIENT_UNCLASSIFIED,
    };
    (category, code.into())
}

// A failure that comes after the request left the device is `RetryLater` only where calling
// again is safe whatever the first request did. Some requests the Dispatch client sends
// outside a kept batch are safe to repeat only while the first is outstanding: an inbox
// append the service no longer holds is appended again, and a late connect request can
// reopen a declined one (Dispatch wire 7.4.3, 7.4.7). A failure doesn't name the request it
// came from, so each such failure is `OutcomeUnknown`, bare as well as behind a kept batch.

/// An answer whose response signature doesn't verify, or whose signed headers don't read:
/// nothing of it was used, its status included, which proves nothing (Dispatch wire 7.1,
/// "Response signature"). The request went out and may have taken effect.
const SENT_UNVERIFIED: (Category, &str) = (Category::OutcomeUnknown, "bad_service_signature");

/// No answer came to a request that may have gone out.
pub(crate) const NO_ANSWER: (Category, &str) = (Category::OutcomeUnknown, "transport_no_answer");

/// The action and stable code of a failure of the host's transport: one that sent nothing
/// keeps its cause's code, and one once the request may have gone out is `OutcomeUnknown`.
fn transport_category(
    error: &pubky_dispatch_client::error::TransportError,
) -> (Category, &'static str) {
    use pubky_dispatch_client::error::TransportError as T;
    use Category::*;
    match error {
        // No connection could be made: nothing was sent, so calling again is safe.
        T::Connect(_) => (RetryLater, "transport"),
        // The transport has no first-handoff facility: it gives this every time.
        T::FirstSendUnavailable => (NotSent, "transport_first_send_unavailable"),
        // A guarded first send passed its deadline and was never released.
        T::FirstSendExpired => (NotSent, "transport_first_send_expired"),
        // The transport may not connect to the service's origin: nothing was sent.
        T::Refused(_) => (NotSent, "transport_refused"),
        // The transport couldn't build the request.
        T::InvalidRequest(_) => (NotSent, "transport_invalid_request"),
        // The call took longer than its timeout, made room for another, or failed otherwise,
        // once the request may have gone out.
        T::Timeout | T::GaveWay | T::Other(_) => NO_ANSWER,
        // The request went out and its answer was larger than the transport takes.
        T::TooLarge(_) => (OutcomeUnknown, "transport_answer_too_large"),
        T::UnreadableSignedHeader { .. } => SENT_UNVERIFIED,
        // A cause these bindings don't know: the request may have gone out.
        _ => CLIENT_UNCLASSIFIED,
    }
}

/// An error answer the service gave before it read the request's body: it binds the request
/// without its body, so it is final for nothing, and the call failed as when no answer comes
/// (Dispatch wire 7.1). The client gives it for these three codes only.
fn body_unread_category(code: pubky_dispatch_core::http::ErrorCode) -> (Category, &'static str) {
    use pubky_dispatch_core::http::ErrorCode as E;
    match code {
        E::TooLarge | E::RateLimited | E::NotFound => (Category::OutcomeUnknown, "body_unread"),
        // A code the client doesn't give here, so unknown to these bindings.
        _ => CLIENT_UNCLASSIFIED,
    }
}

/// The action and stable code of a rule of the Dispatch client's app layer that refused a call.
fn app_refusal_category(refusal: &AppRefusal) -> (Category, &'static str) {
    use Category::*;
    match refusal {
        AppRefusal::Stopped => (Recovery, "stopped"),
        AppRefusal::Left => (Recovery, "left"),
        AppRefusal::Gone => (Recovery, "gone"),
        AppRefusal::Paused => (Recovery, "paused"),
        AppRefusal::RecoveryRequired { .. } => (Recovery, "recovery_required"),
        AppRefusal::Certificate { .. } => (Recovery, "certificate_refused"),
        AppRefusal::Approval(_) => (Permanent, "approval_refused"),
        AppRefusal::BackupNamingKey => (Recovery, "backup_naming_key"),
        // A read or an answer still owed: it clears with no one acting. What doesn't is told
        // apart where it is known: an attempt this app may not make comes as `HeldForUser`,
        // and the answers of `OF_ONE_CALL` from their own calls.
        AppRefusal::NotNow(_) => (RetryLater, "client_not_now"),
        AppRefusal::KeptBatchesAhead(_) => KEPT_BATCHES_AHEAD,
        AppRefusal::Usage(_) => (NotSent, "client_usage"),
        AppRefusal::CarriedTooLarge { .. } => (NotSent, "carried_too_large"),
        AppRefusal::DutiesTooLarge { .. } => (NotSent, "duties_too_large"),
        // The user unblocks enough peers to make room, then the recovery is followed again.
        AppRefusal::DenyListFull { .. } => (NeedsUser, "deny_list_full"),
        AppRefusal::WontDeliver(_) => (Permanent, "wont_deliver"),
        _ => CLIENT_UNCLASSIFIED,
    }
}

/// The longest wait a push relay's `retry_after` asks for that the bindings pass on: one
/// hour. The relay is the vendor's, a party trusted less than the wallet's Dispatch
/// service, whose wait passes uncapped: a host that waited a huge one from the relay before
/// `register_push` would stop getting pushes, with nothing telling the user.
const PUSH_RELAY_RETRY_AFTER_MAX_MS: u64 = 3_600_000;

/// The action, code and Dispatch details of a failure of the Dispatch client.
fn client_failure(e: &AppError) -> (Category, WalletFailure) {
    use pubky_dispatch_client::error::ClientError;
    use Category::*;
    let (mut category, mut failure) = match e.unkept() {
        // Retired before its first handoff, nothing of it applied: the same call passes later.
        AppError::ExpiredUnsent => failure(RetryLater, "expired_unsent"),
        // Reached only behind a kept batch: the commit failed after the batch was kept.
        AppError::Store(_) => failure(OutcomeUnknown, "store_after_kept"),
        AppError::Protocol(_) => failure(OutcomeUnknown, "protocol_store"),
        AppError::Transport(transport) => {
            let (category, code) = transport_category(transport);
            failure(category, code)
        }
        AppError::NotAnsweringAsAccount { .. } => failure(RetryLater, "account_not_answering"),
        // Data that doesn't verify, from the store or from an answer to this call, which may
        // have taken effect: these bindings can't tell which.
        AppError::InvalidData(_) => failure(OutcomeUnknown, "invalid_data"),
        AppError::Alarm(_) => failure(Recovery, "alarm"),
        AppError::Refused(refusal) => {
            let (category, code) = app_refusal_category(refusal);
            failure(category, code)
        }
        AppError::Dispatch(dispatch) => {
            let (category, code) = dispatch_client_category(dispatch);
            let (category, mut failure) = failure(category, &code);
            match dispatch {
                // A refusal whose code the client doesn't know asks for no later try (Dispatch
                // wire 7.6).
                ClientError::UnknownCode { .. } if dispatch.retry().is_none() => {}
                ClientError::Dispatch { retry_after, .. }
                | ClientError::UnknownCode { retry_after, .. }
                | ClientError::BodyUnread { retry_after, .. } => {
                    failure.retry_after_ms = retry_after.map(|s| s.saturating_mul(1000));
                }
                _ => {}
            }
            if let ClientError::Dispatch {
                code: pubky_dispatch_core::http::ErrorCode::QuotaExceeded,
                current,
                ..
            } = dispatch
            {
                failure.quota_limit = current
                    .get("limit")
                    .and_then(|limit| limit.as_str())
                    .and_then(known_quota_limit)
                    .map(Into::into);
            }
            (category, failure)
        }
        // The relay's `429 quota_exceeded`: the push key holds all the handles the relay keeps,
        // and registering again at the same relay URL keeps the key, so only a rotation helps.
        AppError::PushRelay(PushRelayError::Refused {
            status: Some(429), ..
        }) => failure(NeedsUser, "push_relay_quota_exceeded"),
        // A lasting refusal after the service start applied, which may have replaced the
        // registration, with the refused inputs saved: the host registers with new ones.
        AppError::PushRelay(relay) if relay.is_refusal() => {
            failure(NeedsUser, "push_relay_refused")
        }
        // The request reached the relay and its answer was larger than the transport takes:
        // the same call gets the same answer, so it comes as such an answer from the Dispatch,
        // though for push the setting is kept and reconcile doesn't apply: the host registers
        // with another relay. A smaller answer still over the Dispatch client's own cap
        // (`MAX_RELAY_RESPONSE_BYTES`) comes from it as `Unavailable`, below.
        AppError::PushRelay(PushRelayError::Transport(
            transport @ pubky_dispatch_client::error::TransportError::TooLarge(_),
        )) => {
            let (category, code) = transport_category(transport);
            failure(category, code)
        }
        // Any other failure may pass: the relay may come back, and `register_push` goes on
        // from the saved setting. The relay's wait is capped (`PUSH_RELAY_RETRY_AFTER_MAX_MS`).
        AppError::PushRelay(relay) => {
            let (category, mut failure) = failure(RetryLater, "push_relay_unavailable");
            failure.retry_after_ms = relay
                .retry_after()
                .map(|s| s.saturating_mul(1000).min(PUSH_RELAY_RETRY_AFTER_MAX_MS));
            (category, failure)
        }
        _ => failure(CLIENT_UNCLASSIFIED.0, CLIENT_UNCLASSIFIED.1),
    };
    // Of a code the pinned client doesn't know, the text as it came: the client takes only 1 to
    // 64 characters `a` to `z`, `0` to `9` and `_` as one (Dispatch wire 7.6).
    failure.service_code = e.code_text().map(Into::into);
    failure.kept_batch = e.kept_batch().map(Vec::from);
    failure.dispatch_refusal = crate::DispatchRefusal::from_error(e);
    // A batch kept for this call may have applied: reconcile before trying again.
    if failure.kept_batch.is_some() && !matches!(category, Recovery) {
        category = OutcomeUnknown;
    }
    // The resend of a batch kept from an earlier call failed first: nothing of this call was
    // kept or sent, since no write overtakes a kept batch, whatever the resend met. A stop of
    // the wallet as a whole keeps its case.
    if matches!(e, AppError::Ahead { .. }) && !matches!(category, Recovery) {
        category = NotSent;
    }
    (category, failure)
}

impl From<StoreError> for WalletError {
    fn from(e: StoreError) -> Self {
        use crate::StorageError as S;
        let failure = match e {
            StoreError::InUse => S::InUse,
            StoreError::NotOwner => S::NotOwner,
            StoreError::Unavailable => S::Unavailable,
            StoreError::Unknown => S::Unknown,
            StoreError::Full => S::Full,
            StoreError::Corrupt => S::Corrupt,
            StoreError::TooLarge { size, cap, .. } => S::TooLarge { size, cap },
            _ => S::Other,
        };
        Self::Storage { failure }
    }
}
impl From<AppError> for WalletError {
    fn from(e: AppError) -> Self {
        PaykitError::Client(e).into()
    }
}
impl From<PaykitError> for WalletError {
    fn from(e: PaykitError) -> Self {
        use Category::*;
        let categorized = match &e {
            PaykitError::Refused(r) => {
                let refusal = Arc::new(PaymentRefusal(r.clone()));
                let (category, code) = refusal.case();
                let (category, mut failure) = failure(category, code);
                failure.refusal = Some(refusal);
                (category, failure)
            }
            // The enrollment and restore answers keep their own cases, kept or not. A store
            // failure keeps its own case only bare: after a batch was kept it may have applied.
            PaykitError::Client(AppError::Store(e)) => return e.clone().into(),
            PaykitError::Client(AppError::Protocol(failure)) => {
                return failure.error().clone().into()
            }
            PaykitError::Client(error) => match error.unkept() {
                AppError::Refused(AppRefusal::NotJoined) => return Self::NotJoined,
                _ => client_failure(error),
            },
            // The edit is saved and published once what stopped its signing clears. The SDK
            // builds this from a refusal of the Dispatch client: a recovery stays one, kept
            // batches ahead keep their doubt, a wait stays one, and anything else needs the
            // user or a sibling app to act, since the saved edit means "not sent" or "final"
            // is untrue.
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
                _ => failure(METHOD_UNCLASSIFIED.0, METHOD_UNCLASSIFIED.1),
            },
            // A value the caller gave, against data from the network or the store.
            PaykitError::Lib(paykit_lib::Error::Validation(_)) => failure(NotSent, "invalid_input"),
            PaykitError::Lib(_) => failure(Permanent, "invalid_protocol_data"),
            // Nothing applied: read the current state, decide again, then redo.
            PaykitError::Conflict(_) => failure(NotSent, "conflict"),
            PaykitError::Homeserver(_) => failure(RetryLater, "homeserver"),
            // The Dispatch refused a new settlement bucket for lack of a record slot, and its
            // warning couldn't be saved or checked. Nothing was credited and no batch is kept:
            // the user is shown the bucket's warning, which grants no consent to issue a
            // receipt without a mark.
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
            _ => failure(UNCLASSIFIED.0, UNCLASSIFIED.1),
        };
        into_error(categorized)
    }
}

/// What became of a settlement bucket's warning when the wallet couldn't save or check it
/// (`settlement_warning_unsaved`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SettlementWarningOutcome {
    /// This call wrote no warning. When it was the lookup of an earlier warning that failed,
    /// whether one is saved already is unverified: the host shows the bucket's warning if it
    /// has yet to, either way.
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

/// The exact payment refusal and its confirmation evidence retained by the SDK.
#[derive(uniffi::Object)]
pub struct PaymentRefusal(pub(crate) Refusal);

impl PaymentRefusal {
    /// The case and code it comes as. An attempt that failed comes as its cause's case: it was
    /// closed with nothing paid.
    fn case(&self) -> (Category, &'static str) {
        let (category, code) = refusal_category(&self.kind());
        match &self.0 {
            Refusal::AttemptFailed(cause) => (PaymentRefusal((**cause).clone()).case().0, code),
            _ => (category, code),
        }
    }
}

/// Only the code: the SDK's refusal text can quote what the Dispatch or the network said.
impl std::fmt::Debug for PaymentRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PaymentRefusal")
            .field(&self.case().1)
            .finish()
    }
}

#[uniffi::export]
impl PaymentRefusal {
    /// A fixed description for display: the refusal's code and what its case means. The SDK's
    /// own refusal text can quote what the Dispatch or the network said, so it never leaves
    /// the bindings; the refusal's data is in `kind()`.
    pub fn reason(&self) -> String {
        let (category, code) = self.case();
        format!("{code}: {}", category.meaning())
    }
    /// For a failed earlier attempt, return the underlying reason when available.
    pub fn attempted_failure(&self) -> Option<Arc<Self>> {
        match &self.0 {
            Refusal::AttemptFailed(r) => Some(Arc::new(Self(*r.clone()))),
            _ => None,
        }
    }
}
