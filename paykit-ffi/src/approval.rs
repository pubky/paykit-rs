//! Wallet enrollment over the original Pubky Auth inbox (Dispatch wire 3.9 and 3.10.1).

mod relay;
#[cfg(test)]
mod tests;

use crate::runtime;
use pubky_dispatch_client::approval::{ApprovalLink, Delivery, Error, Receipt};
use pubky_dispatch_core::enc;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

/// A failure of the approval exchange. Only fixed descriptions and public limits,
/// status codes and times cross the binding. Never log a link, claim or receipt.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum DispatchApprovalError {
    /// The original shared-secret sign-in link is invalid or ambiguous.
    #[error("invalid sign-in link")]
    InvalidLink,
    /// The signed app request failed verification or belongs to another sign-in.
    #[error("invalid app request")]
    InvalidRequest,
    /// The proposed Dispatch origin is invalid.
    #[error("invalid Dispatch origin")]
    InvalidOrigin,
    /// The relay is invalid or outside the wallet's relay policy.
    #[error("invalid approval inbox")]
    InvalidInbox,
    /// The saved progress is invalid or belongs to a different link.
    #[error("invalid approval receipt")]
    InvalidReceipt,
    /// An incoming approval is malformed or inconsistent.
    #[error("invalid approval message")]
    InvalidMessage,
    /// A relay message exceeds its permitted length.
    #[error("approval message too large")]
    Oversized {
        /// Maximum permitted bytes for this message.
        limit: u64,
    },
    /// Cleanup ran out of time. A read timeout instead returns no delivery.
    #[error("approval cleanup timed out")]
    Timeout,
    /// The runtime or transport is unavailable.
    #[error("approval inbox unavailable")]
    Unavailable,
    /// The relay returned a failure. Never repeat an unchanged 413.
    #[error("approval relay returned HTTP {status}")]
    Server {
        /// HTTP status code.
        status: u16,
        /// Minimum wait in milliseconds. Stop if it exceeds the remaining window.
        retry_after_ms: Option<u64>,
    },
    /// The saved retry time has not elapsed. No deletion was attempted.
    #[error("approval cleanup must wait")]
    RetryPending,
}

use DispatchApprovalError as Failure;

/// An unverified signed claim and its receipt. Keep the claim out of generated
/// record descriptions. Never display or log the contents.
#[derive(uniffi::Object)]
pub struct DispatchApproval {
    claim: Zeroizing<Vec<u8>>,
    receipt: DispatchApprovalReceipt,
}

#[uniffi::export]
impl DispatchApproval {
    /// Pass the original bytes to [`crate::WalletEnrollment::accept_approval`]
    /// with the authenticated issuer and original enrollment reference.
    pub fn claim(&self) -> Vec<u8> {
        self.claim.to_vec()
    }

    /// Persist this with acceptance before calling [`dispatch_ack_approval`].
    pub fn receipt(&self) -> DispatchApprovalReceipt {
        self.receipt.clone()
    }
}

/// Store both fields together in protected, integrity-checked storage, bound
/// to the original link and enrollment. Do not edit them or mix deliveries.
#[derive(Clone, uniffi::Record)]
pub struct DispatchApprovalReceipt {
    /// Opaque deletion progress for this link.
    pub progress: Vec<u8>,
    /// Earliest cleanup retry in Unix milliseconds. Stop if the time exceeds
    /// retention. The maximum value means no retry time could be represented.
    pub retry_at_ms: Option<u64>,
}

impl std::fmt::Debug for DispatchApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchApproval").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for DispatchApprovalReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchApprovalReceipt")
            .field("retry_at_ms", &self.retry_at_ms)
            .finish_non_exhaustive()
    }
}

/// The result of acknowledging an already accepted approval (Dispatch wire 3.10.1).
#[derive(uniffi::Enum)]
pub enum DispatchAcknowledgment {
    /// Cleanup succeeded. The saved link and receipt can be removed.
    Complete,
    /// Keep acceptance and retry only cleanup, within retention.
    Incomplete {
        /// Replace the previous receipt in protected storage before retrying.
        receipt: DispatchApprovalReceipt,
        /// Cause of the failure or outstanding delay.
        error: DispatchApprovalError,
    },
}

/// Attach the original [`crate::EnrollmentRequest::signed_request`] and optional
/// Dispatch origin once. The host owns the one-shot grant and validates it with
/// Pubky. Protect the returned link separately from the pending grant state.
/// Only use a signer and public HTTPS inbox authorized by the host.
#[uniffi::export]
pub fn dispatch_auth_url(
    grant_url: String,
    signed_request: Vec<u8>,
    dispatch_origin: Option<String>,
) -> Result<String, DispatchApprovalError> {
    let grant = Zeroizing::new(grant_url);
    let link = ApprovalLink::attach(&grant, &signed_request, dispatch_origin.as_deref())?;
    relay::check(&grant)?;
    Ok(link)
}

/// Read once within a single deadline. A pending result (including a zero
/// wait) permits another read of the same retained inbox. This never consumes
/// the grant or acknowledges the approval (Dispatch wire 3.10.1).
#[uniffi::export]
pub async fn dispatch_await_approval(
    auth_url: String,
    timeout_secs: u32,
) -> Result<Option<Arc<DispatchApproval>>, DispatchApprovalError> {
    let link = Zeroizing::new(auth_url);
    runtime::run_while_waited(move || async move { Ok(read(&link, timeout_secs).await) })
        .await
        .map_err(|_| Failure::Unavailable)?
}

