//! The errors of this crate against those of the Swift and Kotlin bindings (`paykit-ffi`) and
//! against the host guide's "Wallet errors" table: one SDK error comes as the same case, code
//! and details in every binding. Native only, as `paykit-ffi` is.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::{BTreeMap, BTreeSet};

use paykit_browser_js::error::{PaymentRefusal, SettlementWarningOutcome, WalletError};
use paykit_browser_js::refusals::Refusals;
use paykit_browser_js::views::refusal::RefusalView;
use paykit_lib::PaymentEndpointIdentifier;
use paykit_sdk::{
    HeldForUserReason as Held, ListingRetry, NotNowReason as Wait, PayOptions, PaykitError,
    RailError, RecoveryReason, Refusal,
};
use pubky_dispatch_client::app::{
    Alarm, AppError, PushRelayError, Refusal as AppRefusal, StoreFailure, WontDeliver,
};
use pubky_dispatch_client::error::{ClientError, StoreError, TransportError};
use pubky_dispatch_core::http::ErrorCode;

/// Every refusal of a payment a test outside the SDK can build, with `text` wherever it takes
/// outside text.
fn refusals(text: &str) -> Vec<Refusal> {
    let text = || text.to_owned();
    let may_be_paid = |doubt| Refusal::MayBePaid {
        reason: text(),
        doubt,
    };
    let mut refusals = vec![
        may_be_paid(Some(Box::default())),
        may_be_paid(None),
        Refusal::LossChanged { decisive: None },
        Refusal::Divergent { records: vec![] },
        Refusal::MaybeCredited,
        Refusal::SettlementBucketFull { bucket: 23 },
        Refusal::PeriodNotStarted,
        Refusal::IdentityUnconfirmed,
        Refusal::ScopeMissing(text()),
        Refusal::NotSubscribed,
        Refusal::WaitingForList {
            device_clock_behind: false,
        },
        Refusal::WaitingForList {
            device_clock_behind: true,
        },
        Refusal::DispatchUnavailable(text()),
        Refusal::PaymentInProgress,
        Refusal::BeingHandledByOtherWallet,
        Refusal::IdentityUnavailable(text()),
        Refusal::AttemptedPeriodsFull,
        Refusal::NoDestination(text()),
        Refusal::UnsupportedEndpoint(text()),
        Refusal::EndpointReused {
            identifier: PaymentEndpointIdentifier::parse("btc-onchain").unwrap(),
        },
        Refusal::Destination(text()),
        Refusal::Label(text()),
        Refusal::Recurring,
        Refusal::Usage(text()),
        Refusal::MessageTooLarge {
            kind: text(),
            rule: text(),
        },
        Refusal::AlreadyAccepted,
        Refusal::NoPrivateLists,
        Refusal::NotFound,
        Refusal::Rejected,
        Refusal::Cancelled,
        Refusal::AllowanceEnded,
        Refusal::AllowanceConflicted,
        Refusal::AlreadyPaid,
        Refusal::DeadlinePassed,
        Refusal::PaymentTimeOutside { paid_at_ms: 42 },
        Refusal::Subscribed,
        Refusal::ManualOnly,
        Refusal::NotAutomatic(text()),
        Refusal::NotCurrent(text()),
        Refusal::AppRemoved,
        Refusal::RecordHeld(text()),
        Refusal::RecoveryNeeded(RecoveryReason::PayerPassOwed),
    ];
    refusals.extend(
        [
            Wait::RecordsUnlisted {
                retry: ListingRetry::Receive,
            },
            Wait::RecordsNotListed,
            Wait::ScopeKeysAwaited,
            Wait::ValueAwaitsKey,
            Wait::FloorUnreadable,
            Wait::EndpointChangeUntold,
            Wait::RecordReadOwed,
            Wait::RecordRenewalRefused,
            Wait::FloorRaiseWaiting,
            Wait::NoServiceTime("fixed"),
            Wait::ReadAgain("fixed"),
            Wait::EarlierWriteUnresolved("fixed"),
            Wait::CallAgain("fixed"),
            Wait::WaitEnded,
            Wait::AllowanceLimit { limit: text() },
        ]
        .map(Refusal::NotNow),
    );
    refusals.extend(
        [
            Held::CounterpartyBlocked("fixed"),
            Held::HeldFromAutomatic,
            Held::ActivityBaseChanged,
            Held::CancellationOrderUnknown,
            Held::PublicationConflict(text()),
            Held::RecordUnreadable("fixed"),
            Held::AllowanceNotResumedAfterRestore,
            Held::AllowanceExecutionHeld("fixed"),
            Held::AttemptCheck("fixed"),
            Held::ReloadRequired,
            Held::DispatchClient(text()),
            Held::Unresolved("fixed"),
            Held::PendingProposalsFull,
            Held::AllowanceLedgerFull,
            Held::AnswerOutcomeUnknown,
            Held::PublicEndpointChanged,
            Held::DestinationChanged,
        ]
        .map(Refusal::HeldForUser),
    );
    // A failed attempt comes as its cause: one of each case, and one inside another.
    for cause in [
        Refusal::IdentityUnavailable(text()),
        Refusal::Destination(text()),
        Refusal::NotCurrent(text()),
        Refusal::DeadlinePassed,
        Refusal::HeldForUser(Held::DispatchClient(text())),
        Refusal::AttemptFailed(Box::new(Refusal::RecordHeld(text()))),
    ] {
        refusals.push(Refusal::AttemptFailed(Box::new(cause)));
    }
    refusals
}

