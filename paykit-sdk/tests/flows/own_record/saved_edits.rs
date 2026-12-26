//! An own-record edit the client saves before it reads the service time to sign it (Dispatch
//! spec 4.2): when that read fails, the edit stays saved and unsigned for a later read of the
//! same run. A later run or a restore holds it aside, and Paykit never signs it: it tells the
//! host which endpoints it named (Paykit spec 4, "Changes saved and not yet signed").

use std::sync::{Arc, Mutex};

use paykit_lib::app_record::PaykitMember;
use paykit_sdk::{AppScopes, Notice, NoticeKind, Paykit, PaykitConfig, Rail};
use pubky_dispatch_client::app::{AppError, AppEvent, Publication, Refusal};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_client::TransportError;
use serde_json::Value;

use super::{payload, publishing, receive_first};
use crate::common::{endpoint, share_keys, store, World};

/// Every request body sent.
struct Recorded {
    inner: Arc<dyn Transport>,
    bodies: Mutex<Vec<Vec<u8>>>,
}

impl Recorded {
    fn over(inner: Arc<dyn Transport>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            bodies: Mutex::new(Vec::new()),
        })
    }

    /// How many requests were sent so far.
    fn requests(&self) -> usize {
        self.bodies.lock().unwrap().len()
    }

    /// Whether a request body sent so far holds `needle`, in itself or in a base64 member.
    fn sent(&self, needle: &str) -> bool {
        self.bodies.lock().unwrap().iter().any(|body| {
            serde_json::from_slice::<Value>(body).is_ok_and(|value| mentions(&value, needle))
        })
    }
}

impl Transport for Recorded {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        self.bodies.lock().unwrap().push(request.body.clone());
        self.inner.send(request)
    }
}

/// Whether `value`, or a base64 member of it read as JSON or text, holds `needle`.
fn mentions(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(text) => {
            text.contains(needle)
                || pubky_dispatch_core::enc::unb64(text).is_ok_and(|bytes| {
                    String::from_utf8_lossy(&bytes).contains(needle)
                        || serde_json::from_slice::<Value>(&bytes)
                            .is_ok_and(|inner| mentions(&inner, needle))
                })
        }
        Value::Array(items) => items.iter().any(|item| mentions(item, needle)),
        Value::Object(members) => members.values().any(|member| mentions(member, needle)),
        _ => false,
    }
}

/// The next time read of `signer`'s Dispatch fails, once a fresh sample is too old.
fn time_read_fails(w: &World, signer: &pubky_dispatch_client::testing::TestSigner) {
    w.clock.advance_ms(11 * 60 * 1000);
    signer.dispatch().fail_next(Fault::Unreachable {
        path: "/feed".into(),
        after: 0,
    });
}

/// `shop` offers its endpoint while the service time can't be read: the offer is saved,
/// unsigned.
async fn save_offer_unsigned(w: &World, shop: &mut Paykit) {
    time_read_fails(w, &w.bob);
    assert!(shop
        .set_public_endpoint(endpoint("btc-lightning-bolt12"), payload("lno1tips"))
        .await
        .is_err());
    assert!(
        shop.app_mut()
            .protocol_record("paykit")
            .await
            .unwrap()
            .pending
    );
    assert!(shop.own_public_endpoints().unwrap().is_empty());
}

/// Bob's shop holding `paykit_request`, and `paykit_pay` with `pay`, publishing its
/// record, on `store`.
async fn shop_on(w: &World, pay: bool, store: Arc<dyn StateStore>) -> Paykit {
    let scopes = if pay {
        AppScopes::new().request().pay().build().unwrap()
    } else {
        AppScopes::new().request().build().unwrap()
    };
    w.join_with(&w.bob, "shop", scopes, publishing(), store)
        .await
}

/// Load `app_id` of bob's from `store` with `config`, sending through `recorded`.
async fn load_recorded(
    w: &World,
    store: Arc<dyn StateStore>,
    app_id: [u8; 16],
    config: PaykitConfig,
    recorded: &Arc<Recorded>,
) -> Paykit {
    let mut env = w.env(&w.bob, store);
    env.transport = Arc::clone(recorded) as Arc<dyn Transport>;
    Paykit::load(env, config, app_id, w.rail.clone(), w.timer())
        .await
        .unwrap()
}

#[tokio::test]
async fn test_own_record_saved_offer_never_signed_once_publishing_stops() {
    // An offer saved while the service time can't be read stays unsigned. The app is loaded
    // again without publishing its record: the saved offer never reaches the Dispatch, and the
    // app holds no public endpoints (Paykit spec 4).
    let w = World::new();
    let kept = store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            publishing(),
            Arc::clone(&kept),
        )
        .await;
    save_offer_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut env = w.env(&w.bob, kept);
    env.transport = Arc::clone(&recorded) as Arc<dyn Transport>;
    let mut shop = Paykit::load(
        env,
        PaykitConfig::default(),
        app_id,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.own_public_endpoints().unwrap().is_empty());
    assert!(
        !shop
            .app_mut()
            .protocol_record("paykit")
            .await
            .unwrap()
            .pending
    );
    assert!(!recorded.sent("lno1tips"));
}

#[tokio::test]
async fn test_own_record_restored_saved_offer_never_signed_over_a_later_withdrawal() {
    // The backup carries the offer saved during the outage. The user then withdraws the
    // endpoint, and later restores that backup onto a new store: the restore never signs the
    // saved offer over the withdrawal, so payers never see the withdrawn destination again
    // (Paykit spec 4).
    let w = World::new();
    let mut shop = shop_on(&w, false, store()).await;
    save_offer_unsigned(&w, &mut shop).await;
    let backup = shop.backup().await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(!shop.own_public_endpoints().unwrap().is_empty());
    shop.remove_public_endpoint(&endpoint("btc-lightning-bolt12"))
        .await
        .unwrap();
    assert!(shop.own_public_endpoints().unwrap().is_empty());
    drop(shop);
    // Everything the restored app sends, through the restore and its first read.
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut env = w.env(&w.bob, store());
    env.transport = Arc::clone(&recorded) as Arc<dyn Transport>;
    let mut restored = Paykit::restore(env, publishing(), &backup, w.rail.clone(), w.timer())
        .await
        .unwrap();
    restored.receive(None).await.unwrap();
    let published = PaykitMember::read(&super::on_homeserver(&w, &restored).unwrap()).unwrap();
    assert!(published.public_endpoints.is_empty());
    assert!(!recorded.sent("lno1tips"));
    assert!(told_not_published(&restored).await);
}

#[tokio::test]
async fn test_own_record_saved_offer_never_signed_when_the_record_cant_be_tended() {
    // Loaded again without publishing and with capabilities the record can't carry: the
    // upkeep can't replace the saved offer, and the read still never signs it.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, true, Arc::clone(&kept)).await;
    save_offer_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    w.rail
        .set_endpoint_identifiers(super::oversized_capabilities());
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, PaykitConfig::default(), &recorded).await;
    shop.receive(None).await.unwrap();
    assert!(!recorded.sent("lno1tips"));
}

#[tokio::test]
async fn test_own_record_saved_capabilities_never_signed_once_the_method_drops_them() {
    // The app's upkeep saves capabilities while the service time can't be read. Loaded again
    // after the payment method stopped paying one of them, the app never signs it.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, true, Arc::clone(&kept)).await;
    let mut identifiers = w.rail.endpoint_identifiers();
    identifiers.push(endpoint("btc-dropped-method"));
    w.rail.set_endpoint_identifiers(identifiers.clone());
    time_read_fails(&w, &w.bob);
    assert!(shop.update_own_record().await.is_err());
    assert!(
        shop.app_mut()
            .protocol_record("paykit")
            .await
            .unwrap()
            .pending
    );
    let app_id = shop.app_id();
    drop(shop);
    identifiers.retain(|id| *id != endpoint("btc-dropped-method"));
    w.rail.set_endpoint_identifiers(identifiers);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    shop.receive(None).await.unwrap();
    assert!(!recorded.sent("btc-dropped-method"));
    // A change of capabilities no call of the user's asked is told to no one.
    assert!(told(&shop).await.is_none());
}

/// Whether `shop` tells its host that an endpoint change saved earlier wasn't published.
async fn told_not_published(shop: &Paykit) -> bool {
    shop.notices()
        .await
        .unwrap()
        .iter()
        .any(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished)
}

/// Whether `shop` still holds a change of Paykit's member aside, or owes Paykit the duty
/// that tells of one.
async fn still_held(shop: &mut Paykit) -> bool {
    shop.app_mut()
        .held_record_edit("paykit")
        .await
        .unwrap()
        .is_some()
        || shop
            .app_mut()
            .pending_duty_events()
            .await
            .unwrap()
            .iter()
            .any(|duty| {
                matches!(duty.event, AppEvent::RecordEditsHeld { .. })
                    && duty.owners.iter().any(|owner| owner == "paykit")
            })
}

/// `shop` withdraws its offered endpoint while the service time can't be read: the
/// withdrawal is saved, unsigned, and the offer is still the signed one.
async fn save_withdrawal_unsigned(w: &World, shop: &mut Paykit) {
    shop.set_public_endpoint(endpoint("btc-lightning-bolt12"), payload("lno1tips"))
        .await
        .unwrap();
    time_read_fails(w, &w.bob);
    assert!(shop
        .remove_public_endpoint(&endpoint("btc-lightning-bolt12"))
        .await
        .is_err());
    assert!(
        shop.app_mut()
            .protocol_record("paykit")
            .await
            .unwrap()
            .pending
    );
    assert!(!shop.own_public_endpoints().unwrap().is_empty());
}

fn published_endpoints(w: &World, shop: &Paykit) -> usize {
    PaykitMember::read(&super::on_homeserver(w, shop).unwrap())
        .unwrap()
        .public_endpoints
        .len()
}

