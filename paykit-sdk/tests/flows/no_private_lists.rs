//! A payer who would wait for a Private Payment List of a payee none of whose apps sends any is
//! told so (Paykit spec 3.3, 8.4, "No usable list"), once a send brought the certificates of the
//! payee's apps. The wallet's sends run apart from its calls, as in an app.

use std::sync::Arc;

use paykit_lib::Label;
use paykit_sdk::{AppScopes, PayOptions, PayOutcome, Paykit, Refusal, UnrequestedPayment};
use pubky_dispatch_client::app::DOC_CACHE_MS;
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::records::{IdentityBody, ListedApp, IDENTITY_PATH};

use crate::blocked::renew_with_keys;
use crate::common::{btc, list_version, store, World, BOB_ORIGIN, HOUR_MS};
use crate::destinations::{list_from, list_requests_sent};
use crate::divergent::set_divergent;
use crate::final_check::shop_removed;
use crate::local_state::{lists_of, put, shop_list_at};
use crate::publishing::offered;
use crate::sends::asked;

const LIST_REQUEST: &str = "paykit.private_payment_list_request";

fn to_bob(w: &World) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc("1"))
}

fn to_app(w: &World, app: [u8; 16]) -> UnrequestedPayment {
    to_bob(w).with_options(PayOptions::default().with_list_app(app))
}

async fn refused(buyer: &mut Paykit, payment: UnrequestedPayment) -> Refusal {
    let refused = buyer.pay_without_request(payment).await.outcome;
    refused.unwrap_err().refusal().cloned().unwrap()
}

/// The payment waits for a list, and its answer waited for none of bob's servers.
async fn waits_at_once(w: &World, buyer: &mut Paykit, payment: UnrequestedPayment) {
    let (from, bob) = (w.router.log().len(), w.bob_id());
    let reads = w.homeserver.identity_reads(&bob);
    let refusal = refused(buyer, payment).await;
    let waits = matches!(refusal, Refusal::WaitingForList { .. });
    assert!(waits, "{refusal:?}");
    assert_eq!(asked(w, from, BOB_ORIGIN), 0);
    assert_eq!(w.homeserver.identity_reads(&bob), reads);
}

/// Alice's wallet, which never met bob, and his labelled selling app, which invites her: his
/// Dispatch shows its directory to those it admits.
async fn buyer_and_seller(w: &World) -> (Paykit, Paykit) {
    let mut buyer = w.wallet("wallet").await;
    buyer.send_apart(true);
    let mut seller = w.labelled_shop("seller", "shop1").await;
    seller.app_mut().invite(&w.alice_id()).await.unwrap();
    (buyer, seller)
}

/// A first payment waits for a list, and the send of its request brings the certificates of
/// bob's apps.
async fn meet(w: &World, buyer: &mut Paykit) {
    waits_at_once(w, buyer, to_bob(w)).await;
    buyer.send_now().await.unwrap();
}

/// How many list requests wait for an app of bob's that takes them.
async fn list_requests_queued(buyer: &Paykit) -> usize {
    let queued = buyer.app().queued_messages("paykit").await.unwrap();
    let requests = queued.iter().filter(|queued| queued.kind == LIST_REQUEST);
    requests.count()
}

/// The first payment to somebody the wallet never met can't tell yet. The next one and its
/// preview do, and leave the one request where it is.
#[tokio::test]
async fn test_no_private_lists_of_a_payee_never_met_is_told_from_the_second_payment() {
    let w = World::new();
    let (mut buyer, _seller) = buyer_and_seller(&w).await;
    meet(&w, &mut buyer).await;
    let refusal = refused(&mut buyer, to_bob(&w)).await;
    assert_eq!(refusal, Refusal::NoPrivateLists);
    let preview = buyer.contact_destination_preview(&to_bob(&w)).await;
    let preview = preview.unwrap_err();
    assert_eq!(preview.refusal(), Some(&Refusal::NoPrivateLists));
    assert_eq!(list_requests_queued(&buyer).await, 1);
    assert!(list_requests_sent(&w, &buyer).await.is_empty());
    assert!(buyer.payments().await.unwrap().is_empty());
}

/// Adding a contact already reads their directory.
#[tokio::test]
async fn test_no_private_lists_of_an_added_contact_is_told_at_the_first_payment() {
    let w = World::new();
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let mut buyer = w.join(&w.alice, "wallet", scopes).await;
    buyer.send_apart(true);
    let mut seller = w.labelled_shop("seller", "shop1").await;
    seller.app_mut().invite(&w.alice_id()).await.unwrap();
    buyer.keep_peer(&w.bob_id()).await.unwrap();
    buyer.send_now().await.unwrap();
    let refusal = refused(&mut buyer, to_bob(&w)).await;
    assert_eq!(refusal, Refusal::NoPrivateLists);
    assert_eq!(list_requests_queued(&buyer).await, 0);
}

