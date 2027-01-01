//! The approval of a separate signer app over the wallet's own Pubky sign-in, against a real
//! relay on the loopback address. The relay speaks plain HTTP, which the exported calls
//! refuse, so the relay tests use the calls' own code with that one rule lifted.
use super::{signer, storage::DeviceStore};
use crate::approval::{acknowledge, read, relay_client};
use crate::{
    dispatch_ack_approval, dispatch_auth_url, dispatch_await_approval, DispatchAcknowledgment,
    DispatchApprovalError as Failure, DispatchApprovalReceipt, EnrollmentRequest, WalletEnrollment,
    WalletScopes,
};
use http_relay::HttpRelay;
use pubky_dispatch_client::approval::{ApprovalLink, Error, InboxHttp};
use pubky_dispatch_core::{enc, records::AuthRequest};
use pubky_dispatch_harness::{Backend, World};
use reqwest::{Client, Method, RequestBuilder, Url};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(super) const RELAY: &str = "https://relay.example/inbox";
const ORIGIN: &str = "https://dispatch.example";
/// Long enough for the relay's answers, and far from any test's end.
const WAIT: Duration = Duration::from_secs(20);
/// The bytes of a piece of an approval that doesn't fit one message (Dispatch wire 3.10.1).
const PIECE: usize = 2048;

