//! The limit on requests not yet accepted (Paykit spec 8.1, "Requests not yet accepted"): a
//! payer app records at most 128 counted requests of one sender and 512 of all senders, and
//! tells the host once per sender of a request it left out.

use std::sync::Arc;

use paykit_sdk::{
    AppScopes, NoticeKind, PayOptions, Paykit, PaykitBackup, PaykitConfig, Rail, RequestCount,
    MAX_OPEN_REQUESTS, MAX_OPEN_REQUESTS_PER_SENDER,
};
use pubky_dispatch_client::app::{LocalWrite, UserConfirmed};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_core::enc::b64;
use serde_json::json;

use crate::common::{draft, request_from, send_request_again, store, World, HOUR_MS};

/// Bob's shop sends alice's `wallet` `n` one-time requests, each its own, as its inbox
/// accepts them now.
fn requests(w: &World, wallet: &Paykit, n: usize, tag: &str) {
    for i in 0..n {
        let body = json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": format!("{tag}-{i}"),
            "proposal_expires_at": null,
            "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
        });
        w.inject(
            &w.bob,
            "shop",
            &w.alice,
            &[wallet.app_id()],
            "paykit.payment_request",
            Vec::new(),
            body.as_object().cloned().unwrap(),
        );
    }
}

async fn recorded(wallet: &Paykit) -> usize {
    wallet.requests().await.unwrap().len()
}

/// The notices of requests not recorded the wallet holds.
async fn told(wallet: &Paykit) -> Vec<paykit_sdk::Notice> {
    wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.kind == NoticeKind::RequestsNotRecorded)
        .collect()
}

/// Counted request records of `senders`, `n` each, accepted at `at`, as the wallet's index
/// holds them for records it read: the count of all senders without writing 512 records.
async fn seed_counted(wallet: &mut Paykit, senders: &[[u8; 32]], n: usize, at: u64) {
    let window = at / (30 * 24 * HOUR_MS);
    let mut writes = Vec::new();
    for (s, sender) in senders.iter().enumerate() {
        for i in 0..n {
            let mut record = [u8::try_from(s).unwrap(); 32];
            record[1..9].copy_from_slice(&u64::try_from(i).unwrap().to_be_bytes());
            record[0] = 0xee;
            let value = json!({
                "v": 3,
                "d": { "sender": b64(sender), "accepted_at_ms": at }
            });
            writes.push(LocalWrite::Put {
                key: format!("oc/{window:020}/{}", b64(&record)).into_bytes(),
                value: serde_json::to_vec(&value).unwrap(),
            });
        }
    }
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
}

/// The Allowance at a fixed record under which alice is the Allower of `allowee`.
async fn seed_allower(wallet: &mut Paykit, allowee: &[u8; 32], accepted: bool) {
    let value = json!({
        "v": 3,
        "d": {
            "allowee": b64(allowee),
            "accepted": accepted,
            "active_from_ms": null,
            "expires_at_ms": null
        }
    });
    let writes = [LocalWrite::Put {
        key: format!("oa/{}", b64(&[0xaa; 32])).into_bytes(),
        value: serde_json::to_vec(&value).unwrap(),
    }];
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_open_requests_sender_limit_applied_in_inbox_order_and_told_once() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    // One read takes them all: the 129th, after 128 the same batch recorded, is left out.
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER + 1, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    let notices = told(&wallet).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].counterparty, Some(w.bob_id()));
    assert_eq!(notices[0].request_count, Some(RequestCount::Sender));
    assert!(notices[0].most_counted.is_empty());
    assert!(notices[0].msg_id.is_none() && notices[0].request_hash.is_none());
    // Left out again: told once only, also once the host acknowledged it.
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    requests(&w, &wallet, 2, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_proof_ends_the_count_and_the_sender_is_told_again() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    let first = told(&wallet).await;
    assert_eq!(first.len(), 1);
    wallet.acknowledge_notice(&first[0].id).await.unwrap();
    // The proof ends the paid request's count: the next request is recorded.
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER + 1);
    // Having recorded one of bob's since, the wallet tells the host again.
    requests(&w, &wallet, 1, "c");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER + 1);
    assert_eq!(told(&wallet).await.len(), 1);
}

#[tokio::test]
async fn test_open_requests_cancellation_keeps_the_count_and_updates_a_held_record() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let cancelled = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER - 1, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    // At the count, the payee's cancellation still writes the record it holds; the
    // cancelled request stays counted.
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.request_hash == Some(cancelled.request_hash))
        .unwrap()
        .record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let view = wallet
        .requests()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.request.request_hash == cancelled.request_hash)
        .unwrap();
    assert_eq!(view.status, paykit_sdk::RequestStatus::Cancelled);
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
}

