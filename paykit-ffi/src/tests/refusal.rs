use crate::{
    DispatchRefusalKind, HeldForUserKind, ListingRetryKind, NotNowKind, PaymentOptions,
    PaymentRefusal, RecoveryNeededKind, RefusalKind, WalletError, WalletFailure,
};
use paykit_sdk::{PayOptions, PaykitError, PaymentDoubt, RailError, Refusal};
use pubky_dispatch_client::{
    app::{AppError, PushRelayError, Refusal as AppRefusal},
    error::ClientError,
    transport::TransportError,
};
use pubky_dispatch_core::http::ErrorCode;

#[test]
fn test_payment_refusals_keep_policy_evidence_and_the_original_attempt_failure() {
    let failed = PaymentRefusal(Refusal::AttemptFailed(Box::new(Refusal::ScopeMissing(
        "paykit_pay".into(),
    ))));
    assert!(matches!(failed.kind(), RefusalKind::AttemptFailed));
    assert!(matches!(failed.attempted_failure().unwrap().kind(),
        RefusalKind::ScopeMissing { scope } if scope == "paykit_pay"));
    assert!(matches!(
        PaymentRefusal(Refusal::IdentityUnavailable("refresh".into())).kind(),
        RefusalKind::IdentityUnavailable
    ));
    assert!(matches!(
        PaymentRefusal(Refusal::IdentityUnconfirmed).kind(),
        RefusalKind::IdentityUnconfirmed
    ));
    assert!(matches!(
        PaymentRefusal(Refusal::PaymentTimeOutside { paid_at_ms: 42 }).kind(),
        RefusalKind::PaymentTimeOutside { paid_at_ms: 42 }
    ));
    assert!(matches!(
        PaymentRefusal(Refusal::RecordHeld("unreadable".into())).kind(),
        RefusalKind::RecordHeld
    ));
    assert!(matches!(
        PaymentRefusal(Refusal::NotCurrent("removed".into())).kind(),
        RefusalKind::NotCurrent
    ));
    assert!(matches!(
        PaymentRefusal(Refusal::SettlementBucketFull { bucket: 23 }).kind(),
        RefusalKind::SettlementBucketFull { bucket: 23 }
    ));
    for behind in [false, true] {
        assert!(matches!(
            PaymentRefusal(Refusal::WaitingForList {
                device_clock_behind: behind
            })
            .kind(),
            RefusalKind::WaitingForList { device_clock_behind } if device_clock_behind == behind
        ));
    }
    let mut doubt = paykit_sdk::PaymentDoubt::default();
    doubt.obligation = [9; 32];
    doubt.step = Some(4);
    doubt.next_possibly_duplicate = true;
    doubt.claim_deleted_by_age = true;
    doubt.pending_at_method = vec![paykit_lib::AttemptId::from_bytes([3; 16])];
    doubt.other_app_failed = vec![paykit_lib::AttemptId::from_bytes([5; 16])];
    for prior in [None, Some(Box::new(doubt))] {
        let can_confirm = prior.is_some();
        let refusal = PaymentRefusal(Refusal::MayBePaid {
            reason: "previous payment".into(),
            doubt: prior,
        });
        let RefusalKind::MayBePaid { doubt } = refusal.kind() else {
            panic!("missing prior payment refusal");
        };
        assert_eq!(doubt.is_some(), can_confirm);
        if let Some(doubt) = doubt {
            assert_eq!(doubt.obligation, [9; 32]);
            assert_eq!(doubt.step, Some(4));
            assert!(doubt.next_possibly_duplicate);
            assert!(doubt.claim_deleted_by_age);
            assert_eq!(
                doubt.pending_at_method,
                vec![paykit_lib::AttemptId::from_bytes([3; 16]).to_text()]
            );
            assert_eq!(
                doubt.other_app_failed,
                vec![paykit_lib::AttemptId::from_bytes([5; 16]).to_text()]
            );
        }
    }
}

/// The category and failure of a wallet error, for the categories a host branches on.
pub(super) fn categorized(
    error: WalletError,
) -> Option<(&'static str, std::sync::Arc<WalletFailure>)> {
    Some(match error {
        WalletError::NeedsUser { failure } => ("needs_user", failure),
        WalletError::RetryLater { failure } => ("retry_later", failure),
        WalletError::OutcomeUnknown { failure } => ("outcome_unknown", failure),
        WalletError::NotSent { failure } => ("not_sent", failure),
        WalletError::Permanent { failure } => ("permanent", failure),
        WalletError::Recovery { failure } => ("recovery", failure),
        _ => return None,
    })
}

fn dispatch_answer(code: ErrorCode, retry_after: Option<u64>) -> AppError {
    AppError::Dispatch(ClientError::Dispatch {
        status: code.status(),
        code,
        message: String::new(),
        current: serde_json::Value::Null,
        known_version: None,
        retry_after,
        head_present: false,
    })
}

#[test]
fn test_wallet_errors_categorize_each_failure_with_a_stable_code() {
    let reason = || String::from("reason");
    let cases: Vec<(PaykitError, &str, &str)> = vec![
        (
            PaykitError::Refused(Refusal::MayBePaid {
                reason: reason(),
                doubt: None,
            }),
            "needs_user",
            "may_be_paid_reconcile",
        ),
        (
            PaykitError::Refused(Refusal::MayBePaid {
                reason: reason(),
                doubt: Some(Box::default()),
            }),
            "needs_user",
            "may_be_paid",
        ),
        (
            PaykitError::Refused(Refusal::PeriodNotStarted),
            "needs_user",
            "period_not_started",
        ),
        (
            PaykitError::Refused(Refusal::IdentityUnconfirmed),
            "needs_user",
            "identity_unconfirmed",
        ),
        (
            PaykitError::Refused(Refusal::NotNow(paykit_sdk::NotNowReason::ReadAgain(
                "the deny list must be read again",
            ))),
            "retry_later",
            "read_again",
        ),
        (
            PaykitError::Refused(Refusal::PaymentInProgress),
            "retry_later",
            "payment_in_progress",
        ),
        (
            PaykitError::Refused(Refusal::NoDestination(reason())),
            "not_sent",
            "no_destination",
        ),
        (
            PaykitError::Refused(Refusal::Usage(reason())),
            "not_sent",
            "usage",
        ),
        (
            PaykitError::Refused(Refusal::NotFound),
            "permanent",
            "not_found",
        ),
        (
            PaykitError::Refused(Refusal::AlreadyPaid),
            "permanent",
            "already_paid",
        ),
        (
            PaykitError::Refused(Refusal::RecordHeld(reason())),
            "needs_user",
            "record_held",
        ),
        (
            PaykitError::Refused(Refusal::NotCurrent(reason())),
            "recovery",
            "not_current",
        ),
        (
            PaykitError::Refused(Refusal::AppRemoved),
            "needs_user",
            "app_removed",
        ),
        (
            PaykitError::Client(AppError::Transport(TransportError::Connect(reason()))),
            "retry_later",
            "transport",
        ),
        (
            PaykitError::Client(AppError::ExpiredUnsent),
            "retry_later",
            "expired_unsent",
        ),
        (
            PaykitError::Client(AppError::InvalidData(reason())),
            "outcome_unknown",
            "invalid_data",
        ),
        (
            PaykitError::Client(AppError::Refused(AppRefusal::Gone)),
            "recovery",
            "gone",
        ),
        (
            PaykitError::Client(AppError::Refused(AppRefusal::Stopped)),
            "recovery",
            "stopped",
        ),
        (
            PaykitError::Client(AppError::Refused(AppRefusal::NotNow(reason()))),
            "retry_later",
            "client_not_now",
        ),
        (
            PaykitError::Client(AppError::Refused(AppRefusal::Usage(reason()))),
            "not_sent",
            "client_usage",
        ),
        (
            PaykitError::Client(dispatch_answer(ErrorCode::Unavailable, None)),
            "retry_later",
            "dispatch_unavailable",
        ),
        (
            PaykitError::Client(dispatch_answer(ErrorCode::StaleIdentity, None)),
            "not_sent",
            "dispatch_stale_identity",
        ),
        (
            PaykitError::Client(dispatch_answer(ErrorCode::CertExpired, None)),
            "recovery",
            "dispatch_cert_expired",
        ),
        (
            PaykitError::Client(dispatch_answer(ErrorCode::RecoveryRequired, None)),
            "recovery",
            "dispatch_recovery_required",
        ),
        (
            PaykitError::Client(AppError::Dispatch(ClientError::Usage(reason()))),
            "not_sent",
            "client_usage",
        ),
        (
            PaykitError::Rail(RailError::Unavailable(reason())),
            "retry_later",
            "method_unknown",
        ),
        (
            PaykitError::Rail(RailError::Refused(reason())),
            "not_sent",
            "method_not_submitted",
        ),
        (
            PaykitError::Rail(RailError::InvalidSelection(reason())),
            "permanent",
            "method_invalid_selection",
        ),
    ];
    for (error, category, code) in cases {
        let refused = matches!(error, PaykitError::Refused(_));
        let (found, failure) = categorized(error.into()).expect("a categorized failure");
        assert_eq!((found, failure.code.as_str()), (category, code));
        assert_eq!(failure.refusal.is_some(), refused);
    }
    // The enrollment answer keeps its own variant.
    assert!(matches!(
        WalletError::from(AppError::Refused(AppRefusal::NotJoined)),
        WalletError::NotJoined
    ));
}

