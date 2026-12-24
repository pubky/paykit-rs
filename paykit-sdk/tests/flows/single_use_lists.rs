//! A payee shares an endpoint that can be paid only once, such as an address reserved for one
//! contact: it is offered in one signed version of one contact's list (Paykit spec 8.4,
//! "Reusable and single-use endpoints").

use crate::common::{endpoint, receive_and_send, FailNextKeep, World, HOUR_MS};
use crate::publishing::{
    ask_shop, give_up_withdrawal, list_notices, lists_signed_to, offered, pays, published,
    request_list, reusable, send_list_request, target, two_recipients, unknown_list, unknown_shown,
    version, Endpoints, HALF_LIFETIME_MS, RENEWALS_PER_RECEIVE,
};
use paykit_lib::bodies::{ListEndpoint, PrivatePaymentList, PRIVATE_LIST_MAX_AGE_MS};
use paykit_sdk::{AppScopes, Paykit, PaykitConfig, Refusal, UserConfirmed};
use pubky_dispatch_client::testing::Fault;
use std::sync::Arc;

pub(crate) fn single_use(payload: &str) -> ListEndpoint {
    ListEndpoint {
        single_use: true,
        ..reusable(payload)
    }
}

/// A list whose one endpoint can be paid once.
pub(crate) fn reserved(payload: &str) -> Endpoints {
    [(endpoint("btc-lightning-bolt12"), single_use(payload))]
        .into_iter()
        .collect()
}

/// The list of [`reserved`], beside an endpoint that can be paid again.
pub(crate) fn reserved_with_shared(payload: &str) -> Endpoints {
    let mut list = reserved(payload);
    list.insert(endpoint("btc-onchain"), reusable("bc1shared"));
    list
}

/// The payloads of each list `shop` signed to `to`, by version.
async fn payloads_signed_to(shop: &Paykit, to: &[u8; 32]) -> Vec<Vec<String>> {
    let lists = lists_signed_to(shop, to).await;
    lists.into_iter().map(|(_, payloads, _)| payloads).collect()
}

fn one(payload: &str) -> Vec<String> {
    vec![payload.to_owned()]
}

/// The identifier the refusal of a set offering a payload again names.
fn reused(result: paykit_sdk::Result<()>) -> String {
    let error = result.unwrap_err();
    match error.refusal() {
        Some(Refusal::EndpointReused { identifier }) => {
            let text = error.to_string();
            assert!(text.contains(identifier.as_str()), "{text}");
            assert!(!text.contains("lno1"), "the text quotes a payload: {text}");
            identifier.as_str().to_owned()
        }
        other => panic!("expected a reused endpoint: {other:?}"),
    }
}

#[tokio::test]
async fn test_single_use_list_is_paid_once_until_the_host_sets_another() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1first"))
        .await
        .unwrap();
    // The signed list says that its endpoint is single-use (Paykit wire 4.13).
    let sent = shop.app().sent_to(&payer, 0, u64::MAX).await.unwrap();
    let signed = pubky_dispatch_core::message::Message::parse(
        sent.last().unwrap().plaintext.json(),
        paykit_lib::kinds::OPAQUE_MEMBERS,
    )
    .unwrap();
    let list = PrivatePaymentList::from_body(&signed.body).unwrap();
    assert!(list.payment_endpoints.values().all(|e| e.single_use));

    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    // The payment used the list up. The payer asks for a newer one, and gets none that
    // offers the paid endpoint again.
    assert!(!pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    assert_eq!(payloads_signed_to(&shop, &payer).await, [one("lno1first")]);
    buyer.receive(None).await.unwrap();
    assert!(!pays(&w, &mut buyer).await);

    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    assert_eq!(
        payloads_signed_to(&shop, &payer).await,
        [one("lno1first"), one("lno1second")]
    );
}

