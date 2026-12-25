//! A withdrawal of a Private Payment List takes back each version still queued, and sends no
//! empty version to a counterparty that can hold none (Paykit spec 8.4, "Withdrawing a list").

use crate::common::{receive_and_send, store, World, HOUR_MS};
use crate::publishing::{
    ask_shop, contemporaneous_publishers, lists_signed_to, offered, pays, published, queued,
    target, two_installations, unknown_list, version, HALF_LIFETIME_MS,
};
use crate::stored::kept;
use paykit_sdk::{AppScopes, Paykit, PaykitConfig};
use pubky_dispatch_client::app::AppEvent;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;
use std::sync::Arc;

/// Bob's shop, which holds back every message to alice's wallet, and its store.
async fn shop_holding_back(w: &World) -> (Paykit, Paykit, Arc<dyn StateStore>) {
    let buyer = w.wallet("wallet").await;
    let storage = store();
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
    shop.app_mut().invite(&buyer.identity()).await.unwrap();
    shop.app_mut().hold_queued(&buyer.identity()).await.unwrap();
    (buyer, shop, storage)
}

/// How often `shop` wrote its counter for `buyer`: once for each version it signed.
fn signed(w: &World, shop: &Paykit, buyer: &Paykit) -> usize {
    let target = target(shop, &buyer.identity(), 1);
    w.record_writes(&w.bob, &shop.app().record_key(&target).unwrap())
}

/// The next read of `shop`'s counter for `buyer` gets no answer.
fn lose_the_counter(w: &World, shop: &Paykit, buyer: &Paykit) {
    let target = target(shop, &buyer.identity(), 1);
    let key = shop.app().record_key(&target).unwrap();
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: format!("/records/{}", pubky_dispatch_core::enc::b64(&key)),
        after: 0,
    });
}

/// `shop`, which signed `count` versions for `buyer` and withdrew them, sent none, sends none
/// later, and has nothing left to do for `buyer`.
async fn ended_without_a_message(w: &World, shop: &mut Paykit, buyer: &Paykit, count: usize) {
    let payer = buyer.identity();
    assert_eq!(queued(shop).await, 0);
    shop.app_mut().release_queued(&payer).await.unwrap();
    for _ in 0..2 {
        let seen = shop.receive(None).await.unwrap();
        assert!(!seen.report.events.iter().any(|event| matches!(
            event,
            AppEvent::MessageUndelivered { .. } | AppEvent::DeliveryUnknown { .. }
        )));
        receive_and_send(shop).await;
        shop.withdraw_list_from(payer).await.unwrap();
        w.clock.advance_ms(HOUR_MS);
    }
    assert_eq!(queued(shop).await, 0);
    assert_eq!(signed(w, shop, buyer), count);
    assert!(published(shop, buyer).await.is_empty());
    assert!(kept(shop, "lrec/").await.is_empty());
}

#[tokio::test]
async fn test_lists_never_sent_are_taken_back_without_a_withdrawal() {
    for count in 1..=3 {
        let w = World::new();
        let (mut buyer, mut shop, storage) = shop_holding_back(&w).await;
        let payer = buyer.identity();
        for offer in ["lno1first", "lno1second", "lno1third"]
            .into_iter()
            .take(count)
        {
            shop.publish_list_to(payer, offered(offer)).await.unwrap();
        }
        // Each takes the place of the one before it.
        assert_eq!(queued(&shop).await, 1);
        shop.withdraw_list_from(payer).await.unwrap();
        let app_id = shop.app_id();
        drop(shop);
        let clock = Arc::clone(&w.clock);
        let mut shop = w.load_on_clock(&w.bob, storage, app_id, clock).await;
        ended_without_a_message(&w, &mut shop, &buyer, count).await;

        // Chosen again, the counterparty gets a list, and then the withdrawal of it.
        let next = u64::try_from(count).unwrap() + 1;
        shop.publish_list_to(payer, offered("lno1again"))
            .await
            .unwrap();
        buyer.receive(None).await.unwrap();
        assert!(pays(&w, &mut buyer).await);
        shop.withdraw_list_from(payer).await.unwrap();
        assert_eq!(
            lists_signed_to(&shop, &payer).await,
            [
                (version(next), vec!["lno1again".to_owned()]),
                (version(next + 1), Vec::new())
            ]
        );
    }
}