fn open(link: &str) -> Result<ApprovalLink, Failure> {
    let request = ApprovalLink::parse(link)?;
    relay::check(link)?;
    Ok(request)
}

async fn read(link: &str, seconds: u32) -> Result<Option<Arc<DispatchApproval>>, Failure> {
    let request = open(link)?;
    if seconds == 0 {
        return Ok(None);
    }
    let wait = Duration::from_secs(seconds.into());
    let Some(Delivery { claim, receipt }) = request.inbox().read(relay::client()?, wait).await?
    else {
        return Ok(None);
    };
    let progress = Progress {
        link: enc::hash(link.as_bytes()),
        receipt,
    };
    Ok(Some(Arc::new(DispatchApproval {
        claim: Zeroizing::new(claim),
        receipt: progress.save(None)?,
    })))
}

/// Call only after verifying the authenticated issuer, session and claim and
/// durably saving acceptance with the receipt for this exact link. Keep a
/// single acknowledgment in progress. Never repeat installation or obtain
/// another grant for cleanup (Dispatch wire 3.10.1).
#[uniffi::export]
pub async fn dispatch_ack_approval(
    auth_url: String,
    receipt: DispatchApprovalReceipt,
) -> Result<DispatchAcknowledgment, DispatchApprovalError> {
    let link = Zeroizing::new(auth_url);
    let mut progress = Progress::restore(&link, &receipt.progress)?;
    if waiting(receipt.retry_at_ms, now()) {
        return Ok(DispatchAcknowledgment::Incomplete {
            receipt,
            error: Failure::RetryPending,
        });
    }
    let attempt = runtime::run(move || async move {
        let request = match open(&link) {
            Ok(request) => request,
            Err(error) => return Ok(Err(error)),
        };
        let result = match relay::client() {
            Ok(client) => {
                request
                    .inbox()
                    .acknowledge(client, &mut progress.receipt)
                    .await
            }
            Err(error) => Err(error),
        };
        Ok(progress.finish(result, now()))
    })
    .await;
    match attempt {
        Ok(result) => result,
        Err(_) => Ok(DispatchAcknowledgment::Incomplete {
            receipt: DispatchApprovalReceipt {
                retry_at_ms: None,
                ..receipt
            },
            error: Failure::Unavailable,
        }),
    }
}

// Dispatch checks the channel and piece cursor before its first deletion.
// Also bind the local record to the exact saved link, including the app
// request and origin, even if two links name the same inbox.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    link: [u8; 32],
    receipt: Receipt,
}

impl Progress {
    fn restore(link: &str, bytes: &[u8]) -> Result<Self, Failure> {
        let value: Self = serde_json::from_slice(bytes).map_err(|_| Failure::InvalidReceipt)?;
        if value.link != enc::hash(link.as_bytes()) {
            return Err(Failure::InvalidReceipt);
        }
        Ok(value)
    }

    fn save(&self, retry_at_ms: Option<u64>) -> Result<DispatchApprovalReceipt, Failure> {
        Ok(DispatchApprovalReceipt {
            progress: serde_json::to_vec(self).map_err(|_| Failure::InvalidReceipt)?,
            retry_at_ms,
        })
    }

    fn finish(
        &self,
        result: Result<(), Error>,
        now: Option<Duration>,
    ) -> Result<DispatchAcknowledgment, Failure> {
        let error = match result {
            Ok(()) => return Ok(DispatchAcknowledgment::Complete),
            Err(Error::InvalidMessage) => return Err(Failure::InvalidReceipt),
            Err(error) => error,
        };
        // Only the latest response sets a new delay. Old deadlines have
        // already elapsed. Keep the cursor even on timeout or overflow.
        let retry_at_ms = delay(&error).map(|wait| {
            now.and_then(|time| time.checked_add(wait))
                .map(ceil_ms)
                .unwrap_or(u64::MAX)
        });
        Ok(DispatchAcknowledgment::Incomplete {
            receipt: self.save(retry_at_ms)?,
            error: error.into(),
        })
    }
}

fn now() -> Option<Duration> {
    SystemTime::now().duration_since(UNIX_EPOCH).ok()
}

fn waiting(deadline: Option<u64>, now: Option<Duration>) -> bool {
    deadline
        .is_some_and(|ms| ms == u64::MAX || now.is_none_or(|time| time < Duration::from_millis(ms)))
}

fn ceil_ms(time: Duration) -> u64 {
    u64::try_from(time.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
}

fn delay(error: &Error) -> Option<Duration> {
    match error {
        Error::Server { retry_after, .. } => error.backoff().or(*retry_after),
        _ => None,
    }
}

impl From<Error> for DispatchApprovalError {
    fn from(error: Error) -> Self {
        match error {
            Error::InvalidLink => Self::InvalidLink,
            Error::InvalidRequest => Self::InvalidRequest,
            Error::InvalidOrigin => Self::InvalidOrigin,
            Error::InvalidInbox => Self::InvalidInbox,
            Error::InvalidMessage | Error::InvalidClaim => Self::InvalidMessage,
            Error::Oversized { limit } => Self::Oversized {
                limit: limit as u64,
            },
            Error::Timeout => Self::Timeout,
            Error::Unavailable | Error::Capacity => Self::Unavailable,
            Error::Server { status, .. } => Self::Server {
                status,
                retry_after_ms: delay(&error).map(ceil_ms),
            },
        }
    }
}
