//! `FetchTransport` over a real network, in a browser: the rig's fixed routes on
//! `https://localhost:<rig port>`, which `rig/test.sh --dispatch` serves with TLS and CORS
//! (`rig/dispatch-rig.mjs`).
//!
//! Each test sends through the transport's `send`, as the Dispatch client does, and checks what
//! comes back. The routes that count requests by a `tag` in their query show that a redirect's
//! target, and a refused request to an `https` origin, never reached the rig.
//!
//! The transport exists only on `wasm32-unknown-unknown`, so natively the target is empty.
//! wasm-bindgen-test runs it in a browser page or in a dedicated worker; the runner's
//! environment picks the browser and the context (`rig/runner.mjs`).

#![cfg(all(target_arch = "wasm32", target_os = "unknown"))]

#[path = "../dispatch_rig/mod.rs"]
mod dispatch_rig;

use paykit_browser::fetch::{FetchConfig, FetchTransport};
use pubky_dispatch_client::transport::{
    header_value, Header, Request, Response, Transport, TransportError,
};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::records::MAX_ACCOUNT_OBSERVATION_BYTES;
use serde_json::Value;
use wasm_bindgen_test::wasm_bindgen_test;

use dispatch_rig::{config, origin, port, request, transport};

/// A loopback port nothing listens on, as `rig/test.sh --dispatch` checked on `127.0.0.1` and
/// `::1` and set at compile time in `PAYKIT_BROWSER_RIG_CLOSED_PORT`: 18449 unless that
/// variable was set for the run.
///
/// # Panics
///
/// When the target was built without it, or with something other than a port number.
fn closed_port() -> u16 {
    option_env!("PAYKIT_BROWSER_RIG_CLOSED_PORT")
        .unwrap_or_else(|| {
            panic!(
                "PAYKIT_BROWSER_RIG_CLOSED_PORT is not set: run the network tests with \
                 `paykit-browser/rig/test.sh --dispatch`"
            )
        })
        .parse()
        .expect("PAYKIT_BROWSER_RIG_CLOSED_PORT is a port number")
}

/// The bytes `/rig/bytes?n=<n>&seed=<seed>` answers: byte `i` is `(i * 31 + seed) mod 256`.
fn rig_bytes(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| ((i * 31 + usize::from(seed)) % 256) as u8)
        .collect()
}

/// A tag no other request to this rig has used: `name`, the wall clock and a random number.
/// One rig serves every engine and context of a run, so a tag must differ between them too.
/// It holds only letters, digits and `-`, so it goes into a query as it is.
fn fresh_tag(name: &str) -> String {
    let now = js_sys::Date::now() as u64;
    let random = (js_sys::Math::random() * f64::from(u32::MAX)) as u32;
    format!("{name}-{now}-{random:08x}")
}

/// The requests the rig has seen whose query has `tag`, preflights included, read from
/// `/rig/count` through [`transport`].
///
/// # Panics
///
/// When the rig does not answer, or answers something other than its count.
async fn count(tag: &str) -> u64 {
    let response = transport()
        .send(request("GET", &format!("/rig/count?tag={tag}")))
        .await
        .expect("the rig answers /rig/count");
    assert_eq!(response.status, 200, "/rig/count");
    let value: Value = serde_json::from_slice(&response.body).expect("/rig/count answers JSON");
    value["requests"]
        .as_u64()
        .expect("/rig/count answers its requests")
}

/// The request `/rig/echo` received, from its answer.
struct Echo {
    method: String,
    path: String,
    /// The headers in the order received, names in lower case.
    headers: Vec<Header>,
    /// The body, base64url without padding (Dispatch wire 1.2).
    body_b64: String,
}

fn echo(response: &Response) -> Echo {
    assert_eq!(response.status, 200, "/rig/echo");
    let value: Value = serde_json::from_slice(&response.body).expect("/rig/echo answers JSON");
    let text = |name: &str| {
        value[name]
            .as_str()
            .unwrap_or_else(|| panic!("/rig/echo answers no {name}"))
            .to_owned()
    };
    let headers = value["headers"]
        .as_array()
        .expect("/rig/echo answers its headers")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("a header is a pair");
            let part = |i: usize| pair[i].as_str().expect("a header is text");
            Header::new(part(0), part(1))
        })
        .collect();
    Echo {
        method: text("method"),
        path: text("path"),
        headers,
        body_b64: text("body_b64"),
    }
}