/// Bob adds a wallet after alice was told that he sends no lists: the request that stayed queued
/// goes to it with her app's next flush, and she pays by the list that comes.
#[tokio::test]
async fn test_no_private_lists_ends_with_the_list_of_a_wallet_added_later() {
    let w = World::new();
    let (mut buyer, _seller) = buyer_and_seller(&w).await;
    meet(&w, &mut buyer).await;
    let refusal = refused(&mut buyer, to_bob(&w)).await;
    assert_eq!(refusal, Refusal::NoPrivateLists);
    let mut shop = w.shop().await;
    w.clock.advance_ms(DOC_CACHE_MS);
    buyer.flush().await.unwrap();
    buyer.send_now().await.unwrap();
    assert_eq!(list_requests_sent(&w, &buyer).await, [(None, None)]);
    assert_eq!(list_requests_queued(&buyer).await, 0);
    waits_at_once(&w, &mut buyer, to_bob(&w)).await;
    let read = shop.receive(None).await.unwrap();
    assert_eq!(read.applied.len(), 1);
    let list = shop.publish_list_to(w.alice_id(), offered("lno1added"));
    list.await.unwrap();
    buyer.receive(None).await.unwrap();
    let paid = buyer.pay_without_request(to_bob(&w)).await.outcome;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
}

/// The app a payment names decides alone, beside one that sends lists.
#[tokio::test]
async fn test_no_private_lists_of_the_app_named_is_told() {
    let w = World::new();
    let (mut buyer, seller) = buyer_and_seller(&w).await;
    let shop = w.shop().await;
    meet(&w, &mut buyer).await;
    let unlisted = [7; 16];
    for app in [seller.app_id(), unlisted] {
        let refusal = refused(&mut buyer, to_app(&w, app)).await;
        assert_eq!(refusal, Refusal::NoPrivateLists);
    }
    assert_eq!(list_requests_queued(&buyer).await, 0);
    waits_at_once(&w, &mut buyer, to_app(&w, shop.app_id())).await;
}

/// The wallet's old copy still lists the app that sent lists: the payment asks it for one, and
/// the send brings the newer copy.
#[tokio::test]
async fn test_no_private_lists_once_the_app_that_sent_them_is_removed() {
    let w = World::new();
    let (mut buyer, _seller) = buyer_and_seller(&w).await;
    let shop = w.shop().await;
    meet(&w, &mut buyer).await;
    w.clock.advance_ms(25 * HOUR_MS);
    w.bob.next_doc(shop_removed(&w)).unwrap();
    waits_at_once(&w, &mut buyer, to_bob(&w)).await;
    buyer.send_now().await.unwrap();
    let refusal = refused(&mut buyer, to_bob(&w)).await;
    assert_eq!(refusal, Refusal::NoPrivateLists);
    // The one removed is refused as removed, when a payment names it.
    let refusal = refused(&mut buyer, to_app(&w, shop.app_id())).await;
    assert!(matches!(refusal, Refusal::Destination(_)), "{refusal:?}");
}

/// The list of one app is paused until the user confirms it, and a newer one is held over another
/// app's. Neither app sends lists any more: the payment still names what the user can confirm,
/// and asks for none.
#[tokio::test]
async fn test_no_private_lists_leaves_a_paused_list_to_the_user() {
    let w = World::new();
    let base = store();
    let mut buyer = w.wallet_on("wallet", Arc::clone(&base)).await;
    let mut apps = Vec::new();
    for name in ["shop", "seller"] {
        let scopes = AppScopes::new().request().build().unwrap();
        let mut app = w.join(&w.bob, name, scopes).await;
        app.app_mut().invite(&w.alice_id()).await.unwrap();
        let (to, id) = (buyer.app_id(), "btc-lightning-bolt12");
        list_from(&w, name, to, list_version(1, 1), id, name);
        apps.push(app);
    }
    buyer.receive(None).await.unwrap();
    buyer.send_apart(true);
    let [shop, seller] = [0, 1].map(|at| {
        let target = lists_of(&w, &apps[at].app_id());
        buyer.app().record_key(&target).unwrap()
    });
    let newer = shop_list_at(&w, list_version(1, 2));
    put(&mut buyer, &format!("lh/{}", b64(&shop)), &newer).await;
    set_divergent(&base, &buyer, &seller, true);
    for (app, name) in apps.iter_mut().zip(["shop", "seller"]) {
        let label = Label::parse("shop1").unwrap();
        let scopes = AppScopes::new().request_label(&label).build().unwrap();
        renew_with_keys(&w, &w.bob, name, app, scopes, 1_000).await;
    }
    // The first payment queues a request, whose send brings the certificates.
    for _ in 0..2 {
        let refusal = refused(&mut buyer, to_bob(&w)).await;
        let Refusal::Divergent { records } = &refusal else {
            panic!("{refusal:?}");
        };
        let named: Vec<_> = records.iter().map(|divergent| divergent.record).collect();
        assert_eq!(named, [seller]);
        assert_eq!(list_requests_queued(&buyer).await, 1);
        buyer.send_now().await.unwrap();
    }
    assert!(list_requests_sent(&w, &buyer).await.is_empty());
}

