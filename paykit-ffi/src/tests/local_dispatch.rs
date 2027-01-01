//! A wallet host on a Dispatch of the developer's own machine: what reaches its listener, and
//! what is refused before anything is sent.

use super::{
    approval::{sign_in, RELAY},
    ended_payments::{btc, decided},
    lookups::{payee::offers_publicly, shop, soon},
    method::Account,
    payee::invalid,
    periods::{receive, ENDPOINT},
    slow_pay::recorded,
    storage::DeviceStore,
    wallet::{enrolled_wallet, run, Home},
    TestResult,
};
use crate::{
    dispatch_auth_url, local_dispatch::LocalDispatch, read_app_request, relay::Relays,
    DispatchApprovalError, PaymentOptions, PaymentOutcome, WalletError, WalletHost, WalletScopes,
};
use pubky_dispatch_client::{
    approval::ApprovalLink,
    clock::SystemClock,
    testing::TestHomeserver,
    transport::{
        BoxFuture, FirstSend, Header, HttpConfig, HttpTransport, Request, Response, TimeoutClass,
        Transport, TransportError,
    },
};
use pubky_dispatch_harness::{Backend, World};
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpListener,
    path::Path,
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

const ORIGIN: &str = "https://localhost:8443";
const PATH: &str = "/v1/account/ops?cursor=a%2Fb&limit=0";
const BODY: &[u8] = b"{\"ops\":[\"exact\"]}";

fn request(origin: &str) -> Request {
    Request {
        method: "POST".into(),
        origin: origin.into(),
        path_and_query: PATH.into(),
        headers: vec![Header::new("dispatch-signature", "signed-for-the-origin")],
        body: BODY.to_vec(),
        timeout: TimeoutClass::Ordinary,
    }
}

/// A listener on a free port of 127.0.0.1, and the transport to it for [`ORIGIN`].
fn local() -> TestResult<(TcpListener, LocalDispatch)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    Ok((listener, LocalDispatch::new(ORIGIN.into(), port)?))
}

/// Answer the next connection with `answer` once the whole of [`request`] came. Gives the
/// listener back, with the text of the request.
fn answer_one(listener: TcpListener, answer: String) -> JoinHandle<(TcpListener, String)> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut seen = Vec::new();
        let mut part = [0; 1024];
        while !seen.ends_with(BODY) {
            let read = stream.read(&mut part).unwrap();
            assert_ne!(read, 0, "the request ended early");
            seen.extend_from_slice(&part[..read]);
        }
        stream.write_all(answer.as_bytes()).unwrap();
        (listener, String::from_utf8(seen).unwrap())
    })
}

fn ok() -> String {
    "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 4\r\n\r\ndone".into()
}

/// No connection waits at `listener`. One made before this call would: the system finishes it
/// before the connecting side goes on.
fn assert_unreached(listener: &TcpListener) {
    listener.set_nonblocking(true).unwrap();
    let waiting = listener.accept();
    assert!(matches!(waiting, Err(error) if error.kind() == ErrorKind::WouldBlock));
}

/// `seen` is [`request`] as it was signed.
fn assert_as_signed(seen: &str) {
    let (head, body) = seen.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with(&format!("POST {PATH} HTTP/1.1\r\n")),
        "{head}"
    );
    let signature = "dispatch-signature: signed-for-the-origin";
    assert!(head.lines().any(|line| line == signature), "{head}");
    assert_eq!(body.as_bytes(), BODY);
}

fn is_refused(answer: &Result<Response, TransportError>) -> bool {
    matches!(answer, Err(TransportError::Refused(_)))
}

#[test]
fn test_local_dispatch_accepts_only_a_localhost_origin_and_a_port() -> TestResult {
    for origin in [
        "https://localhost",
        "https://localhost:1",
        "https://localhost:443",
        "https://localhost:65535",
    ] {
        LocalDispatch::new(origin.into(), 8080).map_err(|error| format!("{origin}: {error}"))?;
    }
    for origin in [
        "",
        "localhost:8443",
        "http://localhost:8443",
        "https://LOCALHOST:8443",
        "https://localhost/",
        "https://localhost:8443/",
        "https://localhost:8443?a",
        "https://localhost:",
        "https://localhost:0",
        "https://localhost:08443",
        "https://localhost:65536",
        "https://localhost:8443@dispatch.example",
        "https://user@localhost:8443",
        "https://localhost.dispatch.example",
        "https://localhost.:8443",
        "https://127.0.0.1:8443",
        "https://[::1]:8443",
        "https://dispatch.example",
    ] {
        invalid(LocalDispatch::new(origin.into(), 8080), "dispatch origin");
    }
    invalid(
        LocalDispatch::new(ORIGIN.into(), 0),
        "dispatch listener port",
    );
    Ok(())
}