#[tokio::test]
async fn test_single_use_marks_go_with_the_list_they_belong_to() {
    // Each payment marks its list used in the payer's record. The write that installs the
    // next list carries over none of the marks, so the record doesn't grow with the payments,
    // and another own app, which saw them, takes that write (Paykit wire 5.4).
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let mut phone = w.wallet("phone").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    for payment in 0..4 {
        shop.publish_list_to(payer, reserved(&format!("lno1next{payment}")))
            .await
            .unwrap();
        buyer.receive(None).await.unwrap();
        phone.receive(None).await.unwrap();
        for app in [&buyer, &phone] {
            assert_eq!(marks_held(&w, app, &shop).await, 0, "{payment}");
        }
        assert!(pays(&w, &mut buyer).await);
        phone.receive(None).await.unwrap();
        for app in [&buyer, &phone] {
            assert_eq!(marks_held(&w, app, &shop).await, 1, "{payment}");
        }
        // The other app can't pay the list again.
        assert!(!pays(&w, &mut phone).await);
    }
}

/// The single-use marks in the record of `shop`'s list, as `app` holds it.
async fn marks_held(w: &World, app: &Paykit, shop: &Paykit) -> usize {
    let key = crate::divergent::list_record(w, app, shop);
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    paykit_lib::records::PaymentListRecord::read(held.content.value().unwrap(), &app.identity())
        .unwrap()
        .used
        .len()
}

#[tokio::test]
async fn test_single_use_list_is_not_signed_again_for_a_request_its_expiry_or_a_reload() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let payer = wallet.identity();
    let storage = crate::common::store();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    let publisher = shop.app_id();
    // One single-use endpoint in the set is enough.
    shop.publish_list_to(payer, reserved_with_shared("lno1first"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let signed = [vec!["lno1first".to_owned(), "bc1shared".to_owned()]];
    // A request naming the version as used, and one naming none.
    for held in [Some(version(1)), None] {
        request_list(&mut wallet, &mut shop, publisher, held).await;
        assert_eq!(payloads_signed_to(&shop, &payer).await, signed, "{held:?}");
    }
    drop(shop);
    let mut shop = Paykit::load(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        publisher,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    // Neither half of its lifetime nor its expiry, with the request still unanswered.
    for elapsed in [
        PRIVATE_LIST_MAX_AGE_MS / 2 + HOUR_MS,
        PRIVATE_LIST_MAX_AGE_MS,
    ] {
        w.clock.advance_ms(elapsed);
        shop.receive(None).await.unwrap();
        shop.publish_list_to(payer, reserved_with_shared("lno1first"))
            .await
            .unwrap();
        assert_eq!(payloads_signed_to(&shop, &payer).await, signed);
    }
    wallet.receive(None).await.unwrap();
    // A receive alone, as a flush would drop the client's copy of a list this old.
    let id = send_list_request(&mut wallet, &shop, publisher, Some(version(1))).await;
    assert!(shop.receive(None).await.unwrap().applied.contains(&id));
    assert_eq!(payloads_signed_to(&shop, &payer).await, signed);
    // Another set goes at once, though the counterparty asked before.
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    let [first] = signed;
    assert_eq!(
        payloads_signed_to(&shop, &payer).await,
        [first, one("lno1second")]
    );
}

/// What stops the publication of a list between its signing and the client's answer.
#[derive(Clone, Copy, Debug)]
enum Interrupted {
    /// The store fails before the client keeps the batch: the signed list is lost.
    BeforeKept,
    /// The client keeps the batch, and the store's answer is lost.
    Kept,
    /// The service applies the batch, and its answer is lost.
    Applied,
}

/// A publication interrupted, then the app restarted: the counterparty still gets its one
/// version, and nobody gets the endpoint again (Paykit spec 8.4.1, "Single-use payloads").
async fn interrupted(at: Interrupted) {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let disk = Arc::new(FailNextKeep::default());
    let storage = disk.clone() as Arc<dyn pubky_dispatch_client::store::StateStore>;
    let scopes = AppScopes::new().request().build().unwrap();
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            scopes,
            PaykitConfig::default(),
            storage.clone(),
        )
        .await;
    shop.app_mut().invite(&payer).await.unwrap();
    let publisher = shop.app_id();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    match at {
        Interrupted::BeforeKept => disk.fail_before_keep(),
        Interrupted::Kept => disk.lose_keep_answer(),
        Interrupted::Applied => w.bob.dispatch().fail_next(Fault::LoseAnswer {
            path: "/ops".into(),
        }),
    }
    let failed = shop.publish_list_to(payer, reserved("lno1first")).await;
    assert!(failed.is_err(), "{at:?}");
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, storage, publisher, w.clock.clone())
        .await;
    // While the first publication may still go, its endpoint is taken.
    let refused = shop
        .publish_list_to(w.carol_id(), reserved("lno1first"))
        .await;
    assert_eq!(reused(refused), "btc-lightning-bolt12", "{at:?}");
    let refused = shop
        .publish_list_to(payer, reserved_with_shared("lno1first"))
        .await;
    assert_eq!(reused(refused), "btc-lightning-bolt12", "{at:?}");
    // The same set again waits for that publication, or makes it when none is left.
    let again = shop.publish_list_to(payer, reserved("lno1first")).await;
    assert_eq!(
        again.is_ok(),
        matches!(at, Interrupted::BeforeKept),
        "{at:?}"
    );
    ask_shop(&w, &shop, None);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        shop.publish_list_to(payer, reserved("lno1first"))
            .await
            .unwrap();
    }
    assert_eq!(
        payloads_signed_to(&shop, &payer).await,
        [one("lno1first")],
        "{at:?}"
    );
    assert_eq!(w.record_writes(&w.bob, &key), 1, "{at:?}");
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await, "{at:?}");
    assert!(!pays(&w, &mut buyer).await, "{at:?}");
}