/// An error answer of the Dispatch service.
fn answer(
    code: ErrorCode,
    text: &str,
    current: serde_json::Value,
    retry_after: Option<u64>,
) -> AppError {
    AppError::Dispatch(ClientError::Dispatch {
        status: code.status(),
        code,
        message: text.to_owned(),
        current,
        known_version: None,
        retry_after,
        head_present: false,
    })
}

fn full_quota(limit: &str, text: &str) -> AppError {
    let current = serde_json::json!({ "limit": limit });
    answer(ErrorCode::QuotaExceeded, text, current, None)
}

/// Every kind of Dispatch client failure a test can build, with `text` wherever it takes
/// outside text. Left out: a bare store failure, which comes as `Storage`.
fn client_failures(text: &str) -> Vec<AppError> {
    let owned = || text.to_owned();
    let mut failures: Vec<_> = ErrorCode::ALL
        .into_iter()
        .map(|code| answer(code, text, serde_json::json!(text), Some(3)))
        .collect();
    failures.extend(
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
            text,
        ]
        .map(|limit| full_quota(limit, text)),
    );
    let transports = || {
        [
            TransportError::Connect(owned()),
            TransportError::Timeout,
            TransportError::GaveWay,
            TransportError::Other(owned()),
            TransportError::FirstSendUnavailable,
            TransportError::FirstSendExpired,
            TransportError::Refused(owned()),
            TransportError::InvalidRequest(owned()),
            TransportError::TooLarge(1),
            TransportError::UnreadableSignedHeader { status: 503 },
        ]
    };
    failures.extend(transports().map(AppError::Transport));
    failures.extend(transports().map(|e| AppError::Dispatch(ClientError::Transport(e))));
    failures.extend(transports().map(|e| AppError::PushRelay(PushRelayError::Transport(e))));
    for status in [400, 403, 404, 408, 409, 425, 429, 500, 503] {
        failures.push(AppError::Dispatch(ClientError::UnknownCode {
            status,
            code: "a_later_code".into(),
            retry_after: Some(3),
        }));
    }
    for code in [
        ErrorCode::TooLarge,
        ErrorCode::RateLimited,
        ErrorCode::NotFound,
        // The client gives no other, and one it did give would be unknown.
        ErrorCode::Conflict,
    ] {
        failures.push(AppError::Dispatch(ClientError::BodyUnread {
            status: code.status(),
            code,
            retry_after: Some(7),
        }));
    }
    failures.extend(
        [
            ClientError::OwnRecoveryRequired { generation: 1 },
            ClientError::DisplayReadPending,
            ClientError::BadServiceSignature { status: 502 },
            ClientError::StaleAnswer { server_time_ms: 0 },
            ClientError::InvalidResponse(owned()),
            ClientError::BodyOverCap { cap: 1 },
            ClientError::Unpinned,
            ClientError::Usage(owned()),
            ClientError::Core(pubky_dispatch_core::Error::Invalid(owned())),
        ]
        .map(AppError::Dispatch),
    );
    failures.extend(
        [
            AppRefusal::Stopped,
            AppRefusal::Left,
            AppRefusal::Gone,
            AppRefusal::Paused,
            AppRefusal::RecoveryRequired { generation: 1 },
            AppRefusal::Certificate {
                protocol: owned(),
                reason: owned(),
            },
            AppRefusal::Approval(owned()),
            AppRefusal::BackupNamingKey,
            AppRefusal::NotNow(owned()),
            AppRefusal::Usage(owned()),
            AppRefusal::CarriedTooLarge {
                duty_events: 1,
                owed_calls: 0,
            },
            AppRefusal::DutiesTooLarge { duty_events: 1 },
            AppRefusal::DenyListFull { over: 1 },
            AppRefusal::WontDeliver(WontDeliver::GivenUp),
        ]
        .map(AppError::Refused),
    );
    for status in [None, Some(400), Some(429)] {
        failures.push(AppError::PushRelay(PushRelayError::Refused {
            status,
            reason: owned(),
        }));
    }
    for retry_after in [None, Some(2), Some(3_600), Some(3_601), Some(u64::MAX)] {
        failures.push(AppError::PushRelay(PushRelayError::Unavailable {
            status: Some(503),
            retry_after,
            reason: owned(),
        }));
    }
    failures.extend([
        AppError::ExpiredUnsent,
        AppError::InvalidData(owned()),
        AppError::NotAnsweringAsAccount { since_ms: 0 },
        AppError::Alarm(Alarm::Rollback { reason: owned() }),
    ]);
    failures
}