/// Sends `request` through `transport` and checks that it is refused before `fetch`: the
/// error is `Refused`, and the rig saw no request with `tag`.
async fn assert_refused_unsent(transport: &FetchTransport, request: Request, tag: &str) {
    let url = request.url();
    let error = transport.send(request).await.unwrap_err();
    assert!(
        matches!(error, TransportError::Refused(_)),
        "{url}: {error:?}"
    );
    assert_eq!(count(tag).await, 0, "{url} reached the rig");
}

/// A `GET` returns the status, the headers the rig exposes and the exact body, with a
/// `content-length` and streamed without one, across several chunks.
#[wasm_bindgen_test]
async fn test_fetch_round_trip_get_returns_the_exact_body() {
    let transport = transport();
    for (seed, chunked) in [(7u8, ""), (201, "&chunked=1")] {
        let n = 200_000;
        let path = format!("/rig/bytes?n={n}&seed={seed}{chunked}");
        let response = transport.send(request("GET", &path)).await.unwrap();
        assert_eq!(response.status, 200, "{path}");
        assert_eq!(
            response.header("x-rig-fixed"),
            Some("rig-fixed-value"),
            "{path}"
        );
        assert!(
            response.body == rig_bytes(n, seed),
            "{path}: a body of {} bytes differs",
            response.body.len()
        );
    }
}

/// A `POST` with every byte value in its body arrives byte for byte, at the path and query
/// sent.
#[wasm_bindgen_test]
async fn test_fetch_round_trip_post_sends_the_exact_body() {
    let body: Vec<u8> = (0..=255).collect();
    let path = format!("/rig/echo?tag={}", fresh_tag("post"));
    let mut post = request("POST", &path);
    post.headers
        .push(Header::new("content-type", "application/octet-stream"));
    post.body = body.clone();
    let echo = echo(&transport().send(post).await.unwrap());
    assert_eq!(echo.method, "POST");
    assert_eq!(echo.path, path);
    assert_eq!(echo.body_b64, b64(&body));
}

/// The Dispatch's request headers and the body's type arrive with the values sent, once each,
/// with the method, path and query sent. Headers the browser adds are not checked.
#[wasm_bindgen_test]
async fn test_fetch_request_headers_arrive_unchanged() {
    let sent = [
        (
            "dispatch-identity",
            "8pinxxgqs41n4aididenw5apqp1urfmzdztr8jt4abrkdn435ewo",
        ),
        ("dispatch-app", "paykit-app-1"),
        ("dispatch-cert", "eyJhbGciOiJFZERTQSJ9.e30.c2lnbmF0dXJl"),
        ("dispatch-invite-code", "INVITE-0123-abcd"),
        ("dispatch-transfer", "t_9f8e7d6c5b4a"),
        ("dispatch-timestamp", "1763593200000"),
        (
            "dispatch-signature",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8+/w==",
        ),
        ("dispatch-created", "1763590000123"),
        ("content-type", "application/json"),
    ];
    let path = format!("/rig/echo?tag={}&after=a%2Fb~c", fresh_tag("headers"));
    let mut put = request("PUT", &path);
    put.headers = sent
        .iter()
        .map(|(name, value)| Header::new(name, value))
        .collect();
    put.body = b"{}".to_vec();
    let echo = echo(&transport().send(put).await.unwrap());
    assert_eq!(echo.method, "PUT");
    assert_eq!(echo.path, path);
    assert_eq!(echo.body_b64, b64(b"{}"));
    // A header that arrived twice reads as absent.
    for (name, value) in sent {
        assert_eq!(header_value(&echo.headers, name), Some(value), "{name}");
    }
}

/// An answer with a status outside 2xx is returned as an answer, not as an error.
#[wasm_bindgen_test]
async fn test_fetch_error_status_is_a_response() {
    let transport = transport();
    for code in [404u16, 503] {
        let response = transport
            .send(request("GET", &format!("/rig/status?code={code}")))
            .await
            .unwrap();
        assert_eq!(response.status, code);
        assert_eq!(response.body, format!("status {code}").into_bytes());
    }
}

/// A redirect answer is an error, `Other`, and its target is never requested: the rig sees
/// the redirect request only.
#[wasm_bindgen_test]
async fn test_fetch_redirect_is_an_error_and_not_followed() {
    let tag = fresh_tag("redirect");
    let error = transport()
        .send(request("GET", &format!("/rig/redirect?tag={tag}")))
        .await
        .unwrap_err();
    assert!(matches!(error, TransportError::Other(_)), "{error:?}");
    assert_eq!(count(&tag).await, 1);
}

