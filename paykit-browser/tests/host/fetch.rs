//! `FetchTransport`: the checks it makes before it calls `fetch`. Every request here but one is
//! refused before `fetch`, so none of those reaches the network; the public hosts are under
//! `.invalid`, which never resolves, or a top-level name that does not exist, in case one did.
//! The one that is sent goes to the test runner's own server on this machine, which serves the
//! page.

use paykit_browser::fetch::{FetchConfig, FetchTransport};
use pubky_dispatch_client::transport::{Header, Request, TimeoutClass, Transport, TransportError};
use wasm_bindgen_test::wasm_bindgen_test;

use crate::support::page_server_port;

fn request(origin: &str) -> Request {
    Request {
        method: "GET".into(),
        origin: origin.into(),
        path_and_query: "/v1/x/directory".into(),
        headers: Vec::new(),
        body: Vec::new(),
        timeout: TimeoutClass::Ordinary,
    }
}

/// A config that allows port 8443, so an origin on it is refused only for its host.
fn config() -> FetchConfig {
    let mut config = FetchConfig::default();
    config.extra_ports = vec![8443];
    config
}

/// A request that passes the origin checks and then fails the header check, before `fetch`:
/// a header `fetch` forbids.
fn with_forbidden_header(origin: &str) -> Request {
    let mut request = request(origin);
    request
        .headers
        .push(Header::new("host", "dispatch.invalid"));
    request
}

/// The defaults are those of the native transport (`HttpConfig`): the body limit holds the
/// largest peer list at the service's default limits, 33 MiB (Dispatch wire 7.1 "Answer
/// sizes"). `test_http_config_defaults_match_the_fetch_defaults` (`native.rs`) checks the same
/// values against `HttpConfig` natively; change both tests together.
#[wasm_bindgen_test]
fn test_fetch_config_defaults_match_the_native_transport() {
    let config = FetchConfig::default();
    assert_eq!(config.request_timeout_ms, 10_000);
    assert_eq!(config.long_timeout_ms, 40_000);
    assert!(config.extra_ports.is_empty());
    assert_eq!(config.max_response_bytes, 33 << 20);
}

/// Origins outside the Dispatch's rules, and the names of the local machine in every spelling,
/// are refused before `fetch` (Dispatch wire 7.1, 8.2).
#[wasm_bindgen_test]
async fn test_fetch_refuses_origins_before_sending() {
    let transport = FetchTransport::new(config());
    for origin in [
        "http://dispatch.invalid",
        "https://127.0.0.1",
        "https://[::1]",
        "https://dispatch.invalid:6379",
        "https://user@dispatch.invalid",
        "https://dispatch.invalid/path",
        "https://localhost:8443",
        "https://LOCALHOST",
        "https://localhost.",
        "https://inbox.localhost",
        "https://Inbox.LocalHost:8443",
        "https://localhost.localdomain",
        "https://LocalHost.LocalDomain:8443",
        "https://localhost6.localdomain6",
        "https://localdomain",
        "https://dispatch.localdomain",
    ] {
        let error = transport.send(request(origin)).await.unwrap_err();
        assert!(
            matches!(error, TransportError::Refused(_)),
            "{origin}: {error:?}"
        );
    }
    // An origin on an allowed port passes the origin checks: the header check refuses it.
    let error = transport
        .send(with_forbidden_header("https://dispatch.invalid:8443"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, TransportError::InvalidRequest(_)),
        "{error:?}"
    );
}