/// A sign-in link carries the local Dispatch's origin without a port, and refuses one with a
/// port other than 443 (Dispatch wire 7.1).
#[tokio::test]
async fn test_local_dispatch_sign_in_link_takes_the_origin_without_a_port() -> TestResult {
    let (grant, signed) = sign_in(RELAY).await?;
    let attach =
        |origin: &str| dispatch_auth_url(grant.clone(), signed.clone(), Some(origin.into()));

    let link = attach("https://localhost")?;
    assert_eq!(
        ApprovalLink::parse(&link)?.origin(),
        Some("https://localhost")
    );
    assert_eq!(read_app_request(link)?.client_id, "wallet.example");

    assert_eq!(
        attach("https://localhost:8080"),
        Err(DispatchApprovalError::InvalidOrigin)
    );
    Ok(())
}

#[tokio::test]
async fn test_local_dispatch_delivers_a_request_as_signed() -> TestResult {
    for to_another in [false, true] {
        let (listener, local) = local()?;
        let served = answer_one(listener, ok());
        let answer = if to_another {
            local.send_to_another(request(ORIGIN)).await?
        } else {
            local.send(request(ORIGIN)).await?
        };
        assert_eq!((answer.status, answer.body.as_slice()), (200, &b"done"[..]));
        assert_as_signed(&served.join().unwrap().1);
    }
    Ok(())
}

#[tokio::test]
async fn test_local_dispatch_refuses_another_origin_before_it_connects() -> TestResult {
    let (listener, local) = local()?;
    let itself = format!("http://{}", listener.local_addr()?);
    for origin in [
        "https://dispatch.example",
        "https://localhost",
        "https://localhost:8444",
        "https://LOCALHOST:8443",
        "https://localhost:8443/",
        "http://localhost:8443",
        &itself,
    ] {
        assert!(is_refused(&local.send(request(origin)).await), "{origin}");
        let to_another = local.send_to_another(request(origin)).await;
        assert!(is_refused(&to_another), "{origin}");
    }
    assert_unreached(&listener);
    Ok(())
}

#[tokio::test]
async fn test_local_dispatch_follows_no_redirect() -> TestResult {
    let (listener, local) = local()?;
    let location = format!("http://{}/elsewhere", listener.local_addr()?);
    let moved = format!(
        "HTTP/1.1 302 Found\r\nlocation: {location}\r\nconnection: close\r\n\
         content-length: 0\r\n\r\n"
    );
    let served = answer_one(listener, moved);
    let answer = local.send(request(ORIGIN)).await?;
    assert_eq!(answer.status, 302);
    assert_eq!(answer.header("location"), Some(location.as_str()));
    assert_unreached(&served.join().unwrap().0);
    Ok(())
}

#[tokio::test]
async fn test_local_dispatch_refuses_an_answer_over_the_limit() -> TestResult {
    let (listener, local) = local()?;
    let length = HttpConfig::default().max_response_bytes + 1;
    let served = answer_one(
        listener,
        format!("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {length}\r\n\r\n"),
    );
    let answer = local.send(request(ORIGIN)).await;
    assert!(
        matches!(answer, Err(TransportError::TooLarge(_))),
        "{answer:?}"
    );
    served.join().unwrap();
    Ok(())
}

#[test]
fn test_local_dispatch_keeps_the_time_limits() -> TestResult {
    let (_listener, local) = local()?;
    let public = HttpTransport::new(HttpConfig::default())?;
    for class in [
        TimeoutClass::Ordinary,
        TimeoutClass::Bulk,
        TimeoutClass::LongPoll { wait_s: 30 },
    ] {
        let limit = local.limit_ms(class);
        assert!(limit.is_some(), "{class:?}");
        assert_eq!(limit, public.limit_ms(class), "{class:?}");
    }
    Ok(())
}

fn development_host(root: &Path, origin: &str, port: u16) -> Result<Arc<WalletHost>, WalletError> {
    WalletHost::new_local_development(
        Arc::new(DeviceStore::open(root)),
        Arc::new(Home(Arc::new(TestHomeserver::new()))),
        Arc::new(Account::open(root, Arc::new(SystemClock))),
        Account::declaration(true),
        Vec::new(),
        origin.into(),
        port,
        None,
    )
}

