//! When a payer asks for a Private Payment List after a provider loss of its own: only once
//! the list that answers can count as from after the loss (Paykit spec 8.4, "No usable
//! list"). Until then the request waits in the outbox, and goes by itself.

use std::sync::Arc;

use paykit_lib::bodies::RequestDestination;
use paykit_sdk::{PayOutcome, Paykit};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;

use super::{declare_loss, follow_loss, restored};
use crate::common::{receive_and_send, store, World, BOB_ORIGIN, HOUR_MS};
use crate::destinations::{asked_for_a_list, held_versions};
use crate::period_payments::{by_policy, january, monthly, subscribed_to};
use crate::publishing::{pays, published, version};
use crate::request_destination::list_until;
use crate::single_use_lists::reserved;

/// Bob's shop, on `kept`, which shares its lists with alice's wallet.
async fn shop_on(w: &World, kept: Arc<dyn StateStore>, wallet: &Paykit) -> Paykit {
    let scopes = paykit_sdk::AppScopes::new().request().build().unwrap();
    let config = paykit_sdk::PaykitConfig::default();
    let mut shop = w.join_with(&w.bob, "shop", scopes, config, kept).await;
    shop.app_mut().invite(&wallet.identity()).await.unwrap();
    shop
}

/// Alice's service is lost and `wallet` follows it. From when it asks for lists again: the end
/// of the loss's window plus twice the clock tolerance.
async fn asks_from_after_a_loss(w: &World, wallet: &mut Paykit) -> u64 {
    w.clock.advance_ms(60_000);
    declare_loss(w);
    follow_loss(wallet).await + 2 * CLOCK_TOLERANCE_MS
}

/// `wallet` finds nothing to pay bob from until `from_ms`, however often it tries, and the shop
/// gets no list request. At `from_ms` it gets one, though the wallet tried nothing again, and
/// no second one when it does.
async fn asks_first_at(w: &World, wallet: &mut Paykit, shop: &mut Paykit, from_ms: u64, why: &str) {
    for at_ms in [w.clock.now_ms(), from_ms - 1] {
        w.clock.set_ms(at_ms);
        for _ in 0..2 {
            assert!(!pays(w, wallet).await, "{why} {at_ms}");
            receive_and_send(wallet).await;
        }
        assert!(!asked_for_a_list(shop).await, "{why} {at_ms}");
    }
    w.clock.set_ms(from_ms);
    receive_and_send(wallet).await;
    assert!(asked_for_a_list(shop).await, "{why}");
    assert!(!pays(w, wallet).await, "{why}");
    receive_and_send(wallet).await;
    assert!(!asked_for_a_list(shop).await, "{why}");
}

/// Why the wallet has no list to pay from.
#[derive(Clone, Copy, Debug)]
enum Lacks {
    /// The one it holds is from before the loss.
    Newer,
    /// It holds none.
    Any,
    /// The one it holds is used up.
    Unused,
    /// The one it holds has expired.
    Unexpired,
}

#[tokio::test]
async fn test_list_request_waits_for_the_end_of_a_loss_whatever_the_reason() {
    for lacks in [Lacks::Newer, Lacks::Any, Lacks::Unused, Lacks::Unexpired] {
        for lost in [true, false] {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let mut shop = shop_on(&w, store(), &wallet).await;
            let payer = wallet.identity();
            match lacks {
                // Without a loss it pays from that one.
                Lacks::Newer if !lost => continue,
                Lacks::Any => {}
                Lacks::Newer | Lacks::Unused => {
                    let list = reserved("lno1first");
                    shop.publish_list_to(payer, list).await.unwrap();
                    wallet.receive(None).await.unwrap();
                    if matches!(lacks, Lacks::Unused) {
                        assert!(pays(&w, &mut wallet).await);
                    }
                }
                Lacks::Unexpired => {
                    let until = w.clock.now_ms() + HOUR_MS;
                    let id = "btc-lightning-bolt12";
                    list_until(&w, "shop", wallet.app_id(), id, "lno1first", until);
                    wallet.receive(None).await.unwrap();
                    w.clock.advance_ms(2 * HOUR_MS);
                }
            }
            let why = format!("{lacks:?} {lost}");
            if lost {
                let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
                asks_first_at(&w, &mut wallet, &mut shop, from_ms, &why).await;
            } else {
                assert!(!pays(&w, &mut wallet).await, "{why}");
                assert!(asked_for_a_list(&mut shop).await, "{why}");
            }
        }
    }
}

#[tokio::test]
async fn test_list_request_queued_before_a_loss_waits_for_its_end() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, store(), &wallet).await;
    // Bob's service can't be reached, so the request is still queued at the loss.
    w.router.remove(BOB_ORIGIN);
    assert!(!pays(&w, &mut wallet).await);
    let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    asks_first_at(&w, &mut wallet, &mut shop, from_ms, "queued before").await;
}