#[test]
fn test_dispatch_refusals_name_the_backup_and_deny_list_rules() {
    use crate::DispatchRefusal;
    assert!(matches!(
        DispatchRefusal(AppRefusal::DutiesTooLarge { duty_events: 7 }).kind(),
        DispatchRefusalKind::DutiesTooLarge { duty_events: 7 }
    ));
    assert!(matches!(
        DispatchRefusal(AppRefusal::DenyListFull { over: 3 }).kind(),
        DispatchRefusalKind::DenyListFull { over: 3 }
    ));
    assert!(matches!(
        DispatchRefusal(AppRefusal::BackupNamingKey).kind(),
        DispatchRefusalKind::BackupNamingKey
    ));
    // A rule the bindings don't name is held, never taken for one they do.
    assert!(matches!(
        DispatchRefusal(AppRefusal::NotNow("later".into())).kind(),
        DispatchRefusalKind::NotNow
    ));
}

#[test]
fn test_dispatch_events_carry_the_lists_and_backup_evidence() {
    use crate::{
        AccountEvent, BackupRefusal, ListsLeftOut, RecordEvent, RecoveryEvent, WalletEventData,
    };
    use pubky_dispatch_client::app::{self as app, AppEvent};
    let id = app::EventId::from_bytes(&[1; app::EVENT_ID_LEN]).unwrap();
    let event = WalletEventData::from(AppEvent::ListsUnverified {
        id,
        kept: 2,
        replies: 1,
        contributed: true,
        left_out: app::ListsLeftOut::KeptAndReplies,
    });
    assert!(matches!(
        event,
        WalletEventData::Account {
            event: AccountEvent::ListsUnverified {
                kept: 2,
                replies: 1,
                contributed: true,
                left_out: ListsLeftOut::KeptAndReplies,
            }
        }
    ));
    assert!(matches!(
        WalletEventData::from(AppEvent::RecoveryDenyListFull {
            generation: 3,
            over: 4
        }),
        WalletEventData::Recovery {
            event: RecoveryEvent::RecoveryDenyListFull {
                generation: 3,
                over: 4
            }
        }
    ));
    // A restore's incomplete marks reach the host as their own notice, not as `Other`.
    assert!(matches!(
        WalletEventData::from(AppEvent::SeenMarksIncomplete {
            protocol: "paykit".into()
        }),
        WalletEventData::Record {
            event: RecordEvent::SeenMarksIncomplete { protocol }
        } if protocol == "paykit"
    ));
    assert!(matches!(
        BackupRefusal::from(app::BackupRefusal::DutiesTooLarge { duty_events: 5 }),
        BackupRefusal::DutiesTooLarge { duty_events: 5 }
    ));
}

/// Every member of a provider loss crosses, the count of unverified evidence included
/// (Dispatch spec 12.6, Dispatch wire 7.4.14).
#[test]
fn test_dispatch_provider_loss_carries_every_member() {
    let loss = crate::ProviderLoss::from(pubky_dispatch_client::app::ProviderLoss {
        lost_generation: 1,
        generation: 2,
        declared_at_ms: 3,
        accepted_from_ms: 4,
        uncertain_until_ms: 5,
        unverified: 6,
    });
    assert_eq!(
        (
            loss.lost_generation,
            loss.generation,
            loss.declared_at_ms,
            loss.accepted_from_ms,
            loss.uncertain_until_ms,
            loss.unverified,
        ),
        (1, 2, 3, 4, 5, 6)
    );
}

#[test]
fn test_wallet_errors_carry_the_service_code_and_its_retry_time() {
    let (category, failure) =
        categorized(dispatch_answer(ErrorCode::RateLimited, Some(3)).into()).unwrap();
    assert_eq!(category, "retry_later");
    assert_eq!(failure.code, "dispatch_rate_limited");
    assert_eq!(failure.service_code.as_deref(), Some("rate_limited"));
    assert_eq!(failure.retry_after_ms, Some(3000));
    let (_, failure) = categorized(AppError::Transport(TransportError::Timeout).into()).unwrap();
    assert_eq!(
        (failure.service_code.clone(), failure.retry_after_ms),
        (None, None)
    );
}

/// A refusal with a code the client doesn't know (Dispatch wire 7.6): one whose status asks for
/// a later try is `RetryLater`, and any other `OutcomeUnknown`, never `NotSent` or `Permanent`,
/// as it is final for nothing. The code goes to `service_code` alone, for logs.
#[test]
fn test_wallet_errors_unknown_service_code_is_never_read_as_nothing_paid() {
    for (status, case, code) in [
        (400, "outcome_unknown", "dispatch_unknown_refusal"),
        (403, "outcome_unknown", "dispatch_unknown_refusal"),
        (404, "outcome_unknown", "dispatch_unknown_refusal"),
        (409, "outcome_unknown", "dispatch_unknown_refusal"),
        (408, "retry_later", "dispatch_unknown_wait"),
        (425, "retry_later", "dispatch_unknown_wait"),
        (429, "retry_later", "dispatch_unknown_wait"),
        (500, "retry_later", "dispatch_unknown_wait"),
        (503, "retry_later", "dispatch_unknown_wait"),
    ] {
        let error = AppError::Dispatch(ClientError::UnknownCode {
            status,
            code: "a_later_code".into(),
            retry_after: Some(3),
        });
        let (found, bare) = categorized(error.clone().into()).unwrap();
        assert_eq!((found, bare.code.as_str()), (case, code), "{status}");
        assert_eq!(bare.service_code().as_deref(), Some("a_later_code"));
        let wait = (case == "retry_later").then_some(3_000);
        assert_eq!(bare.retry_after_ms(), wait, "{status}");
        assert!(!bare.context().contains("a_later_code"), "{status}");
        // Behind a kept batch, such as an attempt's, it may have applied, whatever the status.
        let kept = AppError::Kept {
            batch_id: [7; 16],
            error: Box::new(error),
        };
        let (found, kept) = categorized(kept.into()).unwrap();
        assert_eq!(
            (found, kept.code.as_str()),
            ("outcome_unknown", code),
            "{status}"
        );
        assert_eq!(kept.service_code().as_deref(), Some("a_later_code"));
        assert_eq!(kept.kept_batch.as_deref(), Some([7; 16].as_slice()));
    }
}

#[test]
fn test_wallet_errors_kept_batch_makes_the_outcome_unknown() {
    let kept = AppError::Kept {
        batch_id: [7; 16],
        error: Box::new(AppError::Transport(TransportError::Connect(
            "reason".into(),
        ))),
    };
    let (category, failure) = categorized(kept.into()).unwrap();
    assert_eq!(
        (category, failure.code.as_str()),
        ("outcome_unknown", "transport")
    );
    assert_eq!(failure.kept_batch.as_deref(), Some([7; 16].as_slice()));
    // Without a kept batch a failure that sent nothing is only a retry.
    let (category, failure) =
        categorized(AppError::Transport(TransportError::Connect("reason".into())).into()).unwrap();
    assert_eq!(category, "retry_later");
    assert_eq!(failure.kept_batch, None);
}

#[test]
fn test_kept_dispatch_refusals_retain_the_original_batch_and_recovery_generation() {
    let kept = AppError::Kept {
        batch_id: [7; 16],
        error: Box::new(AppError::Refused(AppRefusal::RecoveryRequired {
            generation: 13,
        })),
    };
    // A recovery outranks the kept batch, which the failure still names.
    let (category, failure) = categorized(PaykitError::Client(kept).into()).unwrap();
    assert_eq!(category, "recovery");
    assert_eq!(failure.code, "recovery_required");
    assert_eq!(failure.kept_batch.as_deref(), Some([7; 16].as_slice()));
    assert!(matches!(
        failure.dispatch_refusal.clone().unwrap().kind(),
        DispatchRefusalKind::RecoveryRequired { generation: 13 }
    ));
    let (category, failure) = categorized(AppError::Refused(AppRefusal::Gone).into()).unwrap();
    assert_eq!(category, "recovery");
    assert!(matches!(
        failure.dispatch_refusal.clone().unwrap().kind(),
        DispatchRefusalKind::Gone
    ));
}