/// Every SDK error a test can build that comes with a code, with `text` wherever it takes
/// outside text.
fn failures(text: &str) -> Vec<PaykitError> {
    let owned = || text.to_owned();
    let kept = |error| {
        PaykitError::Client(AppError::Kept {
            batch_id: [9; 16],
            error: Box::new(error),
        })
    };
    let mut failures: Vec<_> = refusals(text)
        .into_iter()
        .map(PaykitError::Refused)
        .collect();
    for failure in client_failures(text) {
        failures.push(PaykitError::Client(failure.clone()));
        failures.push(PaykitError::PublicEndpointChangePending(failure.clone()));
        failures.push(kept(failure));
    }
    let store = StoreError::Unavailable;
    failures.push(kept(AppError::Store(store.clone())));
    failures.push(kept(AppError::Protocol(StoreFailure::of_entry(store))));
    for storage in [
        PaykitError::from(StoreError::Unavailable),
        PaykitError::from(StoreError::Unknown),
        PaykitError::Conflict(owned()),
    ] {
        failures.push(PaykitError::SettlementNoticeUnavailable {
            bucket: 176,
            submission: Box::new(full_quota("record_keys", text)),
            storage: Box::new(storage),
        });
    }
    failures.extend([
        PaykitError::Rail(RailError::Unavailable(owned())),
        PaykitError::Rail(RailError::Refused(owned())),
        PaykitError::Rail(RailError::InvalidSelection(owned())),
        PaykitError::Homeserver(TransportError::Connect(owned())),
        PaykitError::Conflict(owned()),
        PaykitError::MaybeSent(StoreError::Unknown),
        PaykitError::Lib(paykit_lib::Error::Invalid(owned())),
        PaykitError::Lib(paykit_lib::Error::Validation(owned())),
    ]);
    failures
}

/// What a host reads of a failure, in either binding.
#[derive(Debug, PartialEq)]
struct Seen {
    case: &'static str,
    code: String,
    context: String,
    service_code: Option<String>,
    retry_after_ms: Option<u64>,
    quota_limit: Option<String>,
    settlement_bucket: Option<u16>,
    /// Whether the settlement warning may be saved.
    settlement_warning_unknown: Option<bool>,
    kept_batch: Option<Vec<u8>>,
    dispatch_refusal: bool,
    /// The refusal's text, and its cause's for a failed attempt.
    refusal: Option<(String, Option<String>)>,
}

fn seen(error: &WalletError) -> Seen {
    let failure = error.failure().expect("a failure with a code");
    Seen {
        case: error.case(),
        code: failure.code.clone(),
        context: failure.context.clone(),
        service_code: failure.service_code.clone(),
        retry_after_ms: failure.retry_after_ms,
        quota_limit: failure.quota_limit.map(str::to_owned),
        settlement_bucket: failure.settlement_bucket,
        settlement_warning_unknown: failure
            .settlement_warning
            .map(|outcome| outcome == SettlementWarningOutcome::OutcomeUnknown),
        kept_batch: failure.kept_batch.map(Vec::from),
        dispatch_refusal: failure.dispatch_refusal.is_some(),
        refusal: failure.refusal.as_ref().map(|refusal| {
            let cause = refusal.attempted_failure();
            (refusal.reason(), cause.map(|cause| cause.reason()))
        }),
    }
}

