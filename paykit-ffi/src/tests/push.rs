//! Push registration through the wallet bindings (Dispatch spec 9; Dispatch wire 8.1, 8.3).

use super::{
    method::Account,
    payee::{invalid, refused},
    refusal::categorized,
    wallet::{enrolled_payer, run},
};
use crate::{
    ApnsEnv, DeliveryEvent, NativeWallet, PushPlatform, WalletEventData, WalletHost,
    WalletPushRelay,
};
use pubky_dispatch_client::app::MAX_DEVICE_TOKEN_BYTES;
use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, Header, Request, Response, Transport, TransportError,
};
use pubky_dispatch_harness::{Backend, World};
use serde_json::{json, Value};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::watch;

mod waiting;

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
    /// `429 quota_exceeded`: the push key holds all the handles the relay keeps.
    QuotaExceeded,
}

/// A push relay's `POST /v1/register` (Dispatch wire 8.3) on top of the test world's
/// transport, which carries every other request. Its answers never echo the device token.
struct ScriptedRelay {
    world: Arc<dyn Transport>,
    answer: Mutex<Answer>,
    calls: AtomicUsize,
    push_keys: Mutex<Vec<String>>,
    /// Each request's method and path, without the query, in the order they were sent.
    sent: Mutex<Vec<String>>,
    /// Whether the own feed's reads fail to connect.
    feed_down: AtomicBool,
    /// The same app on another device, which replaces the push key during each registration.
    rival: Mutex<Option<Arc<NativeWallet>>>,
    /// While set, the relay takes registrations and answers none.
    silent: watch::Sender<bool>,
    /// The handles of each `PUT /push`, in the order they were sent.
    handles: Mutex<Vec<Vec<Value>>>,
}

impl ScriptedRelay {
    fn over(world: Arc<dyn Transport>) -> Arc<Self> {
        Arc::new(Self {
            world,
            answer: Mutex::new(Answer::Accept),
            calls: AtomicUsize::new(0),
            push_keys: Mutex::default(),
            sent: Mutex::default(),
            feed_down: AtomicBool::new(false),
            rival: Mutex::default(),
            silent: watch::Sender::new(false),
            handles: Mutex::default(),
        })
    }

    /// [`Self::over`] the transport of `host`, with that host sending through it.
    fn on(host: &WalletHost) -> (WalletHost, Arc<Self>) {
        let scripted = Self::over(host.transport.clone());
        let mut relayed = host.clone();
        relayed.transport = scripted.clone();
        (relayed, scripted)
    }

    /// Note `request`; `false` when it is a feed read the transport fails.
    fn note(&self, request: &Request) -> bool {
        let path = request.path_and_query.split('?').next().unwrap_or_default();
        self.sent
            .lock()
            .unwrap()
            .push(format!("{} {path}", request.method));
        if request.method == "PUT" && path.ends_with("/push") {
            let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
            let handles = body["handles"].as_array().cloned().unwrap_or_default();
            self.handles.lock().unwrap().push(handles);
        }
        !(request.method == "GET"
            && path.ends_with("/feed")
            && self.feed_down.load(Ordering::SeqCst))
    }

    /// Where the first request with `method` and a path ending in `suffix` was sent.
    fn first_sent(&self, method: &str, suffix: &str) -> Option<usize> {
        self.sent.lock().unwrap().iter().position(|sent| {
            sent.strip_prefix(method)
                .is_some_and(|path| path.starts_with(' ') && path.ends_with(suffix))
        })
    }

    fn forget_sent(&self) {
        self.sent.lock().unwrap().clear();
    }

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
            Answer::QuotaExceeded => (429, vec![], json!({ "code": "quota_exceeded" })),
        };
        Response {
            status,
            headers,
            body: body.to_string().into_bytes(),
        }
    }
}