#[tokio::test]
async fn test_local_dispatch_host_reaches_only_its_local_dispatch() -> TestResult {
    let root = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let host = development_host(root.path(), ORIGIN, port)?;
    assert!(host.relays == Relays::Public);

    let served = answer_one(listener, ok());
    assert_eq!(host.transport.send(request(ORIGIN)).await?.status, 200);
    let (listener, seen) = served.join().unwrap();
    assert_as_signed(&seen);

    let public = host.transport.send(request("https://dispatch.example"));
    assert!(is_refused(&public.await));
    assert_unreached(&listener);
    Ok(())
}

#[test]
fn test_local_dispatch_host_refuses_a_public_origin_and_port_zero() -> TestResult {
    let root = tempfile::tempdir()?;
    invalid(
        development_host(root.path(), "https://dispatch.example", 8080),
        "dispatch origin",
    );
    invalid(
        development_host(root.path(), ORIGIN, 0),
        "dispatch listener port",
    );
    Ok(())
}

/// What a [`LocalDispatch`] made of the two requests it got with one deadline.
struct Tried {
    another: Result<Response, TransportError>,
    own: Result<Response, TransportError>,
    seen: String,
}

/// The scripted Dispatch, which first gives the deadline of a request sent through
/// [`Transport::send_before`] to a [`LocalDispatch`]: only the client can make one.
struct WithDeadline {
    inner: Arc<dyn Transport>,
    tried: Mutex<Vec<Tried>>,
}

async fn try_with(first: &FirstSend) -> Tried {
    let (listener, local) = local().unwrap();
    let another = local
        .send_before(request("https://dispatch.example"), first)
        .await;
    // A connection made for that one would be answered here in the place of the next.
    let served = answer_one(listener, ok());
    let own = local.send_before(request(ORIGIN), first).await;
    let (listener, seen) = served.join().unwrap();
    assert_unreached(&listener);
    Tried { another, own, seen }
}

impl Transport for WithDeadline {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.inner.send(request)
    }

    fn send_to_another(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.inner.send_to_another(request)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            let tried = try_with(first).await;
            self.tried.lock().unwrap().push(tried);
            self.inner.send_before(request, first).await
        })
    }

    fn limit_ms(&self, class: TimeoutClass) -> Option<u64> {
        self.inner.limit_ms(class)
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }
}

/// A payment to a public endpoint is made while the claim's read gets no answer, and recorded
/// afterwards in a request with a deadline for its first send (Paykit spec 8.4, Dispatch spec
/// 10.1). With that deadline a local Dispatch gets its request, and another origin is refused.
async fn sends_before_a_deadline(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let enrolled = enrolled_wallet(world, root.path(), account.clone(), scopes, None);
    let (host, payer, app_id, _) = Box::pin(enrolled).await?;
    payer.shutdown().await?;
    let transport = Arc::new(WithDeadline {
        inner: host.transport.clone(),
        tried: Mutex::default(),
    });
    let host = WalletHost {
        transport: transport.clone(),
        ..WalletHost::clone(&host)
    };
    let payer = host.load(app_id).await?;

    let mut seller = Box::pin(shop(world, &host, &payer)).await?;
    Box::pin(offers_publicly(&mut seller)).await?;
    let payee = world.identity("shop")?.public();
    soon(receive(&payer)).await?;
    soon(payer.flush()).await?;

    world.lose_answer("GET", "/claims");
    let options = PaymentOptions {
        endpoint: Some(ENDPOINT.into()),
        public_endpoints_confirmed: true,
        ..PaymentOptions::default()
    };
    let paid = soon(payer.pay_without_request(payee.into(), btc(), options)).await?;
    let attempt = match decided(paid)? {
        PaymentOutcome::Paid { attempt_id, .. }
        | PaymentOutcome::PaidOutcomeUnwritten { attempt_id }
        | PaymentOutcome::PaidUnreported { attempt_id } => attempt_id,
        _ => return Err("the payment was not made".into()),
    };
    soon(payer.resume_payments()).await?;
    recorded(&payer, &attempt).await?;
    payer.shutdown().await?;

    let tried = transport.tried.lock().unwrap();
    assert!(!tried.is_empty(), "no request had a deadline");
    for Tried { another, own, seen } in tried.iter() {
        assert!(is_refused(another), "{another:?}");
        assert!(matches!(own, Ok(answer) if answer.status == 200), "{own:?}");
        assert_as_signed(seen);
    }
    Ok(())
}

#[test]
fn test_local_dispatch_sends_before_a_deadline() {
    run(Backend::Scripted, sends_before_a_deadline);
}
