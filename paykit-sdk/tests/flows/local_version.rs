//! Paykit's local state of another version (`state::LOCAL_VERSION` in the SDK): a store or a
//! backup holding state an earlier build wrote is refused at every way in. A load or an
//! attach refuses it before Paykit interprets any record's contents or writes any of its own
//! state; the client's own load housekeeping may have written its own state by then. A
//! restore, into an
//! empty store or in place, refuses it before anything at all is written. A store of this
//! version passes all four.
//!
//! The earlier build's state is this build's state with its version rewritten: the refusal
//! is by the version alone, whatever the record.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use paykit_lib::PaymentEndpointPayload;
use paykit_sdk::{AppScopes, Paykit, PaykitBackup, PaykitConfig, PaykitError, Rail};
use pubky_dispatch_client::app::{
    App, AppBackup, AppConfig, AppError, LocalWrite, PROTOCOL_PREFIX,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::store::{client_namespace, KeyValue, StateStore, WriteBatch};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, FirstSend, Request, Response, Transport};
use serde_json::Value;

use crate::common::{draft, endpoint, request_from, store, World};
use crate::restore::{layer_of, with_layer};

/// The version this build writes, and the one the earlier release candidate wrote.
const CURRENT: u64 = 4;
const EARLIER: u64 = 3;

/// Every pair of app `app_id`'s namespace on `store`, the client's and Paykit's.
fn snapshot(store: &Arc<dyn StateStore>, app_id: [u8; 16]) -> Vec<KeyValue> {
    store
        .scan(&client_namespace(&app_id), b"", None, u32::MAX)
        .unwrap()
}

/// The keys of Paykit's own state in the app's namespace (`p/<name>/` of the client's
/// `STATE.md`).
fn paykit_prefix() -> Vec<u8> {
    [PROTOCOL_PREFIX, b"paykit/"].concat()
}

/// The keys whose pairs differ between `before` and `after`.
fn changed_keys(before: &[KeyValue], after: &[KeyValue]) -> Vec<Vec<u8>> {
    after
        .iter()
        .filter(|pair| !before.contains(pair))
        .chain(before.iter().filter(|pair| !after.contains(pair)))
        .map(|(key, _)| key.clone())
        .collect()
}

/// Nothing of Paykit's own state differs between `before` and `after`. The client's own
/// state may: a load settles its saved record edits before Paykit is asked anything, in its
/// own state, which a refused store no longer serves.
fn assert_paykit_unchanged(before: &[KeyValue], after: &[KeyValue]) {
    let prefix = paykit_prefix();
    assert!(
        before.iter().any(|(key, _)| key.starts_with(&prefix)),
        "the store holds Paykit's state"
    );
    let paykit: Vec<String> = changed_keys(before, after)
        .iter()
        .filter(|key| key.starts_with(&prefix))
        .map(|key| String::from_utf8_lossy(key).into_owned())
        .collect();
    assert!(paykit.is_empty(), "Paykit's state written: {paykit:?}");
}

/// `value` with its version rewritten to `to`, if it is a record of this build's version.
fn rewritten(value: &Value, to: u64) -> Option<Value> {
    if value.get("v").and_then(Value::as_u64) != Some(CURRENT) || value.get("d").is_none() {
        return None;
    }
    let mut out = value.clone();
    out["v"] = Value::from(to);
    Some(out)
}

/// Rewrite every Paykit record of app `app_id` on `store` to version `to`, as a store an
/// earlier build wrote holds it. Returns how many were rewritten.
fn rewrite_store(store: &Arc<dyn StateStore>, app_id: [u8; 16], to: u64) -> usize {
    let ns = client_namespace(&app_id);
    let mut batch = WriteBatch::new();
    let mut count = 0;
    for (key, value) in store.scan(&ns, PROTOCOL_PREFIX, None, u32::MAX).unwrap() {
        let Ok(read) = serde_json::from_slice::<Value>(&value) else {
            continue;
        };
        if let Some(earlier) = rewritten(&read, to) {
            batch
                .put(&ns, key, serde_json::to_vec(&earlier).unwrap())
                .unwrap();
            count += 1;
        }
    }
    store.commit(batch).unwrap();
    count
}