#[tokio::test]
async fn test_single_use_list_goes_in_one_version_after_a_crash_or_a_lost_answer() {
    for at in [
        Interrupted::BeforeKept,
        Interrupted::Kept,
        Interrupted::Applied,
    ] {
        interrupted(at).await;
    }
}

#[tokio::test]
async fn test_single_use_list_is_withdrawn_and_an_undelivered_withdrawal_goes_again() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    give_up_withdrawal(&mut shop, payer).await;
    receive_and_send(&mut shop).await;
    // The first withdrawal never arrived, so an hour later another goes: only the endpoints
    // are signed once.
    w.clock.advance_ms(HOUR_MS);
    receive_and_send(&mut shop).await;
    assert_eq!(
        lists_signed_to(&shop, &payer).await.last(),
        Some(&(version(3), Vec::new(), true))
    );
    buyer.receive(None).await.unwrap();
    assert!(!pays(&w, &mut buyer).await);
    // Chosen again, with a new payload.
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_single_use_list_past_half_its_lifetime_sends_nothing_by_itself() {
    let w = World::new();
    let mut shop = w.shop().await;
    // As many single-use lists as one receive renews, all older than one reusable list.
    let mut counters = Vec::new();
    for n in 0..=RENEWALS_PER_RECEIVE {
        let name = format!("contact{n}");
        let signer = w.signer(&name, &format!("https://{name}.example"));
        let to = signer.identity().public();
        let scopes = AppScopes::new().pay().build().unwrap();
        let mut contact = w.join(&signer, "wallet", scopes).await;
        contact.app_mut().invite(&w.bob_id()).await.unwrap();
        shop.app_mut().invite(&to).await.unwrap();
        w.clock.advance_ms(1);
        let payload = format!("lno1{name}");
        let list = if n < RENEWALS_PER_RECEIVE {
            reserved(&payload)
        } else {
            offered(&payload)
        };
        shop.publish_list_to(to, list).await.unwrap();
        counters.push(shop.app().record_key(&target(&shop, &to, 1)).unwrap());
    }
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    // Only the reusable list is renewed, at the first receive: the others take no place
    // among its renewals (Paykit wire 4.13, Renewal).
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        for (n, key) in counters.iter().enumerate() {
            let versions = 1 + usize::from(n == RENEWALS_PER_RECEIVE);
            assert_eq!(w.record_writes(&w.bob, key), versions, "contact {n}");
        }
    }
}