#[tokio::test]
async fn test_open_requests_left_out_request_resent_is_a_duplicate_and_its_cancellation_held() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    let left_out = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    // The payee cancels the request the wallet left out: taken with no error, nothing
    // recorded.
    let record = shop.payee_activity().await.unwrap()[0].record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    // Once the count is free, the copy of the left-out request is a duplicate: its pair
    // stays processed and no record opens.
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    send_request_again(&w, &mut shop, &left_out).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.request.request_hash != left_out.request_hash));
}

#[tokio::test]
async fn test_open_requests_count_ends_thirty_days_after_acceptance() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    // A millisecond before 30 days: still counted.
    w.clock.advance_ms(30 * 24 * HOUR_MS - 1);
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    // At 30 days, none counts.
    w.clock.advance_ms(1);
    requests(&w, &wallet, 1, "c");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER + 1);
}

#[tokio::test]
async fn test_open_requests_total_names_the_most_and_a_block_frees_it() {
    let w = World::new();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let _shop = w.shop().await;
    let senders: Vec<[u8; 32]> = (1..=4u8).map(|b| [b; 32]).collect();
    let each = MAX_OPEN_REQUESTS / senders.len();
    seed_counted(&mut wallet, &senders, each, w.clock.now_ms()).await;
    requests(&w, &wallet, 1, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, 0);
    let notices = told(&wallet).await;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].request_count, Some(RequestCount::AllSenders));
    assert_eq!(notices[0].most_counted, senders);
    // A blocked sender is left out of the total: bob's next request is recorded.
    wallet.block(&senders[0]).await.unwrap();
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, 1);
}

#[tokio::test]
async fn test_open_requests_allowee_in_force_bound_by_its_own_count_only() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let senders: Vec<[u8; 32]> = (1..=4u8).map(|b| [b; 32]).collect();
    seed_counted(
        &mut wallet,
        &senders,
        MAX_OPEN_REQUESTS / senders.len(),
        w.clock.now_ms(),
    )
    .await;
    // An Allowance not accepted, or ended, leaves bob under the total.
    seed_allower(&mut wallet, &w.bob_id(), false).await;
    requests(&w, &wallet, 1, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, 0);
    // In force, bob is bound by his own count alone.
    seed_allower(&mut wallet, &w.bob_id(), true).await;
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, 1);
}

#[tokio::test]
async fn test_open_requests_restore_counts_the_listed_records() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.reconcile().await.unwrap();
    restored.end_reconcile(UserConfirmed::new()).await.unwrap();
    requests(&w, &restored, 1, "b");
    restored.receive(None).await.unwrap();
    assert_eq!(recorded(&restored).await, MAX_OPEN_REQUESTS_PER_SENDER);
    assert_eq!(told(&restored).await.len(), 1);
}

#[tokio::test]
async fn test_open_requests_each_payer_app_counts_its_own_copy() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut other = w.wallet("other").await;
    let _shop = w.shop().await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER - 1, "a");
    wallet.receive(None).await.unwrap();
    other.receive(None).await.unwrap();
    // The other app took the records the wallet wrote: it counts them.
    assert_eq!(recorded(&other).await, MAX_OPEN_REQUESTS_PER_SENDER - 1);
    let body = json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "both",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
    });
    w.inject(
        &w.bob,
        "shop",
        &w.alice,
        &[other.app_id()],
        "paykit.payment_request",
        Vec::new(),
        body.as_object().cloned().unwrap(),
    );
    other.receive(None).await.unwrap();
    assert_eq!(recorded(&other).await, MAX_OPEN_REQUESTS_PER_SENDER);
    // The wallet sees the other app's record and counts it.
    wallet.receive(None).await.unwrap();
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    assert_eq!(told(&wallet).await.len(), 1);
}

/// Bob's request, whose record write the wallet's account refuses for good, is stored; the
/// wallet then holds `held` counted requests of bob's. Returns the wallet and the request.
async fn stored_request(w: &World, held: usize) -> (Paykit, paykit_sdk::RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    seed_counted(&mut wallet, &[w.bob_id()], held, w.clock.now_ms()).await;
    (wallet, request)
}

#[tokio::test]
async fn test_open_requests_stored_request_written_later_under_the_count() {
    let w = World::new();
    let (mut wallet, request) = stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER - 1).await;
    wallet.receive(None).await.unwrap();
    assert_ne!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_past_the_count_no_longer_stored() {
    let w = World::new();
    let (mut wallet, request) = stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER).await;
    wallet.receive(None).await.unwrap();
    // Judged at its later write by its own times: left out, no longer stored, told.
    assert!(wallet.request(&request).await.is_err());
    assert!(wallet.requests().await.unwrap().is_empty());
    assert_eq!(told(&wallet).await.len(), 1);
}