/// An answer body over `max_response_bytes` is `TooLarge` with that limit, counted as it
/// streams, with a `content-length` and without one; a body of exactly the limit is read.
#[wasm_bindgen_test]
async fn test_fetch_body_over_the_limit_is_too_large() {
    let limit = 1_000;
    let mut small = config();
    small.max_response_bytes = limit;
    let transport = FetchTransport::allowing_localhost_for_loopback_tests(small);
    for chunked in ["", "&chunked=1"] {
        let over = format!("/rig/bytes?n=5000&seed=3{chunked}");
        let error = transport.send(request("GET", &over)).await.unwrap_err();
        assert_eq!(error, TransportError::TooLarge(limit), "{over}");

        let at = format!("/rig/bytes?n={limit}&seed=3{chunked}");
        let response = transport.send(request("GET", &at)).await.unwrap();
        assert_eq!(response.body, rig_bytes(1_000, 3), "{at}");
    }
}

/// An answer to account discovery (`GET /v1/<id>/account`, Dispatch wire 7.4.18) is held to
/// the smaller bound the Dispatch sets for it, `MAX_ACCOUNT_OBSERVATION_BYTES` (Dispatch
/// account binding 2), under the default `max_response_bytes`: one byte over is `TooLarge`
/// with that bound, with a `content-length` and without one, and a body of exactly the bound
/// is read. A smaller `max_response_bytes` still applies. The rig answers `/v1/rig/account`
/// itself.
#[wasm_bindgen_test]
async fn test_fetch_account_discovery_answer_is_capped() {
    let cap = MAX_ACCOUNT_OBSERVATION_BYTES;
    let cap_bytes = u64::try_from(cap).expect("the bound fits in a u64");
    assert!(config().max_response_bytes > cap_bytes);
    let transport = transport();
    for chunked in ["", "&chunked=1"] {
        let over = format!("/v1/rig/account?n={}&seed=3{chunked}", cap + 1);
        let error = transport.send(request("GET", &over)).await.unwrap_err();
        assert_eq!(error, TransportError::TooLarge(cap_bytes), "{over}");

        let at = format!("/v1/rig/account?n={cap}&seed=3{chunked}");
        let response = transport.send(request("GET", &at)).await.unwrap();
        assert_eq!(response.status, 200, "{at}");
        assert_eq!(response.body, rig_bytes(cap, 3), "{at}");
    }

    let smaller = cap_bytes / 2;
    let path = format!("/v1/rig/account?n={cap}&seed=3");
    let mut small = config();
    small.max_response_bytes = smaller;
    let error = FetchTransport::allowing_localhost_for_loopback_tests(small)
        .send(request("GET", &path))
        .await
        .unwrap_err();
    assert_eq!(error, TransportError::TooLarge(smaller), "{path}");
}

/// An answer that announces a `content-length` and breaks off after 16 bytes is `Other`, an
/// unknown outcome, also when the length is beyond what a 32-bit WebAssembly instance can
/// hold, and when it is over the limit: the announced length sizes no buffer, and the limit
/// counts only the bytes read.
#[wasm_bindgen_test]
async fn test_fetch_body_shorter_than_announced_is_other() {
    for (limit, length) in [
        (u64::MAX, 1_000u64),
        (u64::MAX, 3_000_000_000),
        (100, 1_000),
    ] {
        let mut limited = config();
        limited.max_response_bytes = limit;
        let transport = FetchTransport::allowing_localhost_for_loopback_tests(limited);
        let path = format!("/rig/truncated?length={length}");
        let error = transport.send(request("GET", &path)).await.unwrap_err();
        assert!(
            matches!(error, TransportError::Other(_)),
            "{path} with limit {limit}: {error:?}"
        );
    }
}

/// The answer to a `HEAD` is returned, with no body, though its `content-length` announces
/// more than the limit: the limit counts the bytes read, not the length announced.
#[wasm_bindgen_test]
async fn test_fetch_head_answer_is_not_held_to_its_announced_length() {
    let limit = 10;
    let mut small = config();
    small.max_response_bytes = limit;
    let response = FetchTransport::allowing_localhost_for_loopback_tests(small)
        .send(request("HEAD", "/rig/echo"))
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    let announced: u64 = response
        .header("content-length")
        .and_then(|length| length.parse().ok())
        .expect("the answer to a HEAD announces its length");
    assert!(announced > limit, "content-length {announced}");
    assert!(response.body.is_empty());
}

