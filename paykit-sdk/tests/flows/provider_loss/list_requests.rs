//! When a payer asks for a Private Payment List after a provider loss of its own: only once
//! the list that answers can count as from after the loss (Paykit spec 8.4, "No usable
//! list"). Until then the request waits in the outbox, and goes by itself.

use std::sync::Arc;

use paykit_lib::bodies::{PrivatePaymentListRequest, RequestDestination};
use paykit_sdk::{PayOutcome, Paykit};
use pubky_dispatch_client::app::{OutgoingMessage, DOC_CACHE_MS};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::START_MS;
use pubky_dispatch_core::records::{CLOCK_TOLERANCE_MS, DAY_MS};

use super::{declare_loss, follow_loss, restored};
use crate::common::{receive_and_send, store, World, BOB_ORIGIN, HOUR_MS};
use crate::destinations::{held_versions, list_requests_taken};
use crate::local_state::{put, versioned};
use crate::period_payments::{by_policy, january, monthly, subscribed_to};
use crate::publishing::{lists_signed_to, offered, pays, published, version};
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
/// gets no list request. At `from_ms` it gets exactly one, though the wallet tried nothing
/// again, and no second one when it does.
async fn asks_first_at(w: &World, wallet: &mut Paykit, shop: &mut Paykit, from_ms: u64, why: &str) {
    for at_ms in [w.clock.now_ms(), from_ms - 1] {
        w.clock.set_ms(at_ms);
        for _ in 0..2 {
            assert!(!pays(w, wallet).await, "{why} {at_ms}");
            receive_and_send(wallet).await;
        }
        assert_eq!(list_requests_taken(shop).await, 0, "{why} {at_ms}");
    }
    w.clock.set_ms(from_ms);
    receive_and_send(wallet).await;
    assert_eq!(list_requests_taken(shop).await, 1, "{why}");
    assert!(!pays(w, wallet).await, "{why}");
    receive_and_send(wallet).await;
    assert_eq!(list_requests_taken(shop).await, 0, "{why}");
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
                assert_eq!(list_requests_taken(&mut shop).await, 1, "{why}");
            }
        }
    }
}

/// A request still queued at the loss is the one that goes, whether the wallet tries to pay
/// again before its end or not. The next one goes a day after it was asked.
#[tokio::test]
async fn test_list_request_queued_before_a_loss_waits_for_its_end() {
    for tried_meanwhile in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = shop_on(&w, store(), &wallet).await;
        // Bob's service can't be reached, so the request is still queued at the loss.
        w.router.remove(BOB_ORIGIN);
        let asked_ms = w.clock.now_ms();
        assert!(!pays(&w, &mut wallet).await);
        let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
        w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
        if tried_meanwhile {
            asks_first_at(&w, &mut wallet, &mut shop, from_ms, "queued before").await;
        } else {
            w.clock.set_ms(from_ms);
            receive_and_send(&mut wallet).await;
            assert_eq!(list_requests_taken(&mut shop).await, 1);
        }
        for (at_ms, requests) in [(asked_ms + DAY_MS - 1, 0), (asked_ms + DAY_MS, 1)] {
            w.clock.set_ms(at_ms);
            receive_and_send(&mut wallet).await;
            assert!(!pays(&w, &mut wallet).await);
            assert_eq!(list_requests_taken(&mut shop).await, requests, "{at_ms}");
        }
    }
}

/// The wallet's clock jumps ahead between its last read of the service time and the send. Only
/// a time its service told it ends the wait, so the request still goes no earlier.
#[tokio::test]
async fn test_list_request_waits_whatever_the_device_clock_says() {
    let w = World::new();
    let kept = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&kept)).await;
    let mut shop = shop_on(&w, store(), &wallet).await;
    let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let read_ms = from_ms - 60_000;
    w.clock.set_ms(read_ms);
    let device = w.device_clock(read_ms);
    let mut wallet = w
        .load_on_clock(&w.alice, kept, app_id, Arc::clone(&device))
        .await;
    // As in a host: the call leaves the request to the sends after it.
    wallet.send_apart(true);
    assert!(!pays(&w, &mut wallet).await);
    assert!(!wallet.work_due().is_empty());
    device.set_ms(from_ms + 60_000);
    wallet.send_now().await.unwrap();
    assert_eq!(list_requests_taken(&mut shop).await, 0);
    wallet.send_apart(false);
    w.clock.set_ms(from_ms);
    receive_and_send(&mut wallet).await;
    assert_eq!(list_requests_taken(&mut shop).await, 1);
}