/// The endpoint change notice `shop` shows, if any.
async fn told(shop: &Paykit) -> Option<Notice> {
    shop.notices()
        .await
        .unwrap()
        .into_iter()
        .find(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished)
}

fn ids(list: &[paykit_lib::PaymentEndpointIdentifier]) -> Vec<String> {
    list.iter().map(|id| id.as_str().to_owned()).collect()
}

/// What a host does on the notice: withdraw again the endpoints it names to withdraw, after a
/// read, and acknowledge it.
async fn withdraw_again(shop: &mut Paykit) {
    let notice = told(shop).await.expect("an endpoint change notice");
    for id in &notice.endpoints_withdrawn {
        shop.remove_public_endpoint(id).await.unwrap();
    }
    shop.acknowledge_notice(&notice.id).await.unwrap();
}

#[tokio::test]
async fn test_own_record_withdrawal_saved_during_an_outage_is_told_after_a_restart_and_withdrawn_again(
) {
    // A withdrawal saved while the service time can't be read, then a restart: the load holds
    // it aside, and Paykit never signs it. The host is told the endpoint to withdraw, and
    // withdraws it again.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    shop.receive(None).await.unwrap();
    assert_eq!(published_endpoints(&w, &shop), 1);
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(notice.endpoints_offered.is_empty() && notice.endpoints_changed.is_empty());
    assert!(!still_held(&mut shop).await);
    withdraw_again(&mut shop).await;
    assert!(shop.own_public_endpoints().unwrap().is_empty());
    assert_eq!(published_endpoints(&w, &shop), 0);
}

#[tokio::test]
async fn test_own_record_withdrawal_saved_during_an_outage_is_told_after_a_restore() {
    // The backup carries a withdrawal saved during the outage: the restore holds it aside,
    // and once its first read is complete the host is told the endpoint to withdraw again.
    let w = World::new();
    let mut shop = shop_on(&w, false, store()).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        publishing(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    let notice = told(&restored).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(notice.endpoints_offered.is_empty() && notice.endpoints_changed.is_empty());
    assert!(!still_held(&mut restored).await);
    withdraw_again(&mut restored).await;
    assert_eq!(published_endpoints(&w, &restored), 0);
}

#[tokio::test]
async fn test_own_record_offer_saved_during_an_outage_is_not_published_after_a_restart_and_is_told()
{
    // An offer saved during the outage, then a restart: the load holds it aside and Paykit
    // never signs it, and tells the host, which keeps knowing through a restore until it
    // acknowledges it.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_offer_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    shop.receive(None).await.unwrap();
    assert!(shop.own_public_endpoints().unwrap().is_empty());
    assert!(!recorded.sent("lno1tips"));
    assert!(told_not_published(&shop).await);
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_offered),
        vec![a().as_str().to_owned()]
    );
    assert!(notice.endpoints_withdrawn.is_empty() && notice.endpoints_changed.is_empty());
    assert!(!still_held(&mut shop).await);

    let backup = shop.backup().await.unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        publishing(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    assert!(told_not_published(&restored).await);
    let notice = restored
        .notices()
        .await
        .unwrap()
        .into_iter()
        .find(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished)
        .unwrap();
    restored.acknowledge_notice(&notice.id).await.unwrap();
    restored.receive(None).await.unwrap();
    assert!(!told_not_published(&restored).await);
}

#[tokio::test]
async fn test_own_record_endpoint_change_notice_survives_an_in_place_restore_of_an_older_backup() {
    // The installation tells the host an offer saved during an outage wasn't published. A
    // restore in place of a backup taken before it keeps the installation's notice.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    let older = shop.backup().await.unwrap();
    save_offer_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, Arc::clone(&kept), app_id, publishing(), &recorded).await;
    shop.receive(None).await.unwrap();
    assert!(told_not_published(&shop).await);
    drop(shop);
    let restored = Paykit::restore(
        w.env(&w.bob, kept),
        publishing(),
        &older,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    assert!(told_not_published(&restored).await);
}