/// `backup` with every Paykit record of its layer rewritten to version `to`.
fn rewrite_backup(backup: &PaykitBackup, to: u64) -> PaykitBackup {
    let json: Value = serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    let state: Vec<(Vec<u8>, Value)> = layer_of(&json)
        .into_iter()
        .map(|(key, value)| {
            let value = rewritten(&value, to).unwrap_or(value);
            (key, value)
        })
        .collect();
    assert!(
        state
            .iter()
            .any(|(_, value)| value.get("v").and_then(Value::as_u64) == Some(to)),
        "the backup holds a record to rewrite"
    );
    PaykitBackup::from_bytes(&serde_json::to_vec(&with_layer(&json, state)).unwrap()).unwrap()
}

/// A wallet with a received request, on `storage`, its backup and App ID: a store holding
/// Paykit records of several families.
async fn wallet_with_a_request(
    w: &World,
    storage: Arc<dyn StateStore>,
) -> (PaykitBackup, [u8; 16]) {
    let mut wallet = w.wallet_on("wallet", storage).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    (backup, wallet.app_id())
}

async fn load(
    w: &World,
    storage: Arc<dyn StateStore>,
    app_id: [u8; 16],
) -> paykit_sdk::Result<Paykit> {
    Paykit::load(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
}

async fn attach(
    w: &World,
    storage: Arc<dyn StateStore>,
    app_id: [u8; 16],
) -> paykit_sdk::Result<Paykit> {
    let config = PaykitConfig::default();
    let protocol = config.protocol(Arc::clone(&w.rail) as Arc<dyn Rail>);
    let app = App::load(
        w.env(&w.alice, storage),
        Arc::clone(&protocol),
        config.app.clone(),
        app_id,
    )
    .await
    .unwrap();
    Paykit::attach(app, config, protocol, w.timer()).await
}

async fn restore(
    w: &World,
    storage: Arc<dyn StateStore>,
    backup: &PaykitBackup,
) -> paykit_sdk::Result<Paykit> {
    Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
}

/// The client's restore of `backup` with Paykit's protocol registered, as a host that
/// registers the protocol itself restores: Paykit's layer is the only check of its state.
async fn restore_app(
    w: &World,
    storage: Arc<dyn StateStore>,
    backup: &PaykitBackup,
) -> Result<App, AppError> {
    let config = PaykitConfig::default();
    let protocol = config.protocol(Arc::clone(&w.rail) as Arc<dyn Rail>);
    let backup = AppBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    App::restore(
        w.env(&w.alice, storage),
        protocol,
        config.app.clone(),
        &backup,
    )
    .await
}

/// Put `value` at `key` of Paykit's own state, as the store holds it.
fn put_paykit(store: &Arc<dyn StateStore>, app_id: [u8; 16], key: &[u8], value: &[u8]) {
    let mut batch = WriteBatch::new();
    batch
        .put(
            &client_namespace(&app_id),
            [paykit_prefix().as_slice(), key].concat(),
            value.to_vec(),
        )
        .unwrap();
    store.commit(batch).unwrap();
}

fn is_corrupt(result: &paykit_sdk::Result<Paykit>) -> bool {
    matches!(
        result,
        Err(PaykitError::Client(AppError::Store(StoreError::Corrupt)))
    )
}

/// Whether `result` is a restore refused for state of another version.
fn refused_for_version(result: &paykit_sdk::Result<Paykit>) -> bool {
    matches!(
        result,
        Err(PaykitError::Client(AppError::InvalidData(why))) if why.contains("another version")
    )
}

#[tokio::test]
async fn test_local_version_load_refuses_an_earlier_store_writing_none_of_paykits() {
    let w = World::new();
    let storage = store();
    let (_, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    assert!(rewrite_store(&storage, app_id, EARLIER) > 0);
    let before = snapshot(&storage, app_id);
    let loaded = load(&w, Arc::clone(&storage), app_id).await;
    assert!(is_corrupt(&loaded), "{:?}", loaded.err());
    assert_paykit_unchanged(&before, &snapshot(&storage, app_id));
}

#[tokio::test]
async fn test_local_version_load_refuses_a_later_store_writing_none_of_paykits() {
    let w = World::new();
    let storage = store();
    let (_, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    assert!(rewrite_store(&storage, app_id, CURRENT + 1) > 0);
    let before = snapshot(&storage, app_id);
    let loaded = load(&w, Arc::clone(&storage), app_id).await;
    assert!(is_corrupt(&loaded), "{:?}", loaded.err());
    assert_paykit_unchanged(&before, &snapshot(&storage, app_id));
}

/// A store whose load reads none of its values before acting: no shared floor record (a
/// wallet that never unblocked anyone writes none), no floor kept, and the payer's records
/// unlisted, so the floor checks at a load read nothing of Paykit's. It is refused all the
/// same, before anything is written.
#[tokio::test]
async fn test_local_version_load_refuses_an_earlier_store_without_a_floor_or_listing() {
    let w = World::new();
    let storage = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&storage)).await;
    let app_id = wallet.app_id();
    let unlisted: Vec<LocalWrite> = ["fk", "lc"]
        .into_iter()
        .map(|key| LocalWrite::Delete {
            key: key.as_bytes().to_vec(),
        })
        .collect();
    wallet
        .app_mut()
        .protocol_commit("paykit", &unlisted)
        .await
        .unwrap();
    drop(wallet);
    assert!(rewrite_store(&storage, app_id, EARLIER) > 0);
    let before = snapshot(&storage, app_id);
    let loaded = load(&w, Arc::clone(&storage), app_id).await;
    assert!(is_corrupt(&loaded), "{:?}", loaded.err());
    assert_paykit_unchanged(&before, &snapshot(&storage, app_id));
}

#[tokio::test]
async fn test_local_version_attach_refuses_an_earlier_store_writing_none_of_paykits() {
    let w = World::new();
    let storage = store();
    let (_, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    assert!(rewrite_store(&storage, app_id, EARLIER) > 0);
    let before = snapshot(&storage, app_id);
    let attached = attach(&w, Arc::clone(&storage), app_id).await;
    assert!(is_corrupt(&attached), "{:?}", attached.err());
    assert_paykit_unchanged(&before, &snapshot(&storage, app_id));
}

#[tokio::test]
async fn test_local_version_restore_refuses_an_earlier_backup_into_an_empty_store() {
    let w = World::new();
    let (backup, app_id) = wallet_with_a_request(&w, store()).await;
    let earlier = rewrite_backup(&backup, EARLIER);
    let target = store();
    let restored = restore(&w, Arc::clone(&target), &earlier).await;
    assert!(refused_for_version(&restored), "{:?}", restored.err());
    assert!(snapshot(&target, app_id).is_empty());
}

/// A transport that counts the requests sent through it.
struct Counting {
    inner: Arc<dyn Transport>,
    sent: AtomicUsize,
}

impl Counting {
    fn sent(&self) -> usize {
        self.sent.load(Ordering::SeqCst)
    }
}

impl Transport for Counting {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        self.inner.send(request)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.sent.fetch_add(1, Ordering::SeqCst);
        self.inner.send_before(request, first)
    }
}

/// `backup` without its signed naming part, so that a restore into an empty store asks the
/// Dispatch for the key bundle (Dispatch spec 12.4).
fn without_naming_part(backup: &PaykitBackup) -> PaykitBackup {
    let mut json: Value = serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    assert!(
        !json["naming_part"].is_null(),
        "the backup carries its naming part"
    );
    json["naming_part"] = Value::Null;
    PaykitBackup::from_bytes(&serde_json::to_vec(&json).unwrap()).unwrap()
}

#[tokio::test]
async fn test_local_version_restore_refuses_an_earlier_backup_without_a_naming_part_sending_nothing(
) {
    let w = World::new();
    let (backup, app_id) = wallet_with_a_request(&w, store()).await;
    let restore_counted = |backup: PaykitBackup| {
        let w = &w;
        async move {
            let counting = Arc::new(Counting {
                inner: Arc::clone(&w.router) as Arc<dyn Transport>,
                sent: AtomicUsize::new(0),
            });
            let target = store();
            let mut env = w.env(&w.alice, Arc::clone(&target));
            env.transport = Arc::clone(&counting) as Arc<dyn Transport>;
            let restored = Paykit::restore(
                env,
                PaykitConfig::default(),
                &backup,
                Arc::clone(&w.rail) as Arc<dyn Rail>,
                w.timer(),
            )
            .await;
            (restored, counting.sent(), target)
        }
    };
    // This version's backup without the part asks the Dispatch for the key bundle.
    let (_, sent, _) = restore_counted(without_naming_part(&backup)).await;
    assert!(sent > 0, "a restore without the naming part fetches it");
    // An earlier backup without it is refused before the client's restore: nothing is sent.
    let earlier = without_naming_part(&rewrite_backup(&backup, EARLIER));
    let (restored, sent, target) = restore_counted(earlier).await;
    assert!(refused_for_version(&restored), "{:?}", restored.err());
    assert_eq!(sent, 0);
    assert!(snapshot(&target, app_id).is_empty());
}

#[tokio::test]
async fn test_local_version_restore_in_place_refuses_an_earlier_backup_writing_nothing() {
    let w = World::new();
    let storage = store();
    let (backup, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    let earlier = rewrite_backup(&backup, EARLIER);
    let before = snapshot(&storage, app_id);
    let restored = restore(&w, Arc::clone(&storage), &earlier).await;
    assert!(refused_for_version(&restored), "{:?}", restored.err());
    assert_eq!(snapshot(&storage, app_id), before);
}

#[tokio::test]
async fn test_local_version_restore_in_place_refuses_over_an_earlier_store_writing_nothing() {
    let w = World::new();
    let storage = store();
    let (backup, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    assert!(rewrite_store(&storage, app_id, EARLIER) > 0);
    let before = snapshot(&storage, app_id);
    let restored = restore(&w, Arc::clone(&storage), &backup).await;
    assert!(refused_for_version(&restored), "{:?}", restored.err());
    assert_eq!(snapshot(&storage, app_id), before);
    // A restore of the same backup into an empty store, which reads none of it, is the way on.
    let fresh = restore(&w, store(), &backup).await;
    assert!(fresh.is_ok(), "{:?}", fresh.err());
}

#[tokio::test]
async fn test_local_version_restore_in_place_refuses_an_earlier_backup_before_its_other_checks() {
    let w = World::new();
    let storage = store();
    let (backup, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    // Retained state of this version that the restore's later checks refuse.
    put_paykit(&storage, app_id, b"sb/x", b"not a bucket history");
    let refused = restore(&w, Arc::clone(&storage), &backup).await;
    let retained_refused = matches!(
        &refused,
        Err(PaykitError::Client(AppError::InvalidData(why))) if why.contains("settlement bucket")
    );
    assert!(retained_refused, "{:?}", refused.err());
    // An earlier backup answers its own version first, in the layer as before it.
    let earlier = rewrite_backup(&backup, EARLIER);
    let before = snapshot(&storage, app_id);
    let restored = restore_app(&w, Arc::clone(&storage), &earlier).await;
    let backup_refused = matches!(
        &restored,
        Err(AppError::InvalidData(why)) if why.contains("the backup holds Paykit state")
    );
    assert!(backup_refused, "{:?}", restored.err());
    let restored = restore(&w, Arc::clone(&storage), &earlier).await;
    assert!(refused_for_version(&restored), "{:?}", restored.err());
    assert_eq!(snapshot(&storage, app_id), before);
}

#[tokio::test]
async fn test_local_version_restore_answers_a_store_failure_as_the_stores() {
    // The installation's first read, the whole of Paykit's state, a later one, its journal,
    // and its held shared records, read through the client's record iterator: a store
    // failure in any answers as the store's, writing nothing.
    // `None` fails one row of the held records, as the iterator pages them.
    for prefix in [Some(b"p/paykit/".as_slice()), Some(b"p/paykit/j/"), None] {
        let w = World::new();
        let failing = Arc::new(crate::common::FailingRecordReads::default());
        let storage: Arc<dyn StateStore> = Arc::clone(&failing) as Arc<dyn StateStore>;
        let (backup, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
        let before = snapshot(&storage, app_id);
        match prefix {
            Some(prefix) => failing.fail_next_scan(prefix),
            None => failing.fail_next_record_row(),
        }
        let restored = restore(&w, Arc::clone(&storage), &backup).await;
        assert!(
            matches!(
                restored,
                Err(PaykitError::Client(AppError::Store(
                    StoreError::Unavailable
                )))
            ),
            "{:?}",
            restored.err()
        );
        assert_eq!(snapshot(&storage, app_id), before);
        // The failure was the store's: the same restore, retried, goes in.
        let retried = restore(&w, Arc::clone(&storage), &backup).await;
        assert!(retried.is_ok(), "{:?}", retried.err());
    }
}

#[tokio::test]
async fn test_local_version_current_store_loads_attaches_and_restores() {
    let w = World::new();
    let storage = store();
    let (backup, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    let loaded = load(&w, Arc::clone(&storage), app_id).await;
    assert!(loaded.is_ok(), "{:?}", loaded.err());
    drop(loaded);
    let attached = attach(&w, Arc::clone(&storage), app_id).await;
    assert!(attached.is_ok(), "{:?}", attached.err());
    drop(attached);
    let fresh = restore(&w, store(), &backup).await;
    assert!(fresh.is_ok(), "{:?}", fresh.err());
    let in_place = restore(&w, Arc::clone(&storage), &backup).await;
    assert!(in_place.is_ok(), "{:?}", in_place.err());
}

/// A store holding an endpoint offer saved unsigned, as an offer made while the service time
/// couldn't be read leaves it: the client's load settles such saved edits in its own state
/// before Paykit is asked anything. A store of another version is refused all the same, and
/// nothing of Paykit's own state is written; only the client's own keys differ.
#[tokio::test]
async fn test_local_version_load_refuses_an_earlier_store_with_a_saved_offer_writing_none_of_paykits(
) {
    let w = World::new();
    let storage = store();
    let config = PaykitConfig::default().with_app(AppConfig {
        publishes_record: true,
        ..AppConfig::default()
    });
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            config.clone(),
            Arc::clone(&storage),
        )
        .await;
    w.clock.advance_ms(11 * 60 * 1000);
    w.bob.dispatch().fail_next(Fault::Unreachable {
        path: "/feed".into(),
        after: 0,
    });
    assert!(shop
        .set_public_endpoint(
            endpoint("btc-lightning-bolt12"),
            PaymentEndpointPayload::new("lno1tips").unwrap(),
        )
        .await
        .is_err());
    assert!(
        shop.app_mut()
            .protocol_record("paykit")
            .await
            .unwrap()
            .pending
    );
    let app_id = shop.app_id();
    drop(shop);
    assert!(rewrite_store(&storage, app_id, EARLIER) > 0);
    let before = snapshot(&storage, app_id);
    let loaded = Paykit::load(
        w.env(&w.bob, Arc::clone(&storage)),
        config,
        app_id,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await;
    assert!(is_corrupt(&loaded), "{:?}", loaded.err());
    let after = snapshot(&storage, app_id);
    assert_paykit_unchanged(&before, &after);
}