/// One of every refusal kind the bindings show. The match below has no wildcard, so a new
/// kind can't be added without a sample here and a row in the host guide.
fn every_refusal_kind() -> Vec<RefusalKind> {
    use crate::{Amount, RequestId};
    let amount = || Amount {
        asset: "btc".into(),
        value: "7".into(),
    };
    let request = || RequestId {
        payee: vec![1; 32],
        request_hash: vec![2; 32],
    };
    let kinds = vec![
        RefusalKind::HeldAfterRestore { record: Vec::new() },
        RefusalKind::Blocked {
            payee: Vec::new(),
            request: None,
            period: None,
            amount: amount(),
        },
        RefusalKind::MayBePaid { doubt: None },
        RefusalKind::MayBePaid {
            doubt: Some(crate::PriorPaymentDoubt {
                obligation: Vec::new(),
                step: None,
                restored: Vec::new(),
                unknown: Vec::new(),
                orphaned: Vec::new(),
                next_possibly_duplicate: false,
                pending_at_method: Vec::new(),
                other_app_failed: Vec::new(),
                divergent: false,
                after_distrust: false,
                early_pin: false,
                before_loss: None,
                unverified_history: false,
                may_be_moved: false,
                claim_deleted_by_age: false,
            }),
        },
        RefusalKind::LossChanged { boundary: None },
        RefusalKind::Transfer {
            payee: Vec::new(),
            app_id: Vec::new(),
            endpoint: String::new(),
            payload_hash: Vec::new(),
            requested: amount(),
            amount: None,
        },
        RefusalKind::PricedByRate {
            request: request(),
            period: None,
            source_hash: Vec::new(),
            app_id: Vec::new(),
            endpoint: String::new(),
            payload_hash: Vec::new(),
            requested: amount(),
            detail_message_id: None,
            rate: amount(),
            amount: amount(),
        },
        RefusalKind::SettlementBucketFull { bucket: 0 },
        RefusalKind::ListDeliveryUnknown {
            recipient: Vec::new(),
            generation: 0,
            counter: 0,
            msg_id: String::new(),
            withdrawal: false,
            payable_until_ms: None,
        },
        RefusalKind::Divergent {
            records: Vec::new(),
        },
        RefusalKind::NotFound,
        RefusalKind::ScopeMissing {
            scope: String::new(),
        },
        RefusalKind::Label,
        RefusalKind::Rejected,
        RefusalKind::Cancelled,
        RefusalKind::AllowanceEnded,
        RefusalKind::AllowanceConflicted,
        RefusalKind::AllowanceConfirmationNeeded {
            record: vec![0; 32],
        },
        RefusalKind::AlreadyPaid,
        RefusalKind::BeingHandledByOtherWallet,
        RefusalKind::DeadlinePassed,
        RefusalKind::Recurring,
        RefusalKind::MaybeCredited,
        RefusalKind::PaymentTimeOutside { paid_at_ms: 0 },
        RefusalKind::Subscribed,
        RefusalKind::AlreadyAccepted,
        RefusalKind::NotSubscribed,
        RefusalKind::PeriodNotStarted,
        RefusalKind::ManualOnly,
        RefusalKind::NotAutomatic,
        RefusalKind::AttemptedPeriodsFull,
        RefusalKind::Destination,
        RefusalKind::AttemptFailed,
        RefusalKind::NoDestination,
        RefusalKind::UnsupportedEndpoint,
        RefusalKind::NoPrivateLists,
        RefusalKind::EndpointReused {
            identifier: String::new(),
        },
        RefusalKind::WaitingForList {
            device_clock_behind: false,
        },
        RefusalKind::WaitingForList {
            device_clock_behind: true,
        },
        RefusalKind::IdentityUnavailable,
        RefusalKind::IdentityUnconfirmed,
        RefusalKind::PaymentInProgress,
        RefusalKind::NotCurrent,
        RefusalKind::AppRemoved,
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::CounterpartyBlocked,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::HeldFromAutomatic,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::Unknown,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::ActivityBaseChanged,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::CancellationOrderUnknown,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::PublicationConflict,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::RecordUnreadable,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::AllowanceNotResumedAfterRestore,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::AllowanceExecutionHeld,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::AttemptCheck,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::ReloadRequired,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::DispatchClient,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::Unresolved,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::PendingProposalsFull,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::AllowanceLedgerFull,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::AnswerOutcomeUnknown,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::PublicEndpointChanged,
        },
        RefusalKind::HeldForUser {
            reason: HeldForUserKind::DestinationChanged,
        },
        RefusalKind::Usage,
        RefusalKind::MessageTooLarge,
        RefusalKind::RecordHeld,
        RefusalKind::DispatchUnavailable,
        RefusalKind::Unknown,
    ];
    let mut kinds = kinds;
    kinds.extend(
        every_not_now_kind()
            .into_iter()
            .map(|reason| RefusalKind::NotNow { reason }),
    );
    kinds.extend(
        every_recovery_kind()
            .into_iter()
            .map(|reason| RefusalKind::RecoveryNeeded { reason }),
    );
    for kind in &kinds {
        use RefusalKind as K;
        match kind {
            K::HeldAfterRestore { .. }
            | K::Blocked { .. }
            | K::MayBePaid { .. }
            | K::LossChanged { .. }
            | K::Transfer { .. }
            | K::PricedByRate { .. }
            | K::SettlementBucketFull { .. }
            | K::ListDeliveryUnknown { .. }
            | K::Divergent { .. }
            | K::NotFound
            | K::ScopeMissing { .. }
            | K::Label
            | K::Rejected
            | K::Cancelled
            | K::AllowanceEnded
            | K::AllowanceConflicted
            | K::AllowanceConfirmationNeeded { .. }
            | K::AlreadyPaid
            | K::BeingHandledByOtherWallet
            | K::DeadlinePassed
            | K::Recurring
            | K::MaybeCredited
            | K::PaymentTimeOutside { .. }
            | K::Subscribed
            | K::AlreadyAccepted
            | K::NotSubscribed
            | K::PeriodNotStarted
            | K::ManualOnly
            | K::NotAutomatic
            | K::AttemptedPeriodsFull
            | K::Destination
            | K::AttemptFailed
            | K::NoDestination
            | K::UnsupportedEndpoint
            | K::NoPrivateLists
            | K::EndpointReused { .. }
            | K::WaitingForList { .. }
            | K::IdentityUnavailable
            | K::IdentityUnconfirmed
            | K::PaymentInProgress
            | K::NotCurrent
            | K::AppRemoved
            | K::NotNow { .. }
            | K::HeldForUser { .. }
            | K::RecoveryNeeded { .. }
            | K::Usage
            | K::MessageTooLarge
            | K::RecordHeld
            | K::DispatchUnavailable
            | K::Unknown => {}
        }
    }
    kinds
}