/// Bob's publishing shop on `kept`, with `paykit_pay` when `pay`, and a second device of it
/// restored from its backup, each having read once.
async fn shop_on_two_devices(w: &World, pay: bool, kept: Arc<dyn StateStore>) -> (Paykit, Paykit) {
    let mut first = shop_on(w, pay, kept).await;
    first.receive(None).await.unwrap();
    let backup = first.backup().await.unwrap();
    let mut second = Paykit::restore(
        w.env(&w.bob, store()),
        publishing(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    second.receive(None).await.unwrap();
    share_keys(&mut first, &second).await;
    (first, second)
}

fn a() -> paykit_lib::PaymentEndpointIdentifier {
    endpoint("btc-lightning-bolt12")
}

fn b() -> paykit_lib::PaymentEndpointIdentifier {
    endpoint("btc-onchain-address")
}

/// The endpoints `shop` signs, with their payloads.
fn signed_endpoints(shop: &Paykit) -> Vec<(String, String)> {
    shop.own_public_endpoints()
        .unwrap()
        .into_iter()
        .map(|(id, payload)| (id.as_str().to_owned(), payload.as_str().to_owned()))
        .collect()
}

/// `first` offers A and B, which `second` reads.
async fn offer_both(first: &mut Paykit, second: &mut Paykit) {
    first
        .set_public_endpoints(
            std::collections::BTreeMap::from([
                (a(), payload("lno1tips")),
                (b(), payload("bc1qold")),
            ]),
            None,
        )
        .await
        .unwrap();
    second.receive(None).await.unwrap();
    assert_eq!(second.own_public_endpoints().unwrap().len(), 2);
}

/// `first` offers A and B, which `second` reads, then withdraws A while the service time
/// can't be read: the withdrawal is saved, unsigned, and both devices still sign A.
async fn offer_both_then_withdraw_a_unsigned(w: &World, first: &mut Paykit, second: &mut Paykit) {
    offer_both(first, second).await;
    time_read_fails(w, &w.bob);
    assert!(first.remove_public_endpoint(&a()).await.is_err());
    assert!(first.own_public_endpoints().unwrap().contains_key(&a()));
}

#[tokio::test]
async fn test_own_record_reload_signs_nothing_and_tells_a_withdrawal_over_another_devices_change() {
    // A is withdrawn during an outage; another device of the app then changes B. The reload
    // sends nothing and signs nothing; the first receive keeps the newer B and tells the host
    // to withdraw A again, which it does under the record it read.
    let w = World::new();
    let kept = store();
    let (mut first, mut second) = shop_on_two_devices(&w, false, Arc::clone(&kept)).await;
    offer_both_then_withdraw_a_unsigned(&w, &mut first, &mut second).await;
    let app_id = first.app_id();
    drop(first);
    second
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .unwrap();
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut first = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    assert_eq!(recorded.requests(), 0);
    first.receive(None).await.unwrap();
    assert!(!recorded.sent("bc1qold"));
    let notice = told(&first).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(notice.endpoints_offered.is_empty() && notice.endpoints_changed.is_empty());
    withdraw_again(&mut first).await;
    let want = vec![(b().as_str().to_owned(), "bc1qnew".to_owned())];
    assert_eq!(signed_endpoints(&first), want);
    assert_eq!(published_endpoints(&w, &first), 1);
    assert!(!recorded.sent("bc1qold"));
}

/// Bob's shop holding `paykit_pay` on two devices: the first offers A and B, which the
/// second reads, and the first closes. Returns the first's store and app ID, and the second.
async fn first_closed_after_offering_both(w: &World) -> (Arc<dyn StateStore>, [u8; 16], Paykit) {
    let kept = store();
    let (mut first, mut second) = shop_on_two_devices(w, true, Arc::clone(&kept)).await;
    offer_both(&mut first, &mut second).await;
    (kept, first.app_id(), second)
}

/// With the first device closed, the second changes B. Returns the first's store and app ID.
async fn b_changed_while_closed(w: &World) -> (Arc<dyn StateStore>, [u8; 16]) {
    let (kept, app_id, mut second) = first_closed_after_offering_both(w).await;
    second
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .unwrap();
    (kept, app_id)
}

/// As [`b_changed_while_closed`], with the newer record only behind `unread` unrelated inbox
/// entries: Alice's wallet sends the shop those entries before the second device changes B,
/// and the second's Homeserver write of that change fails, so the published copy still holds
/// the old B.
async fn b_changed_behind_unread_entries(
    w: &World,
    unread: u32,
) -> (Arc<dyn StateStore>, [u8; 16]) {
    let (kept, app_id, mut second) = first_closed_after_offering_both(w).await;
    w.join(
        &w.alice,
        "wallet",
        AppScopes::new().request().build().unwrap(),
    )
    .await;
    for _ in 0..unread {
        w.inject(
            &w.alice,
            "wallet",
            &w.bob,
            &[app_id],
            "chat.item",
            Vec::new(),
            Default::default(),
        );
    }
    // The Dispatch accepts the change; only its Homeserver write is owed.
    w.homeserver.fail_writes(1, false);
    let publication = second
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .unwrap();
    assert!(
        matches!(publication, Publication::Owed { .. }),
        "{publication:?}"
    );
    let published = PaykitMember::read(&super::on_homeserver(w, &second).unwrap()).unwrap();
    assert_eq!(
        published.public_endpoints.get(&b()).map(|p| p.as_str()),
        Some("bc1qold")
    );
    (kept, app_id)
}

/// `first` offers A anew: it never sends the B it held, and signs the other device's newer B.
async fn offers_a_over_the_newer_b(first: &mut Paykit, recorded: &Recorded) {
    first
        .set_public_endpoint(a(), payload("lno1new"))
        .await
        .unwrap();
    assert!(!recorded.sent("bc1qold"));
    let want = vec![
        (a().as_str().to_owned(), "lno1new".to_owned()),
        (b().as_str().to_owned(), "bc1qnew".to_owned()),
    ];
    assert_eq!(signed_endpoints(first), want);
}

#[tokio::test]
async fn test_own_record_edit_after_a_reload_reads_another_devices_record_first() {
    // Another device of the app changes B while this one is closed. The reload sends
    // nothing; the first edit reads the feed before it builds and signs, so it keeps the
    // newer B and never sends the B it held (Dispatch spec 4.2, Paykit spec 4).
    let w = World::new();
    let (kept, app_id) = b_changed_while_closed(&w).await;
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut first = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    assert_eq!(recorded.requests(), 0);
    offers_a_over_the_newer_b(&mut first, &recorded).await;
}

#[tokio::test]
async fn test_own_record_edit_after_the_same_backup_is_restored_again_reads_first() {
    // A backup restored again into its store opens as a load does (Dispatch spec 12.4), so the
    // first edit reads the feed before it signs, as another device may have changed the record.
    let w = World::new();
    let mut shop = super::publishing_shop(&w).await;
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let kept = store();
    let restore = || {
        Paykit::restore(
            w.env(&w.bob, Arc::clone(&kept)),
            publishing(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn Rail>,
            w.timer(),
        )
    };
    let mut first = restore().await.unwrap();
    first.receive(None).await.unwrap();
    first.finish_reconcile().await.unwrap();
    assert!(!first.app().reconcile_mode());
    drop(first);

    let mut again = restore().await.unwrap();
    assert!(again.app().already_restored());
    let before = w.router.log().len();
    again
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .unwrap();
    let log = w.router.log().split_off(before);
    let first = |path: &str| log.iter().position(|line| line.contains(path));
    assert!(first("/feed").is_some(), "{log:?}");
    assert!(first("/feed") < first("/ops"), "{log:?}");
    let want = vec![
        (a().as_str().to_owned(), "lno1tips".to_owned()),
        (b().as_str().to_owned(), "bc1qnew".to_owned()),
    ];
    assert_eq!(signed_endpoints(&again), want);
}

#[tokio::test]
async fn test_own_record_update_after_a_reload_reads_another_devices_record_first() {
    // An update of the record after a reload reads the feed first too: the capabilities it
    // signs go with the other device's newer B, never the B this device held (Dispatch spec
    // 4.2, Paykit spec 4).
    let w = World::new();
    let (kept, app_id) = b_changed_while_closed(&w).await;
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut first = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    // The payment method now pays one more identifier, so the update signs a record.
    let mut identifiers = w.rail.endpoint_identifiers();
    identifiers.push(endpoint("btc-another-method"));
    w.rail.set_endpoint_identifiers(identifiers.clone());
    identifiers.sort();
    first.update_own_record().await.unwrap();
    assert!(!recorded.sent("bc1qold"));
    let want = vec![
        (a().as_str().to_owned(), "lno1tips".to_owned()),
        (b().as_str().to_owned(), "bc1qnew".to_owned()),
    ];
    assert_eq!(signed_endpoints(&first), want);
    let published = PaykitMember::read(&super::on_homeserver(&w, &first).unwrap()).unwrap();
    assert_eq!(
        published.public_endpoints.get(&b()).map(|p| p.as_str()),
        Some("bc1qnew")
    );
    assert_eq!(published.endpoint_identifiers, identifiers);
}

#[tokio::test]
async fn test_own_record_edit_after_a_reload_signs_nothing_when_its_read_fails() {
    // The read before the first edit after a reload fails: nothing is saved, sent or signed,
    // and the record held is unchanged. The same edit, once the Dispatch answers, reads
    // first and keeps the other device's newer B (Dispatch spec 4.2, Paykit spec 4).
    let w = World::new();
    let (kept, app_id) = b_changed_while_closed(&w).await;
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut first = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    let held = signed_endpoints(&first);
    w.bob.dispatch().fail_next(Fault::Unreachable {
        path: "/feed".into(),
        after: 0,
    });
    let error = first
        .set_public_endpoint(a(), payload("lno1new"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Transport(_))
        ),
        "{error:?}"
    );
    assert!(!recorded.sent("bc1qold") && !recorded.sent("lno1new"));
    assert!(
        !first
            .app_mut()
            .protocol_record("paykit")
            .await
            .unwrap()
            .pending
    );
    assert_eq!(signed_endpoints(&first), held);
    offers_a_over_the_newer_b(&mut first, &recorded).await;
}

/// The first device reloaded, one inbox entry a page, after [`b_changed_behind_unread_entries`]
/// put the other device's newer record behind more pages than the edit's reads take, with
/// what it sends.
async fn reloaded_behind_unread_entries(w: &World) -> (Paykit, Arc<Recorded>) {
    reloaded_behind_reads(w, 8).await
}

/// As [`reloaded_behind_unread_entries`], with the newer record behind the pages `reads` reads
/// take.
async fn reloaded_behind_reads(w: &World, reads: u32) -> (Paykit, Arc<Recorded>) {
    use pubky_dispatch_client::app::{AppConfig, FEED_PAGES_PER_READ};

    // Each unrelated inbox entry fills one page.
    let (kept, app_id) = b_changed_behind_unread_entries(w, reads * FEED_PAGES_PER_READ).await;
    let config = PaykitConfig::default().with_app(AppConfig {
        publishes_record: true,
        page_size: 1,
        ..AppConfig::default()
    });
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let first = load_recorded(w, kept, app_id, config, &recorded).await;
    (first, recorded)
}

/// `first` receives until its read reaches the end of the feed.
async fn read_to_the_end(first: &mut Paykit) {
    let mut reads = 0;
    while first.receive(None).await.unwrap().report.more {
        reads += 1;
        assert!(reads < 16, "the feed has an end");
    }
}

#[tokio::test]
async fn test_own_record_edit_after_a_reload_waits_for_the_end_of_the_feed() {
    // The other device's newer record is behind unrelated inbox entries that fill more pages
    // than the edit's reads take, and its published copy lags, still holding the old B: the
    // newer record is only behind the unread entries. The edit is refused for now and signs
    // nothing. Once the host has read to the end of the feed, the same edit keeps the other
    // device's newer B (Dispatch spec 4.2, Paykit spec 4).
    let w = World::new();
    let (mut first, recorded) = reloaded_behind_unread_entries(&w).await;
    let error = first
        .set_public_endpoint(a(), payload("lno1new"))
        .await
        .unwrap_err();
    receive_first(&error);
    assert!(!recorded.sent("bc1qold") && !recorded.sent("lno1new"));
    assert_eq!(
        first.own_public_endpoints().unwrap().get(&a()),
        Some(&payload("lno1tips"))
    );
    read_to_the_end(&mut first).await;
    offers_a_over_the_newer_b(&mut first, &recorded).await;
}

#[tokio::test]
async fn test_own_record_edit_after_a_reload_reads_on_to_the_end_of_the_feed() {
    // The other device's newer record is behind more pages than one read takes. The edit
    // reads on by itself and goes at the first call, with no receive of the host's before it
    // (Dispatch spec 4.2, Paykit spec 4).
    let w = World::new();
    let (mut first, recorded) = reloaded_behind_reads(&w, 2).await;
    crate::common::look_up(&mut first, w.alice_id()).await;
    offers_a_over_the_newer_b(&mut first, &recorded).await;
}

#[tokio::test]
async fn test_own_record_read_owed_holds_only_an_edit_of_the_app_record() {
    // The read the first edit of the app record waits for holds no other call: a request goes
    // out while that edit is still refused (Dispatch spec 4.2, Paykit spec 4).
    let w = World::new();
    let (mut first, _) = reloaded_behind_unread_entries(&w).await;
    let draft = crate::common::draft("1", w.clock.now_ms());
    let sent = first.send_request(w.alice_id(), draft).await.unwrap();
    assert!(sent.request.is_some());
    let edit = first.set_public_endpoint(a(), payload("lno1new")).await;
    receive_first(&edit.unwrap_err());
}

/// The payment method of `w` now pays one more identifier, so the upkeep of a receive signs
/// a record. Returns the identifiers it pays, sorted.
fn upkeep_due(w: &World) -> Vec<paykit_lib::PaymentEndpointIdentifier> {
    let mut identifiers = w.rail.endpoint_identifiers();
    identifiers.push(endpoint("btc-another-method"));
    w.rail.set_endpoint_identifiers(identifiers.clone());
    identifiers.sort();
    identifiers
}

/// `first`, having read to the end of the feed, signed and published A as `a_payload` and
/// the other device's newer B with the `identifiers` its method pays: the upkeep left owed
/// is done.
fn upkeep_done_over_the_newer_b(
    w: &World,
    first: &Paykit,
    a_payload: &str,
    identifiers: &[paykit_lib::PaymentEndpointIdentifier],
) {
    let want = vec![
        (a().as_str().to_owned(), a_payload.to_owned()),
        (b().as_str().to_owned(), "bc1qnew".to_owned()),
    ];
    assert_eq!(signed_endpoints(first), want);
    let published = PaykitMember::read(&super::on_homeserver(w, first).unwrap()).unwrap();
    assert_eq!(
        published.public_endpoints.get(&b()).map(|p| p.as_str()),
        Some("bc1qnew")
    );
    assert_eq!(published.endpoint_identifiers, identifiers);
}

#[tokio::test]
async fn test_own_record_edit_after_a_reload_signs_no_upkeep_in_its_read() {
    // The upkeep would sign a record: the payment method pays one more identifier. The reads
    // the first edit after the reload makes don't reach the other device's newer record yet,
    // so their upkeep signs nothing, the old B is never sent, and the edit is refused for
    // now. Made again, the edit reads on, and once its read reaches the end of the feed the
    // upkeep and the edit sign over the newer B (Dispatch spec 4.2, Paykit spec 4).
    let w = World::new();
    let (mut first, recorded) = reloaded_behind_unread_entries(&w).await;
    let identifiers = upkeep_due(&w);
    let mut refused = 0;
    while let Err(error) = first.set_public_endpoint(a(), payload("lno1new")).await {
        receive_first(&error);
        assert!(!recorded.sent("bc1qold") && !recorded.sent("lno1new"));
        refused += 1;
        assert!(refused < 8, "the feed has an end");
    }
    assert!(refused > 0, "the first edit waits for the rest of the feed");
    assert!(!recorded.sent("bc1qold"));
    upkeep_done_over_the_newer_b(&w, &first, "lno1new", &identifiers);
}

#[tokio::test]
async fn test_own_record_restore_tells_a_withdrawal_over_another_devices_change() {
    // The backup carries A's withdrawal saved during an outage; another device then changes
    // B. Restored, the newer B stays and the host is told to withdraw A again.
    let w = World::new();
    let (mut first, mut second) = shop_on_two_devices(&w, false, store()).await;
    offer_both_then_withdraw_a_unsigned(&w, &mut first, &mut second).await;
    let backup = first.backup().await.unwrap();
    drop(first);
    second
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .unwrap();
    let mut restored = Paykit::restore(
        w.env(&w.bob, store()),
        publishing(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    let notice = told(&restored).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(notice.endpoints_offered.is_empty() && notice.endpoints_changed.is_empty());
    withdraw_again(&mut restored).await;
    let want = vec![(b().as_str().to_owned(), "bc1qnew".to_owned())];
    assert_eq!(signed_endpoints(&restored), want);
}

#[tokio::test]
async fn test_own_record_held_change_without_its_record_is_told_without_endpoints() {
    // A held change whose record of what the user asked is gone is still told, naming no
    // endpoint: the host shows the endpoints as they are.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_offer_unsigned(&w, &mut shop).await;
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Delete {
                key: b"ec".to_vec(),
            }],
        )
        .await
        .unwrap();
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    shop.receive(None).await.unwrap();
    let notice = told(&shop).await.unwrap();
    assert!(
        notice.endpoints_withdrawn.is_empty()
            && notice.endpoints_offered.is_empty()
            && notice.endpoints_changed.is_empty()
    );
    // Acknowledging it twice is no error.
    shop.acknowledge_notice(&notice.id).await.unwrap();
    shop.acknowledge_notice(&notice.id).await.unwrap();
}

#[tokio::test]
async fn test_own_record_restored_capability_change_never_erases_a_later_offer() {
    // A change of capabilities saved during an outage, with no endpoints offered, is carried
    // by the backup. The app then offers an endpoint. Restoring that backup in place keeps
    // the offer: a held change is never signed.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, true, Arc::clone(&kept)).await;
    let mut identifiers = w.rail.endpoint_identifiers();
    identifiers.push(endpoint("btc-another-method"));
    w.rail.set_endpoint_identifiers(identifiers);
    time_read_fails(&w, &w.bob);
    assert!(shop.update_own_record().await.is_err());
    let backup = shop.backup().await.unwrap();
    shop.receive(None).await.unwrap();
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, kept),
        publishing(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    restored.receive(None).await.unwrap();
    assert_eq!(
        signed_endpoints(&restored),
        vec![(a().as_str().to_owned(), "lno1tips".to_owned())]
    );
    assert_eq!(published_endpoints(&w, &restored), 1);
    assert!(told(&restored).await.is_none());
}

#[tokio::test]
async fn test_own_record_payload_change_saved_during_an_outage_is_told_as_a_payload_change() {
    // A new payload for an endpoint already signed, saved during an outage, then a restart:
    // never signed, and told as a payload change, which the host makes again only when the
    // user asks. The old payload stays signed meanwhile.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    time_read_fails(&w, &w.bob);
    assert!(shop
        .set_public_endpoint(a(), payload("lno1new"))
        .await
        .is_err());
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    shop.receive(None).await.unwrap();
    assert!(!recorded.sent("lno1new"));
    assert_eq!(
        signed_endpoints(&shop),
        vec![(a().as_str().to_owned(), "lno1tips".to_owned())]
    );
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_changed),
        vec![a().as_str().to_owned()]
    );
    assert!(notice.endpoints_withdrawn.is_empty() && notice.endpoints_offered.is_empty());
}