impl Transport for ScriptedRelay {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.world.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if !self.note(&request) {
            return Box::pin(async { Err(TransportError::Connect("feed down".into())) });
        }
        if request.method == "POST" && request.url() == format!("{RELAY_ORIGIN}/v1/register") {
            let response = self.register(&request);
            let rival = self.rival.lock().unwrap().clone();
            let mut silent = self.silent.subscribe();
            return Box::pin(async move {
                let _ = silent.wait_for(|silent| !silent).await;
                if let Some(rival) = rival {
                    // The first rotation names the key it knows, and may only learn the
                    // newest one: the second then replaces that one.
                    for _ in 0..2 {
                        rival
                            .clone()
                            .rotate_push_key(relay())
                            .await
                            .expect("the rival's rotation");
                    }
                }
                Ok(response)
            });
        }
        self.world.send(request)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        if !self.note(&request) {
            return Box::pin(async { Err(TransportError::Connect("feed down".into())) });
        }
        self.world.send_before(request, first)
    }
}

/// The push relay the host passes to the push calls: the scripted relay's origin, for FCM.
fn relay() -> WalletPushRelay {
    WalletPushRelay {
        origin: RELAY_ORIGIN.into(),
        platform: PushPlatform::Fcm,
    }
}

/// An enrolled payer, reopened on a host whose transport is a scripted relay on top of the
/// test world's, with that relay, on `root`.
async fn pushing_wallet(
    world: &World,
    root: &std::path::Path,
) -> TestResult<(Arc<NativeWallet>, Arc<ScriptedRelay>)> {
    let account = Arc::new(Account::open(root, world.clock().clone()));
    let (host, wallet, app_id, _) = Box::pin(enrolled_payer(world, root, account)).await?;
    wallet.shutdown().await?;
    let (host, scripted) = ScriptedRelay::on(&host);
    Ok((host.load(app_id).await?, scripted))
}

/// An enrolled payer backed up on `root` and restored on `fresh`, on a host whose transport is
/// a scripted relay on top of the test world's, with that relay. The restore's first read is
/// still to be made.
async fn restored_pushing_wallet(
    world: &World,
    root: &std::path::Path,
    fresh: &std::path::Path,
) -> TestResult<(Arc<NativeWallet>, Arc<ScriptedRelay>)> {
    let account = Arc::new(Account::open(root, world.clock().clone()));
    let (_, wallet, app_id, _) = Box::pin(enrolled_payer(world, root, account.clone())).await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    let (host, scripted) = ScriptedRelay::on(&super::wallet::host(world, fresh, account));
    let restored = host.restore(app_id, backup).await?;
    assert!(restored.restore_state().await?.cursor.is_none());
    Ok((restored, scripted))
}

/// The delivery events of the wallet's next receive pages.
async fn delivery_events(wallet: &NativeWallet) -> TestResult<Vec<DeliveryEvent>> {
    let mut events = Vec::new();
    for _ in 0..8 {
        let report = wallet.receive_and_look_up().await?;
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
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    scripted.forget_sent();
    let registered = wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await?;
    assert_eq!(registered.relay_url, RELAY_URL);
    assert_eq!(registered.handles, 1);
    assert_eq!(scripted.calls(), 1);
    // With no restore under way, the call reads neither the feed nor the lists.
    assert_eq!(scripted.first_sent("GET", "/feed"), None);
    assert_eq!(scripted.first_sent("GET", "/allow"), None);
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
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    // Without a registration at the current service there is no push key to replace.
    refused(
        wallet.clone().rotate_push_key(relay()).await,
        "not_sent",
        "push_not_registered",
    )?;
    assert_eq!(scripted.calls(), 0);

    wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "first-token".into())
        .await?;
    let again = wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "second-token".into())
        .await?;
    assert_eq!(again.handles, 1);
    let rotated = wallet.clone().rotate_push_key(relay()).await?;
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