/// Bob's service, which dates the requests it accepts, is behind by all of the tolerance. A
/// request that went after the loss's end is still one from after the loss.
#[tokio::test]
async fn test_list_request_after_a_loss_counts_though_the_payees_service_is_behind() {
    let clock = Arc::new(TestClock::new(START_MS));
    let bobs = Arc::new(TestClock::new(START_MS));
    let w = World::on_clocks(clock, Arc::clone(&bobs));
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, store(), &wallet).await;
    let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
    w.clock.set_ms(from_ms);
    bobs.set_ms(from_ms - CLOCK_TOLERANCE_MS);
    for requests in [1, 0] {
        assert!(!pays(&w, &mut wallet).await);
        receive_and_send(&mut wallet).await;
        assert_eq!(list_requests_taken(&mut shop).await, requests);
    }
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
        assert_eq!(list_requests_taken(&mut shop).await, 1);
        let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
        if tried_meanwhile {
            asks_first_at(&w, &mut wallet, &mut shop, from_ms, "sent before").await;
        } else {
            w.clock.set_ms(from_ms);
            receive_and_send(&mut wallet).await;
            assert_eq!(list_requests_taken(&mut shop).await, 0);
            for requests in [1, 0] {
                assert!(!pays(&w, &mut wallet).await);
                assert_eq!(list_requests_taken(&mut shop).await, requests);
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
    assert_eq!(list_requests_taken(&mut shop).await, 1);
    let mut asked = held_versions(&w, &wallet).await;
    asked.sort();
    assert_eq!(asked, [None, Some(version(2))]);

    shop.publish_list_to(payer, reserved("lno1third"))
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert!(pays(&w, &mut wallet).await);
}

/// While the wallet doesn't know the window of the loss, one request waits, also after one
/// that went before the loss. It goes once the window is known and over, by itself.
#[tokio::test]
async fn test_list_request_waits_while_the_window_of_the_loss_is_unknown() {
    for sent_before in [false, true] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = shop_on(&w, store(), &wallet).await;
        if sent_before {
            assert!(!pays(&w, &mut wallet).await);
            assert_eq!(list_requests_taken(&mut shop).await, 1);
        }
        let recorded = versioned(&wallet, serde_json::json!(2)).await;
        put(&mut wallet, "rl", &recorded).await;
        for _ in 0..2 {
            assert!(!pays(&w, &mut wallet).await);
            receive_and_send(&mut wallet).await;
            assert_eq!(list_requests_taken(&mut shop).await, 0, "{sent_before}");
            w.clock.advance_ms(2 * HOUR_MS);
        }
        let (declared_ms, over_ms) = (w.clock.now_ms(), w.clock.now_ms() + HOUR_MS);
        let window = serde_json::json!({
            "generation": 2,
            "declared_at_ms": declared_ms,
            "uncertain_until_ms": over_ms,
        });
        let window = versioned(&wallet, window).await;
        put(&mut wallet, "pl", &window).await;
        let from_ms = over_ms + 2 * CLOCK_TOLERANCE_MS;
        // The one queued meanwhile goes by itself: no payment is tried again before.
        for (at_ms, requests) in [(from_ms - 1, 0), (from_ms, 1)] {
            w.clock.set_ms(at_ms);
            receive_and_send(&mut wallet).await;
            let taken = list_requests_taken(&mut shop).await;
            assert_eq!(taken, requests, "{sent_before} {at_ms}");
        }
        assert!(!pays(&w, &mut wallet).await);
        receive_and_send(&mut wallet).await;
        assert_eq!(list_requests_taken(&mut shop).await, 0, "{sent_before}");
    }
}

/// A request that names no app and one that names the shop's can both be queued, when the
/// wallet's first list comes between them. The shop answers both with one newer version.
#[tokio::test]
async fn test_list_request_naming_no_app_and_one_naming_it_bring_one_version() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = shop_on(&w, store(), &wallet).await;
    let (payer, app_id) = (wallet.identity(), shop.app_id());
    let from_ms = asks_from_after_a_loss(&w, &mut wallet).await;
    assert!(!pays(&w, &mut wallet).await);
    // The invitation was lost with the service, which the shop looks for again after this.
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(DOC_CACHE_MS + 1);
    assert!(w.clock.now_ms() < from_ms);
    shop.publish_list_to(payer, offered("lno1offer"))
        .await
        .unwrap();
    assert_eq!(lists_signed_to(&shop, &payer).await.len(), 1);
    wallet.receive(None).await.unwrap();
    // As an automatic payment would: by hand, the reusable endpoint can be paid.
    let naming_it = PrivatePaymentListRequest {
        app_id: Some(app_id),
        held_version: Some(version(1)),
    };
    let kind = paykit_lib::Kind::PrivatePaymentListRequest.as_str();
    let body = naming_it.to_body().unwrap();
    let message = OutgoingMessage::new(shop.identity(), kind, body);
    wallet.app_mut().queue(message).await.unwrap();

    w.clock.set_ms(from_ms);
    receive_and_send(&mut wallet).await;
    assert_eq!(list_requests_taken(&mut shop).await, 2);
    for _ in 0..2 {
        receive_and_send(&mut shop).await;
        let signed = lists_signed_to(&shop, &payer).await;
        let versions: Vec<_> = signed.into_iter().map(|(version, _)| version).collect();
        assert_eq!(versions, [version(1), version(2)]);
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