/// The digest the SDK keeps of a set of public endpoints: each identifier and payload
/// length-prefixed, in identifier order.
fn digest(endpoints: &[(&str, &str)]) -> [u8; 32] {
    let mut sorted = endpoints.to_vec();
    sorted.sort();
    let mut bytes = Vec::new();
    for (id, payload) in sorted {
        for part in [id, payload] {
            bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
            bytes.extend_from_slice(part.as_bytes());
        }
    }
    pubky_dispatch_core::enc::hash(&bytes)
}

/// Keep in `shop`'s store an ask of the public endpoints with `endpoints` and `base`
/// digests, withdrawing `withdrawn`, as one a crash left behind.
async fn keep_ask(shop: &mut Paykit, endpoints: [u8; 32], base: [u8; 32], withdrawn: &[&str]) {
    // The SDK's local record: its version, then the value.
    let value = serde_json::json!({ "v": 11, "d": {
        "endpoints": pubky_dispatch_core::enc::b64(&endpoints),
        "base": pubky_dispatch_core::enc::b64(&base),
        "classes": { "withdrawn": withdrawn, "offered": [], "changed": [] },
    }});
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"ec".to_vec(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_own_record_load_tells_a_held_change_before_any_call() {
    // The open tells the held withdrawal and clears it, before any read: a call made right
    // after the load, which signs, can't write over what the user asked, and the host still
    // gets the endpoint to withdraw.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    assert_eq!(recorded.requests(), 0);
    assert!(shop
        .app_mut()
        .held_record_edit("paykit")
        .await
        .unwrap()
        .is_none());
    shop.set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .unwrap();
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(notice.endpoints_offered.is_empty() && notice.endpoints_changed.is_empty());
    // The withdrawal was never signed: the call signed the offer over the record held.
    assert!(signed_endpoints(&shop).contains(&(a().as_str().to_owned(), "lno1tips".to_owned())));
    withdraw_again(&mut shop).await;
    assert_eq!(
        signed_endpoints(&shop),
        vec![(b().as_str().to_owned(), "bc1qnew".to_owned())]
    );
}

#[tokio::test]
async fn test_own_record_restore_tells_a_held_change_at_the_open() {
    // A restore holds the backup's saved offer aside, and the open tells it before any read.
    let w = World::new();
    let mut shop = shop_on(&w, false, store()).await;
    save_offer_unsigned(&w, &mut shop).await;
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let restored = Paykit::restore(
        w.env(&w.bob, store()),
        publishing(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    let notice = told(&restored).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_offered),
        vec!["btc-lightning-bolt12".to_owned()]
    );
    assert!(notice.endpoints_withdrawn.is_empty() && notice.endpoints_changed.is_empty());
}

#[tokio::test]
async fn test_own_record_open_whose_telling_fails_shuts_every_signing_until_it_is_told() {
    // The notice can't be written at the load: the app opens all the same, the change stays
    // held, and every call that would sign is refused, with the store's failure itself,
    // until a later try tells it. A receive whose try fails so ends on that failure.
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let notices = b"p/paykit/nt/endpoint_change_not_published/";
    faulty.fail_put_once(notices);
    let mut shop = Paykit::load(
        w.env(&w.bob, Arc::clone(&faulty) as Arc<dyn StateStore>),
        publishing(),
        app_id,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    assert!(told(&shop).await.is_none());
    assert!(shop
        .app_mut()
        .held_record_edit("paykit")
        .await
        .unwrap()
        .is_some());
    let untold = |error: paykit_sdk::PaykitError| {
        matches!(
            error,
            paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Store(
                pubky_dispatch_client::StoreError::Unavailable
            ))
        )
    };
    faulty.fail_put_once(notices);
    assert!(untold(
        shop.set_public_endpoint(b(), payload("bc1qnew"))
            .await
            .unwrap_err()
    ));
    faulty.fail_put_once(notices);
    assert!(untold(shop.update_own_record().await.unwrap_err()));
    assert_eq!(
        signed_endpoints(&shop),
        vec![(a().as_str().to_owned(), "lno1tips".to_owned())]
    );
    faulty.fail_put_once(notices);
    assert!(untold(shop.receive(None).await.unwrap_err()));
    // The next receive tells it, and signing goes on.
    shop.receive(None).await.unwrap();
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(!still_held(&mut shop).await);
    withdraw_again(&mut shop).await;
    assert!(shop.own_public_endpoints().unwrap().is_empty());
}

#[tokio::test]
async fn test_own_record_held_change_with_another_ask_on_the_same_record_is_told_by_its_endpoints()
{
    // The ask kept is a later one's, made on the record signed now, as a crash between it and
    // its save leaves: the held offer is told by its own endpoints against that record.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_offer_unsigned(&w, &mut shop).await;
    keep_ask(&mut shop, [9; 32], digest(&[]), &["btc-other"]).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_offered),
        vec!["btc-lightning-bolt12".to_owned()]
    );
    assert!(notice.endpoints_withdrawn.is_empty() && notice.endpoints_changed.is_empty());
}

#[tokio::test]
async fn test_own_record_held_change_with_an_ask_on_another_record_names_no_endpoint() {
    // The ask kept was made on a record other than the one signed now: the held change's
    // classes against the record signed now could be wrong, so it is told naming no endpoint.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_offer_unsigned(&w, &mut shop).await;
    keep_ask(&mut shop, [9; 32], [8; 32], &["btc-other"]).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    let notice = told(&shop).await.unwrap();
    assert!(
        notice.endpoints_withdrawn.is_empty()
            && notice.endpoints_offered.is_empty()
            && notice.endpoints_changed.is_empty()
    );
}

