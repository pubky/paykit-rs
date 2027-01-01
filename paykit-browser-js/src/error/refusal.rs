//! The case and the code of each payment refusal (the host guide's "Wallet errors" table).

use paykit_sdk::{HeldForUserReason, NotNowReason, RateSource, RecoveryReason, Refusal};

use super::Category::{self, *};

/// The case and the code of `refusal`. An attempt that failed comes as its cause's case: it was
/// closed with nothing paid. A refusal this version doesn't know is final: never retried and
/// never confirmed.
pub(super) fn refusal_case(refusal: &Refusal) -> (Category, &'static str) {
    match refusal {
        // Confirmed by passing the same refusal back.
        Refusal::HeldAfterRestore { .. } => (NeedsUser, "held_after_restore"),
        Refusal::Blocked { .. } => (NeedsUser, "blocked"),
        Refusal::MayBePaid { doubt: Some(_), .. } => (NeedsUser, "may_be_paid"),
        // No doubt to confirm: the user settles it by reconciling first.
        Refusal::MayBePaid { doubt: None, .. } => (NeedsUser, "may_be_paid_reconcile"),
        Refusal::Transfer { .. } => (NeedsUser, "transfer"),
        // A rate from a source this version can't show is never confirmed.
        Refusal::PricedByRate { payment } => match &payment.source {
            RateSource::Request | RateSource::PeriodDetails { .. } => (NeedsUser, "priced_by_rate"),
            _ => UNKNOWN,
        },
        // Decided by the user through a call of its own.
        Refusal::LossChanged { .. } => (NeedsUser, "loss_changed"),
        Refusal::ListDeliveryUnknown(_) => (NeedsUser, "list_delivery_unknown"),
        Refusal::Divergent { .. } => (NeedsUser, "divergent"),
        Refusal::MaybeCredited => (NeedsUser, "maybe_credited"),
        Refusal::SettlementBucketFull { .. } => (NeedsUser, "settlement_bucket_full"),
        Refusal::PeriodNotStarted => (NeedsUser, "period_not_started"),
        Refusal::IdentityUnconfirmed => (NeedsUser, "identity_unconfirmed"),
        Refusal::ScopeMissing(_) => (NeedsUser, "scope_missing"),
        Refusal::NotSubscribed => (NeedsUser, "not_subscribed"),
        Refusal::AllowanceConfirmationNeeded { .. } => (NeedsUser, "allowance_confirmation_needed"),
        Refusal::HeldForUser(reason) => (NeedsUser, held_for_user_code(reason)),
        Refusal::NotNow(reason) => (RetryLater, not_now_code(reason)),
        Refusal::RecoveryNeeded(reason) => (Recovery, recovery_code(reason)),
        Refusal::WaitingForList {
            device_clock_behind: false,
        } => (RetryLater, "waiting_for_list"),
        // The list expired only by the service's time: the device clock is behind it, and the
        // user is told so (Paykit spec 8.4), even if a newer list clears it later.
        Refusal::WaitingForList {
            device_clock_behind: true,
        } => (NeedsUser, "waiting_for_list_clock_behind"),
        Refusal::DispatchUnavailable(_) => (RetryLater, "dispatch_unavailable"),
        Refusal::PaymentInProgress => (RetryLater, "payment_in_progress"),
        Refusal::BeingHandledByOtherWallet => (RetryLater, "being_handled_by_other_wallet"),
        Refusal::IdentityUnavailable(_) => (RetryLater, "identity_unavailable"),
        Refusal::AttemptedPeriodsFull => (RetryLater, "attempted_periods_full"),
        // Refused before anything was written.
        Refusal::NoDestination(_) => (NotSent, "no_destination"),
        Refusal::UnsupportedEndpoint(_) => (NotSent, "unsupported_endpoint"),
        Refusal::EndpointReused { .. } => (NotSent, "endpoint_reused"),
        Refusal::Destination(_) => (NotSent, "destination"),
        Refusal::Label(_) => (NotSent, "label"),
        Refusal::Recurring => (NotSent, "recurring"),
        Refusal::Usage(_) => (NotSent, "usage"),
        Refusal::MessageTooLarge { .. } => (NotSent, "message_too_large"),
        // The answer wasn't recorded or sent: a cancellation or an end is what is left.
        Refusal::AlreadyAccepted => (NotSent, "already_accepted"),
        Refusal::AttemptFailed(cause) => (refusal_case(cause).0, "attempt_failed"),
        Refusal::NoPrivateLists => (Permanent, "no_private_lists"),
        Refusal::NotFound => (Permanent, "not_found"),
        Refusal::Rejected => (Permanent, "rejected"),
        Refusal::Cancelled => (Permanent, "cancelled"),
        Refusal::AllowanceEnded => (Permanent, "allowance_ended"),
        Refusal::AllowanceConflicted => (Permanent, "allowance_conflicted"),
        Refusal::AlreadyPaid => (Permanent, "already_paid"),
        Refusal::DeadlinePassed => (Permanent, "deadline_passed"),
        Refusal::PaymentTimeOutside { .. } => (Permanent, "payment_time_outside"),
        Refusal::Subscribed => (Permanent, "subscribed"),
        Refusal::ManualOnly => (Permanent, "manual_only"),
        // Final for automatic paying; the user can still pay by hand.
        Refusal::NotAutomatic(_) => (Permanent, "not_automatic"),
        Refusal::NotCurrent(_) => (Recovery, "not_current"),
        // The user connects again; no recovery step of this wallet brings it back.
        Refusal::AppRemoved => (NeedsUser, "app_removed"),
        // One record is held, not the wallet: shown for that request, with nothing to retry.
        Refusal::RecordHeld(_) => (NeedsUser, "record_held"),
        _ => UNKNOWN,
    }
}

