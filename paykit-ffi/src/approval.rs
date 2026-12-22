//! Receiving the approval a signer app sends over the wallet's own Pubky sign-in
//! (Dispatch wire 3.10.1).
//!
//! The Dispatch client binds the link to the signed request, and reads, checks and deletes
//! the messages. This module adds the wallet's HTTPS client and the calls for Kotlin and
//! Swift. It never touches the sign-in's grant, and it accepts nothing:
//! [`crate::WalletEnrollment::accept_approval`] verifies what it reads.
use crate::runtime;
use pubky_dispatch_client::approval::{ApprovalLink, Error, InboxHttp, Receipt};
use reqwest::{redirect::Policy, Client, ClientBuilder, Url};
use rustls::{crypto::ring, ClientConfig, RootCertStore};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

/// Why a call of the approval exchange failed. It quotes no link, claim or receipt.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum DispatchApprovalError {
    /// The link isn't a shared-secret Pubky sign-in, or a value in it is missing or repeated.
    #[error("invalid sign-in link")]
    InvalidLink,
    /// The signed app request doesn't verify, or it was made for another sign-in.
    #[error("invalid app request")]
    InvalidRequest,
    /// The proposed Dispatch origin isn't one.
    #[error("invalid Dispatch origin")]
    InvalidOrigin,
    /// The sign-in's relay isn't an HTTPS inbox.
    #[error("invalid approval inbox")]
    InvalidInbox,
    /// The receipt is damaged, or belongs to another sign-in.
    #[error("invalid approval receipt")]
    InvalidReceipt,
    /// What the inbox holds isn't a complete approval.
    #[error("invalid approval message")]
    InvalidMessage,
    /// The relay can't be reached, or an acknowledgment ran out of time. Try again.
    #[error("approval relay unavailable")]
    Unavailable,
    /// The relay answered with a failure.
    #[error("approval relay returned HTTP {status}")]
    Server {
        /// The HTTP status.
        status: u16,
        /// How long to wait before the next call, in milliseconds, when the relay is busy.
        retry_after_ms: Option<u64>,
    },
}

impl From<Error> for DispatchApprovalError {
    fn from(error: Error) -> Self {
        match error {
            Error::InvalidLink => Self::InvalidLink,
            Error::InvalidRequest => Self::InvalidRequest,
            Error::InvalidOrigin => Self::InvalidOrigin,
            Error::InvalidInbox => Self::InvalidInbox,
            Error::InvalidMessage | Error::InvalidClaim | Error::Oversized { .. } => {
                Self::InvalidMessage
            }
            Error::Timeout | Error::Unavailable | Error::Capacity => Self::Unavailable,
            Error::Server { status, .. } => Self::Server {
                status,
                retry_after_ms: error.backoff().map(millis),
            },
        }
    }
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// An approval read from the inbox, not verified yet.
#[derive(uniffi::Record)]
pub struct DispatchApproval {
    /// The signed claim, for [`crate::WalletEnrollment::accept_approval`].
    pub claim: Vec<u8>,
    /// What [`dispatch_ack_approval`] needs to delete the approval from the relay.
    pub receipt: DispatchApprovalReceipt,
}

/// How far the deletion of an accepted approval has come. Save both fields in one protected
/// write, together with the acceptance and bound to the link.
#[derive(uniffi::Record)]
pub struct DispatchApprovalReceipt {
    /// The deletion progress, opaque to the host.
    pub progress: Vec<u8>,
    /// The earliest time for the next acknowledgment, in Unix milliseconds, when the relay
    /// asked for a delay.
    pub retry_at_ms: Option<u64>,
}

impl DispatchApprovalReceipt {
    fn new(receipt: &Receipt, wait: Option<Duration>) -> Result<Self, DispatchApprovalError> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        Ok(Self {
            progress: serde_json::to_vec(receipt)
                .map_err(|_| DispatchApprovalError::InvalidReceipt)?,
            retry_at_ms: wait.map(|wait| millis(now.unwrap_or_default().saturating_add(wait))),
        })
    }
}

/// What an acknowledgment did.
#[derive(uniffi::Enum)]
pub enum DispatchAcknowledgment {
    /// The relay no longer holds the approval. Delete the link and the receipt.
    Complete,
    /// Messages are left. The acceptance stands: only the acknowledgment is to be retried.
    Incomplete {
        /// Save it in place of the earlier one before the next acknowledgment.
        receipt: DispatchApprovalReceipt,
        /// Why messages are left.
        error: DispatchApprovalError,
    },
}

/// Attach the signed app request ([`crate::EnrollmentRequest::signed_request`]) and the
/// Dispatch origin the wallet proposes, if any, to the wallet's own sign-in link. The link
/// carries the sign-in's secret: save it in protected storage before opening the signer.
#[uniffi::export]
pub fn dispatch_auth_url(
    grant_url: String,
    signed_request: Vec<u8>,
    dispatch_origin: Option<String>,
) -> Result<String, DispatchApprovalError> {
    let grant = Zeroizing::new(grant_url);
    require_https_relay(&grant)?;
    Ok(ApprovalLink::attach(
        &grant,
        &signed_request,
        dispatch_origin.as_deref(),
    )?)
}