#[tokio::test]
async fn test_own_record_ask_with_no_held_change_is_told_as_asked() {
    // An ask neither signed nor held, as one whose held change a restore left behind as
    // unreadable, is told as asked at the next open; one the record signed already has is
    // told to no one.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    let signed = digest(&[(a().as_str(), "lno1tips")]);
    keep_ask(&mut shop, signed, digest(&[]), &[b().as_str()]).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, Arc::clone(&kept), app_id, publishing(), &recorded).await;
    assert!(told(&shop).await.is_none());
    keep_ask(&mut shop, digest(&[]), signed, &[a().as_str()]).await;
    drop(shop);
    let shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
}

#[tokio::test]
async fn test_own_record_each_held_change_is_told_and_acknowledged_apart() {
    // Two held changes, told at two loads: each is a notice of its own, and acknowledging the
    // first leaves the second.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, Arc::clone(&kept), app_id, publishing(), &recorded).await;
    let first = told(&shop).await.unwrap();
    shop.receive(None).await.unwrap();
    time_read_fails(&w, &w.bob);
    assert!(shop
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .is_err());
    drop(shop);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    let notices: Vec<Notice> = shop
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished)
        .collect();
    assert_eq!(notices.len(), 2);
    let second = notices.iter().find(|notice| notice.id != first.id).unwrap();
    assert_eq!(
        ids(&second.endpoints_offered),
        vec![b().as_str().to_owned()]
    );
    shop.acknowledge_notice(&first.id).await.unwrap();
    let left: Vec<String> = shop
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished)
        .map(|notice| notice.id)
        .collect();
    assert_eq!(left, vec![second.id.clone()]);
}

/// Load `app_id` of bob's shop from `faulty`, whose puts of an endpoint change notice are
/// all refused, sending through a recorder: the open can't tell the held change, so it stays
/// held and untold.
async fn load_untold(
    w: &World,
    faulty: &Arc<pubky_dispatch_client::store::FaultStore>,
    app_id: [u8; 16],
) -> (Paykit, Arc<Recorded>) {
    load_untold_with(w, faulty, app_id, publishing()).await
}

/// [`load_untold`] with `config`.
async fn load_untold_with(
    w: &World,
    faulty: &Arc<pubky_dispatch_client::store::FaultStore>,
    app_id: [u8; 16],
    config: PaykitConfig,
) -> (Paykit, Arc<Recorded>) {
    faulty.refuse_puts_as_too_large(Some(b"p/paykit/nt/endpoint_change_not_published/"));
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(
        w,
        Arc::clone(faulty) as Arc<dyn StateStore>,
        app_id,
        config,
        &recorded,
    )
    .await;
    assert!(told(&shop).await.is_none());
    assert!(still_held(&mut shop).await);
    (shop, recorded)
}

/// `shop` receives while its held change can't be told: the receive ends on the store's
/// failure before it reads, so nothing is sent, and the certificate presented and the record
/// held stay the earlier ones. The change stays held.
async fn receive_untold(shop: &mut Paykit, recorded: &Recorded) {
    let cert = shop.app().cert().hash();
    let record = shop.app().record().clone();
    let error = shop.receive(None).await.unwrap_err();
    assert!(
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Store(
                pubky_dispatch_client::StoreError::TooLarge { .. }
            ))
        ),
        "{error:?}"
    );
    assert_eq!(recorded.requests(), 0);
    assert_eq!(shop.app().cert().hash(), cert);
    assert_eq!(shop.app().record(), &record);
    assert!(still_held(shop).await);
}

/// Bob's signer renews `shop`'s certificate for the scopes it holds, then lists the renewal
/// in its next `identity.json`, while the held change of `shop` can't be told: `shop` takes
/// neither. Returns the renewal.
async fn renew_while_untold(
    w: &World,
    shop: &mut Paykit,
    recorded: &Recorded,
) -> pubky_dispatch_core::records::AppCert {
    let old = shop.app().cert().clone();
    let scopes = AppScopes::new().request().build().unwrap();
    let renewed = crate::certificate::renew_for(w, &w.bob, "shop", shop.app_id(), &scopes, 1_000);
    receive_untold(shop, recorded).await;
    crate::certificate::list_for(&w.bob, shop.app_id(), &old, &renewed);
    receive_untold(shop, recorded).await;
    renewed
}

/// Once `faulty` writes the notice again, `shop` receives until it presents `renewed`: the
/// first receive tells the held change before it reads, and the record `shop` holds is then
/// signed under `renewed`.
async fn told_then_renewed(
    w: &World,
    faulty: &pubky_dispatch_client::store::FaultStore,
    shop: &mut Paykit,
    renewed: &pubky_dispatch_core::records::AppCert,
) {
    faulty.refuse_puts_as_too_large(None);
    for _ in 0..3 {
        shop.receive(None).await.unwrap();
        if shop.app().cert().hash() == renewed.hash() {
            break;
        }
    }
    assert_eq!(shop.app().cert().hash(), renewed.hash());
    assert!(told(shop).await.is_some());
    assert!(!still_held(shop).await);
    assert_eq!(super::held(shop, w.bob_id()).cert().hash(), renewed.hash());
}

#[tokio::test]
async fn test_own_record_renewal_waits_for_an_untold_withdrawal_then_signs_the_signed_member() {
    // The client signs Paykit's member when it takes a renewal or adopts a certificate
    // (`PaykitProtocol::member_for`), so a receive tells a held change before it reads: while
    // the held withdrawal can't be told, no receive reads, and neither is taken. Once it is
    // told, the renewal signs the member as signed, the withdrawn endpoint still in it, and
    // the host withdraws again (Paykit spec 4, "Changes saved and not yet signed").
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, recorded) = load_untold(&w, &faulty, app_id).await;
    let signed = signed_endpoints(&shop);
    assert_eq!(
        signed,
        vec![(a().as_str().to_owned(), "lno1tips".to_owned())]
    );
    let renewed = renew_while_untold(&w, &mut shop, &recorded).await;
    told_then_renewed(&w, &faulty, &mut shop, &renewed).await;
    assert_eq!(signed_endpoints(&shop), signed);
    assert_eq!(published_endpoints(&w, &shop), 1);
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    withdraw_again(&mut shop).await;
    assert!(shop.own_public_endpoints().unwrap().is_empty());
}

#[tokio::test]
async fn test_own_record_renewal_waits_for_an_untold_offer_then_signs_the_signed_member() {
    // As above for a held offer: nothing is read or taken while it can't be told, then the
    // renewal signs the member as signed, the offered endpoint still absent from it.
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    time_read_fails(&w, &w.bob);
    assert!(shop
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .is_err());
    let app_id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, recorded) = load_untold(&w, &faulty, app_id).await;
    let signed = signed_endpoints(&shop);
    assert_eq!(
        signed,
        vec![(a().as_str().to_owned(), "lno1tips".to_owned())]
    );
    let renewed = renew_while_untold(&w, &mut shop, &recorded).await;
    told_then_renewed(&w, &faulty, &mut shop, &renewed).await;
    assert_eq!(signed_endpoints(&shop), signed);
    assert_eq!(published_endpoints(&w, &shop), 1);
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_offered),
        vec![b().as_str().to_owned()]
    );
    assert!(!recorded.sent("bc1qnew"));
}

#[tokio::test]
async fn test_own_record_renewal_after_publishing_stops_signs_no_endpoint() {
    // The renewal callback builds the member for what the app does now: loaded without
    // publishing its record, a renewal taken once the held change is told signs no public
    // endpoint, as every other signing would. Nothing is taken before.
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    time_read_fails(&w, &w.bob);
    assert!(shop
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .is_err());
    let app_id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, recorded) = load_untold_with(&w, &faulty, app_id, PaykitConfig::default()).await;
    assert!(!signed_endpoints(&shop).is_empty());
    let renewed = renew_while_untold(&w, &mut shop, &recorded).await;
    told_then_renewed(&w, &faulty, &mut shop, &renewed).await;
    assert!(signed_endpoints(&shop).is_empty());
}

#[tokio::test]
async fn test_own_record_renewal_while_untold_on_two_installations_waits_for_the_telling() {
    // A is withdrawn during an outage on the first installation, which closes; the second
    // changes B, and the certificate is renewed and listed. Loaded while the withdrawal can't
    // be told, the first reads nothing, sends nothing and takes no certificate. Once told, its
    // read takes the second's newer record before the renewal signs it: B stays the newer
    // one, and the B the first held is never sent (Dispatch spec 3.2, 4.2; Paykit spec 4).
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let (mut first, mut second) = shop_on_two_devices(&w, false, Arc::clone(&kept)).await;
    offer_both_then_withdraw_a_unsigned(&w, &mut first, &mut second).await;
    let app_id = first.app_id();
    let old = first.app().cert().clone();
    drop(first);
    second
        .set_public_endpoint(b(), payload("bc1qnew"))
        .await
        .unwrap();
    drop(second);
    let scopes = AppScopes::new().request().build().unwrap();
    let renewed = crate::certificate::renew_for(&w, &w.bob, "shop", app_id, &scopes, 1_000);
    crate::certificate::list_for(&w.bob, app_id, &old, &renewed);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut first, recorded) = load_untold(&w, &faulty, app_id).await;
    receive_untold(&mut first, &recorded).await;
    told_then_renewed(&w, &faulty, &mut first, &renewed).await;
    let notice = told(&first).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    let want = vec![
        (a().as_str().to_owned(), "lno1tips".to_owned()),
        (b().as_str().to_owned(), "bc1qnew".to_owned()),
    ];
    assert_eq!(signed_endpoints(&first), want);
    let published = PaykitMember::read(&super::on_homeserver(&w, &first).unwrap()).unwrap();
    assert_eq!(
        published.public_endpoints.get(&b()).map(|p| p.as_str()),
        Some("bc1qnew")
    );
    assert!(!recorded.sent("bc1qold"));
}