/// A refusal this version doesn't know.
const UNKNOWN: (Category, &str) = (Permanent, "unknown");

/// The stable code of each wait.
fn not_now_code(reason: &NotNowReason) -> &'static str {
    use NotNowReason as R;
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
        R::NoServiceTime(_) => "no_service_time",
        R::ReadAgain(_) => "read_again",
        R::EarlierWriteUnresolved(_) => "earlier_write_unresolved",
        R::CallAgain(_) => "call_again",
        R::WaitEnded => "wait_ended",
        R::AllowanceLimit { .. } => "allowance_limit",
        _ => "not_now",
    }
}

/// The stable code of each answer the user gives first.
fn held_for_user_code(reason: &HeldForUserReason) -> &'static str {
    use HeldForUserReason as R;
    match reason {
        R::CounterpartyBlocked(_) => "counterparty_blocked",
        R::HeldFromAutomatic => "held_from_automatic",
        R::ActivityBaseChanged => "activity_base_changed",
        R::CancellationOrderUnknown => "cancellation_order_unknown",
        R::PublicationConflict(_) => "publication_conflict",
        R::RecordUnreadable(_) => "record_unreadable",
        R::AllowanceNotResumedAfterRestore => "allowance_not_resumed_after_restore",
        R::AllowanceExecutionHeld(_) => "allowance_execution_held",
        R::AttemptCheck(_) => "attempt_check",
        R::ReloadRequired => "reload_required",
        R::DispatchClient(_) => "dispatch_client_hold",
        R::Unresolved(_) => "held_unresolved",
        R::PendingProposalsFull => "pending_proposals_full",
        R::AllowanceLedgerFull => "allowance_ledger_full",
        R::AnswerOutcomeUnknown => "answer_outcome_unknown",
        R::PublicEndpointChanged => "public_endpoint_changed",
        R::DestinationChanged => "destination_changed",
        _ => "held_for_user",
    }
}

/// The stable code of each recovery step.
fn recovery_code(reason: &RecoveryReason) -> &'static str {
    match reason {
        RecoveryReason::PayerPassOwed => "payer_pass_owed",
        _ => "recovery_needed",
    }
}