/// The answer to a request from before the loss may have been lost with the service, so it
/// holds back no request after it, also less than 24 hours later.
#[tokio::test]
async fn test_list_request_sent_before_a_loss_holds_none_back_after_it() {
    for tried_meanwhile in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = shop_on(&w, store(), &wallet).await;
        assert!(!pays(&w, &mut wallet).await);
        assert!(asked_for_a_list(&mut shop).await);
        let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
        if tried_meanwhile {
            asks_first_at(&w, &mut wallet, &mut shop, from_ms, "sent before").await;
        } else {
            w.clock.set_ms(from_ms);
            receive_and_send(&mut wallet).await;
            assert!(!asked_for_a_list(&mut shop).await);
            for asks in [true, false] {
                assert!(!pays(&w, &mut wallet).await);
                assert_eq!(asked_for_a_list(&mut shop).await, asks);
            }
        }
    }
}

/// The restored wallet holds no list, since the lost service held its record. The shop answers
/// its request with the second version again, signed before the loss: that one can't be paid
/// from, and the wallet asks again at once, naming it.
#[tokio::test]
async fn test_list_request_answered_by_an_older_list_goes_again_naming_it() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, store(), &wallet).await;
    let payer = wallet.identity();
    shop.publish_list_to(payer, reserved("lno1first"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    drop(wallet);
    w.clock.advance_ms(60_000);
    declare_loss(&w);
    let mut wallet = restored(&w, &backup).await;
    let from_ms = follow_loss(&mut wallet).await + 2 * CLOCK_TOLERANCE_MS;
    asks_first_at(&w, &mut wallet, &mut shop, from_ms, "restored").await;

    receive_and_send(&mut shop).await;
    let newest = published(&shop, &wallet).await.pop().unwrap();
    assert_eq!((newest.version, newest.repeats), (version(2), 1));
    receive_and_send(&mut wallet).await;
    assert!(!pays(&w, &mut wallet).await);
    receive_and_send(&mut wallet).await;
    assert!(asked_for_a_list(&mut shop).await);
    let mut asked = held_versions(&w, &wallet).await;
    asked.sort();
    assert_eq!(asked, [None, Some(version(2))]);

    shop.publish_list_to(payer, reserved("lno1third"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert!(pays(&w, &mut wallet).await);
}

#[tokio::test]
async fn test_list_request_waits_while_the_window_of_the_loss_is_unknown() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, store(), &wallet).await;
    let recorded = crate::local_state::versioned(&wallet, serde_json::json!(2)).await;
    crate::local_state::put(&mut wallet, "rl", &recorded).await;
    for _ in 0..2 {
        assert!(!pays(&w, &mut wallet).await);
        receive_and_send(&mut wallet).await;
        assert!(!asked_for_a_list(&mut shop).await);
        w.clock.advance_ms(2 * HOUR_MS);
    }
}

/// The list that answers the request can be paid from, also when bob's clock, which dates it,
/// is behind by all of the tolerance.
#[tokio::test]
async fn test_list_request_after_a_loss_brings_a_list_to_pay_from() {
    for behind_ms in [0, CLOCK_TOLERANCE_MS] {
        for subscription in [false, true] {
            let w = World::new();
            let mut wallet = w.wallet("wallet").await;
            let kept = store();
            let mut shop = shop_on(&w, kept.clone(), &wallet).await;
            let (payer, app_id) = (wallet.identity(), shop.app_id());
            shop.publish_list_to(payer, reserved("lno1first"))
                .await
                .unwrap();
            wallet.receive(None).await.unwrap();
            let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
            asks_first_at(&w, &mut wallet, &mut shop, from_ms, "before").await;

            drop(shop);
            let clock = Arc::new(TestClock::new(from_ms - behind_ms));
            let mut shop = w.load_on_clock(&w.bob, kept.clone(), app_id, clock).await;
            shop.publish_list_to(payer, reserved("lno1second"))
                .await
                .unwrap();
            wallet.receive(None).await.unwrap();
            let newest = published(&shop, &wallet).await.pop().unwrap();
            assert_eq!(newest.version, version(2));

            if subscription {
                // Its request is from after the loss, and the block floor is written again.
                w.clock.advance_ms(HOUR_MS);
                let clock = Arc::clone(&w.clock);
                drop(shop);
                let mut shop = w.load_on_clock(&w.bob, kept, app_id, clock).await;
                let mut draft = monthly();
                draft.destination = RequestDestination::Any;
                let (request, _) = subscribed_to(&w, &mut shop, &mut wallet, draft).await;
                let paid = by_policy(&mut wallet, &request, january()).await;
                assert!(
                    matches!(paid, Ok(PayOutcome::Paid { .. })),
                    "{behind_ms}: {paid:?}"
                );
            } else {
                assert!(pays(&w, &mut wallet).await, "{behind_ms}");
            }
            let selections = w.rail.selections();
            let (candidates, _) = selections.last().unwrap();
            assert_eq!(candidates[0].payload.as_str(), "lno1second", "{behind_ms}");
        }
    }
}