/// Host names browsers resolve on the local network are refused before `fetch`, by both
/// constructors, in any case: a name of one label, and `local`, `internal`, `home.arpa`,
/// `lan`, `home`, `corp`, `private` and `intranet` and the names under them (Dispatch wire 8.2).
#[wasm_bindgen_test]
async fn test_fetch_refuses_local_network_names_before_sending() {
    let local_names = [
        "https://router",
        "https://Router:8443",
        "https://router.",
        "https://local",
        "https://printer.local",
        "https://Printer.LOCAL",
        "https://dispatch.internal",
        "https://internal",
        "https://home.arpa",
        "https://dispatch.home.arpa",
        "https://dispatch.Home.Arpa:8443",
        "https://dispatch.lan",
        "https://lan",
        "https://router.home",
        "https://Router.Home:8443",
        "https://home",
        "https://nas.corp",
        "https://dispatch.private",
        "https://intranet",
        "https://wiki.intranet",
    ];
    for transport in [
        FetchTransport::new(config()),
        FetchTransport::allowing_localhost_for_loopback_tests(config()),
    ] {
        for origin in local_names {
            let error = transport.send(request(origin)).await.unwrap_err();
            assert!(
                matches!(error, TransportError::Refused(_)),
                "{origin}: {error:?}"
            );
        }
        // A suffix that only ends a label, a suffix as an inner label, and a public IPv6
        // literal, which has no dot, pass the origin checks: the header check refuses them.
        for origin in [
            "https://dispatch.xlan",
            "https://dispatch.myhome.arpa",
            "https://local.dispatch.invalid",
            "https://dispatch.homes.example",
            "https://dispatch.xcorp",
            "https://home.dispatch.invalid",
            "https://[2606:4700::1111]:8443",
        ] {
            let error = transport
                .send(with_forbidden_header(origin))
                .await
                .unwrap_err();
            assert!(
                matches!(error, TransportError::InvalidRequest(_)),
                "{origin}: {error:?}"
            );
        }
    }
}

/// The loopback test transport allows the names of the local machine, but still only over
/// `https`, on allowed ports, and never to a private address literal.
#[wasm_bindgen_test]
async fn test_fetch_for_loopback_tests_allows_only_localhost() {
    let transport = FetchTransport::allowing_localhost_for_loopback_tests(config());
    for origin in [
        "http://localhost:8443",
        "https://localhost:9999",
        "https://127.0.0.1:8443",
        "https://[::1]:8443",
        "http://localhost.localdomain",
    ] {
        let error = transport.send(request(origin)).await.unwrap_err();
        assert!(
            matches!(error, TransportError::Refused(_)),
            "{origin}: {error:?}"
        );
    }
    // The names of the local machine pass the origin checks: the header check refuses the
    // request.
    for origin in [
        "https://localhost:8443",
        "https://inbox.localhost",
        "https://localhost.localdomain",
        "https://localhost6.localdomain6:8443",
    ] {
        let error = transport
            .send(with_forbidden_header(origin))
            .await
            .unwrap_err();
        assert!(
            matches!(error, TransportError::InvalidRequest(_)),
            "{origin}: {error:?}"
        );
    }
}

/// A request `fetch` would not send as signed is refused before `fetch`: a path or query the
/// URL parser changes, a fragment, a header `fetch` forbids, trims, merges or refuses, a
/// method it refuses or upper-cases, and a body on a `GET` (Dispatch wire 7.1).
#[wasm_bindgen_test]
async fn test_fetch_refuses_requests_it_cant_send_as_signed() {
    let transport = FetchTransport::new(FetchConfig::default());
    let origin = "https://dispatch.invalid";
    let mut cases = Vec::new();
    for path in [
        "v1/x/directory",
        "/v1/x/../y",
        "/v1/x directory",
        "/v1/x/feed?after=a b",
        "/v1/x/directory#part",
    ] {
        let mut request = request(origin);
        request.path_and_query = path.into();
        cases.push(request);
    }
    for headers in [
        vec![Header::new("host", "dispatch.invalid")],
        vec![Header::new("cookie", "a=b")],
        vec![Header::new("sec-anything", "a")],
        vec![Header::new("proxy-anything", "a")],
        vec![Header::new("dispatch-identity", " padded")],
        vec![Header::new("dispatch-identity", "a\nb")],
        vec![Header::new("dispatch-identity", "caf\u{e9}")],
        vec![Header::new("bad name", "a")],
        vec![
            Header::new("dispatch-identity", "a"),
            Header::new("Dispatch-Identity", "b"),
        ],
    ] {
        let mut request = request(origin);
        request.headers = headers;
        cases.push(request);
    }
    // `fetch` upper-cases `get` and `post` without an error; only the transport's own check
    // of the method it built refuses them.
    for method in ["TRACE", "CONNECT", "BAD METHOD", "get", "post"] {
        let mut request = request(origin);
        request.method = method.into();
        cases.push(request);
    }
    let mut get_with_body = request(origin);
    get_with_body.body = b"{}".to_vec();
    cases.push(get_with_body);
    for case in cases {
        let error = transport.send(case.clone()).await.unwrap_err();
        assert!(
            matches!(error, TransportError::InvalidRequest(_)),
            "{} {} {:?}: {error:?}",
            case.method,
            case.path_and_query,
            case.headers
        );
    }
}