#[tokio::test]
async fn test_own_record_reconcile_while_untold_lists_nothing_and_takes_no_renewal() {
    // A listing of the records reads the own directory, which can adopt a kept renewal the
    // new `identity.json` lists, and the client then signs Paykit's member (Dispatch spec
    // 3.2, 4.2). The shop keeps the renewal, saves a withdrawal it can't sign and closes;
    // the renewal is listed. Loaded while the withdrawal can't be told, its reconcile ends
    // on the store's failure before it lists: nothing is sent and the certificate stays the
    // earlier one. Once told, the renewal is taken (Paykit spec 4, "Changes saved and not
    // yet signed").
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    let old = shop.app().cert().clone();
    let scopes = AppScopes::new().request().build().unwrap();
    let renewed = crate::certificate::renew_for(&w, &w.bob, "shop", shop.app_id(), &scopes, 1_000);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.app().cert().hash(), old.hash());
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    crate::certificate::list_for(&w.bob, app_id, &old, &renewed);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, recorded) = load_untold(&w, &faulty, app_id).await;
    let record = shop.app().record().clone();
    let error = shop.reconcile().await.unwrap_err();
    assert_eq!(shop.app().cert().hash(), old.hash());
    assert_eq!(shop.app().record(), &record);
    assert_eq!(recorded.requests(), 0);
    assert!(
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Store(
                pubky_dispatch_client::StoreError::TooLarge { .. }
            ))
        ),
        "{error:?}"
    );
    assert!(still_held(&mut shop).await);
    told_then_renewed(&w, &faulty, &mut shop, &renewed).await;
}

#[tokio::test]
async fn test_own_record_renewal_through_the_clients_own_read_while_untold_signs_the_signed_member_and_keeps_the_change_held(
) {
    // Paykit gates only the reads it makes in the ordinary course; a read the host makes
    // through `Paykit::app_mut` can still take a renewal while a held withdrawal is untold
    // (`Paykit::held_change_settled_before_read`). The client then signs Paykit's member as
    // signed, the withdrawn endpoint still in it: the held change has no effect, stays held
    // and untold, and is told once it can be (`PaykitProtocol::member_for`; Paykit spec 4,
    // "Changes saved and not yet signed").
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, _recorded) = load_untold(&w, &faulty, app_id).await;
    let signed = signed_endpoints(&shop);
    assert_eq!(
        signed,
        vec![(a().as_str().to_owned(), "lno1tips".to_owned())]
    );
    let old = shop.app().cert().clone();
    let scopes = AppScopes::new().request().build().unwrap();
    let renewed = crate::certificate::renew_for(&w, &w.bob, "shop", app_id, &scopes, 1_000);
    shop.app_mut().receive_and_look_up(None).await.unwrap();
    crate::certificate::list_for(&w.bob, app_id, &old, &renewed);
    shop.app_mut().receive_and_look_up(None).await.unwrap();
    assert_eq!(shop.app().cert().hash(), renewed.hash());
    assert_eq!(super::held(&shop, w.bob_id()).cert().hash(), renewed.hash());
    assert_eq!(signed_endpoints(&shop), signed);
    assert_eq!(published_endpoints(&w, &shop), 1);
    assert!(still_held(&mut shop).await);
    assert!(told(&shop).await.is_none());
    told_then_renewed(&w, &faulty, &mut shop, &renewed).await;
    assert_eq!(signed_endpoints(&shop), signed);
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    withdraw_again(&mut shop).await;
    assert!(shop.own_public_endpoints().unwrap().is_empty());
}

#[tokio::test]
async fn test_own_record_receive_while_untold_leaves_an_entry_unread() {
    // While a held change can't be told, a receive ends on the store's failure before its
    // read: the inbox entry waiting stays before the cursor and nothing is sent. Once the
    // notice can be written, the next receive tells the change and reads the entry.
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    w.join(
        &w.alice,
        "wallet",
        AppScopes::new().request().build().unwrap(),
    )
    .await;
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, recorded) = load_untold(&w, &faulty, app_id).await;
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[app_id],
        "chat.item",
        Vec::new(),
        Default::default(),
    );
    let cursor = shop.app().cursor();
    receive_untold(&mut shop, &recorded).await;
    assert_eq!(shop.app().cursor(), cursor);
    faulty.refuse_puts_as_too_large(None);
    shop.receive(None).await.unwrap();
    assert!(shop.app().cursor().seq > cursor.seq);
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(!still_held(&mut shop).await);
}

#[tokio::test]
async fn test_own_record_receive_of_an_app_that_leaves_while_untold_returns_the_clients_refusal() {
    // An app that left can't tell a held change: the client refuses its local calls. Its
    // receive goes on to the client's read, which refuses the same way and takes no
    // certificate, so the host gets the client's refusal, never a wait for the telling.
    use pubky_dispatch_client::app::{LeaveMode, UserConfirmed};
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, _) = load_untold(&w, &faulty, app_id).await;
    shop.app_mut()
        .leave(LeaveMode::Immediate(UserConfirmed::new()))
        .await
        .unwrap();
    let error = shop.receive(None).await.unwrap_err();
    assert!(
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Refused(Refusal::Left))
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_own_record_receive_of_an_app_stopped_on_an_alarm_while_untold_returns_the_clients_refusal(
) {
    // An app stopped on an alarm can't tell a held change: the client refuses its local
    // calls as stopped. Its receive goes on to the client's read, which refuses the same
    // way, so the host gets the client's refusal, never a wait for the telling.
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, _) = load_untold(&w, &faulty, app_id).await;
    shop.app_mut()
        .raise_rollback("paykit", "test rollback")
        .await
        .unwrap();
    let error = shop.receive(None).await.unwrap_err();
    assert!(
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Refused(Refusal::Stopped))
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_own_record_receive_of_a_removed_app_while_untold_tells_the_removal() {
    // The shop is removed from bob's identity while it is closed with a held change, and
    // the client learns it through a read the host makes on the client itself. A removed
    // app can't tell the change: the client refuses its local calls as gone. Its receive
    // tells the removal, never a wait for the telling the host would retry (Dispatch spec
    // 12.2).
    use pubky_dispatch_client::store::{Fault, FaultStore};
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let now = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
    w.bob
        .next_doc(|body| {
            body.apps.retain(|listed| listed.app_id != app_id);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id,
                distrust_from: now,
            });
        })
        .unwrap();
    let faulty = Arc::new(FaultStore::new(kept, Fault::None));
    let (mut shop, _) = load_untold(&w, &faulty, app_id).await;
    assert!(
        shop.app_mut()
            .receive_and_look_up(None)
            .await
            .unwrap()
            .stopped
    );
    // The client now refuses the telling's local calls as gone.
    assert!(matches!(
        shop.app_mut().held_record_edit("paykit").await,
        Err(AppError::Refused(Refusal::Gone))
    ));
    let told = shop.receive(None).await.unwrap_err();
    assert_eq!(
        told.refusal(),
        Some(&paykit_sdk::Refusal::AppRemoved),
        "{told:?}"
    );
}

#[tokio::test]
async fn test_own_record_two_withdrawals_to_the_same_endpoints_are_two_notices() {
    // Withdrawing A to no endpoint is told and left unacknowledged. B is offered alone, and
    // withdrawing it to no endpoint is saved and held in turn: a second notice, naming B,
    // not lost under the first because both leave the same endpoints.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, Arc::clone(&kept), app_id, publishing(), &recorded).await;
    let first = told(&shop).await.unwrap();
    assert_eq!(
        ids(&first.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    shop.receive(None).await.unwrap();
    shop.set_public_endpoints(
        std::collections::BTreeMap::from([(b(), payload("bc1q"))]),
        None,
    )
    .await
    .unwrap();
    time_read_fails(&w, &w.bob);
    assert!(shop.remove_public_endpoint(&b()).await.is_err());
    drop(shop);
    let shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    let mut withdrawn: Vec<Vec<String>> = shop
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished)
        .map(|notice| ids(&notice.endpoints_withdrawn))
        .collect();
    withdrawn.sort();
    assert_eq!(
        withdrawn,
        vec![vec![a().as_str().to_owned()], vec![b().as_str().to_owned()]]
    );
}

/// A store whose next commit deleting a key that starts with `prefix` fails, applying
/// nothing.
struct FailingDelete {
    inner: Arc<dyn StateStore>,
    prefix: Mutex<Option<Vec<u8>>>,
}

impl FailingDelete {
    fn failing(&self, batch: &pubky_dispatch_client::store::WriteBatch) -> bool {
        let mut prefix = self.prefix.lock().unwrap();
        let hit = prefix.as_ref().is_some_and(|prefix| {
            batch.writes().iter().any(|write| {
                matches!(write, pubky_dispatch_client::store::Write::Delete { key, .. }
                    if key.starts_with(prefix))
            })
        });
        if hit {
            *prefix = None;
        }
        hit
    }
}

impl StateStore for FailingDelete {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        if self.failing(&batch) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        self.inner.commit(batch)
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        if self.failing(&batch) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        self.inner.commit_if(ns, owner, batch)
    }
}

