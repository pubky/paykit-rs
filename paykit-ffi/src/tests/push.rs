//! Push registration through the wallet bindings (Dispatch spec 9; Dispatch wire 8.1, 8.3).

use super::{
    method::Account,
    refusal::categorized,
    wallet::{enrolled_payer, host, run},
};
use crate::{
    ApnsEnv, DeliveryEvent, NativeWallet, PushPlatform, WalletError, WalletEventData, WalletHost,
    WalletPushRelay,
};
use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, Header, Request, Response, Transport, TransportError,
};
use pubky_dispatch_harness::{Backend, World};
use serde_json::{json, Value};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The relay's origin, and the URL the service sends pushes to there: one relay host both
/// harness backends accept.
const RELAY_ORIGIN: &str = "https://push.example";
const RELAY_URL: &str = "https://push.example/v1/hook";
/// What the scripted relay answers, in seconds, with its `503`.
const RETRY_AFTER_S: u64 = 7;

/// How the scripted relay answers its next registrations.
#[derive(Clone, Copy)]
enum Answer {
    Accept,
    /// `400 bad_request`: a lasting refusal.
    Refuse,
    /// `503 unavailable` with a `retry-after`: a failure that may pass.
    Unavailable,
}

/// A push relay's `POST /v1/register` (Dispatch wire 8.3) on top of the test world's
/// transport, which carries every other request. Its answers never echo the device token.
struct ScriptedRelay {
    world: Arc<dyn Transport>,
    answer: Mutex<Answer>,
    calls: AtomicUsize,
    push_keys: Mutex<Vec<String>>,
}

impl ScriptedRelay {
    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn push_keys(&self) -> Vec<String> {
        self.push_keys.lock().unwrap().clone()
    }

    fn register(&self, request: &Request) -> Response {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        if let Some(key) = body["push_key"].as_str() {
            self.push_keys.lock().unwrap().push(key.into());
        }
        let (status, headers, body) = match *self.answer.lock().unwrap() {
            Answer::Accept => (200, vec![], json!({ "handle": format!("handle-{n}") })),
            Answer::Refuse => (400, vec![], json!({ "code": "bad_request" })),
            Answer::Unavailable => (
                503,
                vec![Header::new("retry-after", &RETRY_AFTER_S.to_string())],
                json!({ "code": "unavailable" }),
            ),
        };
        Response {
            status,
            headers,
            body: body.to_string().into_bytes(),
        }
    }
}

impl Transport for ScriptedRelay {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if request.method == "POST" && request.url() == format!("{RELAY_ORIGIN}/v1/register") {
            let response = self.register(&request);
            return Box::pin(async move { Ok(response) });
        }
        self.world.send(request)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.world.send_before(request, first)
    }
}

/// The scripted relay on `host`'s transport, and the wallet's relay object reaching it.
fn scripted_relay(host: &WalletHost) -> TestResult<(Arc<ScriptedRelay>, Arc<WalletPushRelay>)> {
    let scripted = Arc::new(ScriptedRelay {
        world: host.transport.clone(),
        answer: Mutex::new(Answer::Accept),
        calls: AtomicUsize::new(0),
        push_keys: Mutex::default(),
    });
    let mut relayed = host.clone();
    relayed.transport = scripted.clone();
    let relay = WalletPushRelay::new(Arc::new(relayed), RELAY_ORIGIN.into(), PushPlatform::Fcm)?;
    Ok((scripted, relay))
}

/// An enrolled payer, its scripted relay and the wallet's relay object, on `root`.
async fn pushing_wallet(
    world: &World,
    root: &std::path::Path,
) -> TestResult<(Arc<NativeWallet>, Arc<ScriptedRelay>, Arc<WalletPushRelay>)> {
    let account = Arc::new(Account::open(root, world.clock().clone()));
    let (host, wallet, _, _) = Box::pin(enrolled_payer(world, root, account)).await?;
    let (scripted, relay) = scripted_relay(&host)?;
    Ok((wallet, scripted, relay))
}

/// The case and code of a failed call.
fn case_and_code(error: WalletError) -> TestResult<(&'static str, String)> {
    let (case, failure) = categorized(error).ok_or("expected a categorized failure")?;
    Ok((case, failure.code()))
}

/// The delivery events of the wallet's next receive pages.
async fn delivery_events(wallet: &NativeWallet) -> TestResult<Vec<DeliveryEvent>> {
    let mut events = Vec::new();
    for _ in 0..8 {
        let report = wallet.receive().await?;
        events.extend(report.events.into_iter().filter_map(|e| match e.data {
            WalletEventData::Delivery { event } => Some(event),
            _ => None,
        }));
        if !report.more {
            return Ok(events);
        }
    }
    Err("wallet did not finish its pages".into())
}