/// An answer whose signed header (`Dispatch-Head`, `Dispatch-Server-Time` or
/// `Dispatch-Service-Signature`) `fetch` cannot hand on as received is refused as
/// `UnreadableSignedHeader`: one sent twice, which `fetch` joins into one value with ", ", one
/// with a tab inside its value, and one with a byte that is not printable ASCII (Dispatch wire
/// 7.1 "The head and repeated headers").
#[wasm_bindgen_test]
async fn test_fetch_signed_header_not_read_exactly_is_refused() {
    let transport = transport();
    for case in ["repeated-signed", "tab-signed", "nontext-signed"] {
        let path = format!("/rig/headers?case={case}");
        let error = transport.send(request("GET", &path)).await.err();
        assert_eq!(
            error,
            Some(TransportError::UnreadableSignedHeader { status: 200 }),
            "{path}"
        );
    }
}

/// Another header sent twice comes back as the one value `fetch` joins with ", ", and one whose
/// value is not text is left out. Neither fails the answer: nothing reads them.
#[wasm_bindgen_test]
async fn test_fetch_unsigned_header_joined_or_left_out() {
    let transport = transport();
    let joined = transport
        .send(request("GET", "/rig/headers?case=repeated-unsigned"))
        .await
        .unwrap();
    assert_eq!(joined.status, 200);
    assert_eq!(joined.header("x-rig-fixed"), Some("a, b"));

    let left_out = transport
        .send(request("GET", "/rig/headers?case=nontext-unsigned"))
        .await
        .unwrap();
    assert_eq!(left_out.status, 200);
    assert_eq!(left_out.header("x-rig-fixed"), None);
    assert_eq!(left_out.body, b"headers");
}

/// An origin the transport refuses is `Refused`, though each one points at the rig's own
/// port: plain `http`, a port that is not allowed, an address literal, and `localhost` through
/// `FetchTransport::new`. The transport returns `Refused` only from its checks before `fetch`.
/// For the last three the rig's counter also shows that no request reached it; it cannot see
/// a plain `http` request (see that case).
#[wasm_bindgen_test]
async fn test_fetch_refused_origins_send_nothing() {
    let port = port();
    let echo_request = |origin: String, tag: &str| {
        let mut request = request("GET", &format!("/rig/echo?tag={tag}"));
        request.origin = origin;
        request
    };

    // The rig serves only TLS and counts a request only once its handshake is done, so its
    // counter reads 0 for a plain `http` request whether or not one was sent. Here `Refused`
    // alone shows that the transport refused the origin before `fetch`.
    let tag = fresh_tag("refused-http");
    assert_refused_unsent(
        &transport(),
        echo_request(format!("http://localhost:{port}"), &tag),
        &tag,
    )
    .await;

    let tag = fresh_tag("refused-port");
    assert_refused_unsent(
        &FetchTransport::allowing_localhost_for_loopback_tests(FetchConfig::default()),
        echo_request(origin().into(), &tag),
        &tag,
    )
    .await;

    let tag = fresh_tag("refused-address");
    assert_refused_unsent(
        &transport(),
        echo_request(format!("https://127.0.0.1:{port}"), &tag),
        &tag,
    )
    .await;

    let tag = fresh_tag("refused-localhost");
    assert_refused_unsent(
        &FetchTransport::new(config()),
        echo_request(origin().into(), &tag),
        &tag,
    )
    .await;
}

/// An origin that does not answer is `Other`, an unknown outcome, never `Connect` or
/// `Refused`, which would tell the client nothing was sent.
#[wasm_bindgen_test]
async fn test_fetch_unreachable_origin_is_other() {
    let closed_port = closed_port();
    let mut closed = config();
    closed.extra_ports.push(closed_port);
    let mut unreachable = request("GET", "/rig/health");
    unreachable.origin = format!("https://localhost:{closed_port}");
    let error = FetchTransport::allowing_localhost_for_loopback_tests(closed)
        .send(unreachable)
        .await
        .unwrap_err();
    assert!(matches!(error, TransportError::Other(_)), "{error:?}");
}

/// A call past its timeout is `Timeout`, as soon as the timeout passes rather than when the
/// slow answer comes.
#[wasm_bindgen_test]
async fn test_fetch_call_past_its_timeout_is_timeout() {
    let mut short = config();
    short.request_timeout_ms = 300;
    let transport = FetchTransport::allowing_localhost_for_loopback_tests(short);
    let started = js_sys::Date::now();
    let error = transport
        .send(request("GET", "/rig/slow?ms=3000"))
        .await
        .unwrap_err();
    let elapsed = js_sys::Date::now() - started;
    assert_eq!(error, TransportError::Timeout);
    assert!(
        (250.0..2_000.0).contains(&elapsed),
        "returned after {elapsed} ms"
    );
}