/// Shared, withdrawn and shared again, twice, before anything could leave: the list withdrawn
/// first was never sent either.
#[tokio::test]
async fn test_lists_never_sent_include_those_of_an_earlier_choice() {
    let w = World::new();
    let (buyer, mut shop, _) = shop_holding_back(&w).await;
    let payer = buyer.identity();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    shop.withdraw_list_from(payer).await.unwrap();
    for offer in ["lno1second", "lno1third"] {
        shop.publish_list_to(payer, offered(offer)).await.unwrap();
    }
    assert_eq!(queued(&shop).await, 1);
    shop.withdraw_list_from(payer).await.unwrap();
    ended_without_a_message(&w, &mut shop, &buyer, 3).await;
}

#[tokio::test]
async fn test_lists_never_sent_include_a_renewal_queued_after_its_list() {
    let w = World::new();
    let (buyer, mut shop, _) = shop_holding_back(&w).await;
    let payer = buyer.identity();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    shop.receive(None).await.unwrap();
    assert_eq!(queued(&shop).await, 1);
    shop.withdraw_list_from(payer).await.unwrap();
    ended_without_a_message(&w, &mut shop, &buyer, 2).await;
}

/// Alice's wallet and bob's shop, which holds back every message to it. The answer to the
/// second version's batch was lost, so the first stayed queued beside it.
async fn two_queued_together(w: &World) -> (Paykit, Paykit) {
    let (buyer, mut shop, _) = shop_holding_back(w).await;
    let payer = buyer.identity();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let lost = shop.publish_list_to(payer, offered("lno1second")).await;
    assert!(lost.unwrap_err().kept_batch().is_some());
    shop.receive(None).await.unwrap();
    assert_eq!(queued(&shop).await, 2);
    (buyer, shop)
}

#[tokio::test]
async fn test_lists_never_sent_include_two_queued_together() {
    let w = World::new();
    let (buyer, mut shop) = two_queued_together(&w).await;
    shop.withdraw_list_from(buyer.identity()).await.unwrap();
    ended_without_a_message(&w, &mut shop, &buyer, 2).await;
}

/// The next version takes back only the one it replaces. The oldest stays queued and never
/// goes, until a withdrawal takes it back. That one sends an empty version, also when no version
/// left: the newest doesn't tell that the oldest never did.
#[tokio::test]
async fn test_lists_never_sent_left_by_a_lost_answer_stay_until_a_withdrawal() {
    for sent in [true, false] {
        let w = World::new();
        let (buyer, mut shop) = two_queued_together(&w).await;
        let payer = buyer.identity();
        shop.publish_list_to(payer, offered("lno1third"))
            .await
            .unwrap();
        assert_eq!(queued(&shop).await, 2);
        if sent {
            shop.app_mut().release_queued(&payer).await.unwrap();
            receive_and_send(&mut shop).await;
            assert_eq!(
                lists_signed_to(&shop, &payer).await,
                [(version(3), vec!["lno1third".to_owned()])]
            );
            assert_eq!(queued(&shop).await, 1);
        }
        shop.withdraw_list_from(payer).await.unwrap();
        shop.app_mut().release_queued(&payer).await.unwrap();
        receive_and_send(&mut shop).await;
        assert_eq!(queued(&shop).await, 0, "sent {sent}");
        let lists = published(&shop, &buyer).await;
        assert_eq!(lists.len(), 1 + usize::from(sent));
        let newest = lists.last().unwrap();
        assert!(newest.version == version(4) && newest.withdrawn);
    }
}

#[tokio::test]
async fn test_lists_never_sent_need_no_withdrawal_once_the_counter_is_read_later() {
    for count in [1, 2] {
        let w = World::new();
        let (buyer, mut shop, storage) = shop_holding_back(&w).await;
        let payer = buyer.identity();
        for offer in ["lno1first", "lno1second"].into_iter().take(count) {
            shop.publish_list_to(payer, offered(offer)).await.unwrap();
        }
        lose_the_counter(&w, &shop, &buyer);
        shop.withdraw_list_from(payer).await.unwrap_err();
        // The lists are gone from the outbox, and the withdrawal is still owed.
        assert_eq!(queued(&shop).await, 0);
        assert_eq!(kept(&shop, "lrec/").await.len(), 1);
        let app_id = shop.app_id();
        drop(shop);
        let clock = Arc::clone(&w.clock);
        let mut shop = w.load_on_clock(&w.bob, storage, app_id, clock).await;
        ended_without_a_message(&w, &mut shop, &buyer, count).await;
    }
}