/// The origin of the local Dispatch in the tests for local development, and its listener port.
const LOCAL_ORIGIN: &str = "https://localhost:8443";
const LISTENER_PORT: u16 = 8080;

fn local(origin: &str, listener_port: u16) -> Result<FetchTransport, TransportError> {
    FetchTransport::for_local_development(config(), origin, listener_port)
}

/// The transport for local development takes only `https://localhost`, with or without a port,
/// and a listener port other than 0.
#[wasm_bindgen_test]
fn test_fetch_for_local_development_accepts_only_a_localhost_origin_and_a_port() {
    for origin in [
        "https://localhost",
        "https://localhost:1",
        "https://localhost:443",
        "https://localhost:65535",
    ] {
        assert!(local(origin, LISTENER_PORT).is_ok(), "{origin}");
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
        "https://localhost:8443@dispatch.invalid",
        "https://user@localhost:8443",
        "https://localhost.dispatch.invalid",
        "https://localhost.:8443",
        "https://127.0.0.1:8443",
        "https://[::1]:8443",
        "https://dispatch.invalid",
    ] {
        let error = local(origin, LISTENER_PORT).unwrap_err();
        assert!(
            matches!(error, TransportError::Refused(_)),
            "{origin}: {error:?}"
        );
    }
    let error = local(LOCAL_ORIGIN, 0).unwrap_err();
    assert!(matches!(error, TransportError::Refused(_)), "{error:?}");
}

/// The transport for local development refuses every origin but its own before `fetch`, its
/// listener's own address and a port in `extra_ports` included (Dispatch wire 7.1).
#[wasm_bindgen_test]
async fn test_fetch_for_local_development_refuses_other_origins_before_sending() {
    // `config` allows port 8443, which this Dispatch's origin doesn't have.
    let transport = local("https://localhost:8444", LISTENER_PORT).unwrap();
    for origin in [
        "https://dispatch.invalid",
        "https://localhost",
        "https://localhost:8443",
        "https://LOCALHOST:8444",
        "https://localhost:8444/",
        "http://localhost:8444",
        "https://127.0.0.1:8444",
        "http://127.0.0.1:8080",
    ] {
        let error = transport.send(request(origin)).await.unwrap_err();
        assert!(
            matches!(error, TransportError::Refused(_)),
            "{origin}: {error:?}"
        );
    }
}

/// The transport for local development passes its own origin, whatever the listener port, 80
/// included, which a URL leaves out: the header check refuses the request. A path or query the
/// URL parser changes is refused as for any other origin (Dispatch wire 7.1).
#[wasm_bindgen_test]
async fn test_fetch_for_local_development_sends_only_the_signed_path() {
    for listener_port in [80, LISTENER_PORT] {
        let transport = local(LOCAL_ORIGIN, listener_port).unwrap();
        let error = transport
            .send(with_forbidden_header(LOCAL_ORIGIN))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, TransportError::InvalidRequest(what) if what.contains("header")),
            "{listener_port}: {error:?}"
        );
        for path in [
            "v1/x/directory",
            "@dispatch.invalid/v1/x",
            "/v1/x/../y",
            "/v1/x directory",
            "/v1/x/feed?after=a b",
            "/v1/x/directory#part",
        ] {
            let mut request = request(LOCAL_ORIGIN);
            request.path_and_query = path.into();
            let error = transport.send(request).await.unwrap_err();
            assert!(
                matches!(error, TransportError::InvalidRequest(_)),
                "{path}: {error:?}"
            );
        }
    }
}

/// The transport for local development reaches the listener over plain HTTP. The listener is the
/// server the page came from, so the browser asks it for no CORS answer.
#[wasm_bindgen_test]
async fn test_fetch_for_local_development_reaches_its_listener() {
    let port = page_server_port();
    let origin = format!("https://localhost:{port}");
    let mut request = request(&origin);
    request.path_and_query = "/".into();
    let response = local(&origin, port).unwrap().send(request).await.unwrap();
    assert_eq!(response.status, 200);
    assert!(!response.body.is_empty());
}
