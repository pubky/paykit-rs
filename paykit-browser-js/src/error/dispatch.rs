//! The case and the code of each failure of the Dispatch client.

use pubky_dispatch_client::app::{AppError, PushRelayError, Refusal as AppRefusal};
use pubky_dispatch_client::error::{ClientError, TransportError};
use pubky_dispatch_core::http::{ErrorCode, Retry};

use super::Category::{self, *};
use super::{failure, DispatchRefusal, WalletFailure};

/// A Dispatch client failure this version doesn't know.
const CLIENT_UNCLASSIFIED: (Category, &str) = (OutcomeUnknown, "client_unclassified");

// A failure that comes after the request left the device is `RetryLater` only where calling
// again is safe whatever the first request did. Some requests the Dispatch client sends outside
// a kept batch are safe to repeat only while the first is outstanding (Dispatch wire 7.4.3,
// 7.4.7), and a failure doesn't name its request, so each such failure is `OutcomeUnknown`.

/// An answer whose response signature doesn't verify, or whose signed headers don't read:
/// nothing of it was used, its status included (Dispatch wire 7.1).
const SENT_UNVERIFIED: (Category, &str) = (OutcomeUnknown, "bad_service_signature");

/// The longest wait a push relay's `retry_after` asks for that is passed on: one hour. The
/// relay is trusted less than the wallet's Dispatch service, whose wait passes uncapped.
const PUSH_RELAY_RETRY_AFTER_MAX_MS: u64 = 3_600_000;

/// The case, code and Dispatch details of a failure of the Dispatch client.
pub(super) fn client_failure(error: &AppError) -> (Category, WalletFailure) {
    let (mut category, mut failure) = match error.unkept() {
        // Retired before its first handoff, nothing of it applied: the same call passes later.
        AppError::ExpiredUnsent => failure(RetryLater, "expired_unsent"),
        // Reached only behind a kept batch: the commit failed after the batch was kept.
        AppError::Store(_) => failure(OutcomeUnknown, "store_after_kept"),
        AppError::Protocol(_) => failure(OutcomeUnknown, "protocol_store"),
        AppError::Transport(transport) => {
            let (category, code) = transport_case(transport);
            failure(category, code)
        }
        AppError::NotAnsweringAsAccount { .. } => failure(RetryLater, "account_not_answering"),
        // Data that doesn't verify, from the store or from an answer to this call, which may
        // have taken effect: the error doesn't tell which.
        AppError::InvalidData(_) => failure(OutcomeUnknown, "invalid_data"),
        AppError::Alarm(_) => failure(Recovery, "alarm"),
        AppError::Refused(refusal) => {
            let (category, code) = app_refusal_case(refusal);
            failure(category, code)
        }
        AppError::Dispatch(answer) => answer_failure(answer),
        AppError::PushRelay(relay) => push_relay_failure(relay),
        _ => failure(CLIENT_UNCLASSIFIED.0, CLIENT_UNCLASSIFIED.1),
    };
    // Of a code the pinned client doesn't know, the text as it came: the client takes only 1 to
    // 64 characters `a` to `z`, `0` to `9` and `_` as one (Dispatch wire 7.6).
    failure.service_code = error.code_text().map(Into::into);
    failure.kept_batch = error.kept_batch();
    failure.dispatch_refusal = DispatchRefusal::of(error);
    // A stop of the wallet as a whole keeps its case.
    if category != Recovery {
        if failure.kept_batch.is_some() {
            // A batch kept for this call may have applied: reconcile before trying again.
            category = OutcomeUnknown;
        } else if matches!(error, AppError::Ahead { .. }) {
            // The resend of a batch kept from an earlier call failed first: nothing of this
            // call was kept or sent, since no write overtakes a kept batch.
            category = NotSent;
        }
    }
    (category, failure)
}