fn seen_in_ffi(error: &paykit::WalletError) -> Seen {
    use paykit::WalletError as E;
    let (case, failure) = match error {
        E::NeedsUser { failure } => ("NeedsUser", failure),
        E::RetryLater { failure } => ("RetryLater", failure),
        E::OutcomeUnknown { failure } => ("OutcomeUnknown", failure),
        E::NotSent { failure } => ("NotSent", failure),
        E::Permanent { failure } => ("Permanent", failure),
        E::Recovery { failure } => ("Recovery", failure),
        other => panic!("no code: {other:?}"),
    };
    Seen {
        case,
        code: failure.code(),
        context: failure.context(),
        service_code: failure.service_code(),
        retry_after_ms: failure.retry_after_ms(),
        quota_limit: failure.quota_limit(),
        settlement_bucket: failure.settlement_bucket(),
        settlement_warning_unknown: failure
            .settlement_warning_outcome()
            .map(|outcome| matches!(outcome, paykit::SettlementWarningOutcome::OutcomeUnknown)),
        kept_batch: failure.kept_batch(),
        dispatch_refusal: failure.dispatch_refusal().is_some(),
        refusal: failure.refusal().map(|refusal| {
            let cause = refusal.attempted_failure();
            (refusal.reason(), cause.map(|cause| cause.reason()))
        }),
    }
}

#[test]
fn test_errors_come_as_in_the_other_bindings() {
    // The SDK's error isn't `Clone`: the same list is built for each.
    for (ours, theirs) in failures("reason").into_iter().zip(failures("reason")) {
        let text = format!("{ours:?}");
        assert_eq!(
            seen(&ours.into()),
            seen_in_ffi(&theirs.into()),
            "for {text}"
        );
    }
}

/// The codes by which `paykit-ffi` takes an error as one that refuses the app. They are read from
/// its source, as its `refuses_app` is its own.
fn ffi_codes_refusing_the_app() -> BTreeSet<&'static str> {
    let (_, method) = include_str!("../../paykit-ffi/src/error.rs")
        .split_once("fn refuses_app(")
        .expect("paykit-ffi has a `refuses_app`");
    let (body, _) = method.split_once("\n    }\n").expect("the method ends");
    // What is between two quotes is every second part.
    body.split('"').skip(1).step_by(2).collect()
}

/// The tests of the views have the other refusals a user may confirm, which only a wallet makes.
#[test]
fn test_errors_give_a_reference_to_each_refusal_a_payment_can_confirm() {
    let mut refusals = Refusals::default();
    let mut confirmable = 0;
    for refusal in self::refusals("outside text") {
        // Of a failed attempt, the user confirms the cause.
        let mut asked = &refusal;
        while let Refusal::AttemptFailed(cause) = asked {
            asked = cause;
        }
        let confirmed = PayOptions::default().confirm_refusal(asked);
        confirmable += usize::from(confirmed);
        let view = RefusalView::new(&PaymentRefusal::from(refusal.clone()), &mut refusals);
        assert_eq!(view.reference.is_some(), confirmed, "{refusal:?}");
    }
    assert_eq!(confirmable, 1);
}

#[test]
fn test_errors_that_refuse_the_app_are_those_of_the_other_bindings() {
    let expected = ffi_codes_refusing_the_app();
    assert_eq!(expected.len(), 5, "{expected:?}");
    let mut refusing = BTreeSet::new();
    for error in failures("reason") {
        let error = WalletError::from(error);
        let code = &error.failure().expect("a failure with a code").code;
        assert_eq!(
            error.refuses_app(),
            expected.contains(code.as_str()),
            "{code}"
        );
        if error.refuses_app() {
            refusing.insert(code.clone());
        }
    }
    // Each of them was there to be told apart.
    assert!(refusing.iter().eq(&expected), "{refusing:?}");
    assert!(!WalletError::Closed.refuses_app());
}

