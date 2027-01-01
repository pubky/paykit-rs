//! The rules that hold across codes. `tests/errors.rs` compares every code with the other
//! bindings and the host guide.

use super::*;
use pubky_dispatch_client::error::{ClientError, TransportError};
use pubky_dispatch_core::http::ErrorCode;

fn kept(error: AppError) -> AppError {
    AppError::Kept {
        batch_id: [9; 16],
        error: Box::new(error),
    }
}

fn answer(code: ErrorCode, current: serde_json::Value, retry_after: Option<u64>) -> AppError {
    AppError::Dispatch(ClientError::Dispatch {
        status: code.status(),
        code,
        message: "outside text".into(),
        current,
        known_version: None,
        retry_after,
        head_present: false,
    })
}

/// The case, the code and the failure of `error`.
fn sorted(error: impl Into<WalletError>) -> (&'static str, WalletFailure) {
    let error = error.into();
    let failure = error.failure().expect("a failure with a code").clone();
    (error.case(), failure)
}

#[test]
fn test_error_context_is_the_code_and_fixed_words() {
    let (case, failure) = sorted(AppError::Transport(TransportError::Connect(
        "outside text".into(),
    )));
    assert_eq!((case, failure.code.as_str()), ("RetryLater", "transport"));
    assert_eq!(failure.context, "transport: a later call can succeed");
}

#[test]
fn test_error_kept_batch_makes_the_outcome_unknown() {
    let refused = || AppError::Refused(AppRefusal::Usage("rule".into()));
    let (case, bare) = sorted(refused());
    assert_eq!((case, bare.kept_batch), ("NotSent", None));
    let (case, failure) = sorted(kept(refused()));
    assert_eq!((case, failure.code), ("OutcomeUnknown", bare.code));
    assert_eq!(failure.kept_batch, Some([9; 16]));
    assert!(matches!(
        failure
            .dispatch_refusal
            .as_ref()
            .map(DispatchRefusal::client),
        Some(AppRefusal::Usage(_))
    ));
}

#[test]
fn test_error_recovery_keeps_its_case_behind_a_kept_batch() {
    let (case, failure) = sorted(kept(AppError::Refused(AppRefusal::Stopped)));
    assert_eq!((case, failure.code.as_str()), ("Recovery", "stopped"));
    assert_eq!(failure.kept_batch, Some([9; 16]));
}

#[test]
fn test_error_store_failure_is_storage_only_without_a_kept_batch() {
    let store = || AppError::Store(StoreError::Unknown);
    assert!(matches!(
        WalletError::from(store()),
        WalletError::Storage {
            failure: StorageError::Unknown
        }
    ));
    let (case, failure) = sorted(kept(store()));
    assert_eq!(
        (case, failure.code.as_str()),
        ("OutcomeUnknown", "store_after_kept")
    );
}

#[test]
fn test_error_before_the_call_wrote_an_unknown_outcome_is_not_sent() {
    let timeout = || AppError::Transport(TransportError::Timeout);
    let (case, failure) = sorted(WalletError::from(timeout()).before_the_call_wrote());
    assert_eq!(case, "NotSent");
    assert_eq!(
        failure.context,
        "transport_no_answer: no payment or message went out"
    );
    // A batch kept for the call may still apply.
    let (case, failure) = sorted(WalletError::from(kept(timeout())).before_the_call_wrote());
    assert_eq!(case, "OutcomeUnknown");
    assert_eq!(
        failure.context,
        "transport_no_answer: the call may have taken effect"
    );
    // Every other case stays.
    for error in [
        AppError::ExpiredUnsent,
        AppError::Refused(AppRefusal::Gone),
        AppError::Store(StoreError::Unknown),
    ] {
        let error = WalletError::from(error);
        let case = error.case();
        assert_eq!(error.before_the_call_wrote().case(), case);
    }
}