/// The code and category of one of every failure class the bindings sort, other than the
/// payment refusals.
fn every_other_failure() -> Vec<WalletError> {
    let reason = || String::from("reason");
    let client = |e: ClientError| AppError::Dispatch(e);
    let mut errors: Vec<PaykitError> = ErrorCode::ALL
        .into_iter()
        .map(|code| PaykitError::Client(dispatch_answer(code, None)))
        .collect();
    // A full quota by the limit it names (Dispatch wire 9.3).
    for limit in [
        "inbox",
        "storage",
        "connect_requests",
        "open_attempts",
        "attempts",
    ] {
        let mut answer = dispatch_answer(ErrorCode::QuotaExceeded, None);
        if let AppError::Dispatch(ClientError::Dispatch { current, .. }) = &mut answer {
            *current = serde_json::json!({ "limit": limit });
        }
        errors.push(PaykitError::Client(answer));
    }
    errors.push(unsaved_settlement_warning(
        pubky_dispatch_client::StoreError::Unavailable.into(),
    ));
    let app = [
        AppError::ExpiredUnsent,
        AppError::Transport(TransportError::Timeout),
        AppError::Transport(TransportError::Connect(reason())),
        AppError::InvalidData(reason()),
        client(ClientError::Transport(TransportError::Timeout)),
        client(ClientError::DisplayReadPending),
        client(ClientError::Unpinned),
        client(ClientError::InvalidResponse(reason())),
        client(ClientError::UnknownCode {
            status: 403,
            code: reason(),
            retry_after: None,
        }),
        client(ClientError::UnknownCode {
            status: 503,
            code: reason(),
            retry_after: None,
        }),
        client(ClientError::Usage(reason())),
        client(ClientError::OwnRecoveryRequired { generation: 1 }),
        client(ClientError::BadServiceSignature { status: 404 }),
        client(ClientError::BadServiceSignature { status: 502 }),
        client(ClientError::StaleAnswer { server_time_ms: 0 }),
        client(ClientError::BodyUnread {
            status: 429,
            code: ErrorCode::RateLimited,
            retry_after: None,
        }),
        client(ClientError::BodyUnread {
            status: 404,
            code: ErrorCode::NotFound,
            retry_after: None,
        }),
        client(ClientError::BodyUnread {
            status: 413,
            code: ErrorCode::TooLarge,
            retry_after: None,
        }),
        AppError::Transport(TransportError::FirstSendUnavailable),
        AppError::Transport(TransportError::FirstSendExpired),
        AppError::Transport(TransportError::Refused(reason())),
        AppError::Transport(TransportError::TooLarge(1)),
        AppError::Transport(TransportError::InvalidRequest(reason())),
        client(ClientError::BodyOverCap { cap: 1 }),
        client(ClientError::Core(pubky_dispatch_core::Error::Invalid(
            reason(),
        ))),
        AppError::NotAnsweringAsAccount { since_ms: 0 },
        AppError::Alarm(pubky_dispatch_client::app::Alarm::Rollback { reason: reason() }),
        AppError::PushRelay(PushRelayError::Refused {
            status: Some(400),
            reason: reason(),
        }),
        AppError::PushRelay(PushRelayError::Refused {
            status: Some(429),
            reason: reason(),
        }),
        AppError::PushRelay(PushRelayError::Unavailable {
            status: Some(503),
            retry_after: Some(2),
            reason: reason(),
        }),
        AppError::PushRelay(PushRelayError::Transport(TransportError::Timeout)),
        AppError::PushRelay(PushRelayError::Transport(TransportError::Refused(reason()))),
        AppError::PushRelay(PushRelayError::Transport(TransportError::TooLarge(1))),
    ];
    errors.extend(app.into_iter().map(PaykitError::Client));
    // A store failure behind a kept batch may have applied; bare, it keeps its own case.
    for kept in [
        AppError::Store(pubky_dispatch_client::error::StoreError::Unavailable),
        AppError::Protocol(pubky_dispatch_client::app::StoreFailure::of_entry(
            pubky_dispatch_client::error::StoreError::Unavailable,
        )),
    ] {
        errors.push(PaykitError::Client(AppError::Kept {
            batch_id: [9; 16],
            error: Box::new(kept),
        }));
    }
    errors.extend([
        PaykitError::PublicEndpointChangePending(AppError::Refused(AppRefusal::NotNow(reason()))),
        PaykitError::Rail(RailError::Unavailable(reason())),
        PaykitError::Rail(RailError::Refused(reason())),
        PaykitError::Rail(RailError::InvalidSelection(reason())),
        PaykitError::Homeserver(TransportError::Timeout),
        PaykitError::Conflict(reason()),
        PaykitError::MaybeSent(pubky_dispatch_client::error::StoreError::Unknown),
        PaykitError::Lib(paykit_lib::Error::Invalid(reason())),
        PaykitError::Lib(paykit_lib::Error::Validation(reason())),
    ]);
    errors.into_iter().map(WalletError::from).collect()
}

/// The guide's "Wallet errors" table: each code with the case it comes as.
fn guide_rows() -> Vec<(String, String)> {
    let guide = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../docs/paykit-host-guide.md"
    ));
    let start = guide
        .find("\n## Wallet errors\n")
        .expect("the host guide has a Wallet errors section");
    let section = &guide[start + 1..];
    let end = section[3..]
        .find("\n## ")
        .map_or(section.len(), |at| at + 3);
    section[..end]
        .lines()
        .filter_map(|line| {
            let cells: Vec<_> = line.split('|').map(str::trim).collect();
            let code = cells.get(1)?.strip_prefix('`')?.strip_suffix('`')?;
            // The case table above the codes has two columns.
            if cells.len() == 4 {
                return None;
            }
            // The code table's rows: code, from, case, what the host does, all filled.
            assert_eq!(
                cells.len(),
                6,
                "the row for {code} has another column count"
            );
            assert!(
                cells[2..5].iter().all(|cell| !cell.is_empty()),
                "the row for {code} has an empty column"
            );
            let case = cells[3].trim_matches('`');
            Some((code.to_string(), case.to_string()))
        })
        .collect()
}

#[test]
fn test_wallet_errors_match_the_host_guide_table() {
    use std::collections::BTreeMap;
    let mut produced: BTreeMap<String, &str> = BTreeMap::new();
    let mut add = |code: String, case: &'static str| {
        let earlier = produced.insert(code.clone(), case);
        assert!(
            earlier.is_none_or(|earlier| earlier == case),
            "{code} comes as two cases"
        );
    };
    for kind in every_refusal_kind() {
        let (category, code) = crate::error::refusal_category(&kind);
        add(code.into(), category.case());
    }
    let reason = || String::from("reason");
    // Through the same conversion a host's errors take, short-cuts included.
    for refusal in [
        AppRefusal::Stopped,
        AppRefusal::Left,
        AppRefusal::Gone,
        AppRefusal::RecoveryRequired { generation: 1 },
        AppRefusal::Approval(reason()),
        AppRefusal::NotJoined,
        AppRefusal::Paused,
        AppRefusal::BackupNamingKey,
        AppRefusal::NotNow(reason()),
        AppRefusal::Usage(reason()),
        AppRefusal::Certificate {
            protocol: reason(),
            reason: reason(),
        },
        AppRefusal::CarriedTooLarge {
            duty_events: 1,
            owed_calls: 0,
        },
        AppRefusal::DutiesTooLarge { duty_events: 1 },
        AppRefusal::DenyListFull { over: 1 },
        AppRefusal::WontDeliver(pubky_dispatch_client::app::WontDeliver::GivenUp),
    ] {
        let enrollment = matches!(refusal, AppRefusal::NotJoined);
        match categorized(AppError::Refused(refusal).into()) {
            Some((case, failure)) => add(failure.code.clone(), case_name(case)),
            None => assert!(enrollment, "a refusal outside the table"),
        }
    }
    for error in every_other_failure() {
        let (case, failure) = categorized(error).expect("a categorized failure");
        add(failure.code.clone(), case_name(case));
    }
    // No test can build these failures; the mapping's own arms give their codes.
    for (category, code) in crate::error::UNBUILT {
        add(code.into(), category.case());
    }
    // One call's own answers, each made by that call in its own test.
    for (category, code) in crate::error::OF_ONE_CALL {
        add(code.into(), category.case());
    }
    // `NotSent` promises no payment or message went out, so a host may redo the call: each of these is
    // refused before anything was written, sent or applied.
    let not_sent: Vec<_> = produced
        .iter()
        .filter(|(_, case)| **case == "NotSent")
        .map(|(code, _)| code.as_str())
        .collect();
    assert_eq!(
        not_sent,
        [
            "already_accepted",                 // refused before the answer was recorded
            "body_over_cap",                    // not sent: over its call's cap
            "carried_too_large",                // nothing written by the restore
            "client_usage",                     // not sent: breaks a Dispatch rule
            "conflict",                         // nothing applied: the state changed first
            "destination",                      // refused before the attempt was written
            "dispatch_identity_needed",         // refused by the Dispatch, nothing applied
            "dispatch_moved",                   // refused by the Dispatch, nothing applied
            "dispatch_not_admitted", // refused by the recipient's Dispatch, nothing applied
            "dispatch_quota_connect_requests", // the recipient's pending list is full
            "dispatch_quota_wait",   // refused by the Dispatch, nothing applied
            "dispatch_stale_epoch",  // refused by the Dispatch, nothing applied
            "dispatch_stale_generation", // refused by the Dispatch, nothing applied
            "dispatch_stale_identity", // refused by the Dispatch, nothing applied
            "dispatch_stale_key",    // refused by the Dispatch, nothing applied
            "dispatch_too_large",    // refused by the Dispatch as over a cap, nothing applied
            "display_read_pending",  // not sent: a display read comes first
            "duties_too_large",      // nothing written by the backup
            "endpoint_reused",       // refused before the list was stored
            "invalid_input",         // the caller's value breaks a Paykit rule
            "label",                 // refused before the request was sent
            "message_too_large",     // refused before the message was written
            "method_not_submitted",  // the method submitted nothing
            "no_destination",        // refused before the attempt was written
            "push_not_registered",   // refused before the relay or the service was asked
            "recurring",             // refused before the attempt was written
            "transport_first_send_expired", // a first send never released
            "transport_first_send_unavailable", // a first send that couldn't be timed
            "transport_invalid_request", // the transport couldn't build the request
            "transport_refused",     // the transport may not connect to the origin
            "unpinned",              // not sent without a pinned key
            "unsupported_endpoint",  // nothing written
            "usage",                 // the caller's value breaks a Paykit rule
        ]
    );
    let rows = guide_rows();
    let guide: BTreeMap<_, _> = rows.iter().cloned().collect();
    assert_eq!(guide.len(), rows.len(), "a code has two rows in the guide");
    // An attempt that failed, and a pending public endpoint change, come as their cause's
    // case, which the table says in words.
    let mut guide = guide;
    for code in ["attempt_failed", "public_endpoint_change_pending"] {
        assert_eq!(guide.get(code).map(String::as_str), Some("as its cause"));
        produced.remove(code);
        guide.remove(code);
    }
    for (code, case) in &produced {
        assert_eq!(
            guide.get(code).map(String::as_str),
            Some(*case),
            "the guide row for {code}"
        );
    }
    for code in guide.keys() {
        assert!(
            produced.contains_key(code),
            "the guide lists {code}, which nothing gives"
        );
    }
}