/// A failure of the Dispatch client's base client, with the wait and the quota it names.
fn answer_failure(error: &ClientError) -> (Category, WalletFailure) {
    let limit = match error {
        ClientError::Dispatch {
            code: ErrorCode::QuotaExceeded,
            current,
            ..
        } => current.get("limit").and_then(|limit| limit.as_str()),
        _ => None,
    };
    let (category, code) = base_client_case(error, limit);
    let (category, mut failure) = failure(category, code);
    failure.quota_limit = limit.and_then(known_quota_limit);
    match error {
        // A refusal whose code the client doesn't know asks for no later try (Dispatch wire
        // 7.6).
        ClientError::UnknownCode { .. } if error.retry().is_none() => {}
        ClientError::Dispatch { retry_after, .. }
        | ClientError::UnknownCode { retry_after, .. }
        | ClientError::BodyUnread { retry_after, .. } => {
            failure.retry_after_ms = retry_after.map(|s| s.saturating_mul(1000));
        }
        _ => {}
    }
    (category, failure)
}

/// The case and the code of a failure of the Dispatch client's base client, where `limit` is
/// the one a full quota names.
fn base_client_case(error: &ClientError, limit: Option<&str>) -> (Category, String) {
    use ClientError as C;
    let (category, code) = match error {
        C::Dispatch {
            code: ErrorCode::QuotaExceeded,
            ..
        } => quota_case(limit),
        C::Dispatch { code, .. } => {
            return (
                service_category(*code),
                format!("dispatch_{}", code.as_str()),
            )
        }
        // A verified refusal with a code the pinned client doesn't know, read by its status
        // (Dispatch wire 7.6). One that asks for a later try is a wait. Any other is final for
        // nothing: the request went out, so it is never `NotSent`.
        C::UnknownCode { .. } if error.retry().is_some() => (RetryLater, "dispatch_unknown_wait"),
        C::UnknownCode { .. } => (OutcomeUnknown, "dispatch_unknown_refusal"),
        C::OwnRecoveryRequired { .. } => (Recovery, "own_recovery_required"),
        // Signed by the service and not verifying: evidence handled as a rollback.
        C::Chain(_) => (Recovery, "chain"),
        // A display read is owed first, and nothing was sent.
        C::DisplayReadPending => (NotSent, "display_read_pending"),
        C::Transport(transport) => transport_case(transport),
        C::BadServiceSignature { .. } => SENT_UNVERIFIED,
        // A public read outside its window: a read, so calling again is safe.
        C::StaleAnswer { .. } => (RetryLater, "stale_answer"),
        // An error answer given before the request's body was read binds the request without
        // its body, so it is final for nothing (Dispatch wire 7.1). The client gives it for
        // these three codes only.
        C::BodyUnread {
            code: ErrorCode::TooLarge | ErrorCode::RateLimited | ErrorCode::NotFound,
            ..
        } => (OutcomeUnknown, "body_unread"),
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

/// The case a Dispatch service's error answer calls for, by the Retry column of Dispatch spec
/// 6.4, so a code this version doesn't name takes the case of its rule. An error answer applied
/// nothing: it is `RetryLater` only where the same request passes later as it is, and `NotSent`
/// where the app does something first.
fn service_category(code: ErrorCode) -> Category {
    match (code, code.retry()) {
        // The app's certificate or its place in the identity ended: stop and recover.
        (ErrorCode::NotCurrent | ErrorCode::CertExpired, _) | (_, Retry::HeldForNextGeneration) => {
            Recovery
        }
        // The certificate lacks the permission: the user approves a wider one.
        (ErrorCode::PermissionMissing, _) => NeedsUser,
        // The recipient may admit the sender later, a smaller request fits, or a delivery after
        // a `receive` reads the current `identity.json`.
        (ErrorCode::NotAdmitted | ErrorCode::TooLarge | ErrorCode::StaleIdentity, _) => NotSent,
        (_, Retry::No) => Permanent,
        (_, Retry::Yes | Retry::AfterRetryAfter | Retry::WithNewTimestamp | Retry::AfterReread) => {
            RetryLater
        }
        (
            _,
            Retry::AfterKeyBundle
            | Retry::AfterResigning
            | Retry::AfterResealing
            | Retry::AfterDeliveringIdentity
            | Retry::AtNextService
            | Retry::WhenLimitFrees,
        ) => NotSent,
    }
}

/// The limit names of Dispatch wire 9.3.
pub(crate) const QUOTA_LIMITS: [&str; 13] = [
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
];

/// A limit name of Dispatch wire 9.3, as this crate's own text: a name the answer gives that
/// isn't one of them is never passed on, since the answer's text is the service's.
fn known_quota_limit(limit: &str) -> Option<&'static str> {
    QUOTA_LIMITS.into_iter().find(|known| *known == limit)
}

/// The case a full quota calls for, by the limit the answer names and what frees it (Dispatch
/// wire 9.3).
fn quota_case(limit: Option<&str>) -> (Category, &'static str) {
    match limit {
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
        // A limit this version doesn't know: shown, never retried by itself.
        _ => (NeedsUser, "dispatch_quota_exceeded"),
    }
}

/// The case and the code of a failure of the transport: one that sent nothing keeps its
/// cause's code, and one once the request may have gone out is `OutcomeUnknown`.
fn transport_case(error: &TransportError) -> (Category, &'static str) {
    use TransportError as T;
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
        // No answer came to a request that may have gone out.
        T::Timeout | T::GaveWay | T::Other(_) => (OutcomeUnknown, "transport_no_answer"),
        // The request went out and its answer was larger than the transport takes.
        T::TooLarge(_) => (OutcomeUnknown, "transport_answer_too_large"),
        T::UnreadableSignedHeader { .. } => SENT_UNVERIFIED,
        _ => CLIENT_UNCLASSIFIED,
    }
}

