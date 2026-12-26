//! The holds a restore in place keeps (Paykit spec 7.2, "What a restore loses"): those of the
//! installation it replaces, from an earlier restore or a `missed` item, with their bounds
//! and what they still owe, whatever the verdict on this restore. No answer given before the
//! restore releases them.

use paykit_sdk::AppScopes;
use pubky_dispatch_client::app::LocalWrite;
use pubky_dispatch_client::store::StateStore;
use serde_json::{json, Value};

use super::bound::{bounds, kept_hold, put_hold, refused_as_held, restored_into, signed_at};
use super::*;

/// What set the hold the installation keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Set {
    /// An earlier restore that wasn't clean.
    Restore,
    /// A `missed` item.
    Missed,
}

/// Alice's wallet with a hold in force, and a backup of it from before that hold.
struct Installed {
    shop: Paykit,
    requests: [RequestRef; 2],
    /// The backup from before the hold.
    backup: PaykitBackup,
    storage: Arc<dyn StateStore>,
    wallet: Paykit,
}

async fn with_a_hold(w: &World, set: Set) -> Installed {
    let (shop, requests, backup, id, _) = backed_up_with_requests(w).await;
    let storage = store();
    let wallet = match set {
        Set::Restore => restored_into(w, &backup, Arc::clone(&storage)).await,
        Set::Missed => {
            let mut wallet = restored_on(w, &backup, Arc::clone(&storage)).await;
            assert_eq!(wallet.app_id(), id);
            missed(w);
            wallet.receive(None).await.unwrap();
            wallet
        }
    };
    Installed {
        shop,
        requests,
        backup,
        storage,
        wallet,
    }
}

impl Installed {
    /// The bound of the wallet's hold.
    async fn bound(&self, set: Set) -> u64 {
        match set {
            Set::Restore => bounds(&self.wallet).await.0.unwrap(),
            Set::Missed => missed_hold(&self.wallet).await.0.unwrap(),
        }
    }

    /// A backup of another copy of the wallet that read as far and holds nothing.
    async fn clean_backup(&mut self, w: &World) -> PaykitBackup {
        w.clock.advance_ms(1_000);
        crate::common::read_as_far(&self.backup, &self.wallet.backup().await.unwrap())
    }

    /// The wallet stopped, and [`Installed::clean_backup`] restored in place of it: clean.
    async fn replaced(mut self, w: &World) -> (Paykit, Paykit, [RequestRef; 2]) {
        let backup = self.clean_backup(w).await;
        drop(self.wallet);
        let app = restored_on(w, &backup, self.storage).await;
        assert_eq!(restore_verdict(&app).await, "clean");
        (app, self.shop, self.requests)
    }
}

/// `backup` restored on `storage`, with nothing read yet.
async fn unread(w: &World, backup: &PaykitBackup, storage: Arc<dyn StateStore>) -> Paykit {
    Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap()
}

/// Another own app of alice blocks carol.
async fn carol_blocked(w: &World) {
    let scopes = AppScopes::new().manage_contacts().build().unwrap();
    let mut contacts = w.join(&w.alice, "contacts", scopes).await;
    contacts.app_mut().deny(&w.carol_id()).await.unwrap();
}

/// The time carol's block mark at `app` starts at (`bd/`).
async fn carol_marked_from(w: &World, app: &Paykit) -> Option<Value> {
    let mark = format!("bd/{}", pubky_dispatch_core::enc::b64(&w.carol_id()));
    Some(kept(app, &mark).await?["earliest_ms"].clone())
}