#[tokio::test]
async fn test_single_use_list_goes_again_as_signed_to_a_payer_naming_an_older_version() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let payer = wallet.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    for offer in ["lno1first", "lno1second"] {
        shop.publish_list_to(payer, reserved(offer)).await.unwrap();
    }
    let mut expected = published(&shop, &wallet).await;
    assert_eq!(expected.len(), 2);
    w.clock.advance_ms(2 * HOUR_MS);
    let publisher = shop.app_id();
    request_list(&mut wallet, &mut shop, publisher, Some(version(1))).await;
    // The same version, message and bytes: nothing newly signed.
    expected[1].repeats += 1;
    assert_eq!(published(&shop, &wallet).await, expected);
}

#[tokio::test]
async fn test_single_use_list_goes_again_although_another_request_needs_a_newer_one() {
    for unanswerable in [None, Some(version(2))] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let payer = wallet.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        for offer in ["lno1first", "lno1second"] {
            shop.publish_list_to(payer, reserved(offer)).await.unwrap();
        }
        let mut expected = published(&shop, &wallet).await;
        w.clock.advance_ms(2 * HOUR_MS);
        shop.receive(None).await.unwrap();
        let requests = w.router.log().len();
        shop.receive(None).await.unwrap();
        let idle = w.router.log().len() - requests;
        // Only another set from the host answers this request: until then it costs a receive
        // nothing.
        let publisher = shop.app_id();
        request_list(&mut wallet, &mut shop, publisher, unanswerable).await;
        let requests = w.router.log().len();
        shop.receive(None).await.unwrap();
        assert_eq!(w.router.log().len() - requests, idle, "{unanswerable:?}");
        assert_eq!(published(&shop, &wallet).await, expected);
        // Another of the payer's apps still holds the first list.
        request_list(&mut wallet, &mut shop, publisher, Some(version(1))).await;
        expected[1].repeats += 1;
        assert_eq!(
            published(&shop, &wallet).await,
            expected,
            "{unanswerable:?}"
        );
    }
}

#[tokio::test]
async fn test_single_use_list_of_unknown_delivery_asks_nothing_and_is_not_sent_again() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, reserved("lno1first"))
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    assert!(list_notices(&shop).await.is_empty());
    // Nothing goes in its place on its own, whatever the host calls or the payer asks
    // (Paykit spec 8.4, "Publishing").
    shop.publish_list_to(payer, reserved("lno1first"))
        .await
        .unwrap();
    ask_shop(&w, &shop, None);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 1);
    // A new set goes with no confirmation.
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    assert_eq!(w.record_writes(&w.bob, &key), 2);
    assert_eq!(payloads_signed_to(&shop, &payer).await, [one("lno1second")]);
}

#[tokio::test]
async fn test_single_use_list_is_not_sent_again_by_an_earlier_lists_confirmation() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, offered("lno1offer"))
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    let shown = unknown_shown(
        shop.publish_list_to(payer, offered("lno1offer"))
            .await
            .unwrap_err(),
    );
    let (_, key) = unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, reserved("lno1first"))
            .await
            .unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    shop.send_list_again(&shown, UserConfirmed::new())
        .await
        .unwrap();
    assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
    assert_eq!(w.record_writes(&w.bob, &key), 2);
}