#[test]
fn test_errors_not_joined_and_bare_store_failures_come_as_in_the_other_bindings() {
    let not_joined = || AppError::Refused(AppRefusal::NotJoined);
    assert!(matches!(not_joined().into(), WalletError::NotJoined));
    assert!(matches!(
        not_joined().into(),
        paykit::WalletError::NotJoined
    ));

    for error in [
        StoreError::InUse,
        StoreError::NotOwner,
        StoreError::Unavailable,
        StoreError::Unknown,
        StoreError::Full,
        StoreError::Corrupt,
        StoreError::TooLarge { size: 2, cap: 1 },
        StoreError::Other("reason".into()),
    ] {
        // Bare, from the client's store and from a protocol's.
        for client in [
            AppError::Store(error.clone()),
            AppError::Protocol(StoreFailure::unavailable(error.clone())),
        ] {
            let WalletError::Storage { failure: ours } = client.clone().into() else {
                panic!("{error:?} isn't a storage failure here");
            };
            let paykit::WalletError::Storage { failure: theirs } = client.into() else {
                panic!("{error:?} isn't a storage failure there");
            };
            assert_eq!(format!("{ours:?}"), format!("{theirs:?}"), "{error:?}");
        }
    }
}

#[test]
fn test_errors_show_no_outside_text() {
    let sentinel = "SENTINEL-outside-text";
    for error in failures(sentinel) {
        let error = WalletError::from(error);
        let failure = error.failure().expect("a failure with a code");
        let seen = format!("{:?}", seen(&error));
        for shown in [error.to_string(), format!("{error:?}"), seen] {
            assert!(!shown.contains(sentinel), "{}: {shown}", failure.code);
        }
    }
    let storage = WalletError::from(StoreError::Other(sentinel.into()));
    assert!(!format!("{storage} {storage:?}").contains(sentinel));
}

/// The codes of the guide's table that no error here gives.
const NOT_BUILT_HERE: [&str; 28] = [
    // The evidence of these refusals can only be built inside the SDK.
    "allowance_confirmation_needed",
    "blocked",
    "held_after_restore",
    "list_delivery_unknown",
    "priced_by_rate",
    "transfer",
    // The client's own evidence, or a kind this version doesn't know.
    "chain",
    "held_for_user",
    "kept_batches_ahead",
    "method_unclassified",
    "not_now",
    "recovery_needed",
    "unclassified",
    "unknown",
    // Answers of one call of the other bindings each, which this crate doesn't have.
    "account_start_unfinished",
    "backup_outdated",
    "backup_unusable",
    "device_clock_off",
    "label_taken",
    "push_not_registered",
    "swap_not_fundable",
    "swap_not_offered",
    "swap_provider_equivocated",
    "swap_quote_invalid",
    "swap_quote_unanswered",
    "swap_quote_used",
    "swap_record_unreadable",
    "swap_resolved",
];

/// The guide's table of codes: each with the case it comes as.
fn guide_rows() -> BTreeMap<&'static str, &'static str> {
    let guide = include_str!("../../docs/paykit-host-guide.md");
    let (_, section) = guide
        .split_once("\n## Wallet errors\n")
        .expect("the host guide has a Wallet errors section");
    let section = section.split("\n## ").next().unwrap_or_default();
    section
        .lines()
        .filter_map(|line| {
            // Code, from, case, what the host does. The table of cases above has fewer columns.
            let cells: Vec<_> = line.split('|').map(str::trim).collect();
            let [_, code, _, case, _, _] = cells[..] else {
                return None;
            };
            let code = code.strip_prefix('`')?.strip_suffix('`')?;
            Some((code, case.trim_matches('`')))
        })
        .collect()
}

#[test]
fn test_errors_match_the_host_guide_table() {
    let guide = guide_rows();
    let mut given = BTreeSet::new();
    for error in failures("reason") {
        let seen = seen(&error.into());
        let Some(case) = guide.get(seen.code.as_str()) else {
            panic!("the guide has no row for {}", seen.code);
        };
        // A batch kept for the call may still apply, whatever its failure alone would mean.
        let expected = match *case {
            "as its cause" => seen.case,
            case if seen.kept_batch.is_some() && case != "Recovery" => "OutcomeUnknown",
            case => case,
        };
        assert_eq!(seen.case, expected, "{}", seen.code);
        given.insert(seen.code);
    }
    let missing: BTreeSet<_> = guide
        .keys()
        .copied()
        .filter(|code| !given.contains(*code))
        .collect();
    assert_eq!(missing, BTreeSet::from(NOT_BUILT_HERE));
}
