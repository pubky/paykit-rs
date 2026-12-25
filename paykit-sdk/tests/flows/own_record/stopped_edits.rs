//! A change of the app's record while a restore's first read is stopped (Paykit spec 4, Dispatch
//! spec 12.4): the host is told the stop itself, not a wait that no later read ends.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use paykit_sdk::{AppScopes, Paykit, PaykitBackup, PaykitError, Rail, Refusal};
use pubky_dispatch_client::app::{AppError, Refusal as ClientRefusal};
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::Transport;
use pubky_dispatch_core::records::IDENTITY_PATH;

use super::{change_record, publishing, RecordChange};
use crate::common::{store, World, HOUR_MS};
use crate::erasure::ErasedDispatch;

/// Alice's app that publishes its record and holds `paykit_request`, and its backup.
async fn backed_up(w: &World) -> (Paykit, PaykitBackup) {
    let scopes = AppScopes::new().request().build().unwrap();
    let mut shop = w
        .join_with(&w.alice, "shop", scopes, publishing(), store())
        .await;
    let backup = shop.backup().await.unwrap();
    (shop, backup)
}

/// `backup` restored into `storage`, its requests going through `transport`.
async fn restored(
    w: &World,
    backup: &PaykitBackup,
    storage: Arc<dyn StateStore>,
    transport: Arc<dyn Transport>,
) -> Paykit {
    let mut env = w.env(&w.alice, storage);
    env.transport = transport;
    let rail = Arc::clone(&w.rail) as Arc<dyn Rail>;
    Paykit::restore(env, publishing(), backup, rail, w.timer())
        .await
        .unwrap()
}

/// Each way to change the record of `shop` answers with a refusal that is `stop`, at the read
/// that stops and after it.
async fn every_change_tells(shop: &mut Paykit, stop: impl Fn(&PaykitError) -> bool) {
    for change in [
        RecordChange::Set,
        RecordChange::Replace,
        RecordChange::Remove,
        RecordChange::Capabilities,
    ] {
        let told = change_record(shop, change).await.unwrap_err();
        assert!(stop(&told), "{change:?}: {told:?}");
    }
}

fn client_refusal(error: &PaykitError, refusal: &ClientRefusal) -> bool {
    matches!(error, PaykitError::Client(AppError::Refused(told)) if told == refusal)
}

#[tokio::test]
async fn test_own_record_restored_change_tells_the_account_is_gone() {
    let w = World::new();
    let (shop, backup) = backed_up(&w).await;
    drop(shop);
    let transport = Arc::new(ErasedDispatch {
        inner: Arc::clone(&w.router),
        erased: AtomicBool::new(true),
    });
    w.homeserver.remove(w.alice_id(), IDENTITY_PATH);
    let mut shop = restored(&w, &backup, store(), transport as Arc<dyn Transport>).await;
    // The client takes the account as gone once it has not been hosted for a day.
    for _ in 0..4 {
        shop.app_mut().receive_and_look_up(None).await.unwrap_err();
        w.clock.advance_ms(6 * HOUR_MS);
    }
    assert!(
        shop.app_mut()
            .receive_and_look_up(None)
            .await
            .unwrap()
            .stopped
    );
    every_change_tells(&mut shop, |told| client_refusal(told, &ClientRefusal::Gone)).await;
}

#[tokio::test]
async fn test_own_record_restored_change_tells_another_copy_took_over() {
    // The restored app registered its key and read no page yet when a second copy of it took
    // over: the change's own read is the one that finds it.
    let w = World::new();
    let (shop, backup) = backed_up(&w).await;
    drop(shop);
    let router = || Arc::clone(&w.router) as Arc<dyn Transport>;
    let mut shop = restored(&w, &backup, store(), router()).await;
    w.alice.dispatch().fail_next(Fault::Unreachable {
        path: "records?collection=".into(),
        after: 0,
    });
    shop.receive(None).await.unwrap_err();
    assert_eq!(shop.app().restore_held_cursor(), None);
    let again = shop.backup().await.unwrap();
    // A key registered since that backup, so the other copy registers its own above it.
    assert!(shop.app_mut().rotate().await.unwrap());
    let mut other = restored(&w, &again, store(), router()).await;
    other.receive(None).await.unwrap();
    assert!(shop.app().pause().is_none());
    every_change_tells(&mut shop, |told| {
        client_refusal(told, &ClientRefusal::Paused)
    })
    .await;
}

#[tokio::test]
async fn test_own_record_restored_change_tells_an_alarm() {
    // The restored app raised an alarm before it read a page.
    let w = World::new();
    let (shop, backup) = backed_up(&w).await;
    drop(shop);
    let router = Arc::clone(&w.router) as Arc<dyn Transport>;
    let mut shop = restored(&w, &backup, store(), router).await;
    shop.app_mut()
        .raise_rollback("paykit", "test rollback")
        .await
        .unwrap();
    assert_eq!(shop.app().restore_held_cursor(), None);
    every_change_tells(&mut shop, |told| {
        client_refusal(told, &ClientRefusal::Stopped)
    })
    .await;
}

#[tokio::test]
async fn test_own_record_restored_change_tells_the_certificate_is_refused() {
    // The restored app took a renewal Paykit refuses and was closed. Loaded again it has to
    // confirm its identity before the first read counts, which it doesn't do under such a
    // certificate: no later read ends that wait.
    let w = World::new();
    let (shop, backup) = backed_up(&w).await;
    let me = shop.app_id();
    let old = shop.app().cert().clone();
    drop(shop);
    let storage = store();
    let router = Arc::clone(&w.router) as Arc<dyn Transport>;
    let mut shop = restored(&w, &backup, Arc::clone(&storage), router).await;
    let scopes = crate::certificate::refused(AppScopes::new().request().build().unwrap());
    let renewed = crate::certificate::renew_for(&w, &w.alice, "shop", me, &scopes, 1_000);
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().receive_and_look_up(None).await.unwrap();
    crate::certificate::list_for(&w.alice, me, &old, &renewed);
    shop.app_mut().refresh_identity().await.unwrap();
    assert_eq!(shop.app().cert().hash(), renewed.hash());
    drop(shop);
    let clock = Arc::clone(&w.clock);
    let mut shop = w
        .load_with(&w.alice, storage, me, clock, publishing())
        .await;
    assert_eq!(shop.app().identity_confirmed_at(), None);
    every_change_tells(&mut shop, |told| {
        matches!(told, PaykitError::Refused(Refusal::CertificateRefused(_)))
    })
    .await;
}