/// The list of an app that sells under a label since expired by the service's time alone: the user
/// is told that the device clock is behind, also once it is known that no newer list comes.
#[tokio::test]
async fn test_no_private_lists_keeps_the_warning_of_a_device_clock_behind() {
    let w = World::new();
    let base = store();
    let mut buyer = w.wallet_on("wallet", Arc::clone(&base)).await;
    let app_id = buyer.app_id();
    let mut shop = w.shop().await;
    let lists = [app_id];
    w.list_to_alice(&mut shop, &lists, list_version(1, 1)).await;
    let sent = w.clock.now_ms();
    buyer.receive(None).await.unwrap();
    drop(buyer);
    let label = Label::parse("shop1").unwrap();
    let scopes = AppScopes::new().request_label(&label).build().unwrap();
    renew_with_keys(&w, &w.bob, "shop", &mut shop, scopes, 1_000).await;
    let expires = sent + 30 * 24 * HOUR_MS;
    w.clock.set_ms(expires);
    let behind = Arc::new(TestClock::new(expires - 10_000));
    let mut buyer = w.load_on_clock(&w.alice, base, app_id, behind).await;
    buyer.send_apart(true);
    buyer.receive(None).await.unwrap();
    // The send of the first payment's request brings the certificates.
    for _ in 0..2 {
        let refusal = refused(&mut buyer, to_bob(&w)).await;
        let warned = Refusal::WaitingForList {
            device_clock_behind: true,
        };
        assert_eq!(refusal, warned);
        buyer.send_now().await.unwrap();
    }
    let named = buyer.app().peer_certificates(&w.bob_id()).await.unwrap();
    let scopes: Vec<_> = named.iter().map(|cert| cert.scopes().to_vec()).collect();
    assert!(!scopes.is_empty());
    assert!(scopes
        .concat()
        .iter()
        .all(|scope| scope != "paykit_request"));
}

/// Beside an app that sends lists the payee is asked for one as before, and by the certificates
/// held, however old, nothing is asked of his servers before the payment answers.
#[tokio::test]
async fn test_no_private_lists_is_not_told_beside_an_app_that_sends_them() {
    let w = World::new();
    let (mut buyer, _seller) = buyer_and_seller(&w).await;
    let _shop = w.shop().await;
    meet(&w, &mut buyer).await;
    assert_eq!(list_requests_sent(&w, &buyer).await, [(None, None)]);
    waits_at_once(&w, &mut buyer, to_bob(&w)).await;
    w.clock.advance_ms(25 * HOUR_MS);
    waits_at_once(&w, &mut buyer, to_bob(&w)).await;
    buyer.send_now().await.unwrap();
    assert_eq!(list_requests_sent(&w, &buyer).await.len(), 2);
}

/// By the certificates held no app of bob's sends lists, but his servers don't confirm it now:
/// the payment goes on as if a list may come, and the user is asked nothing.
#[tokio::test]
async fn test_no_private_lists_is_not_told_while_it_is_not_confirmed() {
    for missing in ["identity", "confirmation", "app", "certificate"] {
        let w = World::new();
        let (mut buyer, seller) = buyer_and_seller(&w).await;
        meet(&w, &mut buyer).await;
        w.clock.advance_ms(DOC_CACHE_MS);
        match missing {
            "identity" => {
                w.homeserver.remove(w.bob_id(), IDENTITY_PATH);
                w.router.remove(BOB_ORIGIN);
            }
            "confirmation" => w.bob.dispatch().fail_next(Fault::Unreachable {
                path: "/identity".into(),
                after: 0,
            }),
            // An app whose certificate isn't held.
            "app" => {
                let app = ListedApp {
                    app_id: [7; 16],
                    cert: [8; 32],
                };
                w.bob.next_doc(|body| body.apps.push(app)).unwrap();
            }
            // Another certificate than the one held.
            _ => {
                let change = |app: &mut ListedApp| {
                    if app.app_id == seller.app_id() {
                        app.cert = [9; 32];
                    }
                };
                let apps = |body: &mut IdentityBody| body.apps.iter_mut().for_each(change);
                w.bob.next_doc(apps).unwrap();
            }
        }
        let refusal = refused(&mut buyer, to_bob(&w)).await;
        let waits = matches!(refusal, Refusal::WaitingForList { .. });
        assert!(waits, "{missing}: {refusal:?}");
        if missing == "confirmation" {
            // Bob's Dispatch answers again. A look-up counts for 10 minutes, also one that failed.
            w.clock.advance_ms(DOC_CACHE_MS);
            let refusal = refused(&mut buyer, to_bob(&w)).await;
            assert_eq!(refusal, Refusal::NoPrivateLists);
        }
    }
}

/// Bob's Dispatch doesn't admit alice, so it shows her no directory: every payment waits, and asks
/// his servers nothing.
#[tokio::test]
async fn test_no_private_lists_is_not_told_without_certificates() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    buyer.send_apart(true);
    let _seller = w.labelled_shop("seller", "shop1").await;
    meet(&w, &mut buyer).await;
    waits_at_once(&w, &mut buyer, to_bob(&w)).await;
}