#[tokio::test]
async fn test_lists_never_sent_include_a_choice_no_version_was_signed_for() {
    let w = World::new();
    let (buyer, mut shop, _) = shop_holding_back(&w).await;
    let payer = buyer.identity();
    lose_the_counter(&w, &shop, &buyer);
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap_err();
    assert_eq!(kept(&shop, "lrec/").await.len(), 1);
    assert_eq!(signed(&w, &shop, &buyer), 0);
    shop.withdraw_list_from(payer).await.unwrap();
    ended_without_a_message(&w, &mut shop, &buyer, 0).await;
}

/// The client gave the list up before the host withdrew it, whether or not a receive took its
/// report in between.
#[tokio::test]
async fn test_lists_never_sent_include_one_given_up_before_its_withdrawal() {
    for received in [true, false] {
        let w = World::new();
        let (buyer, mut shop, _) = shop_holding_back(&w).await;
        let payer = buyer.identity();
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
        let list = shop
            .app()
            .queued_messages("paykit")
            .await
            .unwrap()
            .remove(0);
        assert!(shop
            .app_mut()
            .withdraw_message("paykit", &list.msg_id)
            .await
            .unwrap());
        if received {
            shop.receive(None).await.unwrap();
        }
        shop.withdraw_list_from(payer).await.unwrap();
        if !received {
            // The host hears of the end it didn't cause.
            shop.receive(None).await.unwrap();
        }
        ended_without_a_message(&w, &mut shop, &buyer, 1).await;
    }
}

/// The payer asks for a list naming one the app never sent: its word doesn't outweigh the
/// client's report.
#[tokio::test]
async fn test_lists_never_sent_include_one_the_payer_says_it_holds() {
    let w = World::new();
    let (buyer, mut shop, _) = shop_holding_back(&w).await;
    let payer = buyer.identity();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    ask_shop(&w, &shop, Some(version(1)));
    shop.receive(None).await.unwrap();
    // The answer takes the place of the list it names.
    assert_eq!(queued(&shop).await, 1);
    shop.withdraw_list_from(payer).await.unwrap();
    ended_without_a_message(&w, &mut shop, &buyer, 2).await;
}

#[derive(Clone, Copy, Debug)]
enum Earlier {
    /// It arrived.
    Accepted,
    /// The client gave it up after a try that got no answer.
    Unknown,
    /// It is still queued after a try that got no answer.
    Tried,
}

#[tokio::test]
async fn test_lists_that_may_have_left_are_withdrawn_with_an_empty_version() {
    for earlier in [Earlier::Accepted, Earlier::Unknown, Earlier::Tried] {
        for newer in [false, true] {
            let w = World::new();
            let (buyer, mut shop, _) = shop_holding_back(&w).await;
            let payer = buyer.identity();
            shop.app_mut().release_queued(&payer).await.unwrap();
            if matches!(earlier, Earlier::Tried) {
                w.alice.dispatch().fail_next(Fault::Unanswered {
                    path: "/inbox".into(),
                    after: 0,
                });
            }
            if matches!(earlier, Earlier::Unknown) {
                unknown_list(&w, &mut shop, payer, async |shop| {
                    shop.publish_list_to(payer, offered("lno1first"))
                        .await
                        .unwrap();
                })
                .await;
            } else {
                shop.publish_list_to(payer, offered("lno1first"))
                    .await
                    .unwrap();
            }
            shop.app_mut().hold_queued(&payer).await.unwrap();
            if newer {
                shop.publish_list_to(payer, offered("lno1second"))
                    .await
                    .unwrap();
            }
            shop.withdraw_list_from(payer).await.unwrap();
            // Only the withdrawal is queued.
            assert_eq!(queued(&shop).await, 1, "{earlier:?}, newer {newer}");
            shop.app_mut().release_queued(&payer).await.unwrap();
            receive_and_send(&mut shop).await;
            let newest = published(&shop, &buyer).await.pop().unwrap();
            let count = signed(&w, &shop, &buyer);
            assert_eq!(newest.version.counter(), u64::try_from(count).unwrap());
            assert!(newest.withdrawn, "{earlier:?}, newer {newer}");
        }
    }
}