/// The case name of a category as `categorized` reports it.
fn case_name(category: &str) -> &'static str {
    match category {
        "needs_user" => "NeedsUser",
        "retry_later" => "RetryLater",
        "outcome_unknown" => "OutcomeUnknown",
        "not_sent" => "NotSent",
        "permanent" => "Permanent",
        "recovery" => "Recovery",
        _ => panic!("no case {category}"),
    }
}

#[test]
fn test_wallet_host_refuses_repeated_endpoints_and_too_many_fraction_digits() {
    use crate::{environment::supported_endpoints, EndpointSupport};
    let support = |identifier: &str, fraction_digits| EndpointSupport {
        identifier: identifier.into(),
        fraction_digits,
        states_payer: false,
    };
    let declared = supported_endpoints(vec![
        support("btc-lightning-bolt11", Some(18)),
        support("btc-onchain", None),
    ])
    .unwrap();
    assert_eq!(declared.len(), 2);
    for refused in [
        vec![
            support("btc-onchain", None),
            support("btc-onchain", Some(8)),
        ],
        vec![support("btc-onchain", Some(19))],
        vec![support("private", None)],
    ] {
        assert!(matches!(
            supported_endpoints(refused),
            Err(WalletError::InvalidInput { .. })
        ));
    }
}

#[test]
fn test_wallet_errors_attempt_failed_comes_as_its_cause() {
    for (cause, case) in [
        (
            Refusal::IdentityUnavailable("refresh".into()),
            "retry_later",
        ),
        (Refusal::Destination("expired".into()), "not_sent"),
        (Refusal::NotCurrent("removed".into()), "recovery"),
        (Refusal::DeadlinePassed, "permanent"),
        (
            Refusal::MayBePaid {
                reason: "earlier payment".into(),
                doubt: Some(Box::default()),
            },
            "needs_user",
        ),
    ] {
        let error = PaykitError::Refused(Refusal::AttemptFailed(Box::new(cause)));
        let (found, failure) = categorized(error.into()).expect("a categorized failure");
        assert_eq!((found, failure.code.as_str()), (case, "attempt_failed"));
        assert!(failure
            .refusal
            .as_ref()
            .is_some_and(|r| r.attempted_failure().is_some()));
    }
}

/// One of every wait; the match has no wildcard, so a new one needs a sample and a row.
fn every_not_now_kind() -> Vec<NotNowKind> {
    use NotNowKind as R;
    let mut kinds: Vec<_> = [
        ListingRetryKind::Receive,
        ListingRetryKind::OriginalAction,
        ListingRetryKind::Reconcile,
        ListingRetryKind::Unknown,
    ]
    .into_iter()
    .map(|retry| R::RecordsUnlisted { retry })
    .collect();
    kinds.extend([
        R::RecordsNotListed,
        R::ScopeKeysAwaited,
        R::ValueAwaitsKey,
        R::FloorUnreadable,
        R::FloorRaiseWaiting,
        R::EndpointChangeUntold,
        R::RecordReadOwed,
        R::RecordRenewalRefused,
        R::NoServiceTime,
        R::ReadAgain,
        R::EarlierWriteUnresolved,
        R::CallAgain,
        R::WaitEnded,
        R::AllowanceLimit {
            limit: "lifetime".into(),
        },
        R::Unknown,
    ]);
    for kind in &kinds {
        match kind {
            R::RecordsUnlisted { .. }
            | R::RecordsNotListed
            | R::ScopeKeysAwaited
            | R::ValueAwaitsKey
            | R::FloorUnreadable
            | R::FloorRaiseWaiting
            | R::EndpointChangeUntold
            | R::RecordReadOwed
            | R::RecordRenewalRefused
            | R::NoServiceTime
            | R::ReadAgain
            | R::EarlierWriteUnresolved
            | R::CallAgain
            | R::WaitEnded
            | R::AllowanceLimit { .. }
            | R::Unknown => {}
        }
    }
    kinds
}

/// One of every recovery step; the match has no wildcard.
fn every_recovery_kind() -> Vec<RecoveryNeededKind> {
    use RecoveryNeededKind as R;
    let kinds = vec![R::PayerPassOwed, R::Unknown];
    for kind in &kinds {
        match kind {
            R::PayerPassOwed | R::Unknown => {}
        }
    }
    // Every reason a user answers or is shown; the match has no wildcard either.
    {
        match HeldForUserKind::CounterpartyBlocked {
            HeldForUserKind::CounterpartyBlocked
            | HeldForUserKind::HeldFromAutomatic
            | HeldForUserKind::ActivityBaseChanged
            | HeldForUserKind::CancellationOrderUnknown
            | HeldForUserKind::PublicationConflict
            | HeldForUserKind::RecordUnreadable
            | HeldForUserKind::AllowanceNotResumedAfterRestore
            | HeldForUserKind::AllowanceExecutionHeld
            | HeldForUserKind::AttemptCheck
            | HeldForUserKind::ReloadRequired
            | HeldForUserKind::DispatchClient
            | HeldForUserKind::Unresolved
            | HeldForUserKind::PendingProposalsFull
            | HeldForUserKind::AllowanceLedgerFull
            | HeldForUserKind::AnswerOutcomeUnknown
            | HeldForUserKind::PublicEndpointChanged
            | HeldForUserKind::DestinationChanged
            | HeldForUserKind::Unknown => {}
        }
    }
    kinds
}

#[test]
fn test_wallet_errors_each_refusal_variant_comes_as_one_case() {
    use std::collections::HashMap;
    // A host may branch on the refusal kind alone: every reason of a kind has its case.
    let mut cases = HashMap::new();
    for kind in every_refusal_kind() {
        let (category, code) = crate::error::refusal_category(&kind);
        // The one kind with two cases: a list expired only by the service's time is shown to
        // the user, the device clock being behind (Paykit spec 8.4).
        if matches!(kind, RefusalKind::WaitingForList { .. }) {
            continue;
        }
        let earlier = cases.insert(std::mem::discriminant(&kind), category.case());
        assert!(
            earlier.is_none_or(|earlier| earlier == category.case()),
            "{code} comes as another case than its kind's other reasons"
        );
    }
}