/// The case and the code of a rule of the Dispatch client's app layer that refused a call.
fn app_refusal_case(refusal: &AppRefusal) -> (Category, &'static str) {
    match refusal {
        AppRefusal::Stopped => (Recovery, "stopped"),
        AppRefusal::Left => (Recovery, "left"),
        AppRefusal::Gone => (Recovery, "gone"),
        AppRefusal::Paused => (Recovery, "paused"),
        AppRefusal::RecoveryRequired { .. } => (Recovery, "recovery_required"),
        AppRefusal::Certificate { .. } => (Recovery, "certificate_refused"),
        AppRefusal::Approval(_) => (Permanent, "approval_refused"),
        AppRefusal::BackupNamingKey => (Recovery, "backup_naming_key"),
        // A read or an answer still owed: it clears with no one acting.
        AppRefusal::NotNow(_) => (RetryLater, "client_not_now"),
        // The call's own batch is kept unsent behind earlier ones, so it may still apply.
        AppRefusal::KeptBatchesAhead(_) => (OutcomeUnknown, "kept_batches_ahead"),
        AppRefusal::Usage(_) => (NotSent, "client_usage"),
        AppRefusal::CarriedTooLarge { .. } => (NotSent, "carried_too_large"),
        AppRefusal::DutiesTooLarge { .. } => (NotSent, "duties_too_large"),
        // The user unblocks enough peers to make room, then the recovery is followed again.
        AppRefusal::DenyListFull { .. } => (NeedsUser, "deny_list_full"),
        AppRefusal::WontDeliver(_) => (Permanent, "wont_deliver"),
        _ => CLIENT_UNCLASSIFIED,
    }
}

/// A failure of the push relay a registration went to.
fn push_relay_failure(error: &PushRelayError) -> (Category, WalletFailure) {
    match error {
        // The push key holds all the handles the relay keeps: only a rotation helps.
        PushRelayError::Refused {
            status: Some(429), ..
        } => failure(NeedsUser, "push_relay_quota_exceeded"),
        // A lasting refusal after the service start applied: the host registers with new inputs.
        relay if relay.is_refusal() => failure(NeedsUser, "push_relay_refused"),
        // The same call gets the same answer, larger than the transport takes.
        PushRelayError::Transport(transport @ TransportError::TooLarge(_)) => {
            let (category, code) = transport_case(transport);
            failure(category, code)
        }
        // Any other failure may pass: the relay may come back.
        relay => {
            let (category, mut failure) = failure(RetryLater, "push_relay_unavailable");
            failure.retry_after_ms = relay
                .retry_after()
                .map(|s| s.saturating_mul(1000).min(PUSH_RELAY_RETRY_AFTER_MAX_MS));
            (category, failure)
        }
    }
}