/// The user lets the payment of `request` go on over the hold in force.
async fn let_go_on(app: &mut Paykit, request: &RequestRef) {
    let held = crate::common::held(app, request).await;
    app.confirm_possibly_cancelled(request, &held, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(
        app.request(request).await.unwrap().status,
        RequestStatus::Open
    );
}

/// The value `app` keeps at `key`, without its envelope.
async fn kept(app: &Paykit, key: &str) -> Option<Value> {
    let raw = app.app().protocol_get("paykit", key.as_bytes()).await;
    raw.unwrap()
        .map(|raw| serde_json::from_slice::<Value>(&raw).unwrap()["d"].clone())
}

/// Write `value` at `key`, in the envelope of the hold's identifier, which every hold sets.
async fn keep(app: &mut Paykit, key: &str, value: Value) {
    let raw = app.app().protocol_get("paykit", b"he").await.unwrap();
    let mut row: Value = serde_json::from_slice(&raw.unwrap()).unwrap();
    row["d"] = value;
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: key.as_bytes().to_vec(),
                value: serde_json::to_vec(&row).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_restore_hold_in_place_keeps_the_hold_the_backup_lacks() {
    // The wallet holds bob's requests, and its user let one go on. A backup from before the
    // hold is restored in place and is clean: the hold stays with its bound, and the answer
    // given before counts for nothing. A request made later isn't held.
    for set in [Set::Restore, Set::Missed] {
        let w = World::new();
        let mut installed = with_a_hold(&w, set).await;
        let first = installed.requests[0];
        let_go_on(&mut installed.wallet, &first).await;
        let bound = installed.bound(set).await;
        let (mut app, _shop, requests) = installed.replaced(&w).await;
        for request in &requests {
            assert_eq!(
                app.request(request).await.unwrap().status,
                RequestStatus::Held,
                "{set:?}"
            );
            refused_as_held(&mut app, request).await;
        }
        assert!(w.rail.all_executions().is_empty());
        let kept = match set {
            Set::Restore => bounds(&app).await,
            Set::Missed => (None, missed_hold(&app).await.0),
        };
        assert_eq!(kept, (None, Some(bound)), "{set:?}");
        w.clock.advance_ms(HOUR_MS);
        let later = signed_at(&w, "order-9", w.clock.now_ms());
        super::bound::delivered(&w, &mut app, &later).await;
        assert_eq!(status_of(&w, &app, &later).await, RequestStatus::Open);
        // The user's answer after the restore counts.
        let_go_on(&mut app, &first).await;
    }
}

#[tokio::test]
async fn test_restore_hold_in_place_is_the_replaced_installations_alone() {
    // The same backup restored into a fresh store and clean holds nothing: the hold is the
    // replaced installation's.
    for set in [Set::Restore, Set::Missed] {
        let w = World::new();
        let mut installed = with_a_hold(&w, set).await;
        let backup = installed.clean_backup(&w).await;
        drop(installed.wallet);
        let app = restored_on(&w, &backup, store()).await;
        assert_eq!(restore_verdict(&app).await, "clean");
        assert_eq!(bounds(&app).await, (None, None), "{set:?}");
        assert_eq!(missed_hold(&app).await, (None, false), "{set:?}");
        for request in &installed.requests {
            assert_eq!(
                app.request(request).await.unwrap().status,
                RequestStatus::Open,
                "{set:?}"
            );
        }
    }
}

#[tokio::test]
async fn test_restore_hold_in_place_reaches_to_the_later_bound_of_both_sides() {
    // The backup and the installation both hold bob's requests after a `missed` item, and
    // each side's user let the first go on. The restored hold reaches up to the later bound
    // and has none while either side has none. Neither answer counts, also where both sides
    // keep the same hold.
    for (installed_bound, backup_bound) in [(3, 5), (5, 3), (5, 5)] {
        for unknown in [None, Some(Set::Restore), Some(Set::Missed)] {
            let w = World::new();
            let mut installed = with_a_hold(&w, Set::Missed).await;
            let first = installed.requests[0];
            let base = w.clock.now_ms();
            let bound = |minutes: u64| json!({ "bound_ms": base + minutes * 60_000 });
            let_go_on(&mut installed.wallet, &first).await;
            keep(&mut installed.wallet, "mh", bound(backup_bound)).await;
            // `Set::Missed` here is the backup's side, `Set::Restore` the installation's.
            if unknown == Some(Set::Missed) {
                keep(&mut installed.wallet, "mu", json!(true)).await;
            }
            let backup = installed.wallet.backup().await.unwrap();
            keep(&mut installed.wallet, "mh", bound(installed_bound)).await;
            if unknown == Some(Set::Restore) {
                keep(&mut installed.wallet, "mu", json!(true)).await;
            } else {
                let delete = LocalWrite::Delete {
                    key: b"mu".to_vec(),
                };
                let app = installed.wallet.app_mut();
                app.protocol_commit("paykit", &[delete]).await.unwrap();
            }
            drop(installed.wallet);
            let mut app = unread(&w, &backup, installed.storage).await;
            let later = base + installed_bound.max(backup_bound) * 60_000;
            assert_eq!(
                missed_hold(&app).await,
                (Some(later), unknown.is_some()),
                "{installed_bound} {backup_bound} {unknown:?}"
            );
            app.receive(None).await.unwrap();
            reconciled(&mut app).await;
            assert_eq!(restore_verdict(&app).await, "clean");
            for request in &installed.requests {
                assert_eq!(
                    app.request(request).await.unwrap().status,
                    RequestStatus::Held,
                    "{installed_bound} {backup_bound} {unknown:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn test_restore_hold_in_place_over_no_hold_keeps_the_backups_answers() {
    // The installation holds nothing. The backup's hold and the user's answer to it stay as
    // on a restore into a fresh store: the request let go on is open, the other held.
    let w = World::new();
    let mut installed = with_a_hold(&w, Set::Missed).await;
    let [first, second] = installed.requests;
    let_go_on(&mut installed.wallet, &first).await;
    let bound = installed.bound(Set::Missed).await;
    let holding = installed.wallet.backup().await.unwrap();
    let clean = installed.clean_backup(&w).await;
    drop(installed.wallet);
    let storage = store();
    let mut none = restored_on(&w, &clean, Arc::clone(&storage)).await;
    assert_eq!(missed_hold(&none).await, (None, false));
    w.clock.advance_ms(1_000);
    let backup = crate::common::read_as_far(&holding, &none.backup().await.unwrap());
    drop(none);
    let app = restored_on(&w, &backup, storage).await;
    assert_eq!(restore_verdict(&app).await, "clean");
    assert_eq!(missed_hold(&app).await, (Some(bound), false));
    let status = async |request| app.request(request).await.unwrap().status;
    assert_eq!(status(&first).await, RequestStatus::Open);
    assert_eq!(status(&second).await, RequestStatus::Held);
}

#[tokio::test]
async fn test_restore_hold_in_place_still_owes_a_restores_resends_and_widening() {
    // The installation's last restore wasn't clean and stopped before it asked bob to
    // re-send and before it applied its widening. The backup holds no such debt: after a clean
    // restore in place bob is asked, and carol, blocked meanwhile, is marked.
    let w = World::new();
    let mut installed = with_a_hold(&w, Set::Restore).await;
    installed.shop.receive(None).await.unwrap();
    // Bob re-sends one message to alice at most once an hour (Paykit wire 4.12).
    w.clock.advance_ms(HOUR_MS);
    let mut hold = kept_hold(&installed.wallet).await;
    let from = hold["d"]["resend_from_ms"].clone();
    hold["d"]["asks_queued"] = json!(false);
    hold["d"]["widening_from_ms"] = from.clone();
    hold["d"]["widening_read"] = Value::Null;
    put_hold(&mut installed.wallet, &hold).await;
    carol_blocked(&w).await;
    let (app, mut shop, _) = installed.replaced(&w).await;
    assert!(shop.receive(None).await.unwrap().resends >= 1);
    assert_eq!(carol_marked_from(&w, &app).await, Some(from));
    let hold = kept_hold(&app).await;
    assert_eq!(hold["d"]["earlier_widening"], Value::Null);
}

#[tokio::test]
async fn test_restore_hold_in_place_still_owes_a_missed_items_resends_and_widening() {
    // As above for a `missed` item, which the installation stopped before it settled.
    let w = World::new();
    let mut installed = with_a_hold(&w, Set::Missed).await;
    installed.shop.receive(None).await.unwrap();
    let from = w.clock.now_ms() - 1_000;
    w.clock.advance_ms(HOUR_MS);
    let id = pubky_dispatch_core::enc::b64(&[19; 16]);
    let window = json!({ "from_ms": from, "until_ms": from + 1_000, "floor_ms": from + 1_000 });
    let widening = json!({ "id": id, "deny": null, "windows": [window] });
    keep(&mut installed.wallet, &format!("bw/{id}"), widening).await;
    let item = json!({ "from_ms": from, "asked": [] });
    keep(&mut installed.wallet, &format!("mi/{from:020}"), item).await;
    carol_blocked(&w).await;
    let (app, mut shop, _) = installed.replaced(&w).await;
    assert!(shop.receive(None).await.unwrap().resends >= 1);
    assert_eq!(carol_marked_from(&w, &app).await, Some(json!(from)));
    for prefix in ["mi/", "bw/"] {
        let rows = app.app().protocol_scan("paykit", prefix.as_bytes()).await;
        assert_eq!(rows.unwrap().len(), 0, "{prefix}");
    }
}

#[tokio::test]
async fn test_restore_hold_in_place_over_a_restore_with_no_verdict_yet() {
    // The installation's last restore read nothing yet, so its verdict isn't known. It leaves
    // no hold of its own, since this restore's verdict covers the same entries. An earlier
    // hold it carried stays with its bound (Paykit spec 7.2).
    for carried in [true, false] {
        let w = World::new();
        let mut installed = with_a_hold(&w, Set::Restore).await;
        let bound = installed.bound(Set::Restore).await;
        let last = if carried {
            installed.wallet.backup().await.unwrap()
        } else {
            let clean = installed.clean_backup(&w).await;
            installed.storage = store();
            clean
        };
        drop(installed.wallet);
        installed.wallet = unread(&w, &last, Arc::clone(&installed.storage)).await;
        assert_eq!(restore_verdict(&installed.wallet).await, "open");
        let (app, _shop, requests) = installed.replaced(&w).await;
        let (earlier, status) = if carried {
            (Some(bound), RequestStatus::Held)
        } else {
            (None, RequestStatus::Open)
        };
        assert_eq!(bounds(&app).await, (None, earlier));
        for request in &requests {
            assert_eq!(app.request(request).await.unwrap().status, status);
        }
    }
}
