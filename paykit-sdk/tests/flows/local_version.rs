//! Paykit's local state of another version (`state::LOCAL_VERSION` in the SDK): a store or a
//! backup holding state an earlier build wrote is refused at every way in, at a load, an
//! attach, a restore into an empty store and a restore in place, before anything is read or
//! written, and a store of this version passes all four.
//!
//! The earlier build's state is this build's state with its version rewritten: the refusal
//! is by the version alone, whatever the record.

use std::sync::Arc;

use paykit_sdk::{Paykit, PaykitBackup, PaykitConfig, PaykitError, Rail};
use pubky_dispatch_client::app::{App, AppError, LocalWrite, PROTOCOL_PREFIX};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{client_namespace, KeyValue, StateStore, WriteBatch};
use serde_json::Value;

use crate::common::{draft, request_from, store, World};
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
async fn test_local_version_load_refuses_an_earlier_store_writing_nothing() {
    let w = World::new();
    let storage = store();
    let (_, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    assert!(rewrite_store(&storage, app_id, EARLIER) > 0);
    let before = snapshot(&storage, app_id);
    let loaded = load(&w, Arc::clone(&storage), app_id).await;
    assert!(is_corrupt(&loaded), "{:?}", loaded.err());
    assert_eq!(snapshot(&storage, app_id), before);
}

#[tokio::test]
async fn test_local_version_load_refuses_a_later_store_writing_nothing() {
    let w = World::new();
    let storage = store();
    let (_, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    assert!(rewrite_store(&storage, app_id, CURRENT + 1) > 0);
    let before = snapshot(&storage, app_id);
    let loaded = load(&w, Arc::clone(&storage), app_id).await;
    assert!(is_corrupt(&loaded), "{:?}", loaded.err());
    assert_eq!(snapshot(&storage, app_id), before);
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
    assert_eq!(snapshot(&storage, app_id), before);
}

#[tokio::test]
async fn test_local_version_attach_refuses_an_earlier_store_writing_nothing() {
    let w = World::new();
    let storage = store();
    let (_, app_id) = wallet_with_a_request(&w, Arc::clone(&storage)).await;
    assert!(rewrite_store(&storage, app_id, EARLIER) > 0);
    let before = snapshot(&storage, app_id);
    let attached = attach(&w, Arc::clone(&storage), app_id).await;
    assert!(is_corrupt(&attached), "{:?}", attached.err());
    assert_eq!(snapshot(&storage, app_id), before);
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