#[tokio::test]
async fn test_single_use_list_is_withdrawn_not_signed_again_after_a_restore_from_an_older_backup() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1before"))
        .await
        .unwrap();
    let backup = shop.backup().await.unwrap();
    // The backup knows nothing of the list the payer holds.
    shop.publish_list_to(payer, reserved("lno1later"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, crate::common::store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    receive_and_send(&mut restored).await;
    ask_shop(&w, &restored, Some(version(2)));
    receive_and_send(&mut restored).await;
    // Neither set comes back: the payer gets an empty list until the host sets a new one.
    assert_eq!(
        lists_signed_to(&restored, &payer).await,
        [(version(3), Vec::new(), true)]
    );
    buyer.receive(None).await.unwrap();
    assert!(!pays(&w, &mut buyer).await);
    restored
        .publish_list_to(payer, reserved("lno1after"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    // The restored shop's set is single-use too: one payment uses it up.
    assert!(!pays(&w, &mut buyer).await);
    receive_and_send(&mut restored).await;
    buyer.receive(None).await.unwrap();
    assert!(!pays(&w, &mut buyer).await);
    assert_eq!(
        payloads_signed_to(&restored, &payer).await,
        [Vec::new(), one("lno1after")]
    );
}

#[tokio::test]
async fn test_single_use_list_the_client_dropped_is_owed_no_repeat() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let payer = wallet.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    for offer in ["lno1first", "lno1second"] {
        shop.publish_list_to(payer, reserved(offer)).await.unwrap();
    }
    w.clock.advance_ms(2 * HOUR_MS);
    let publisher = shop.app_id();
    request_list(&mut wallet, &mut shop, publisher, Some(version(1))).await;
    assert_eq!(published(&shop, &wallet).await[1].repeats, 1);
    // Past 30 days the client has no copy left to send again.
    w.clock.advance_ms(PRIVATE_LIST_MAX_AGE_MS + 24 * HOUR_MS);
    shop.flush().await.unwrap();
    assert!(published(&shop, &wallet).await.is_empty());
    shop.receive(None).await.unwrap();
    // From then on a receive doesn't read the counter for that repeat.
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    let key = pubky_dispatch_core::enc::b64(&key);
    let before = w.router.log().len();
    shop.receive(None).await.unwrap();
    let read = w.router.log()[before..]
        .iter()
        .any(|sent| sent.contains(&key));
    assert!(!read);
}

#[tokio::test]
async fn test_single_use_list_of_unknown_delivery_asks_nothing_while_its_replacement_waits() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    unknown_list(&w, &mut shop, payer, async |shop| {
        shop.publish_list_to(payer, reserved("lno1first"))
            .await
            .unwrap();
    })
    .await;
    // The replacement is chosen, and the write that reserves it isn't answered.
    let interrupt = || {
        w.bob.dispatch().fail_next(Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
    };
    interrupt();
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap_err();
    assert!(list_notices(&shop).await.is_empty());
    interrupt();
    receive_and_send(&mut shop).await;
    assert!(list_notices(&shop).await.is_empty());
    for _ in 0..2 {
        receive_and_send(&mut shop).await;
    }
    assert!(list_notices(&shop).await.is_empty());
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_single_use_list_carried_by_a_restore_asks_for_no_confirmation() {
    for (set, notices) in [(offered("lno1offer"), 1), (reserved("lno1offer"), 0)] {
        let w = World::new();
        let buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        shop.app_mut().hold_queued(&payer).await.unwrap();
        shop.publish_list_to(payer, set).await.unwrap();
        shop.app_mut().release_queued(&payer).await.unwrap();
        let backup = shop.backup().await.unwrap();
        drop(shop);
        let mut restored = Paykit::restore(
            w.env(&w.bob, crate::common::store()),
            PaykitConfig::default(),
            &backup,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        // The withdrawal the restore owes, which replaces the carried list, doesn't go yet.
        // The restored app registers its own key and moves its cursor before it.
        w.bob.dispatch().fail_next(Fault::Unanswered {
            path: "/ops".into(),
            after: 2,
        });
        restored.receive(None).await.unwrap();
        assert_eq!(list_notices(&restored).await.len(), notices);
    }
}

#[tokio::test]
async fn test_single_use_payload_is_refused_in_a_changed_list_of_any_counterparty() {
    let w = World::new();
    let (mut shop, _, _) = two_recipients(&w, crate::common::store()).await;
    let (alice, carol) = (w.alice_id(), w.carol_id());
    let (offer, invoice) = (
        endpoint("btc-lightning-bolt12"),
        endpoint("btc-lightning-bolt11"),
    );
    let set = |address: ListEndpoint, second: ListEndpoint| -> Endpoints {
        [(offer.clone(), address), (invoice.clone(), second)].into()
    };
    let first = set(single_use("lno1reserved"), reusable("lno1shared"));
    shop.publish_list_to(alice, first.clone()).await.unwrap();
    let before = lists_signed_to(&shop, &alice).await;

    // Only the shared details change: the reserved payload isn't new.
    let changed = set(single_use("lno1reserved"), reusable("lno1newer"));
    let refused = shop.publish_list_to(alice, changed).await;
    assert_eq!(reused(refused), "btc-lightning-bolt12");
    // The same payload under another identifier is the same payload.
    let moved = set(single_use("lno1other"), single_use("lno1reserved"));
    let refused = shop.publish_list_to(alice, moved).await;
    assert_eq!(reused(refused), "btc-lightning-bolt11");
    // Another counterparty gets it neither as single-use nor as reusable.
    for again in [reserved("lno1reserved"), offered("lno1reserved")] {
        let refused = shop.publish_list_to(carol, again).await;
        assert_eq!(reused(refused), "btc-lightning-bolt12");
    }
    // A reusable payload other counterparties were given can't become single-use.
    let shared = set(single_use("lno1fresh"), single_use("lno1carol"));
    let refused = shop.publish_list_to(alice, shared).await;
    assert_eq!(reused(refused), "btc-lightning-bolt11");

    // A refusal stores and sends nothing: the set shared before is still the current one.
    shop.publish_list_to(alice, first).await.unwrap();
    assert_eq!(lists_signed_to(&shop, &alice).await, before);
    assert_eq!(payloads_signed_to(&shop, &carol).await, [one("lno1carol")]);

    // New single-use payloads go, with a reusable one that several counterparties share.
    for (to, address) in [(alice, "lno1fresh"), (carol, "lno1another")] {
        shop.publish_list_to(to, set(single_use(address), reusable("lno1shared")))
            .await
            .unwrap();
    }
    assert_eq!(lists_signed_to(&shop, &alice).await.len(), before.len() + 1);
    assert_eq!(lists_signed_to(&shop, &carol).await.len(), 2);
}

#[tokio::test]
async fn test_single_use_payload_is_refused_twice_in_one_set() {
    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let payer = wallet.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    let twice = |first: ListEndpoint, second: ListEndpoint| -> Endpoints {
        [
            (endpoint("btc-lightning-bolt11"), first),
            (endpoint("btc-lightning-bolt12"), second),
        ]
        .into()
    };
    // Paid at one identifier, the payload could be paid again at the other.
    for (first, second) in [
        (single_use("lno1offer"), single_use("lno1offer")),
        (single_use("lno1offer"), reusable("lno1offer")),
        (reusable("lno1offer"), single_use("lno1offer")),
    ] {
        let refused = shop.publish_list_to(payer, twice(first, second)).await;
        assert_eq!(reused(refused), "btc-lightning-bolt11");
    }
    // Nothing was stored, and a payload that can be paid again may stand at both.
    shop.receive(None).await.unwrap();
    assert!(payloads_signed_to(&shop, &payer).await.is_empty());
    shop.publish_list_to(payer, twice(reusable("lno1offer"), reusable("lno1offer")))
        .await
        .unwrap();
    assert_eq!(payloads_signed_to(&shop, &payer).await.len(), 1);
}

#[tokio::test]
async fn test_single_use_payload_is_not_offered_again_with_another_mark() {
    let w = World::new();
    let wallet = w.wallet("wallet").await;
    let payer = wallet.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1offer"))
        .await
        .unwrap();
    // As reusable, the payer could pay it a second time.
    let refused = shop.publish_list_to(payer, offered("lno1offer")).await;
    assert_eq!(reused(refused), "btc-lightning-bolt12");
    // One already shared as reusable may have been paid.
    shop.publish_list_to(payer, offered("lno1shared"))
        .await
        .unwrap();
    let refused = shop.publish_list_to(payer, reserved("lno1shared")).await;
    assert_eq!(reused(refused), "btc-lightning-bolt12");
    assert_eq!(
        payloads_signed_to(&shop, &payer).await,
        [one("lno1offer"), one("lno1shared")]
    );
}