/// A rotation says `push_not_registered` only when there is no push key to replace, and then
/// sends nothing. An interrupted registration that got its push key is rotated, and what the
/// client waits for stays `client_not_now`.
async fn rotation_without_a_key(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    // A registration whose start never reached the service keeps a setting with no push key.
    world.unreachable("PUT", "/push");
    assert!(wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await
        .is_err());
    scripted.forget_sent();
    refused(
        wallet.clone().rotate_push_key(relay()).await,
        "not_sent",
        "push_not_registered",
    )?;
    assert_eq!(scripted.first_sent("PUT", "/push"), None);
    assert_eq!(scripted.calls(), 0);
    // `register_push` finishes it.
    let registered = wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await?;
    assert_eq!(registered.handles, 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_rotate_without_a_push_key_sends_nothing_on_scripted() {
    run(Backend::Scripted, rotation_without_a_key);
}
#[test]
fn test_push_rotate_without_a_push_key_sends_nothing_on_postgresql() {
    run(Backend::Service, rotation_without_a_key);
}

async fn rotation_during_a_display_read(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    wallet
        .lend(async |app| app.app_mut().begin_display_read().await.map(drop))
        .await??;
    scripted.forget_sent();
    // No registration either, but `register_push` waits for the same read.
    refused(
        wallet.clone().rotate_push_key(relay()).await,
        "retry_later",
        "client_not_now",
    )?;
    refused(
        wallet
            .clone()
            .register_push(relay(), RELAY_URL.into(), "device-token".into())
            .await,
        "retry_later",
        "client_not_now",
    )?;
    assert_eq!(scripted.first_sent("PUT", "/push"), None);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_rotate_waits_for_a_display_read_on_scripted() {
    run(Backend::Scripted, rotation_during_a_display_read);
}

async fn contended_rotation(world: &World, shared: bool) -> TestResult {
    let (root, other) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, app_id, _) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    let (host, scripted) = ScriptedRelay::on(&host);
    let wallet = host.load(app_id.clone()).await?;
    let (rival_host, _) = ScriptedRelay::on(&super::wallet::host(world, other.path(), account));
    let rival = rival_host.restore(app_id, backup).await?;
    // Only copies sharing the app should contend. A restore on its own takes over.
    if shared {
        for device in [&wallet, &rival] {
            device
                .with_wallet(|app| {
                    Box::pin(async move { Ok(app.app_mut().set_multi_device(true).await?) })
                })
                .await?;
        }
    }

    // The service minted the push key, and the relay had no room under it.
    scripted.answer(Answer::QuotaExceeded);
    refused(
        wallet
            .clone()
            .register_push(relay(), RELAY_URL.into(), "device-token".into())
            .await,
        "needs_user",
        "push_relay_quota_exceeded",
    )?;
    scripted.answer(Answer::Accept);
    rival
        .clone()
        .register_push(relay(), RELAY_URL.into(), "rival-token".into())
        .await?;

    if !shared {
        let calls = scripted.calls();
        refused(
            wallet.clone().rotate_push_key(relay()).await,
            "recovery",
            "paused",
        )?;
        assert!(wallet.paused().await?.is_some());
        assert_eq!(scripted.calls(), calls);
        rival.shutdown().await?;
        wallet.shutdown().await?;
        return Ok(());
    }

    // The rotation reaches the service and the relay, and loses each of its four starts to
    // the other device: a wait, never one that says nothing was sent.
    *scripted.rival.lock().unwrap() = Some(rival.clone());
    scripted.forget_sent();
    let calls = scripted.calls();
    refused(
        wallet.clone().rotate_push_key(relay()).await,
        "retry_later",
        "client_not_now",
    )?;
    assert!(scripted.first_sent("PUT", "/push").is_some());
    assert_eq!(scripted.calls(), calls + 4);
    *scripted.rival.lock().unwrap() = None;
    rival.shutdown().await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_rotate_contended_after_an_interruption_waits_on_scripted() {
    run(Backend::Scripted, async |world| {
        contended_rotation(world, true).await
    });
}
#[test]
fn test_push_rotate_contended_after_an_interruption_waits_on_postgresql() {
    run(Backend::Service, async |world| {
        contended_rotation(world, true).await
    });
}

#[test]
fn test_push_rotation_stops_after_a_restore_on_scripted() {
    run(Backend::Scripted, async |world| {
        contended_rotation(world, false).await
    });
}

#[test]
fn test_push_rotation_stops_after_a_restore_on_postgresql() {
    run(Backend::Service, async |world| {
        contended_rotation(world, false).await
    });
}

async fn relay_refusal_keeps_setting(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    scripted.answer(Answer::Refuse);
    refused(
        wallet
            .clone()
            .register_push(relay(), RELAY_URL.into(), "device-token".into())
            .await,
        "needs_user",
        "push_relay_refused",
    )?;
    // A relay's refusal keeps the setting with the refused inputs, and the push key the
    // service minted: `reregister_push` sends those same inputs again under that push key,
    // with no call naming the token. Here the relay takes them the second time.
    scripted.answer(Answer::Accept);
    let again = wallet
        .clone()
        .reregister_push(relay())
        .await?
        .ok_or("the setting the refused registration left")?;
    assert_eq!(again.relay_url, RELAY_URL);
    assert_eq!(again.handles, 1);
    let keys = scripted.push_keys();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
    // Once set, it answers the registration as it stands, without the relay.
    let set = wallet
        .clone()
        .reregister_push(relay())
        .await?
        .ok_or("the set one")?;
    assert_eq!(set.handles, 1);
    assert_eq!(scripted.calls(), 2);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_relay_refusal_keeps_the_refused_setting_on_scripted() {
    run(Backend::Scripted, relay_refusal_keeps_setting);
}
#[test]
fn test_push_relay_refusal_keeps_the_refused_setting_on_postgresql() {
    run(Backend::Service, relay_refusal_keeps_setting);
}

/// After a restore, a push registration makes the restore's first read before it writes
/// (Dispatch spec 12.4), and is refused while that read can't be made.
async fn registration_after_restore(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let fresh = tempfile::tempdir()?;
    let (restored, scripted) =
        Box::pin(restored_pushing_wallet(world, root.path(), fresh.path())).await?;

    // While the first read can't be made, the call fails as that read does, and nothing is
    // registered.
    scripted.feed_down.store(true, Ordering::SeqCst);
    scripted.forget_sent();
    let error = restored
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await
        .err()
        .ok_or("a registration before the first read")?;
    let (case, failure) = categorized(error).ok_or("expected a categorized failure")?;
    // The read's own failure, which may pass.
    assert_eq!(
        (case, failure.code().as_str()),
        ("retry_later", "transport")
    );
    assert!(scripted.first_sent("GET", "/feed").is_some());
    assert_eq!(scripted.first_sent("PUT", "/push"), None);
    assert_eq!(scripted.calls(), 0);

    // Once it can, the first read comes before the service starts the registration.
    scripted.feed_down.store(false, Ordering::SeqCst);
    scripted.forget_sent();
    let registered = restored
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await?;
    assert_eq!(registered.handles, 1);
    let read = scripted.first_sent("GET", "/feed").ok_or("no first read")?;
    let start = scripted
        .first_sent("PUT", "/push")
        .ok_or("no registration")?;
    assert!(read < start, "the first read comes first");
    assert!(restored.restore_state().await?.cursor.is_some());
    restored.shutdown().await?;
    Ok(())
}

/// A push call other than registering.
#[derive(Clone, Copy, Debug)]
enum PushCall {
    Reregister,
    Rotate,
    Unregister,
}

impl PushCall {
    async fn make(self, wallet: &Arc<NativeWallet>) -> Result<(), crate::WalletError> {
        match self {
            Self::Reregister => {
                let registration = wallet.clone().reregister_push(relay()).await?;
                assert!(registration.is_none(), "a push setting after a restore");
                Ok(())
            }
            Self::Rotate => wallet.clone().rotate_push_key(relay()).await.map(drop),
            Self::Unregister => wallet.clone().unregister_push().await,
        }
    }
}

/// After a restore, `call` makes the restore's first read before anything else, as
/// registering does (Dispatch spec 12.4): while the read can't be made, it fails as the read
/// does and sends nothing for push. A restore keeps no push setting, on a new device or in
/// place, so once the read is made the call answers as for an app with no push setting and
/// sends nothing for push either: the order of the read and a push request is observed by
/// `registration_after_restore`.
async fn push_call_after_restore(world: &World, call: PushCall) -> TestResult {
    let root = tempfile::tempdir()?;
    let fresh = tempfile::tempdir()?;
    let (restored, scripted) =
        Box::pin(restored_pushing_wallet(world, root.path(), fresh.path())).await?;

    // While the first read can't be made, the call fails as that read does.
    scripted.feed_down.store(true, Ordering::SeqCst);
    scripted.forget_sent();
    let error = call
        .make(&restored)
        .await
        .err()
        .ok_or(format!("{call:?} before the first read"))?;
    let (case, failure) = categorized(error).ok_or("expected a categorized failure")?;
    assert_eq!(
        (case, failure.code().as_str()),
        ("retry_later", "transport"),
        "{call:?}"
    );
    assert!(scripted.first_sent("GET", "/feed").is_some(), "{call:?}");
    assert_eq!(scripted.first_sent("PUT", "/push"), None, "{call:?}");
    assert_eq!(scripted.calls(), 0, "{call:?}");
    assert!(restored.restore_state().await?.cursor.is_none(), "{call:?}");

    // Once it can, the call makes it, then answers as for an app with no push setting.
    scripted.feed_down.store(false, Ordering::SeqCst);
    scripted.forget_sent();
    let answer = call.make(&restored).await;
    match call {
        // Without a registration at the current service, as `rotate_push_key` says.
        PushCall::Rotate => {
            let error = answer.err().ok_or("a rotation with no registration")?;
            let (case, failure) = categorized(error).ok_or("expected a categorized failure")?;
            assert_eq!(
                (case, failure.code().as_str()),
                ("not_sent", "push_not_registered")
            );
        }
        PushCall::Reregister | PushCall::Unregister => answer?,
    }
    assert!(scripted.first_sent("GET", "/feed").is_some(), "{call:?}");
    assert!(restored.restore_state().await?.cursor.is_some(), "{call:?}");
    assert_eq!(scripted.first_sent("PUT", "/push"), None, "{call:?}");
    assert_eq!(scripted.calls(), 0, "{call:?}");
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_reregister_reads_first_after_a_restore_on_scripted() {
    run(Backend::Scripted, async |world| {
        push_call_after_restore(world, PushCall::Reregister).await
    });
}
#[test]
fn test_push_reregister_reads_first_after_a_restore_on_postgresql() {
    run(Backend::Service, async |world| {
        push_call_after_restore(world, PushCall::Reregister).await
    });
}
#[test]
fn test_push_rotate_reads_first_after_a_restore_on_scripted() {
    run(Backend::Scripted, async |world| {
        push_call_after_restore(world, PushCall::Rotate).await
    });
}
#[test]
fn test_push_rotate_reads_first_after_a_restore_on_postgresql() {
    run(Backend::Service, async |world| {
        push_call_after_restore(world, PushCall::Rotate).await
    });
}
#[test]
fn test_push_unregister_reads_first_after_a_restore_on_scripted() {
    run(Backend::Scripted, async |world| {
        push_call_after_restore(world, PushCall::Unregister).await
    });
}
#[test]
fn test_push_unregister_reads_first_after_a_restore_on_postgresql() {
    run(Backend::Service, async |world| {
        push_call_after_restore(world, PushCall::Unregister).await
    });
}

#[test]
fn test_push_register_reads_first_after_a_restore_on_scripted() {
    run(Backend::Scripted, registration_after_restore);
}
#[test]
fn test_push_register_reads_first_after_a_restore_on_postgresql() {
    run(Backend::Service, registration_after_restore);
}

async fn relay_unavailable(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    scripted.answer(Answer::Unavailable);
    let error = wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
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
        .clone()
        .reregister_push(relay())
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

async fn relay_quota(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "first-token".into())
        .await?;
    scripted.answer(Answer::QuotaExceeded);
    refused(
        wallet
            .clone()
            .register_push(relay(), RELAY_URL.into(), "second-token".into())
            .await,
        "needs_user",
        "push_relay_quota_exceeded",
    )?;
    // A rotation binds the token to a new push key, which the quota doesn't hold.
    scripted.answer(Answer::Accept);
    let rotated = wallet.clone().rotate_push_key(relay()).await?;
    assert_eq!(rotated.relay_url, RELAY_URL);
    assert_eq!(rotated.handles, 1);
    let keys = scripted.push_keys();
    assert_eq!(keys.len(), 3);
    assert_eq!(keys[0], keys[1]);
    assert_ne!(keys[1], keys[2]);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_relay_quota_asks_for_a_rotation_on_scripted() {
    run(Backend::Scripted, relay_quota);
}
#[test]
fn test_push_relay_quota_asks_for_a_rotation_on_postgresql() {
    run(Backend::Service, relay_quota);
}

async fn unregistration(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    // Without a setting there is nothing to remove, and nothing is reported.
    wallet.clone().unregister_push().await?;
    assert!(!delivery_events(&wallet)
        .await?
        .iter()
        .any(|e| matches!(e, DeliveryEvent::PushRemoved)));

    wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await?;
    wallet.clone().unregister_push().await?;
    assert!(
        delivery_events(&wallet)
            .await?
            .iter()
            .any(|e| matches!(e, DeliveryEvent::PushRemoved)),
        "the next receive reports the removal"
    );
    assert!(wallet.clone().reregister_push(relay()).await?.is_none());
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

/// A relay URL on another host than the relay origin, a device token the Dispatch client's
/// relay refuses for every platform, or a relay origin on another host than the relay URL of
/// a registration that is set is refused before anything is sent: the working registration
/// stays as it was (Dispatch wire 8.1, Dispatch spec 9).
async fn invalid_inputs(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    let registered = wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await?;
    assert_eq!(
        (registered.relay_url.as_str(), registered.handles),
        (RELAY_URL, 1)
    );
    let keys = scripted.push_keys();
    assert_eq!(keys.len(), 1);

    scripted.forget_sent();
    invalid(
        wallet
            .clone()
            .register_push(
                relay(),
                "https://other.example/v1/hook".into(),
                "device-token".into(),
            )
            .await,
        "relay_url",
    );
    invalid(
        wallet
            .clone()
            .register_push(
                relay(),
                "http://push.example/v1/hook".into(),
                "device-token".into(),
            )
            .await,
        "relay_url",
    );
    // Empty, one byte over the limit, ASCII whitespace, and a control character that isn't
    // whitespace.
    let too_long = "a".repeat(MAX_DEVICE_TOKEN_BYTES + 1);
    for token in ["", too_long.as_str(), "device token", "a\u{0080}b"] {
        invalid(
            wallet
                .clone()
                .register_push(relay(), RELAY_URL.into(), token.into())
                .await,
            "device_token",
        );
    }
    let elsewhere = WalletPushRelay {
        origin: "https://other.example".into(),
        platform: PushPlatform::Fcm,
    };
    invalid(
        wallet.clone().rotate_push_key(elsewhere).await,
        "push relay origin",
    );
    // Nothing reached the service or the relay: the registration and its push key stand.
    assert_eq!(scripted.first_sent("PUT", "/push"), None);
    assert_eq!(scripted.calls(), 1);
    assert_eq!(scripted.push_keys(), keys);
    let kept = wallet
        .clone()
        .reregister_push(relay())
        .await?
        .ok_or("the registration is gone")?;
    assert_eq!((kept.relay_url.as_str(), kept.handles), (RELAY_URL, 1));
    assert_eq!(scripted.calls(), 1);

    // A token of exactly the limit passes, and reaches the relay.
    let longest = "a".repeat(MAX_DEVICE_TOKEN_BYTES);
    let registered = wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), longest)
        .await?;
    assert_eq!(registered.handles, 1);
    assert_eq!(scripted.calls(), 2);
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

/// The relay is a plain value: the same one, passed to two wallets with different transports,
/// sends through each calling wallet's own transport.
async fn relay_of_two_wallets(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, wallet, app_id, _) = Box::pin(enrolled_payer(world, root.path(), account)).await?;
    wallet.shutdown().await?;
    // The same app, opened once through each of two scripted relays.
    let open = async |scripted: &Arc<ScriptedRelay>| {
        let mut relayed = (*host).clone();
        relayed.transport = scripted.clone();
        relayed.load(app_id.clone()).await
    };
    let first_scripted = ScriptedRelay::over(host.transport.clone());
    let second_scripted = ScriptedRelay::over(host.transport.clone());
    let first = open(&first_scripted).await?;
    let registered = first
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await?;
    assert_eq!(registered.handles, 1);
    assert_eq!(first_scripted.calls(), 1);
    first.shutdown().await?;
    let second = open(&second_scripted).await?;
    let registered = second
        .clone()
        .register_push(relay(), RELAY_URL.into(), "device-token".into())
        .await?;
    assert_eq!(registered.handles, 1);
    let rotated = second.clone().rotate_push_key(relay()).await?;
    assert_eq!(rotated.relay_url, RELAY_URL);
    // Each call reached the relay through the calling wallet's transport only.
    assert_eq!(second_scripted.calls(), 2);
    assert_eq!(first_scripted.calls(), 1);
    second.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_relay_sends_through_the_calling_wallet_on_scripted() {
    run(Backend::Scripted, relay_of_two_wallets);
}

/// A push call refuses a relay origin other than `https` on port 443 with no path, before any
/// call: neither the relay nor the service hears of it, and a restore's first read isn't made.
async fn relay_origin(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let fresh = tempfile::tempdir()?;
    let (restored, scripted) =
        Box::pin(restored_pushing_wallet(world, root.path(), fresh.path())).await?;
    scripted.forget_sent();
    for origin in [
        "http://push.example",
        "https://push.example:8443",
        "https://push.example/v1",
    ] {
        let relay = || WalletPushRelay {
            origin: origin.into(),
            platform: PushPlatform::Apns { env: None },
        };
        invalid(
            restored
                .clone()
                .register_push(relay(), RELAY_URL.into(), "device-token".into())
                .await,
            "push relay origin",
        );
        invalid(
            restored.clone().reregister_push(relay()).await,
            "push relay origin",
        );
        invalid(
            restored.clone().rotate_push_key(relay()).await,
            "push relay origin",
        );
    }
    assert_eq!(scripted.calls(), 0);
    assert!(scripted.sent.lock().unwrap().is_empty());
    assert!(restored.restore_state().await?.cursor.is_none());
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_relay_refuses_an_origin_other_than_https_on_scripted() {
    run(Backend::Scripted, relay_origin);
}

async fn token_redaction(world: &World) -> TestResult {
    const SENTINEL: &str = "sentinel-device-token-5f2a";
    let root = tempfile::tempdir()?;
    let (wallet, scripted) = Box::pin(pushing_wallet(world, root.path())).await?;
    scripted.answer(Answer::Refuse);
    let error = wallet
        .clone()
        .register_push(relay(), RELAY_URL.into(), SENTINEL.into())
        .await
        .err()
        .ok_or("a refused registration")?;
    let shown = [format!("{error:?}"), error.to_string()];
    let (case, failure) = categorized(error).ok_or("expected a categorized failure")?;
    assert_eq!(
        (case, failure.code().as_str()),
        ("needs_user", "push_relay_refused")
    );
    for text in shown
        .iter()
        .chain([&format!("{failure:?}"), &failure.context()])
    {
        assert!(!text.contains(SENTINEL), "{text}");
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_push_errors_never_show_the_device_token_on_scripted() {
    run(Backend::Scripted, token_redaction);
}