/// Another installation of the app published a version, so the counterparty may hold that one,
/// and the withdrawal stays owed while the counter can't be read.
#[tokio::test]
async fn test_lists_of_another_installation_are_withdrawn_with_an_empty_version() {
    let w = World::new();
    let (buyer, mut shop, _, _) = contemporaneous_publishers(&w).await;
    let payer = buyer.identity();
    shop.app_mut().hold_queued(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1third"))
        .await
        .unwrap();
    lose_the_counter(&w, &shop, &buyer);
    shop.withdraw_list_from(payer).await.unwrap_err();
    assert_eq!(queued(&shop).await, 0);
    assert_eq!(signed(&w, &shop, &buyer), 3);
    shop.app_mut().release_queued(&payer).await.unwrap();
    receive_and_send(&mut shop).await;
    let newest = published(&shop, &buyer).await.pop().unwrap();
    assert_eq!(newest.version, version(4));
    assert!(newest.withdrawn);
}

/// Another installation published between two versions of this one: the counterparty may hold
/// that list, though this one's own never left.
#[tokio::test]
async fn test_lists_of_another_installation_between_two_own_are_withdrawn() {
    let w = World::new();
    let (buyer, mut shop, mut second, _) = two_installations(&w).await;
    let payer = buyer.identity();
    shop.app_mut().hold_queued(&payer).await.unwrap();
    for (own, offer) in [
        (true, "lno1first"),
        (false, "lno1second"),
        (true, "lno1third"),
    ] {
        let publisher = if own { &mut shop } else { &mut second };
        publisher
            .publish_list_to(payer, offered(offer))
            .await
            .unwrap();
    }
    assert_eq!(signed(&w, &shop, &buyer), 3);
    assert_eq!(queued(&shop).await, 1);
    shop.withdraw_list_from(payer).await.unwrap();
    shop.app_mut().release_queued(&payer).await.unwrap();
    receive_and_send(&mut shop).await;
    let newest = published(&shop, &buyer).await.pop().unwrap();
    assert_eq!(newest.version, version(4));
    assert!(newest.withdrawn);
}

/// Bob's shop, whose only list to alice never left it, `withdrawn` or not, restored on `storage`
/// from a backup.
async fn restored_after_a_list_never_sent(
    w: &World,
    withdrawn: bool,
    storage: Arc<dyn StateStore>,
) -> Paykit {
    let (_, mut shop, _) = shop_holding_back(w).await;
    let payer = w.alice_id();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    if withdrawn {
        shop.withdraw_list_from(payer).await.unwrap();
        shop.receive(None).await.unwrap();
    }
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let mut restored = Paykit::restore(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    restored.app_mut().release_queued(&payer).await.unwrap();
    restored
}

/// A restored copy can't tell what the app sent since the backup, so its withdrawal always
/// goes (Paykit spec 7.2), also of a list the backup shows was never sent.
#[tokio::test]
async fn test_lists_never_sent_before_a_backup_are_withdrawn_after_its_restore() {
    for withdrawn in [false, true] {
        let w = World::new();
        let payer = w.alice_id();
        let mut restored = restored_after_a_list_never_sent(&w, withdrawn, store()).await;
        receive_and_send(&mut restored).await;
        receive_and_send(&mut restored).await;
        assert_eq!(
            lists_signed_to(&restored, &payer).await,
            [(version(2), Vec::new())],
            "withdrawn {withdrawn}"
        );
    }
}

/// The restored app stops after any one of its writes and is loaded again: the withdrawal the
/// restore owes still goes, once (Paykit spec 7.2).
#[tokio::test]
async fn test_lists_never_sent_are_withdrawn_wherever_the_restored_app_stopped() {
    let mut writes = 0;
    loop {
        let w = World::new();
        let payer = w.alice_id();
        let storage = store();
        let restored = restored_after_a_list_never_sent(&w, true, storage.clone()).await;
        let app_id = restored.app_id();
        drop(restored);

        let stopping = Arc::new(FaultStore::new(
            storage.clone(),
            StoreFault::StopAfter(writes + 1),
        ));
        let clock = Arc::clone(&w.clock);
        let mut shop = w
            .load_on_clock(&w.bob, stopping.clone(), app_id, clock)
            .await;
        for _ in 0..2 {
            let _ = shop.receive(None).await;
            let _ = shop.flush().await;
        }
        drop(shop);
        if !stopping.stopped() {
            break;
        }
        writes += 1;

        let clock = Arc::clone(&w.clock);
        let mut shop = w.load_on_clock(&w.bob, storage, app_id, clock).await;
        for _ in 0..2 {
            receive_and_send(&mut shop).await;
        }
        assert_eq!(
            lists_signed_to(&shop, &payer).await,
            [(version(2), Vec::new())],
            "stopped after {writes} writes"
        );
    }
    assert!(writes > 0);
}
