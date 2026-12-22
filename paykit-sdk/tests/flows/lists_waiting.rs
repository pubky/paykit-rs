//! A payee learns which counterparties need a new set of endpoints, since a list with a
//! single-use endpoint is signed once (Paykit spec 8.4, "Reusable and single-use endpoints").

use crate::common::{draft, request_from, store, World, HOUR_MS};
use crate::list_renewals::{follow, moved};
use crate::publishing::{
    contacts_shop, give_up_withdrawal, offered, pays, proof_naming, published, request_list,
    reusable, target, unknown_list, version, HALF_LIFETIME_MS,
};
use crate::single_use_lists::{reserved, reserved_with_shared, single_use};
use paykit_lib::bodies::{RequestDestination, PRIVATE_LIST_MAX_AGE_MS};
use paykit_sdk::{ListWaitReason, PayOptions, PayOutcome, Paykit, PaykitConfig, Refusal};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;

/// The counterparties waiting for endpoints. Asking makes no request.
async fn waiting(w: &World, shop: &Paykit) -> Vec<([u8; 32], ListWaitReason)> {
    let requests = w.router.log().len();
    let answer = shop.lists_waiting_for_endpoints().await.unwrap();
    assert_eq!(w.router.log().len(), requests);
    answer
        .into_iter()
        .map(|list| (list.recipient, list.reason))
        .collect()
}