#[test]
fn test_wallet_errors_full_quota_comes_as_what_frees_it() {
    for (limit, case, code) in [
        (Some("inbox"), "not_sent", "dispatch_quota_wait"),
        (Some("sender_share"), "not_sent", "dispatch_quota_wait"),
        (Some("claim_share"), "not_sent", "dispatch_quota_wait"),
        (
            Some("open_attempts"),
            "needs_user",
            "dispatch_quota_open_attempts",
        ),
        (Some("record_keys"), "needs_user", "dispatch_quota_full"),
        (Some("reply_peers"), "needs_user", "dispatch_quota_full"),
        (Some("deny"), "needs_user", "dispatch_quota_full"),
        (Some("invite_codes"), "needs_user", "dispatch_quota_full"),
        (Some("storage"), "needs_user", "dispatch_quota_full"),
        (Some("kept_peers"), "needs_user", "dispatch_quota_full"),
        (Some("claims"), "not_sent", "dispatch_quota_wait"),
        (
            Some("connect_requests"),
            "not_sent",
            "dispatch_quota_connect_requests",
        ),
        (Some("attempts"), "permanent", "dispatch_quota_final"),
        (
            Some("record_origins"),
            "needs_user",
            "dispatch_quota_exceeded",
        ),
        (
            Some("a later limit"),
            "needs_user",
            "dispatch_quota_exceeded",
        ),
        (None, "needs_user", "dispatch_quota_exceeded"),
    ] {
        let mut answer = dispatch_answer(ErrorCode::QuotaExceeded, None);
        if let (AppError::Dispatch(ClientError::Dispatch { current, .. }), Some(limit)) =
            (&mut answer, limit)
        {
            *current = serde_json::json!({ "limit": limit });
        }
        let (found, failure) = categorized(answer.into()).expect("a categorized failure");
        assert_eq!((found, failure.code.as_str()), (case, code), "{limit:?}");
        assert_eq!(failure.service_code.as_deref(), Some("quota_exceeded"));
        // Only a limit name of Dispatch wire 9.3 is passed on, never the service's other text.
        let known = limit.filter(|limit| *limit != "a later limit" && *limit != "record_origins");
        assert_eq!(failure.quota_limit().as_deref(), known);
    }
}

#[test]
fn test_wallet_errors_refused_restore_keeps_a_store_failure_apart() {
    use pubky_dispatch_client::error::StoreError;
    // A restore the store failed answers as the store's failure, which may be retried; one
    // refused for the backup's contents stays a refusal of the data.
    assert!(matches!(
        WalletError::from(PaykitError::Client(AppError::Store(
            StoreError::Unavailable
        ))),
        WalletError::Storage {
            failure: crate::StorageError::Unavailable
        }
    ));
    let (case, failure) = categorized(
        PaykitError::Client(AppError::InvalidData(
            "the backup layer of `paykit`: the backup holds Paykit state of another version".into(),
        ))
        .into(),
    )
    .expect("a categorized failure");
    assert_eq!(
        (case, failure.code.as_str()),
        ("outcome_unknown", "invalid_data")
    );
}

#[test]
fn test_wallet_errors_store_failure_keeps_its_kept_batch() {
    use pubky_dispatch_client::error::StoreError;
    assert!(matches!(
        WalletError::from(AppError::Store(StoreError::Unavailable)),
        WalletError::Storage { .. }
    ));
    let kept = AppError::Kept {
        batch_id: [9; 16],
        error: Box::new(AppError::Store(StoreError::Unavailable)),
    };
    let (case, failure) = categorized(kept.into()).expect("a categorized failure");
    assert_eq!(
        (case, failure.code.as_str()),
        ("outcome_unknown", "store_after_kept")
    );
    assert_eq!(failure.kept_batch.as_deref(), Some([9; 16].as_slice()));
}

#[test]
fn test_wallet_errors_context_carries_no_outside_text() {
    // Text the service, the network, the method, the store or a document can put in an error.
    let sentinel = "SENTINEL-outside-text";
    let text = || String::from(sentinel);
    let mut service = dispatch_answer(ErrorCode::Unavailable, None);
    if let AppError::Dispatch(ClientError::Dispatch { message, .. }) = &mut service {
        *message = text();
    }
    let errors = [
        PaykitError::Client(service),
        PaykitError::Client(AppError::Transport(TransportError::Connect(text()))),
        PaykitError::Client(AppError::InvalidData(text())),
        PaykitError::Client(AppError::Refused(AppRefusal::Usage(text()))),
        PaykitError::Client(AppError::Kept {
            batch_id: [3; 16],
            error: Box::new(AppError::Transport(TransportError::Connect(text()))),
        }),
        PaykitError::PublicEndpointChangePending(AppError::Refused(AppRefusal::NotNow(text()))),
        PaykitError::Refused(Refusal::Usage(text())),
        PaykitError::Refused(Refusal::Destination(text())),
        // The SDK builds these from what the Dispatch or the network said.
        PaykitError::Refused(Refusal::DispatchUnavailable(text())),
        PaykitError::Refused(Refusal::IdentityUnavailable(text())),
        PaykitError::Refused(Refusal::AttemptFailed(Box::new(Refusal::HeldForUser(
            paykit_sdk::HeldForUserReason::DispatchClient(text()),
        )))),
        PaykitError::Client(AppError::Alarm(
            pubky_dispatch_client::app::Alarm::Rollback { reason: text() },
        )),
        PaykitError::Client(AppError::Dispatch(ClientError::InvalidResponse(text()))),
        PaykitError::Client(AppError::Dispatch(ClientError::Usage(text()))),
        PaykitError::Client(AppError::Dispatch(ClientError::Transport(
            TransportError::Connect(text()),
        ))),
        PaykitError::Client(AppError::Refused(AppRefusal::Approval(text()))),
        PaykitError::Client(AppError::Refused(AppRefusal::NotNow(text()))),
        PaykitError::Rail(RailError::Refused(text())),
        PaykitError::Rail(RailError::InvalidSelection(text())),
        PaykitError::Lib(paykit_lib::Error::Validation(text())),
        PaykitError::Rail(RailError::Unavailable(text())),
        PaykitError::Lib(paykit_lib::Error::Invalid(text())),
        PaykitError::Conflict(text()),
        PaykitError::Homeserver(TransportError::Connect(text())),
        PaykitError::Client(AppError::PushRelay(PushRelayError::Refused {
            status: Some(400),
            reason: text(),
        })),
        PaykitError::Client(AppError::PushRelay(PushRelayError::Refused {
            status: Some(429),
            reason: text(),
        })),
        PaykitError::Client(AppError::PushRelay(PushRelayError::Unavailable {
            status: Some(503),
            retry_after: Some(2),
            reason: text(),
        })),
        PaykitError::Client(AppError::PushRelay(PushRelayError::Transport(
            TransportError::Connect(text()),
        ))),
        PaykitError::Client(AppError::PushRelay(PushRelayError::Transport(
            TransportError::Refused(text()),
        ))),
        PaykitError::Client(AppError::PushRelay(PushRelayError::Transport(
            TransportError::TooLarge(1),
        ))),
    ];
    for error in errors {
        let error = WalletError::from(error);
        let (_, failure) = categorized(error.clone()).expect("a categorized failure");
        let code = &failure.code;
        // The context is the final code and the meaning of the case the error comes as.
        let (case, _) = categorized(error.clone()).expect("a categorized failure");
        assert_eq!(failure.context, format!("{code}: {}", meaning_of(case)));
        // Every text a host or the bindings can print: the context, the message, the debug
        // output, and the refusals' reason and debug output.
        let mut shown = vec![
            failure.context.clone(),
            error.to_string(),
            format!("{error:?}"),
            format!("{failure:?}"),
        ];
        if let Some(refusal) = &failure.refusal {
            shown.push(refusal.reason());
            shown.push(format!("{refusal:?}"));
            if let Some(cause) = refusal.attempted_failure() {
                shown.push(cause.reason());
            }
        }
        if let Some(rule) = &failure.dispatch_refusal {
            shown.push(format!("{rule:?}"));
        }
        for text in shown {
            assert!(!text.contains(sentinel), "{code}: {text}");
        }
    }
}

#[test]
fn test_wallet_errors_push_relay_retry_after() {
    let unavailable = |retry_after| {
        AppError::PushRelay(PushRelayError::Unavailable {
            status: Some(503),
            retry_after,
            reason: String::from("reason"),
        })
    };
    // A wait up to an hour passes unchanged; the relay's longer wait is capped at an hour.
    for (retry_after, expected) in [
        (Some(2), Some(2_000)),
        (Some(3_600), Some(3_600_000)),
        (Some(3_601), Some(3_600_000)),
        (Some(u64::MAX), Some(3_600_000)),
        (None, None),
    ] {
        let (case, failure) =
            categorized(unavailable(retry_after).into()).expect("a categorized failure");
        assert_eq!(
            (case, failure.code.as_str(), failure.retry_after_ms),
            ("retry_later", "push_relay_unavailable", expected)
        );
    }
}