#[test]
fn test_push_platform_maps_to_the_dispatch_platform() {
    use pubky_dispatch_client::app;
    let cases = [
        (PushPlatform::Fcm, app::PushPlatform::Fcm),
        (
            PushPlatform::Apns { env: None },
            app::PushPlatform::Apns { env: None },
        ),
        (
            PushPlatform::Apns {
                env: Some(ApnsEnv::Production),
            },
            app::PushPlatform::Apns {
                env: Some(app::ApnsEnv::Production),
            },
        ),
        (
            PushPlatform::Apns {
                env: Some(ApnsEnv::Sandbox),
            },
            app::PushPlatform::Apns {
                env: Some(app::ApnsEnv::Sandbox),
            },
        ),
    ];
    for (platform, expected) in cases {
        assert_eq!(app::PushPlatform::from(platform), expected);
    }
}

async fn registration(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted, relay) = Box::pin(pushing_wallet(world, root.path())).await?;
    let registered = wallet
        .register_push(relay, RELAY_URL.into(), "device-token".into())
        .await?;
    assert_eq!(registered.relay_url, RELAY_URL);
    assert_eq!(registered.handles, 1);
    assert_eq!(scripted.calls(), 1);
    let events = delivery_events(&wallet).await?;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, DeliveryEvent::PushRegistered { handles: 1 })),
        "the next receive reports the registration"
    );
    // Nothing was registered again, so the following receive reports none.
    assert!(!delivery_events(&wallet)
        .await?
        .iter()
        .any(|e| matches!(e, DeliveryEvent::PushRegistered { .. })));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_register_reports_the_registration_on_scripted() {
    run(Backend::Scripted, registration);
}
#[test]
fn test_push_register_reports_the_registration_on_postgresql() {
    run(Backend::Service, registration);
}

async fn rotation(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted, relay) = Box::pin(pushing_wallet(world, root.path())).await?;
    // Without a registration at the current service there is no push key to replace.
    let error = wallet
        .rotate_push_key(relay.clone())
        .await
        .err()
        .ok_or("a rotation without a registration")?;
    assert_eq!(
        case_and_code(error)?,
        ("needs_user", "client_not_now".into())
    );
    assert_eq!(scripted.calls(), 0);

    wallet
        .register_push(relay.clone(), RELAY_URL.into(), "first-token".into())
        .await?;
    let again = wallet
        .register_push(relay.clone(), RELAY_URL.into(), "second-token".into())
        .await?;
    assert_eq!(again.handles, 1);
    let rotated = wallet.rotate_push_key(relay).await?;
    assert_eq!(rotated.relay_url, RELAY_URL);
    assert_eq!(rotated.handles, 1);
    // The same relay URL keeps the push key; the rotation binds the token to a new one.
    let keys = scripted.push_keys();
    assert_eq!(keys.len(), 3);
    assert_eq!(keys[0], keys[1]);
    assert_ne!(keys[1], keys[2]);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_rotate_key_binds_a_new_push_key_on_scripted() {
    run(Backend::Scripted, rotation);
}
#[test]
fn test_push_rotate_key_binds_a_new_push_key_on_postgresql() {
    run(Backend::Service, rotation);
}

async fn relay_refusal(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted, relay) = Box::pin(pushing_wallet(world, root.path())).await?;
    scripted.answer(Answer::Refuse);
    let error = wallet
        .register_push(relay.clone(), RELAY_URL.into(), "device-token".into())
        .await
        .err()
        .ok_or("a refused registration")?;
    assert_eq!(
        case_and_code(error)?,
        ("not_sent", "push_relay_refused".into())
    );
    // A relay's refusal keeps the setting and the push key the service minted: the
    // registration resumes from them, with no call naming the token again.
    scripted.answer(Answer::Accept);
    let resumed = wallet
        .reregister_push(relay.clone())
        .await?
        .ok_or("the setting the refused registration left")?;
    assert_eq!(resumed.relay_url, RELAY_URL);
    assert_eq!(resumed.handles, 1);
    let keys = scripted.push_keys();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
    // Once set, it answers the registration as it stands, without the relay.
    let set = wallet.reregister_push(relay).await?.ok_or("the set one")?;
    assert_eq!(set.handles, 1);
    assert_eq!(scripted.calls(), 2);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_relay_refusal_resumes_from_the_kept_setting_on_scripted() {
    run(Backend::Scripted, relay_refusal);
}
#[test]
fn test_push_relay_refusal_resumes_from_the_kept_setting_on_postgresql() {
    run(Backend::Service, relay_refusal);
}