/// A wallet's enrollment that waits for the approval of `reference`. It asks for every Paykit
/// scope: the keys of so many make an approval of several pieces.
async fn asked(
    wallet: &WalletEnrollment,
    reference: [u8; 16],
) -> TestResult<(AuthRequest, EnrollmentRequest)> {
    let scopes = WalletScopes {
        pay: true,
        request: true,
        allowance: true,
        allowance_execute: true,
        manage_contacts: true,
        recovery: true,
        ..Default::default()
    };
    let info = wallet
        .begin_enrollment(reference.into(), scopes.clone())
        .await?;
    let auth = AuthRequest {
        client_id: "wallet.example".into(),
        client_key: [8; 32],
        caps: info.capabilities,
        secret: enc::hash(&reference),
    };
    let request = wallet
        .prepare_enrollment(
            reference.into(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
            scopes,
        )
        .await?;
    Ok((auth, request))
}

/// The sign-in link the wallet's Pubky SDK makes.
fn grant(auth: &AuthRequest, relay: &str) -> String {
    let mut url = Url::parse("pubkyauth://signin_grant").unwrap();
    url.query_pairs_mut()
        .append_pair("cid", &auth.client_id)
        .append_pair("cpk", &enc::pubky_id(&auth.client_key))
        .append_pair("caps", &auth.caps)
        .append_pair("secret", &enc::b64(&auth.secret))
        .append_pair("relay", relay)
        .append_pair("x-success", "wallet://ready");
    url.into()
}

pub(super) async fn sign_in(relay: &str) -> TestResult<(String, Vec<u8>)> {
    let root = tempfile::tempdir()?;
    let wallet = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let (auth, request) = asked(&wallet, [7; 16]).await?;
    Ok((grant(&auth, relay), request.signed_request))
}

/// A relay whose connection fails after `left` more requests.
struct Failing {
    client: Client,
    left: Mutex<usize>,
    error: Error,
}

impl Failing {
    fn after(left: usize, error: Error) -> TestResult<Self> {
        Ok(Self {
            client: relay_client()?.https_only(false).build()?,
            left: Mutex::new(left),
            error,
        })
    }
}

impl InboxHttp for Failing {
    async fn request(&self, method: Method, url: Url) -> Result<RequestBuilder, Error> {
        let mut left = self.left.lock().unwrap();
        *left = left.checked_sub(1).ok_or_else(|| self.error.clone())?;
        Ok(self.client.request(method, url))
    }
}

#[tokio::test]
async fn test_approval_link_keeps_the_sign_in_and_carries_the_request() -> TestResult {
    let (grant, signed) = sign_in(RELAY).await?;
    let link = dispatch_auth_url(grant.clone(), signed.clone(), Some(ORIGIN.into()))?;
    assert!(link.starts_with(&grant));
    let parsed = ApprovalLink::parse(&link)?;
    assert_eq!(parsed.origin(), Some(ORIGIN));
    assert_eq!(serde_json::to_vec(parsed.request().signed())?, signed);
    assert_eq!(
        dispatch_auth_url(link, signed, None),
        Err(Failure::InvalidLink)
    );
    Ok(())
}

#[tokio::test]
async fn test_approval_link_refuses_another_request_origin_or_relay() -> TestResult {
    let (link, signed) = sign_in(RELAY).await?;
    let attach = |link: String, origin: Option<&str>| {
        dispatch_auth_url(link, signed.clone(), origin.map(Into::into))
    };
    assert_eq!(
        attach(link.replace("wallet.example", "other.example"), None),
        Err(Failure::InvalidRequest)
    );
    assert_eq!(
        attach(link.clone(), Some("http://dispatch.example")),
        Err(Failure::InvalidOrigin)
    );
    for relay in ["http://relay.example/inbox", "https://relay.example/link"] {
        let (link, signed) = sign_in(relay).await?;
        assert_eq!(
            dispatch_auth_url(link, signed, None),
            Err(Failure::InvalidInbox)
        );
    }
    Ok(())
}

#[tokio::test]
async fn test_approval_wait_of_zero_is_pending_and_checks_the_link() -> TestResult {
    let (grant, signed) = sign_in(RELAY).await?;
    let link = dispatch_auth_url(grant.clone(), signed, None)?;
    assert!(dispatch_await_approval(link, 0).await?.is_none());
    let refused = dispatch_await_approval(grant, 0).await;
    assert_eq!(refused.err(), Some(Failure::InvalidLink));
    Ok(())
}

#[tokio::test]
async fn test_approval_link_accepts_https_in_any_case() -> TestResult {
    for relay in ["HTTPS://relay.example/inbox", "Https://relay.example/inbox"] {
        let (grant, signed) = sign_in(relay).await?;
        let link = dispatch_auth_url(grant, signed, None)?;
        assert!(dispatch_await_approval(link, 0).await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn test_approval_calls_refuse_a_plain_http_link_before_they_connect() -> TestResult {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let relay = format!("http://{}/inbox", listener.local_addr()?);
    let (grant, signed) = sign_in(&relay).await?;
    let link = ApprovalLink::attach(&grant, &signed, None)?;
    for wait in [0, 20] {
        let refused = dispatch_await_approval(link.clone(), wait).await;
        assert_eq!(refused.err(), Some(Failure::InvalidInbox));
    }
    // The link is refused before the receipt is read.
    let receipt = DispatchApprovalReceipt {
        progress: b"not a receipt".into(),
        retry_at_ms: None,
    };
    let refused = dispatch_ack_approval(link.clone(), receipt).await;
    assert_eq!(refused.err(), Some(Failure::InvalidInbox));
    // The calls' own client refuses plain HTTP by itself, too.
    let refused = read(&link, &relay_client()?.build()?, WAIT).await;
    assert_eq!(refused.err(), Some(Failure::Unavailable));
    let connected = listener.accept().map(|_| ());
    assert_eq!(
        connected.map_err(|error| error.kind()),
        Err(std::io::ErrorKind::WouldBlock)
    );
    Ok(())
}

#[tokio::test]
async fn test_approval_acknowledgment_refuses_a_damaged_receipt() -> TestResult {
    let (grant, signed) = sign_in(RELAY).await?;
    let link = dispatch_auth_url(grant, signed, None)?;
    for progress in [b"".as_slice(), b"{}", b"not a receipt"] {
        let receipt = DispatchApprovalReceipt {
            progress: progress.into(),
            retry_at_ms: None,
        };
        let refused = dispatch_ack_approval(link.clone(), receipt).await;
        assert_eq!(refused.err(), Some(Failure::InvalidReceipt));
    }
    Ok(())
}

#[test]
fn test_approval_failures_tell_the_wait_and_quote_nothing() {
    let server = |status, seconds: Option<u64>| Error::Server {
        status,
        retry_after: seconds.map(Duration::from_secs),
    };
    for (error, status, retry_after_ms) in [
        (server(429, Some(7)), 429, Some(7000)),
        (server(503, None), 503, Some(1000)),
        (server(429, Some(u64::MAX)), 429, Some(u64::MAX)),
        (server(404, None), 404, None),
    ] {
        let expected = Failure::Server {
            status,
            retry_after_ms,
        };
        assert_eq!(Failure::from(error), expected);
    }
    for error in [
        Error::InvalidMessage,
        Error::InvalidClaim,
        Error::Oversized { limit: 2048 },
    ] {
        assert_eq!(Failure::from(error), Failure::InvalidMessage);
    }
    assert_eq!(Failure::from(Error::Timeout), Failure::Unavailable);
    let failure = dispatch_auth_url("pubkyauth://private".into(), vec![], None).unwrap_err();
    assert_eq!(
        format!("{failure:?} {failure}"),
        "InvalidLink invalid sign-in link"
    );
}

/// A signer's approval goes through the relay in pieces. The wallet's first waits end early, it
/// is stopped between accepting and acknowledging, and its first acknowledgments are throttled.
async fn split_approval(world: &World) -> TestResult {
    let relay = HttpRelay::builder()
        .inbox_timeout(Duration::from_millis(300))
        .run()
        .await?;
    let inbox = format!("http://{}/inbox", relay.http_address());
    let root = tempfile::tempdir()?;
    let open = || WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let identity = world.identity("buyer")?.public();
    let mut signer = signer::serving(world, "buyer").await?;

    let reference = [1; 16];
    let (auth, request) = asked(&open(), reference).await?;
    let link = ApprovalLink::attach(&grant(&auth, &inbox), &request.signed_request, None)?;
    let http = relay_client()?.https_only(false).build()?;
    let first = read(&link, &http, WAIT).await?;
    assert!(
        first.is_none(),
        "the relay ended the wait with nothing sent"
    );

    let received = ApprovalLink::parse(&link)?;
    let review = signer.review(received.request().signed(), received.auth())?;
    let approved = Box::pin(signer.approve(review)).await?;
    let sealed = received.inbox().seal(&approved.claim)?;
    // Enough that both interruptions below leave pieces to go.
    let pieces = sealed.len().div_ceil(PIECE);
    assert!(pieces > 2, "{} bytes", sealed.len());
    received
        .inbox()
        .post_sealed(&http, &sealed, 100, || WAIT)
        .await?;

    // Cut off after the index and one piece. Nothing is lost: the next read gets it all.
    let cut = Failing::after(2, Error::Unavailable)?;
    assert_eq!(
        read(&link, &cut, WAIT).await.err(),
        Some(Failure::Unavailable)
    );
    let approval = read(&link, &http, WAIT).await?.ok_or("no approval")?;
    assert_eq!(approval.claim, approved.claim);
    open()
        .accept_approval(reference.into(), identity.into(), approval.claim)
        .await?;

    // Stopped before the receipt was saved: the same approval is read and accepted again.
    let approval = read(&link, &http, WAIT).await?.ok_or("no approval")?;
    open()
        .accept_approval(reference.into(), identity.into(), approval.claim)
        .await?;

    // A receipt of another sign-in deletes nothing.
    let (other_auth, other) = asked(&open(), [2; 16]).await?;
    let other = ApprovalLink::attach(&grant(&other_auth, &inbox), &other.signed_request, None)?;
    let first = approval.receipt.progress;
    assert_eq!(approval.receipt.retry_at_ms, None);
    let foreign = acknowledge(&other, &first, &http).await;
    assert_eq!(foreign.err(), Some(Failure::InvalidReceipt));
    // Neither does the exported call with this one: the relay speaks plain HTTP, and trying
    // again wouldn't change that.
    let plain = DispatchApprovalReceipt {
        progress: first.clone(),
        retry_at_ms: None,
    };
    let refused = dispatch_ack_approval(link.clone(), plain).await;
    assert_eq!(refused.err(), Some(Failure::InvalidInbox));

    // Throttled with pieces left, then with only the index left. The receipt moves on.
    let busy = Error::Server {
        status: 429,
        retry_after: Some(Duration::from_secs(7)),
    };
    let expected = Failure::Server {
        status: 429,
        retry_after_ms: Some(7000),
    };
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let mut last = first.clone();
    for sent in [2, pieces] {
        let throttled = Failing::after(sent, busy.clone())?;
        let DispatchAcknowledgment::Incomplete { receipt, error } =
            acknowledge(&link, &last, &throttled).await?
        else {
            return Err("the relay was throttled".into());
        };
        assert_eq!(error, expected);
        let retry_at = receipt.retry_at_ms.ok_or("no retry time")?;
        assert!((now + 7000..now + 7000 + 60_000).contains(&retry_at));
        last = receipt.progress;
    }
    assert_ne!(last, first);
    // Its answer may be lost, so the receipt saved first also finishes, and again after that.
    for receipt in [&last, &first, &last] {
        assert!(matches!(
            acknowledge(&link, receipt, &http).await?,
            DispatchAcknowledgment::Complete
        ));
    }
    assert!(read(&link, &http, WAIT).await?.is_none());
    signer.claim_delivered(&approved.request).await?;
    relay.shutdown().await?;
    Ok(())
}

#[test]
fn test_approval_in_pieces_survives_interruptions_over_a_relay() {
    super::wallet::run(Backend::Scripted, split_approval);
}