#[test]
fn test_wallet_errors_push_relay_quota_comes_as_its_own_code() {
    let refused = |status| {
        AppError::PushRelay(PushRelayError::Refused {
            status,
            reason: String::from("reason"),
        })
    };
    // The relay's `429 quota_exceeded` frees only with a rotated push key.
    let (case, failure) = categorized(refused(Some(429)).into()).expect("a categorized failure");
    assert_eq!(
        (case, failure.code.as_str(), failure.retry_after_ms),
        ("needs_user", "push_relay_quota_exceeded", None)
    );
    // Any other refusal, or a `429` that may pass, keeps its own code.
    for (error, case, code) in [
        (refused(Some(400)), "needs_user", "push_relay_refused"),
        (refused(None), "needs_user", "push_relay_refused"),
        (
            AppError::PushRelay(PushRelayError::Transport(TransportError::InvalidRequest(
                String::from("reason"),
            ))),
            "needs_user",
            "push_relay_refused",
        ),
        (
            AppError::PushRelay(PushRelayError::Unavailable {
                status: Some(429),
                retry_after: None,
                reason: String::from("reason"),
            }),
            "retry_later",
            "push_relay_unavailable",
        ),
    ] {
        let (found, failure) = categorized(error.into()).expect("a categorized failure");
        assert_eq!((found, failure.code.as_str()), (case, code));
    }
}

#[test]
fn test_wallet_errors_push_relay_answer_too_large_comes_as_the_transport_code() {
    // The relay's answer over the transport's cap is the same on every try: it is no wait.
    let too_large = AppError::PushRelay(PushRelayError::Transport(TransportError::TooLarge(1)));
    let (case, failure) = categorized(too_large.into()).expect("a categorized failure");
    assert_eq!(
        (case, failure.code.as_str(), failure.retry_after_ms),
        ("outcome_unknown", "transport_answer_too_large", None)
    );
    // Another transport failure on the way to the relay may pass.
    let timeout = AppError::PushRelay(PushRelayError::Transport(TransportError::Timeout));
    let (case, failure) = categorized(timeout.into()).expect("a categorized failure");
    assert_eq!(
        (case, failure.code.as_str()),
        ("retry_later", "push_relay_unavailable")
    );
}

/// What each case tells the host, as `context` and `reason()` spell it.
fn meaning_of(case: &str) -> &'static str {
    match case {
        "needs_user" => "the user must see this and decide",
        "retry_later" => "a later call can succeed",
        "outcome_unknown" => "the call may have taken effect",
        "not_sent" => "no payment or message went out",
        "permanent" => "the answer is final",
        "recovery" => "the wallet stopped for a recovery",
        _ => panic!("no case {case}"),
    }
}

#[test]
fn test_wallet_errors_pending_endpoint_change_keeps_what_its_cause_needs() {
    // The SDK builds it from a bare refusal of the Dispatch client to sign the own record: a
    // sibling's policy, a read owed, or a stop of the client.
    for (inner, case) in [
        (
            AppError::Refused(AppRefusal::Usage("expiry".into())),
            "needs_user",
        ),
        (
            AppError::Refused(AppRefusal::NotNow("a renewal refused".into())),
            "needs_user",
        ),
        (
            AppError::Refused(AppRefusal::RecoveryRequired { generation: 4 }),
            "recovery",
        ),
        (AppError::Refused(AppRefusal::Stopped), "recovery"),
    ] {
        let (found, failure) =
            categorized(PaykitError::PublicEndpointChangePending(inner).into()).unwrap();
        assert_eq!(
            (found, failure.code.as_str()),
            (case, "public_endpoint_change_pending")
        );
    }
}

#[test]
fn test_wallet_errors_sdk_refusals_take_the_table_code_through_the_conversion() {
    // The guide's table is built from the refusal kinds; the conversion a host's errors take
    // must land on the same code and case.
    for (refusal, case, code) in [
        (
            Refusal::HeldForUser(paykit_sdk::HeldForUserReason::HeldFromAutomatic),
            "needs_user",
            "held_from_automatic",
        ),
        (Refusal::NotFound, "permanent", "not_found"),
        (Refusal::Rejected, "permanent", "rejected"),
        (Refusal::NoPrivateLists, "permanent", "no_private_lists"),
        (
            Refusal::RecordHeld("unreadable".into()),
            "needs_user",
            "record_held",
        ),
        (
            Refusal::NotCurrent("removed".into()),
            "recovery",
            "not_current",
        ),
        (
            Refusal::DispatchUnavailable("down".into()),
            "retry_later",
            "dispatch_unavailable",
        ),
        (Refusal::Usage("bad".into()), "not_sent", "usage"),
        (
            Refusal::NotNow(paykit_sdk::NotNowReason::FloorUnreadable),
            "retry_later",
            "floor_unreadable",
        ),
        (
            Refusal::NotNow(paykit_sdk::NotNowReason::EndpointChangeUntold),
            "retry_later",
            "endpoint_change_untold",
        ),
        (
            Refusal::NotNow(paykit_sdk::NotNowReason::RecordReadOwed),
            "retry_later",
            "record_read_owed",
        ),
        (
            Refusal::NotNow(paykit_sdk::NotNowReason::RecordRenewalRefused),
            "retry_later",
            "record_renewal_refused",
        ),
    ] {
        let (found, failure) = categorized(PaykitError::Refused(refusal).into()).unwrap();
        assert_eq!((found, failure.code.as_str()), (case, code));
    }
}

/// A refused record slot for settlement bucket 176, whose warning couldn't be saved for
/// `storage`.
fn unsaved_settlement_warning(storage: PaykitError) -> PaykitError {
    let mut answer = dispatch_answer(ErrorCode::QuotaExceeded, None);
    if let AppError::Dispatch(ClientError::Dispatch { current, .. }) = &mut answer {
        *current = serde_json::json!({ "limit": "record_keys" });
    }
    PaykitError::SettlementNoticeUnavailable {
        bucket: 176,
        submission: Box::new(answer),
        storage: Box::new(storage),
    }
}

#[test]
fn test_wallet_errors_unsaved_settlement_warning_keeps_its_bucket_and_outcome() {
    use crate::SettlementWarningOutcome::{Failed, OutcomeUnknown};
    for (storage, outcome) in [
        (
            PaykitError::from(pubky_dispatch_client::StoreError::Unavailable),
            Failed,
        ),
        (
            PaykitError::from(pubky_dispatch_client::StoreError::Unknown),
            OutcomeUnknown,
        ),
        (PaykitError::Conflict("notice".into()), Failed),
    ] {
        let (case, failure) =
            categorized(unsaved_settlement_warning(storage).into()).expect("a categorized failure");
        // The user is shown the bucket's warning. The refused batch is over: none is named.
        assert_eq!(
            (case, failure.code().as_str()),
            ("needs_user", "settlement_warning_unsaved")
        );
        assert_eq!(failure.settlement_bucket(), Some(176));
        assert_eq!(failure.kept_batch(), None);
        assert_eq!(failure.service_code().as_deref(), Some("quota_exceeded"));
        assert_eq!(failure.quota_limit().as_deref(), Some("record_keys"));
        // Whether the warning may already be saved.
        assert_eq!(failure.settlement_warning_outcome(), Some(outcome));
    }
    // Every other failure carries no bucket and no warning outcome.
    let (_, other) = categorized(PaykitError::Conflict("state".into()).into()).unwrap();
    assert_eq!(other.settlement_bucket(), None);
    assert_eq!(other.settlement_warning_outcome(), None);
}