async fn relay_unavailable(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted, relay) = Box::pin(pushing_wallet(world, root.path())).await?;
    scripted.answer(Answer::Unavailable);
    let error = wallet
        .register_push(relay.clone(), RELAY_URL.into(), "device-token".into())
        .await
        .err()
        .ok_or("a registration the relay couldn't take")?;
    let (case, failure) = categorized(error).ok_or("expected a categorized failure")?;
    assert_eq!(
        (case, failure.code().as_str(), failure.retry_after_ms()),
        (
            "retry_later",
            "push_relay_unavailable",
            Some(RETRY_AFTER_S * 1000)
        )
    );
    scripted.answer(Answer::Accept);
    let resumed = wallet
        .reregister_push(relay)
        .await?
        .ok_or("the setting the failed registration left")?;
    assert_eq!(resumed.handles, 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_relay_unavailable_retries_later_on_scripted() {
    run(Backend::Scripted, relay_unavailable);
}
#[test]
fn test_push_relay_unavailable_retries_later_on_postgresql() {
    run(Backend::Service, relay_unavailable);
}

async fn unregistration(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted, relay) = Box::pin(pushing_wallet(world, root.path())).await?;
    // Without a setting there is nothing to remove, and nothing is reported.
    wallet.unregister_push().await?;
    assert!(!delivery_events(&wallet)
        .await?
        .iter()
        .any(|e| matches!(e, DeliveryEvent::PushRemoved)));

    wallet
        .register_push(relay.clone(), RELAY_URL.into(), "device-token".into())
        .await?;
    wallet.unregister_push().await?;
    assert!(
        delivery_events(&wallet)
            .await?
            .iter()
            .any(|e| matches!(e, DeliveryEvent::PushRemoved)),
        "the next receive reports the removal"
    );
    assert!(wallet.reregister_push(relay).await?.is_none());
    assert_eq!(scripted.calls(), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_unregister_removes_the_setting_on_scripted() {
    run(Backend::Scripted, unregistration);
}
#[test]
fn test_push_unregister_removes_the_setting_on_postgresql() {
    run(Backend::Service, unregistration);
}

async fn invalid_inputs(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted, relay) = Box::pin(pushing_wallet(world, root.path())).await?;
    // The Dispatch client refuses an empty token before any call.
    let error = wallet
        .register_push(relay.clone(), RELAY_URL.into(), String::new())
        .await
        .err()
        .ok_or("an empty device token")?;
    assert_eq!(case_and_code(error)?, ("not_sent", "client_usage".into()));
    // The relay object refuses a relay URL outside its origin, sending nothing there.
    let error = wallet
        .register_push(
            relay.clone(),
            "https://other.example/v1/hook".into(),
            "device-token".into(),
        )
        .await
        .err()
        .ok_or("a relay URL outside the relay origin")?;
    assert_eq!(
        case_and_code(error)?,
        ("not_sent", "push_relay_refused".into())
    );
    assert_eq!(scripted.calls(), 0);
    // The right relay URL then replaces what the refused one started.
    let registered = wallet
        .register_push(relay, RELAY_URL.into(), "device-token".into())
        .await?;
    assert_eq!(registered.relay_url, RELAY_URL);
    assert_eq!(registered.handles, 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_register_refuses_invalid_inputs_on_scripted() {
    run(Backend::Scripted, invalid_inputs);
}
#[test]
fn test_push_register_refuses_invalid_inputs_on_postgresql() {
    run(Backend::Service, invalid_inputs);
}

async fn relay_origin(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let host = host(world, root.path(), account);
    WalletPushRelay::new(host.clone(), RELAY_ORIGIN.into(), PushPlatform::Fcm)?;
    for origin in [
        "http://push.example",
        "https://push.example:8443",
        "https://push.example/v1",
    ] {
        assert!(
            matches!(
                WalletPushRelay::new(
                    host.clone(),
                    origin.into(),
                    PushPlatform::Apns { env: None }
                ),
                Err(WalletError::InvalidInput { field }) if field == "push relay origin"
            ),
            "{origin}"
        );
    }
    Ok(())
}

#[test]
fn test_push_relay_refuses_an_origin_other_than_https_on_scripted() {
    run(Backend::Scripted, relay_origin);
}
#[test]
fn test_push_relay_refuses_an_origin_other_than_https_on_postgresql() {
    run(Backend::Service, relay_origin);
}

async fn token_redaction(world: &World) -> TestResult {
    const SENTINEL: &str = "sentinel-device-token-5f2a";
    let root = tempfile::tempdir()?;
    let (wallet, scripted, relay) = Box::pin(pushing_wallet(world, root.path())).await?;
    assert!(!format!("{relay:?}").contains("push.example"));
    scripted.answer(Answer::Refuse);
    let error = wallet
        .register_push(relay.clone(), RELAY_URL.into(), SENTINEL.into())
        .await
        .err()
        .ok_or("a refused registration")?;
    let shown = [format!("{error:?}"), error.to_string()];
    let (case, failure) = categorized(error).ok_or("expected a categorized failure")?;
    assert_eq!(
        (case, failure.code().as_str()),
        ("not_sent", "push_relay_refused")
    );
    for text in shown
        .iter()
        .chain([&format!("{failure:?}"), &failure.context()])
    {
        assert!(!text.contains(SENTINEL), "{text}");
    }
    assert!(!format!("{relay:?}").contains(SENTINEL));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_errors_never_show_the_device_token_on_scripted() {
    run(Backend::Scripted, token_redaction);
}
#[test]
fn test_push_errors_never_show_the_device_token_on_postgresql() {
    run(Backend::Service, token_redaction);
}