/// Bob's shop, which shared the single-use payload `lno1first` with alice's wallet.
async fn shared(w: &World) -> (Paykit, Paykit) {
    let mut buyer = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&buyer.identity()).await.unwrap();
    shop.publish_list_to(buyer.identity(), reserved("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    (shop, buyer)
}

#[tokio::test]
async fn test_lists_waiting_names_a_paid_list_until_the_host_sets_the_next_one() {
    // Also where the payment method can't state who paid, and nothing is kept of the proof.
    for no_payer in [false, true] {
        let w = World::new();
        w.rail.declare_no_payer(no_payer);
        let (mut shop, mut buyer) = shared(&w).await;
        let payer = buyer.identity();
        assert_eq!(waiting(&w, &shop).await, []);
        for next in ["lno1second", "lno1third"] {
            assert!(pays(&w, &mut buyer).await, "{next}");
            shop.receive(None).await.unwrap();
            // Asking changes nothing, and neither does another receive.
            for _ in 0..2 {
                let used = [(payer, ListWaitReason::Used)];
                assert_eq!(waiting(&w, &shop).await, used, "{no_payer} {next}");
                shop.receive(None).await.unwrap();
            }
            shop.publish_list_to(payer, reserved(next)).await.unwrap();
            assert_eq!(waiting(&w, &shop).await, [], "{no_payer} {next}");
            buyer.receive(None).await.unwrap();
            shop.receive(None).await.unwrap();
            assert_eq!(waiting(&w, &shop).await, [], "{no_payer} {next}");
        }
        assert!(pays(&w, &mut buyer).await);
    }
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_that_paid_a_request() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let mut any = draft("1", w.clock.now_ms());
    any.destination = RequestDestination::Any;
    let request = request_from(&mut shop, buyer.identity(), any).await;
    buyer.receive(None).await.unwrap();
    let paid = buyer.pay_request(&request, PayOptions::default()).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_list_paid_at_a_reusable_endpoint() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&buyer.identity()).await.unwrap();
    // The proof names the Lightning endpoint, here the reusable one.
    let mut set = offered("lno1shared");
    set.insert(
        crate::common::endpoint("btc-onchain"),
        single_use("bc1first"),
    );
    shop.publish_list_to(buyer.identity(), set).await.unwrap();
    proof_naming(&w, shop.app_id(), Some(version(1)), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_proof_of_an_earlier_list() {
    let w = World::new();
    let (mut shop, buyer) = shared(&w).await;
    shop.publish_list_to(buyer.identity(), reserved("lno1second"))
        .await
        .unwrap();
    // By now a request naming the first list would get the second one again.
    w.clock.advance_ms(2 * HOUR_MS);
    proof_naming(&w, shop.app_id(), Some(version(1)), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    // It is no request either, so the newest list isn't sent again for it.
    assert_eq!(published(&shop, &buyer).await[1].repeats, 0);
    proof_naming(&w, shop.app_id(), Some(version(2)), "t2");
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_the_counterparty_asks_to_replace() {
    for (held, reason) in [
        (Some(version(1)), ListWaitReason::Used),
        (None, ListWaitReason::Requested),
    ] {
        let w = World::new();
        let (mut shop, mut buyer) = shared(&w).await;
        let (payer, publisher) = (buyer.identity(), shop.app_id());
        request_list(&mut buyer, &mut shop, publisher, held).await;
        assert_eq!(waiting(&w, &shop).await, [(payer, reason)]);
        // The next list answers it from the moment it is signed, delivered or not.
        w.alice.dispatch().fail_next(Fault::Unanswered {
            path: "/inbox".into(),
            after: 0,
        });
        shop.publish_list_to(payer, reserved("lno1second"))
            .await
            .unwrap();
        assert_eq!(waiting(&w, &shop).await, []);
        shop.flush().await.unwrap();
        assert_eq!(waiting(&w, &shop).await, []);
        // A request that the current list answers, sent again, needs no new one.
        w.clock.advance_ms(2 * HOUR_MS);
        request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        assert_eq!(waiting(&w, &shop).await, []);
    }
}

#[tokio::test]
async fn test_lists_waiting_names_an_expiring_list_from_the_moment_others_are_renewed() {
    let w = World::new();
    let (mut shop, buyer) = shared(&w).await;
    let payer = buyer.identity();
    shop.app_mut().invite(&w.carol_id()).await.unwrap();
    // A set of reusable endpoints never waits: the SDK renews it.
    shop.publish_list_to(w.carol_id(), offered("lno1carol"))
        .await
        .unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS - HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    for elapsed in [HOUR_MS + 1, PRIVATE_LIST_MAX_AGE_MS] {
        w.clock.advance_ms(elapsed);
        shop.receive(None).await.unwrap();
        assert_eq!(
            waiting(&w, &shop).await,
            [(payer, ListWaitReason::Expiring)]
        );
    }
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_that_did_not_arrive_or_may_not_have() {
    for unknown in [true, false] {
        let w = World::new();
        let buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        if unknown {
            unknown_list(&w, &mut shop, payer, async |shop| {
                shop.publish_list_to(payer, reserved("lno1first"))
                    .await
                    .unwrap();
            })
            .await;
        } else {
            // Given up before it was ever sent.
            shop.app_mut().hold_queued(&payer).await.unwrap();
            shop.publish_list_to(payer, reserved("lno1first"))
                .await
                .unwrap();
            assert_eq!(waiting(&w, &shop).await, []);
            let queued = shop.app().queued_messages("paykit").await.unwrap();
            let [list] = queued.as_slice() else {
                panic!("one queued list: {}", queued.len())
            };
            let id = list.msg_id.clone();
            assert!(shop
                .app_mut()
                .withdraw_message("paykit", &id)
                .await
                .unwrap());
            shop.app_mut().release_queued(&payer).await.unwrap();
        }
        shop.receive(None).await.unwrap();
        assert_eq!(
            waiting(&w, &shop).await,
            [(payer, ListWaitReason::NotDelivered)],
            "{unknown}"
        );
        if unknown {
            // A proof naming a reusable or an unknown endpoint of it still shows it arrived.
            let mut proven = reserved_with_shared("lno1second");
            proven.insert(
                crate::common::endpoint("btc-lightning-bolt12"),
                reusable("lno1shared2"),
            );
            proven.insert(
                crate::common::endpoint("btc-onchain"),
                single_use("bc1second"),
            );
            unknown_list(&w, &mut shop, payer, async |shop| {
                shop.publish_list_to(payer, proven).await.unwrap();
            })
            .await;
            shop.receive(None).await.unwrap();
            assert_eq!(waiting(&w, &shop).await.len(), 1);
            proof_naming(&w, shop.app_id(), Some(version(2)), "t1");
            shop.receive(None).await.unwrap();
        } else {
            shop.publish_list_to(payer, reserved("lno1second"))
                .await
                .unwrap();
        }
        assert_eq!(waiting(&w, &shop).await, [], "{unknown}");
    }
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_withdrawn_list() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await.len(), 1);
    // Also while the withdrawal itself didn't arrive.
    give_up_withdrawal(&mut shop, buyer.identity()).await;
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    w.clock.advance_ms(PRIVATE_LIST_MAX_AGE_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_blocked_counterparty_until_the_unblock() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = contacts_shop(&w, store()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    let used = [(payer, ListWaitReason::Used)];
    assert_eq!(waiting(&w, &shop).await, used);
    shop.block(&payer).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    shop.unblock(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, used);
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_list_another_installation_ended() {
    // The other installation publishes in the shop's generation, or after a move.
    for after_a_move in [false, true] {
        let w = World::new();
        let (mut shop, mut buyer) = shared(&w).await;
        let payer = buyer.identity();
        let backup = shop.backup().await.unwrap();
        assert!(pays(&w, &mut buyer).await);
        shop.receive(None).await.unwrap();
        let used = [(payer, ListWaitReason::Used)];
        assert_eq!(waiting(&w, &shop).await, used, "{after_a_move}");
        if after_a_move {
            moved(&w, w.bob.dispatch(), 2);
            follow(&mut shop).await;
        }
        // The move alone changes nothing.
        assert_eq!(waiting(&w, &shop).await, used, "{after_a_move}");
        let mut other = Paykit::restore(
            w.env(&w.bob, store()),
            PaykitConfig::default(),
            &backup,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        // It owes the withdrawal of a restore, and waits for no endpoints until its host
        // sets a list.
        for _ in 0..2 {
            other.receive(None).await.unwrap();
        }
        assert_eq!(waiting(&w, &other).await, [], "{after_a_move}");
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, [], "{after_a_move}");
        // The restored one is asked for the list it set.
        other
            .publish_list_to(payer, reserved("lno1other"))
            .await
            .unwrap();
        buyer.receive(None).await.unwrap();
        assert!(pays(&w, &mut buyer).await);
        // Installations of one app share their place in the feed: the first to read takes it.
        for shop in [&mut other, &mut shop] {
            shop.receive(None).await.unwrap();
        }
        assert_eq!(waiting(&w, &shop).await, [], "{after_a_move}");
        assert_eq!(waiting(&w, &other).await, used, "{after_a_move}");
    }
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_set_stored_and_not_sent_yet() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let payer = buyer.identity();
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    // A refused set isn't stored, so the list still waits.
    let refused = shop
        .publish_list_to(payer, reserved_with_shared("lno1first"))
        .await
        .unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::EndpointReused { .. })
    ));
    assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap_err();
    assert_eq!(waiting(&w, &shop).await, []);
}

#[tokio::test]
async fn test_lists_waiting_bounds_the_lists_a_counterparty_can_ask_for_in_a_day() {
    let w = World::new();
    let (mut shop, buyer) = shared(&w).await;
    let payer = buyer.identity();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    let used = [(payer, ListWaitReason::Used)];
    // Each proof names the newest list. Four new ones a day answer them.
    for counter in 1..=4 {
        w.clock.advance_ms(1);
        proof_naming(
            &w,
            shop.app_id(),
            Some(version(counter)),
            &format!("t{counter}"),
        );
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, used, "{counter}");
        shop.publish_list_to(payer, reserved(&format!("lno1next{counter}")))
            .await
            .unwrap();
    }
    w.clock.advance_ms(1);
    proof_naming(&w, shop.app_id(), Some(version(5)), "t5");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    // The host may still set one, whose wallet saw the payment.
    shop.publish_list_to(payer, reserved("lno1next5"))
        .await
        .unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 6);
    w.clock.advance_ms(1);
    proof_naming(&w, shop.app_id(), Some(version(6)), "t6");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    w.clock.advance_ms(24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, used);
}

#[tokio::test]
async fn test_lists_waiting_names_a_paid_list_after_a_restore_that_missed_earlier_ones() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let payer = buyer.identity();
    let backup = shop.backup().await.unwrap();
    // The backup knows nothing of this list, which may have answered a request.
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    drop(shop);
    let mut shop = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    shop.receive(None).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1third"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
}