/// A failure that comes after the request left the device is `OutcomeUnknown`, bare as well as
/// behind a kept batch: a timeout, an answer whose signature doesn't verify at any status, one
/// too large to take, one given before the body was read, and one that doesn't read or
/// verify. Only a failure that sent nothing keeps a case that calls again (Dispatch wire 7.1).
#[test]
fn test_wallet_errors_failures_after_sending_are_outcome_unknown() {
    use pubky_dispatch_client::error::{ClientError as C, TransportError as T};
    let reason = || String::from("reason");
    let unread = |status, code| {
        AppError::Dispatch(C::BodyUnread {
            status,
            code,
            retry_after: None,
        })
    };
    let rows = [
        // Nothing was sent.
        (
            AppError::Transport(T::Connect(reason())),
            "retry_later",
            "transport",
        ),
        (
            AppError::Transport(T::FirstSendUnavailable),
            "not_sent",
            "transport_first_send_unavailable",
        ),
        (
            AppError::Dispatch(C::Transport(T::FirstSendExpired)),
            "not_sent",
            "transport_first_send_expired",
        ),
        (
            AppError::Transport(T::Refused(reason())),
            "not_sent",
            "transport_refused",
        ),
        (
            AppError::Transport(T::InvalidRequest(reason())),
            "not_sent",
            "transport_invalid_request",
        ),
        // The request may have gone out.
        (
            AppError::Transport(T::Timeout),
            "outcome_unknown",
            "transport_no_answer",
        ),
        (
            AppError::Dispatch(C::Transport(T::Timeout)),
            "outcome_unknown",
            "transport_no_answer",
        ),
        (
            AppError::Transport(T::Other(reason())),
            "outcome_unknown",
            "transport_no_answer",
        ),
        (
            AppError::Transport(T::TooLarge(1)),
            "outcome_unknown",
            "transport_answer_too_large",
        ),
        (
            AppError::Transport(T::UnreadableSignedHeader { status: 503 }),
            "outcome_unknown",
            "bad_service_signature",
        ),
        (
            AppError::Dispatch(C::BadServiceSignature { status: 502 }),
            "outcome_unknown",
            "bad_service_signature",
        ),
        (
            AppError::Dispatch(C::BadServiceSignature { status: 200 }),
            "outcome_unknown",
            "bad_service_signature",
        ),
        (
            unread(429, ErrorCode::RateLimited),
            "outcome_unknown",
            "body_unread",
        ),
        (
            unread(404, ErrorCode::NotFound),
            "outcome_unknown",
            "body_unread",
        ),
        (
            unread(413, ErrorCode::TooLarge),
            "outcome_unknown",
            "body_unread",
        ),
        (
            unread(409, ErrorCode::Conflict),
            "outcome_unknown",
            "client_unclassified",
        ),
        (
            AppError::Dispatch(C::InvalidResponse(reason())),
            "outcome_unknown",
            "invalid_response",
        ),
        (
            AppError::Dispatch(C::Core(pubky_dispatch_core::Error::Invalid(reason()))),
            "outcome_unknown",
            "invalid_data",
        ),
        (
            AppError::InvalidData(reason()),
            "outcome_unknown",
            "invalid_data",
        ),
    ];
    for (error, case, code) in rows {
        let (bare_case, bare) =
            categorized(PaykitError::Client(error.clone()).into()).expect("categorized");
        assert_eq!((bare_case, bare.code.as_str()), (case, code));
        // Behind a kept batch the code stays the cause's.
        let kept = AppError::Kept {
            batch_id: [5; 16],
            error: Box::new(error),
        };
        let (kept_case, kept) = categorized(PaykitError::Client(kept).into()).expect("kept");
        assert_eq!((kept_case, kept.code.as_str()), ("outcome_unknown", code));
        assert_eq!(kept.kept_batch.as_deref(), Some([5; 16].as_slice()));
    }
    // A delay an unread answer gives comes with the failure, in milliseconds.
    let delayed = AppError::Dispatch(C::BodyUnread {
        status: 429,
        code: ErrorCode::RateLimited,
        retry_after: Some(7),
    });
    let (_, delayed) = categorized(PaykitError::Client(delayed).into()).expect("categorized");
    assert_eq!(delayed.retry_after_ms, Some(7_000));
}

/// Every Dispatch client failure, every answer of the Dispatch and every quota limit: the case
/// is `RetryLater` exactly when the SDK's table, the one a resume applies, counts it a wait
/// (`PaykitError::is_wait`, Paykit spec 7.2). A failure after the request may have left stays
/// `OutcomeUnknown`, and a stop of the wallet stays `Recovery`, wait or not.
#[test]
fn test_wallet_errors_dispatch_client_failures_follow_the_sdk_wait_table() {
    use pubky_dispatch_client::error::{ClientError as C, TransportError as T};
    let reason = || String::from("reason");
    let unread = |status, code| {
        AppError::Dispatch(C::BodyUnread {
            status,
            code,
            retry_after: None,
        })
    };
    let mut errors = vec![
        AppError::ExpiredUnsent,
        AppError::NotAnsweringAsAccount { since_ms: 0 },
        AppError::Transport(T::Connect(reason())),
        AppError::Transport(T::Timeout),
        AppError::Transport(T::Other(reason())),
        AppError::Transport(T::UnreadableSignedHeader { status: 503 }),
        AppError::Transport(T::UnreadableSignedHeader { status: 401 }),
        AppError::Transport(T::FirstSendUnavailable),
        AppError::Transport(T::FirstSendExpired),
        AppError::Transport(T::Refused(reason())),
        AppError::Transport(T::TooLarge(1)),
        AppError::Transport(T::InvalidRequest(reason())),
        AppError::Dispatch(C::Transport(T::Timeout)),
        AppError::Dispatch(C::BadServiceSignature { status: 503 }),
        AppError::Dispatch(C::BadServiceSignature { status: 401 }),
        unread(429, ErrorCode::RateLimited),
        unread(404, ErrorCode::NotFound),
        unread(413, ErrorCode::TooLarge),
        AppError::Dispatch(C::StaleAnswer { server_time_ms: 0 }),
        AppError::Dispatch(C::DisplayReadPending),
        AppError::Dispatch(C::InvalidResponse(reason())),
        AppError::Dispatch(C::Core(pubky_dispatch_core::Error::Invalid(reason()))),
        AppError::Dispatch(C::Usage(reason())),
        AppError::Dispatch(C::BodyOverCap { cap: 1 }),
        AppError::Dispatch(C::Unpinned),
        AppError::Dispatch(C::OwnRecoveryRequired { generation: 1 }),
        AppError::Dispatch(C::UnknownCode {
            status: 403,
            code: "a_later_code".into(),
            retry_after: None,
        }),
        AppError::Dispatch(C::UnknownCode {
            status: 429,
            code: "a_later_code".into(),
            retry_after: None,
        }),
        AppError::Dispatch(C::UnknownCode {
            status: 503,
            code: "a_later_code".into(),
            retry_after: None,
        }),
        AppError::InvalidData(reason()),
        AppError::Refused(AppRefusal::NotNow(reason())),
        AppError::Refused(AppRefusal::Usage(reason())),
    ];
    errors.extend(ErrorCode::ALL.map(|code| dispatch_answer(code, None)));
    for limit in [
        "inbox",
        "sender_share",
        "claims",
        "claim_share",
        "open_attempts",
        "storage",
        "record_keys",
        "kept_peers",
        "reply_peers",
        "deny",
        "invite_codes",
        "connect_requests",
        "attempts",
        "a limit these bindings don't know",
    ] {
        let mut answer = dispatch_answer(ErrorCode::QuotaExceeded, None);
        if let AppError::Dispatch(C::Dispatch { current, .. }) = &mut answer {
            *current = serde_json::json!({ "limit": limit });
        }
        errors.push(answer);
    }
    let mut checked = 0;
    for error in errors {
        let waits = PaykitError::Client(error.clone()).is_wait();
        let (case, failure) =
            categorized(PaykitError::Client(error.clone()).into()).expect("categorized");
        if !matches!(case, "outcome_unknown" | "recovery") {
            assert_eq!(case == "retry_later", waits, "{}: {case}", failure.code);
            checked += 1;
        }
        // Behind a kept batch it may have applied; behind an earlier batch nothing of this
        // call was sent. A stop of the wallet stays one either way.
        let kept = AppError::Kept {
            batch_id: [3; 16],
            error: Box::new(error),
        };
        let (kept_case, kept) = categorized(PaykitError::Client(kept).into()).expect("kept");
        let expected = if case == "recovery" {
            "recovery"
        } else {
            "outcome_unknown"
        };
        assert_eq!(
            (kept_case, kept.code.as_str()),
            (expected, failure.code.as_str())
        );
    }
    // The waits and the failures that aren't, each told apart by the table.
    assert!(checked > 40, "{checked}");
}

#[test]
fn test_payment_options_take_only_a_refusal_that_can_be_confirmed() {
    let mut doubt = PaymentDoubt::default();
    doubt.obligation = [9; 32];
    let may_be_paid = |doubt| Refusal::MayBePaid {
        reason: "previous payment".into(),
        doubt,
    };
    let confirming = |refusals: Vec<Refusal>| PaymentOptions {
        confirmed_refusals: refusals
            .into_iter()
            .map(|refusal| std::sync::Arc::new(PaymentRefusal(refusal)))
            .collect(),
        ..PaymentOptions::default()
    };
    let in_doubt = may_be_paid(Some(Box::new(doubt.clone())));
    let options = PayOptions::try_from(confirming(vec![in_doubt.clone()])).expect("confirmed");
    assert_eq!(
        options,
        PayOptions::default().with_may_be_paid_confirmed(doubt)
    );
    for refusal in [
        may_be_paid(None),
        Refusal::AlreadyPaid,
        Refusal::AttemptFailed(Box::new(in_doubt.clone())),
    ] {
        let refused = PayOptions::try_from(confirming(vec![in_doubt.clone(), refusal]));
        let error = refused.expect_err("not confirmable").to_string();
        assert!(error.contains("payment confirmation"), "{error}");
    }
}