#[tokio::test]
async fn test_own_record_notice_acknowledged_before_its_clear_is_shown_once() {
    // The notice is written at the load and the clear after it fails. The host acknowledges
    // it while the change is still held; the next receive clears the change, and the notice
    // isn't shown again.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let failing = Arc::new(FailingDelete {
        inner: kept,
        prefix: Mutex::new(Some(b"rheld/".to_vec())),
    });
    let mut shop = Paykit::load(
        w.env(&w.bob, Arc::clone(&failing) as Arc<dyn StateStore>),
        publishing(),
        app_id,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    assert!(failing.prefix.lock().unwrap().is_none());
    assert!(shop
        .app_mut()
        .held_record_edit("paykit")
        .await
        .unwrap()
        .is_some());
    let notice = told(&shop).await.unwrap();
    assert_eq!(
        ids(&notice.endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    shop.acknowledge_notice(&notice.id).await.unwrap();
    assert!(told(&shop).await.is_none());
    shop.receive(None).await.unwrap();
    assert!(!still_held(&mut shop).await);
    assert!(told(&shop).await.is_none());
}

/// Sign `member` as Paykit's, as another writer of the record could, not through Paykit.
async fn sign_paykit_member(shop: &mut Paykit, member: serde_json::Map<String, Value>) {
    shop.app_mut()
        .set_protocol_member("paykit", Some(member), None)
        .await
        .unwrap();
}

fn unreadable_member() -> serde_json::Map<String, Value> {
    serde_json::json!({ "public_endpoints": "not an object" })
        .as_object()
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn test_own_record_unreadable_signed_member_with_nothing_held_opens_the_gate() {
    // The record signed holds a Paykit member that doesn't read, and nothing is held or
    // asked: there is nothing to tell, so nothing waits for a telling.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    sign_paykit_member(&mut shop, unreadable_member()).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    assert!(told(&shop).await.is_none());
    let error = shop.update_own_record().await.unwrap_err();
    assert!(
        !matches!(
            error,
            paykit_sdk::PaykitError::Refused(paykit_sdk::Refusal::NotNow(
                paykit_sdk::NotNowReason::EndpointChangeUntold
            ))
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn test_own_record_held_change_over_an_unreadable_signed_member_is_told_and_cleared() {
    // The record signed holds a Paykit member that doesn't read, and a change saved after it
    // is held at the load: it is told naming no endpoint, and cleared.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    sign_paykit_member(&mut shop, unreadable_member()).await;
    let offer = PaykitMember {
        endpoint_identifiers: Vec::new(),
        public_endpoints: std::collections::BTreeMap::from([(a(), payload("lno1tips"))]),
    };
    time_read_fails(&w, &w.bob);
    assert!(shop
        .app_mut()
        .set_protocol_member("paykit", Some(offer.to_member()), None)
        .await
        .is_err());
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    let notice = told(&shop).await.unwrap();
    assert!(
        notice.endpoints_withdrawn.is_empty()
            && notice.endpoints_offered.is_empty()
            && notice.endpoints_changed.is_empty()
    );
    assert!(shop
        .app_mut()
        .held_record_edit("paykit")
        .await
        .unwrap()
        .is_none());
    assert!(!recorded.sent("lno1tips"));
}

#[tokio::test]
async fn test_own_record_unreadable_held_change_is_told_by_an_ask_only_on_the_record_signed() {
    // A held change that doesn't read, beside an ask made on another record than the one
    // signed now: that ask may name an endpoint offered since, so the change is told naming no
    // endpoint. An ask made on the record signed now is told as asked.
    for (base_is_signed, named) in [(false, Vec::new()), (true, vec![a().as_str().to_owned()])] {
        let w = World::new();
        let kept = store();
        let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
        time_read_fails(&w, &w.bob);
        assert!(shop
            .app_mut()
            .set_protocol_member("paykit", Some(unreadable_member()), None)
            .await
            .is_err());
        let base = if base_is_signed { digest(&[]) } else { [8; 32] };
        keep_ask(&mut shop, [9; 32], base, &[a().as_str()]).await;
        let app_id = shop.app_id();
        drop(shop);
        let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
        let shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
        let notice = told(&shop).await.unwrap();
        assert_eq!(ids(&notice.endpoints_withdrawn), named, "{base_is_signed}");
        assert!(notice.endpoints_offered.is_empty() && notice.endpoints_changed.is_empty());
    }
}

#[tokio::test]
async fn test_own_record_restore_in_place_over_an_unreadable_ask_completes() {
    // The installation's ask doesn't read: a restore in place leaves it out, as the settling
    // reads it, and completes.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    let backup = shop.backup().await.unwrap();
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"ec".to_vec(),
                value: b"not an ask".to_vec(),
            }],
        )
        .await
        .unwrap();
    drop(shop);
    let restored = Paykit::restore(
        w.env(&w.bob, kept),
        publishing(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await;
    assert!(restored.is_ok(), "{:?}", restored.err());
}

/// `backup` with its Paykit layer's rows rewritten by `change`.
fn rewrite_layer(
    backup: &paykit_sdk::PaykitBackup,
    change: impl FnOnce(&mut Vec<(Vec<u8>, Vec<u8>)>),
) -> paykit_sdk::PaykitBackup {
    let mut value: Value = serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    let data =
        pubky_dispatch_core::enc::unb64(value["layers"][0]["data"].as_str().unwrap()).unwrap();
    let mut layer = paykit_sdk::read_backup_layer(&data).unwrap();
    change(&mut layer);
    value["layers"][0]["data"] = Value::String(pubky_dispatch_core::enc::b64(
        &paykit_sdk::write_backup_layer(&layer),
    ));
    paykit_sdk::PaykitBackup::from_bytes(&serde_json::to_vec(&value).unwrap()).unwrap()
}

#[tokio::test]
async fn test_own_record_restore_refuses_an_endpoint_notice_under_another_tellings_key() {
    // Two endpoint change notices in a backup: restored as they are, both are kept. Swapped,
    // or one moved under another telling's key, the backup is refused: each notice is bound
    // to the telling its key names.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, Arc::clone(&kept), app_id, publishing(), &recorded).await;
    shop.receive(None).await.unwrap();
    shop.set_public_endpoints(
        std::collections::BTreeMap::from([(b(), payload("bc1q"))]),
        None,
    )
    .await
    .unwrap();
    time_read_fails(&w, &w.bob);
    assert!(shop.remove_public_endpoint(&b()).await.is_err());
    drop(shop);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    shop.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let prefix = b"nt/endpoint_change_not_published/";
    let restore = |backup: paykit_sdk::PaykitBackup| {
        let w = &w;
        async move {
            Paykit::restore(
                w.env(&w.bob, store()),
                publishing(),
                &backup,
                w.rail.clone(),
                w.timer(),
            )
            .await
        }
    };
    let restored = restore(backup.clone()).await.unwrap();
    let notices = restored.notices().await.unwrap();
    assert_eq!(
        notices
            .iter()
            .filter(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished)
            .count(),
        2
    );
    drop(restored);
    let swapped = rewrite_layer(&backup, |layer| {
        let at: Vec<usize> = layer
            .iter()
            .enumerate()
            .filter(|(_, (key, _))| key.starts_with(prefix))
            .map(|(at, _)| at)
            .collect();
        assert_eq!(at.len(), 2);
        let first = layer[at[0]].1.clone();
        layer[at[0]].1 = layer[at[1]].1.clone();
        layer[at[1]].1 = first;
    });
    assert!(restore(swapped).await.is_err());
    let moved = rewrite_layer(&backup, |layer| {
        let row = layer
            .iter_mut()
            .find(|(key, _)| key.starts_with(prefix))
            .unwrap();
        let mut key = prefix.to_vec();
        key.extend_from_slice(pubky_dispatch_core::enc::b64(&[7; 32]).as_bytes());
        row.0 = key;
        layer.sort();
    });
    assert!(restore(moved).await.is_err());
}

/// Bob's shop holds a withdrawal saved unsigned, and tells it at a load whose clear of the
/// change fails, so the change stays held. `damage` then rewrites the bytes of that notice, as
/// a damaged store holds them. Reloaded on a store whose reads of that notice fail, the
/// telling at the open fails on the read: the change stays held and the damaged value stays
/// as it is. Once the store reads again, the receive writes the notice over the damaged
/// value; it reads back, tells the withdrawal once, and the change is no longer held.
async fn held_withdrawal_told_over(damage: impl FnOnce(Vec<u8>) -> Vec<u8>) {
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let failing = Arc::new(FailingDelete {
        inner: Arc::clone(&kept),
        prefix: Mutex::new(Some(b"rheld/".to_vec())),
    });
    let mut shop = Paykit::load(
        w.env(&w.bob, Arc::clone(&failing) as Arc<dyn StateStore>),
        publishing(),
        app_id,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    assert!(failing.prefix.lock().unwrap().is_none());
    assert!(still_held(&mut shop).await);
    let id = told(&shop).await.unwrap().id;
    let key = format!("nt/{id}");
    let written = crate::local_state::held(&shop, &key).await.unwrap();
    let damaged = damage(written);
    shop.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: key.clone().into_bytes(),
                value: damaged.clone(),
            }],
        )
        .await
        .unwrap();
    drop(shop);
    let reads = Arc::new(FailingNoticeReads {
        inner: kept,
        failing: std::sync::atomic::AtomicBool::new(true),
    });
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(
        &w,
        Arc::clone(&reads) as Arc<dyn StateStore>,
        app_id,
        publishing(),
        &recorded,
    )
    .await;
    assert!(still_held(&mut shop).await);
    reads
        .failing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    // Nothing was written over at the open.
    assert_eq!(crate::local_state::held(&shop, &key).await, Some(damaged));
    shop.receive(None).await.unwrap();
    let notices: Vec<Notice> = shop
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished)
        .collect();
    // `notices()` lists only the notices the host hasn't acknowledged, so the one read back
    // is unacknowledged: writing over the damaged value dropped any acknowledgement it held,
    // and the host is shown the change again.
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].id, id);
    assert_eq!(
        ids(&notices[0].endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(!still_held(&mut shop).await);
}

#[tokio::test]
async fn test_own_record_unreadable_endpoint_change_notice_is_written_over_and_told() {
    // A value at the telling's key that doesn't read never ends every receive: the receive
    // writes over it the notice the telling fully determines.
    held_withdrawal_told_over(|_| b"not a notice".to_vec()).await;
}

#[tokio::test]
async fn test_own_record_endpoint_change_notice_of_another_telling_is_written_over_and_told() {
    // The notice the SDK wrote, acknowledged and changed to tell another change than its key
    // names: it still decodes, and the receive writes over it the notice of the telling its
    // key names, unacknowledged, so the change is shown again.
    held_withdrawal_told_over(|written| {
        let mut value: Value = serde_json::from_slice(&written).unwrap();
        let acknowledged = &mut value["d"]["acknowledged"];
        assert!(acknowledged.is_boolean(), "{acknowledged}");
        *acknowledged = Value::Bool(true);
        let target = &mut value["d"]["telling"]["target"];
        assert!(target.is_string(), "{target}");
        *target = Value::String(pubky_dispatch_core::enc::b64(&[7; 32]));
        serde_json::to_vec(&value).unwrap()
    })
    .await;
}

/// A store whose reads of endpoint change notices fail while `failing`, as a store that
/// can't be read for a moment; every other call passes through.
struct FailingNoticeReads {
    inner: Arc<dyn StateStore>,
    failing: std::sync::atomic::AtomicBool,
}

impl StateStore for FailingNoticeReads {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::StoreError> {
        if self.failing.load(std::sync::atomic::Ordering::SeqCst)
            && key.starts_with(b"p/paykit/nt/endpoint_change_not_published/")
        {
            return Err(pubky_dispatch_client::StoreError::Unavailable);
        }
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::StoreError> {
        self.inner.commit(batch)
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<pubky_dispatch_client::store::AcquireOutcome, pubky_dispatch_client::StoreError>
    {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::StoreError>
    {
        self.inner.commit_if(ns, owner, batch)
    }
}

#[tokio::test]
async fn test_own_record_endpoint_change_notice_read_failure_still_fails_the_receive() {
    // A store that can't read the telling's key is a store failure, not a value that doesn't
    // read: the receive ends on it, the change stays held, and nothing is written over.
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    save_withdrawal_unsigned(&w, &mut shop).await;
    let app_id = shop.app_id();
    drop(shop);
    let reads = Arc::new(FailingNoticeReads {
        inner: kept,
        failing: std::sync::atomic::AtomicBool::new(true),
    });
    let mut shop = Paykit::load(
        w.env(&w.bob, Arc::clone(&reads) as Arc<dyn StateStore>),
        publishing(),
        app_id,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    let error = shop.receive(None).await.unwrap_err();
    assert!(
        matches!(
            error,
            paykit_sdk::PaykitError::Client(AppError::Store(
                pubky_dispatch_client::StoreError::Unavailable
            ))
        ),
        "{error:?}"
    );
    assert!(told(&shop).await.is_none());
    assert!(still_held(&mut shop).await);
    // Once the store reads again, the next receive tells it.
    reads
        .failing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    shop.receive(None).await.unwrap();
    assert_eq!(
        ids(&told(&shop).await.unwrap().endpoints_withdrawn),
        vec![a().as_str().to_owned()]
    );
    assert!(!still_held(&mut shop).await);
}

/// Bob's shop reloaded, with what it sends, after it took a certificate renewed to read
/// `paykit_pay`'s records too, whose scope keys no bundle brings, so its listing waits for
/// them. Returns the shop, its app ID and the renewed certificate.
async fn reloaded_while_a_listing_waits_for_a_key(
    w: &World,
) -> (
    Paykit,
    Arc<Recorded>,
    [u8; 16],
    pubky_dispatch_core::records::AppCert,
) {
    let kept = store();
    let mut shop = shop_on(w, false, Arc::clone(&kept)).await;
    shop.receive(None).await.unwrap();
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    let app_id = shop.app_id();
    let old = shop.app().cert().clone();
    let wider = crate::certificate::renew_for(
        w,
        &w.bob,
        "shop",
        app_id,
        &AppScopes::new().request().pay().build().unwrap(),
        1_000,
    );
    shop.receive(None).await.unwrap();
    crate::certificate::list_for(&w.bob, app_id, &old, &wider);
    shop.receive(None).await.unwrap();
    let summary = shop.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    assert_eq!(shop.app().cert().hash(), wider.hash());
    drop(shop);
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let shop = load_recorded(w, kept, app_id, publishing(), &recorded).await;
    (shop, recorded, app_id, wider)
}

#[tokio::test]
async fn test_own_record_edit_after_a_reload_waits_while_a_listing_waits_for_a_key() {
    // Reloaded while its listing waits for scope keys, the first edit's read reads no feed,
    // and neither stops nor says there is more: the edit is refused for now and signs
    // nothing. Once the keys come, the same edit goes (Dispatch spec 4.2, 8.2; Paykit
    // spec 4).
    let w = World::new();
    let (mut shop, recorded, app_id, wider) = reloaded_while_a_listing_waits_for_a_key(&w).await;
    let error = shop
        .set_public_endpoint(a(), payload("lno1new"))
        .await
        .unwrap_err();
    receive_first(&error);
    assert!(!recorded.sent("lno1new"));
    assert_eq!(
        shop.own_public_endpoints().unwrap().get(&a()),
        Some(&payload("lno1tips"))
    );
    crate::certificate::store_bundle_for(&w.bob, app_id, &wider);
    let mut listed = false;
    for _ in 0..3 {
        if !shop.receive(None).await.unwrap().scope_keys_awaited {
            listed = true;
            break;
        }
    }
    assert!(listed, "the keys come");
    shop.set_public_endpoint(a(), payload("lno1new"))
        .await
        .unwrap();
    assert!(recorded.sent("lno1new"));
}

#[tokio::test]
async fn test_own_record_receive_after_a_reload_runs_the_upkeep_while_a_listing_waits_for_a_key() {
    // The listing that waits for scope keys keeps the read before the first edit owed, and
    // the edit is refused for now. The host's receive doesn't wait on that read: its upkeep
    // signs and publishes the identifiers the payment method now pays, as before any load
    // (Paykit spec 4).
    let w = World::new();
    let (mut shop, _, _, _) = reloaded_while_a_listing_waits_for_a_key(&w).await;
    let identifiers = upkeep_due(&w);
    let summary = shop.receive(None).await.unwrap();
    assert!(summary.scope_keys_awaited, "{summary:?}");
    let published = PaykitMember::read(&super::on_homeserver(&w, &shop).unwrap()).unwrap();
    assert_eq!(published.endpoint_identifiers, identifiers);
    receive_first(
        &shop
            .set_public_endpoint(a(), payload("lno1new"))
            .await
            .unwrap_err(),
    );
}

#[tokio::test]
async fn test_own_record_edit_after_a_reload_of_a_removed_app_is_refused_as_removed() {
    // The shop is removed from bob's identity while it is closed. Reloaded, the host's
    // receive tells the removal, and so does the first edit, never a wait the host would
    // retry (Dispatch spec 12.2, 12.3).
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    shop.receive(None).await.unwrap();
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    let app_id = shop.app_id();
    drop(shop);
    let now = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
    w.bob
        .next_doc(|body| {
            body.apps.retain(|listed| listed.app_id != app_id);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id,
                distrust_from: now,
            });
        })
        .unwrap();
    let recorded = Recorded::over(Arc::clone(&w.router) as Arc<dyn Transport>);
    let mut shop = load_recorded(&w, kept, app_id, publishing(), &recorded).await;
    let told = shop.receive(None).await.unwrap_err();
    let removed = Some(&paykit_sdk::Refusal::AppRemoved);
    assert_eq!(told.refusal(), removed, "{told:?}");
    for _ in 0..2 {
        let error = shop
            .set_public_endpoint(a(), payload("lno1new"))
            .await
            .unwrap_err();
        assert_eq!(error.refusal(), removed, "{error:?}");
    }
    assert!(!recorded.sent("lno1new"));
}

#[tokio::test]
async fn test_saved_edits_setter_refused_before_save_leaves_no_unpublished_notice() {
    // When a setter is refused before the client saves, here on a removed app, no ask is kept,
    // so a reload does not raise a spurious `PublicEndpointChangeNotPublished` notice (Paykit
    // spec 4, "Changes saved and not yet signed").
    let w = World::new();
    let kept = store();
    let mut shop = shop_on(&w, false, Arc::clone(&kept)).await;
    shop.receive(None).await.unwrap();
    shop.set_public_endpoint(a(), payload("lno1tips"))
        .await
        .unwrap();
    let app_id = shop.app_id();
    let now = pubky_dispatch_client::clock::Clock::now_ms(&*w.clock);
    w.bob
        .next_doc(|body| {
            body.apps.retain(|listed| listed.app_id != app_id);
            body.removed.push(pubky_dispatch_core::records::RemovedApp {
                app_id,
                distrust_from: now,
            });
        })
        .unwrap();
    let told = shop.receive(None).await.unwrap_err();
    let removed = Some(&paykit_sdk::Refusal::AppRemoved);
    assert_eq!(told.refusal(), removed, "{told:?}");
    let err = shop
        .set_public_endpoint(a(), payload("lno1refused"))
        .await
        .unwrap_err();
    assert_eq!(err.refusal(), removed, "{err:?}");
    drop(shop);
    let reloaded = w
        .load_with(&w.bob, kept, app_id, Arc::clone(&w.clock), publishing())
        .await;
    let notices = reloaded.notices().await.unwrap();
    assert!(
        !notices
            .iter()
            .any(|notice| notice.kind == NoticeKind::PublicEndpointChangeNotPublished),
        "refused pre-save edit must not raise an unpublished-change notice: {notices:?}"
    );
}