#[test]
fn test_error_service_answer_keeps_its_code_and_wait() {
    let (case, failure) = sorted(answer(
        ErrorCode::RateLimited,
        serde_json::Value::Null,
        Some(3),
    ));
    assert_eq!(
        (case, failure.code.as_str()),
        ("RetryLater", "dispatch_rate_limited")
    );
    assert_eq!(failure.service_code.as_deref(), Some("rate_limited"));
    assert_eq!(failure.retry_after_ms, Some(3_000));
}

#[test]
fn test_error_unknown_service_code_is_never_read_as_nothing_sent() {
    for (status, sorted_as, code, wait) in [
        (403, "OutcomeUnknown", "dispatch_unknown_refusal", None),
        (503, "RetryLater", "dispatch_unknown_wait", Some(3_000)),
    ] {
        let (case, failure) = sorted(AppError::Dispatch(ClientError::UnknownCode {
            status,
            code: "a_later_code".into(),
            retry_after: Some(3),
        }));
        assert_eq!((case, failure.code.as_str()), (sorted_as, code));
        assert_eq!(failure.service_code.as_deref(), Some("a_later_code"));
        assert_eq!(failure.retry_after_ms, wait);
    }
}

#[test]
fn test_error_quota_limit_is_a_known_name_only() {
    let full = |limit: &str| {
        let current = serde_json::json!({ "limit": limit });
        sorted(answer(ErrorCode::QuotaExceeded, current, None)).1
    };
    assert_eq!(full("storage").quota_limit, Some("storage"));
    let unknown = full("outside text");
    assert_eq!(unknown.code, "dispatch_quota_exceeded");
    assert_eq!(unknown.quota_limit, None);
}

#[test]
fn test_error_failed_attempt_comes_as_its_cause() {
    for (cause, sorted_as) in [
        (Refusal::NotFound, "Permanent"),
        (Refusal::Destination("expired".into()), "NotSent"),
        (Refusal::NotCurrent("removed".into()), "Recovery"),
    ] {
        let (case, failure) = sorted(PaykitError::Refused(Refusal::AttemptFailed(Box::new(
            cause,
        ))));
        assert_eq!((case, failure.code.as_str()), (sorted_as, "attempt_failed"));
        let refusal = failure.refusal.expect("the refusal");
        assert!(matches!(refusal.sdk(), Refusal::AttemptFailed(_)));
        let cause = refusal.attempted_failure().expect("its cause");
        assert!(cause.attempted_failure().is_none());
    }
}

#[test]
fn test_error_unsaved_settlement_warning_names_its_bucket_and_outcome() {
    for (storage, outcome) in [
        (StoreError::Unavailable, SettlementWarningOutcome::Failed),
        (
            StoreError::Unknown,
            SettlementWarningOutcome::OutcomeUnknown,
        ),
    ] {
        let current = serde_json::json!({ "limit": "record_keys" });
        let (case, failure) = sorted(PaykitError::SettlementNoticeUnavailable {
            bucket: 176,
            submission: Box::new(answer(ErrorCode::QuotaExceeded, current, None)),
            storage: Box::new(storage.into()),
        });
        assert_eq!(
            (case, failure.code.as_str()),
            ("NeedsUser", "settlement_warning_unsaved")
        );
        assert_eq!(failure.settlement_bucket, Some(176));
        assert_eq!(failure.settlement_warning, Some(outcome));
    }
    let (_, other) = sorted(PaykitError::Conflict("state".into()));
    assert_eq!(other.settlement_bucket, None);
    assert_eq!(other.settlement_warning, None);
}

#[test]
fn test_error_input_enrollment_and_wallet_answers_have_no_failure() {
    for (error, case, text) in [
        (
            WalletError::InvalidInput { field: "payee" },
            "InvalidInput",
            "invalid payee",
        ),
        (
            WalletError::NotJoined,
            "NotJoined",
            "no wallet with this app id",
        ),
        (WalletError::Closed, "Closed", "the wallet is closed"),
    ] {
        assert_eq!(error.case(), case);
        assert_eq!(error.to_string(), text);
        assert!(error.failure().is_none());
    }
}