/// The Dispatch client also takes a relay on plain HTTP; the wallet's own must use HTTPS.
/// Every call checks it first: a link that can never work is refused as such, not reported as
/// pending or as a relay to try again. The client checks everything else in the link.
fn require_https_relay(link: &str) -> Result<(), DispatchApprovalError> {
    let link = Url::parse(link).map_err(|_| DispatchApprovalError::InvalidLink)?;
    let (_, relay) = link
        .query_pairs()
        .find(|(name, _)| name == "relay")
        .ok_or(DispatchApprovalError::InvalidLink)?;
    match Url::parse(&relay) {
        Ok(relay) if relay.scheme() == "https" => Ok(()),
        _ => Err(DispatchApprovalError::InvalidInbox),
    }
}

/// Wait up to `timeout_secs` for the approval of a link [`dispatch_auth_url`] made. `None`
/// means it isn't complete yet: call again. The relay may end a wait early. Reading deletes
/// nothing, so a call that failed, or that the host stopped waiting for, can be repeated.
#[uniffi::export]
pub async fn dispatch_await_approval(
    auth_url: String,
    timeout_secs: u32,
) -> Result<Option<DispatchApproval>, DispatchApprovalError> {
    let link = Zeroizing::new(auth_url);
    require_https_relay(&link)?;
    let wait = Duration::from_secs(timeout_secs.into());
    runtime::run_while_waited(move || async move {
        Ok(match client() {
            Ok(relay) => read(&link, &relay, wait).await,
            Err(error) => Err(error),
        })
    })
    .await
    .map_err(|_| DispatchApprovalError::Unavailable)?
}

/// Delete an accepted approval from the relay. Call it only once the acceptance and the
/// receipt are saved, and not before the receipt's `retry_at_ms`. It runs to its end even if
/// the host stops waiting, and repeating it is safe: a message already gone counts as deleted.
#[uniffi::export]
pub async fn dispatch_ack_approval(
    auth_url: String,
    receipt: DispatchApprovalReceipt,
) -> Result<DispatchAcknowledgment, DispatchApprovalError> {
    let link = Zeroizing::new(auth_url);
    require_https_relay(&link)?;
    runtime::run(move || async move {
        Ok(match client() {
            Ok(relay) => acknowledge(&link, &receipt.progress, &relay).await,
            Err(error) => Err(error),
        })
    })
    .await
    .map_err(|_| DispatchApprovalError::Unavailable)?
}

pub(crate) async fn read(
    link: &str,
    relay: &impl InboxHttp,
    wait: Duration,
) -> Result<Option<DispatchApproval>, DispatchApprovalError> {
    let link = ApprovalLink::parse(link)?;
    let Some(delivery) = link.inbox().read(relay, wait).await? else {
        return Ok(None);
    };
    Ok(Some(DispatchApproval {
        claim: delivery.claim,
        receipt: DispatchApprovalReceipt::new(&delivery.receipt, None)?,
    }))
}

pub(crate) async fn acknowledge(
    link: &str,
    progress: &[u8],
    relay: &impl InboxHttp,
) -> Result<DispatchAcknowledgment, DispatchApprovalError> {
    let link = ApprovalLink::parse(link)?;
    let mut receipt: Receipt =
        serde_json::from_slice(progress).map_err(|_| DispatchApprovalError::InvalidReceipt)?;
    match link.inbox().acknowledge(relay, &mut receipt).await {
        Ok(()) => Ok(DispatchAcknowledgment::Complete),
        // The client found that the receipt names another inbox, before deleting anything.
        Err(Error::InvalidMessage) => Err(DispatchApprovalError::InvalidReceipt),
        Err(error) => Ok(DispatchAcknowledgment::Incomplete {
            receipt: DispatchApprovalReceipt::new(&receipt, error.backoff())?,
            error: error.into(),
        }),
    }
}

/// The relay client: HTTPS only, no redirects, and the trust anchors and crypto provider of
/// the wallet's Dispatch transport. The relay is the wallet's own setting, not another
/// party's as a Dispatch origin is, so its address isn't restricted.
pub(crate) fn relay_client() -> Result<ClientBuilder, DispatchApprovalError> {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| DispatchApprovalError::Unavailable)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Client::builder()
        .tls_backend_preconfigured(tls)
        .https_only(true)
        .no_proxy()
        .redirect(Policy::none()))
}

/// Each call makes a client of its own, so that none reuses a connection that was cut while
/// the app was suspended.
fn client() -> Result<Client, DispatchApprovalError> {
    relay_client()?
        .build()
        .map_err(|_| DispatchApprovalError::Unavailable)
}
