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
use pubky_dispatch_client::testing::TestSigner;
use pubky_dispatch_core::enc::b64;
use serde_json::json;

use crate::common::{
    draft, request_from, send_request_again, store, FinishRestore, World, HOUR_MS,
};

/// Bob's shop sends alice's `wallet` `n` one-time requests, each its own, as its inbox
/// accepts them now.
pub(crate) fn requests(w: &World, wallet: &Paykit, n: usize, tag: &str) {
    requests_from(w, &w.bob, wallet, n, tag);
}

/// [`requests`], from `sender`'s app `shop`.
fn requests_from(w: &World, sender: &TestSigner, wallet: &Paykit, n: usize, tag: &str) {
    for i in 0..n {
        let body = json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": format!("{tag}-{i}"),
            "proposal_expires_at": null,
            "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
        });
        w.inject(
            sender,
            "shop",
            &w.alice,
            &[wallet.app_id()],
            "paykit.payment_request",
            Vec::new(),
            body.as_object().cloned().unwrap(),
        );
    }
}

/// Four senders other than bob, whose 128 requests each the wallet records: the count of all
/// senders, reached by records the wallet holds. Returns their keys, and their signers and
/// shops, kept for the test's length.
async fn fill_total(w: &World, wallet: &mut Paykit) -> (Vec<[u8; 32]>, Vec<(TestSigner, Paykit)>) {
    let before = recorded(wallet).await;
    let mut senders = Vec::new();
    let mut kept = Vec::new();
    for i in 1..=4 {
        let signer = w.signer(
            &format!("sender{i}"),
            &format!("https://sender{i}-dispatch.example"),
        );
        let shop = w
            .join(&signer, "shop", AppScopes::new().request().build().unwrap())
            .await;
        let id = signer.identity().public();
        wallet.app_mut().invite(&id).await.unwrap();
        requests_from(
            w,
            &signer,
            wallet,
            MAX_OPEN_REQUESTS_PER_SENDER,
            &format!("s{i}"),
        );
        senders.push(id);
        kept.push((signer, shop));
    }
    // The reads page through them.
    for _ in 0..8 {
        if recorded(wallet).await == before + MAX_OPEN_REQUESTS {
            break;
        }
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(recorded(wallet).await, before + MAX_OPEN_REQUESTS);
    senders.sort();
    (senders, kept)
}

async fn recorded(wallet: &Paykit) -> usize {
    wallet.requests().await.unwrap().len()
}

/// The notices of requests not recorded the wallet holds.
pub(crate) async fn told(wallet: &Paykit) -> Vec<paykit_sdk::Notice> {
    wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.kind == NoticeKind::RequestsNotRecorded)
        .collect()
}

/// Index entries of counted requests of `senders`, `n` each, accepted at `at`, whose records
/// the wallet doesn't hold: entries of records gone. The index takes them as room used until
/// a count is reached, then reads their records again and drops them. Returns the keys it
/// wrote.
async fn seed_counted(
    wallet: &mut Paykit,
    senders: &[[u8; 32]],
    n: usize,
    at: u64,
) -> Vec<Vec<u8>> {
    let window = at / (30 * 24 * HOUR_MS);
    let mut writes = Vec::new();
    for (s, sender) in senders.iter().enumerate() {
        for i in 0..n {
            let mut record = [u8::try_from(s).unwrap(); 32];
            record[1..9].copy_from_slice(&u64::try_from(i).unwrap().to_be_bytes());
            record[0] = 0xee;
            let value = json!({
                "v": 10,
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
    writes
        .into_iter()
        .filter_map(|write| match write {
            LocalWrite::Put { key, .. } => Some(key),
            _ => None,
        })
        .collect()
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
    // The others come after it, so paying it ends its own count alone.
    w.clock.advance_ms(1);
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    let first = told(&wallet).await;
    assert_eq!(first.len(), 1);
    // The proof ends the paid request's count: the next request is recorded. The service
    // time doesn't move, so the next notice is raised at the same time as the first.
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER + 1);
    // Having recorded one of bob's since, the wallet tells the host again, in a notice of
    // its own: the first, still unacknowledged, is neither replaced nor removed with it.
    requests(&w, &wallet, 1, "c");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER + 1);
    let both = told(&wallet).await;
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both.iter().any(|n| n.id == first[0].id));
    wallet.acknowledge_notice(&first[0].id).await.unwrap();
    let left = told(&wallet).await;
    assert_eq!(left.len(), 1);
    assert_ne!(left[0].id, first[0].id);
}

#[tokio::test]
async fn test_open_requests_notice_acknowledged_leaves_the_next_its_own_id() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    // The others come after it, so paying it ends its own count alone.
    w.clock.advance_ms(1);
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    let first = told(&wallet).await;
    assert_eq!(first.len(), 1);
    // The host acknowledges the notice; a slot frees and one of bob's requests is recorded,
    // and the count is reached again, all at the same service time: the next notice is its
    // own, not the first one again.
    wallet.acknowledge_notice(&first[0].id).await.unwrap();
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER + 1);
    requests(&w, &wallet, 1, "c");
    wallet.receive(None).await.unwrap();
    let next = told(&wallet).await;
    assert_eq!(next.len(), 1);
    assert_ne!(next[0].id, first[0].id);
    assert!(next[0].raised_at_ms > first[0].raised_at_ms);
    // Acknowledging the first again removes nothing.
    let _ = wallet.acknowledge_notice(&first[0].id).await;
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
    let paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER - 1, "a");
    wallet.receive(None).await.unwrap();
    let left_out = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
    // The payee cancels the request the wallet left out: taken with no error, nothing
    // recorded, the cancellation kept for the record it names.
    let record = shop
        .payee_activity()
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.request_hash == Some(left_out.request_hash))
        .unwrap()
        .record;
    shop.cancel_sent_request(&record, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(kept_cancellations(&wallet).await, 1);
    // A proof frees the count within the copy's window: the copy of the left-out request
    // arrives, a duplicate, its pair processed, and no record opens.
    wallet
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    send_request_again(&w, &mut shop, &left_out).await;
    let report = wallet.receive(None).await.unwrap().report;
    assert!(
        report
            .events
            .iter()
            .any(|e| matches!(e, pubky_dispatch_client::app::AppEvent::Duplicate { .. })),
        "{:?}",
        report.events
    );
    assert!(wallet
        .requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.request.request_hash != left_out.request_hash));
    assert_eq!(kept_cancellations(&wallet).await, 1);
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
    let (senders, _kept) = fill_total(&w, &mut wallet).await;
    requests(&w, &wallet, 1, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS);
    let notices = told(&wallet).await;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].counterparty, Some(w.bob_id()));
    assert_eq!(notices[0].request_count, Some(RequestCount::AllSenders));
    let mut most = notices[0].most_counted.clone();
    most.sort();
    assert_eq!(most, senders);
    // A blocked sender is left out of the total: bob's next request is recorded.
    wallet.block(&senders[0]).await.unwrap();
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS + 1);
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
    restored.finish_restore().await.unwrap();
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

/// Bob's request, whose record write the wallet's account refuses for good, is stored, on
/// `store`; another payer app of alice's then records `held` requests of bob's, which the
/// wallet reads before it writes the stored one again. Returns the wallet, the other app and
/// the request.
async fn stored_request(
    w: &World,
    held: usize,
    store: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (Paykit, Paykit, paykit_sdk::RequestRef) {
    stored_request_with(w, held, store, AppScopes::new().pay().build().unwrap()).await
}

/// [`stored_request`], the wallet holding `scopes`.
async fn stored_request_with(
    w: &World,
    held: usize,
    store: Arc<dyn pubky_dispatch_client::store::StateStore>,
    scopes: paykit_sdk::RequestedScopes,
) -> (Paykit, Paykit, paykit_sdk::RequestRef) {
    let mut wallet = w
        .join_with(&w.alice, "wallet", scopes, PaykitConfig::default(), store)
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    let mut other = w.wallet("other").await;
    requests(w, &other, held, "a");
    other.receive(None).await.unwrap();
    assert_eq!(recorded(&other).await, held);
    (wallet, other, request)
}

/// The cancellations the wallet keeps for records it doesn't hold.
async fn kept_cancellations(wallet: &Paykit) -> usize {
    wallet
        .app()
        .protocol_scan("paykit", b"kc/")
        .await
        .unwrap()
        .len()
}

/// Whether the wallet recorded `request`: it is open, neither parked nor left out.
async fn holds_request(wallet: &Paykit, request: &paykit_sdk::RequestRef) -> bool {
    wallet
        .request(request)
        .await
        .is_ok_and(|view| view.status == paykit_sdk::RequestStatus::Open)
}

/// Whether the wallet holds no record of `request`: a successful listing that names it in
/// no status.
async fn lacks_request(wallet: &Paykit, request: &paykit_sdk::RequestRef) -> bool {
    wallet
        .requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.request.request_hash != request.request_hash)
}

#[tokio::test]
async fn test_open_requests_stored_request_written_later_under_the_count() {
    let w = World::new();
    let (mut wallet, _other, request) =
        stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER - 1, store()).await;
    wallet.receive(None).await.unwrap();
    assert!(holds_request(&wallet, &request).await);
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_past_the_count_no_longer_stored() {
    let w = World::new();
    let (mut wallet, _other, request) =
        stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER, store()).await;
    wallet.receive(None).await.unwrap();
    // Judged at its later write by its own times, against the records the other app wrote:
    // left out, no longer stored, told.
    assert!(wallet.request(&request).await.is_err());
    assert!(lacks_request(&wallet, &request).await);
    assert!(wallet.app_mut().parked_entries().await.unwrap().is_empty());
    assert_eq!(told(&wallet).await.len(), 1);
}

/// `request` is written into its record, which the wallet holds, and no entry waits.
async fn assert_written(wallet: &mut Paykit, request: &paykit_sdk::RequestRef) {
    let view = wallet.request(request).await.unwrap();
    assert!(wallet
        .app()
        .shared_record(&view.record)
        .await
        .unwrap()
        .is_some());
    assert!(wallet.app_mut().parked_entries().await.unwrap().is_empty());
}

/// Keep the SETTLED mark of `request`'s obligation (`so/`) on `wallet`, as another own app
/// settling it leaves once the claim view is gone, after a provider loss among others.
async fn mark_settled(wallet: &mut Paykit, request: &paykit_sdk::RequestRef) {
    let obligation = paykit_lib::derive::request_obligation_blinded(
        &wallet.app().blind(&request.payee),
        &wallet.app().blind(&request.request_hash),
        0,
    );
    let value = json!({ "v": 10, "d": { "deletable_from_ms": { "1": null } } });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: format!("so/{}", b64(&obligation)).into_bytes(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
}

/// The obligation of `request`'s period starting at `start` (seconds; 0 for a one-time
/// request), as `wallet` blinds it.
fn obligation_of(wallet: &Paykit, request: &paykit_sdk::RequestRef, start: u64) -> [u8; 32] {
    paykit_lib::derive::request_obligation_blinded(
        &wallet.app().blind(&request.payee),
        &wallet.app().blind(&request.request_hash),
        start,
    )
}

/// Keep on `wallet` the record of `obligation`'s payments seen (`ps/`), naming each of
/// `seen`'s attempts, and beside each the facts holding its sighting from the source named
/// (`jf/`, a `PaidSource` as its record spells it), or no facts for `None`: as reading the
/// claim or the method leaves once the claim view and the SETTLED mark are both gone.
async fn mark_seen_paid(wallet: &mut Paykit, obligation: [u8; 32], seen: &[(&str, Option<&str>)]) {
    let attempts: Vec<_> = seen.iter().map(|(attempt, _)| *attempt).collect();
    let named = json!({ "v": 10, "d": { "attempts": attempts, "deadline": null } });
    let mut writes = vec![LocalWrite::Put {
        key: format!("ps/{}", b64(&obligation)).into_bytes(),
        value: serde_json::to_vec(&named).unwrap(),
    }];
    for (attempt, source) in seen {
        let Some(source) = source else { continue };
        let facts = json!({ "v": 10, "d": {
            "attempt_id": attempt, "proof": null, "paid_at_ms": null, "proof_msg_id": null,
            "method_failed": false, "failed_on_claim": false, "ask_again": false,
            "paid_seen": {
                "source": { "kind": source },
                "obligation": b64(&obligation),
                "first_seen_ms": 1
            },
            "ledger_dropped": false
        }});
        writes.push(LocalWrite::Put {
            key: format!("jf/{attempt}").into_bytes(),
            value: serde_json::to_vec(&facts).unwrap(),
        });
    }
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
}

const ATTEMPT: &str = "mAFdg5_0tVNjmrgiTUZW4g";
const OTHER_ATTEMPT: &str = "nAFdg5_0tVNjmrgiTUZW4g";

/// Keep a verified signed `done` of `request`'s obligation on `wallet`.
async fn mark_signed_done(wallet: &mut Paykit, request: &paykit_sdk::RequestRef) {
    let obligation = obligation_of(wallet, request, 0);
    mark_seen_paid(wallet, obligation, &[(ATTEMPT, Some("signed_done"))]).await;
}

/// The wallet at the count of bob's requests, and bob's next request, not received yet.
async fn at_the_count(w: &World) -> (Paykit, paykit_sdk::RequestRef) {
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    requests(w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    (wallet, request)
}

#[tokio::test]
async fn test_open_requests_request_seen_paid_by_history_beside_a_signed_done_recorded() {
    let w = World::new();
    let (mut wallet, request) = at_the_count(&w).await;
    let obligation = obligation_of(&wallet, &request, 0);
    mark_seen_paid(
        &mut wallet,
        obligation,
        &[
            (ATTEMPT, Some("paid_history")),
            (OTHER_ATTEMPT, Some("signed_done")),
        ],
    )
    .await;
    wallet.receive(None).await.unwrap();
    assert_written(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_request_seen_paid_only_by_history_left_out() {
    let w = World::new();
    let (mut wallet, request) = at_the_count(&w).await;
    // The method's history is no claim read: the request is judged on the rest, and left out.
    let obligation = obligation_of(&wallet, &request, 0);
    mark_seen_paid(&mut wallet, obligation, &[(ATTEMPT, Some("paid_history"))]).await;
    wallet.receive(None).await.unwrap();
    assert!(lacks_request(&wallet, &request).await);
    assert_eq!(told(&wallet).await.len(), 1);
}

#[tokio::test]
async fn test_open_requests_request_seen_paid_without_its_sighting_is_a_corrupt_store() {
    let w = World::new();
    let (mut wallet, request) = at_the_count(&w).await;
    // The record names an attempt with no facts: the store breaks its rule, and nothing is
    // judged on it. The client keeps the message, stored as refused by the store, and the
    // request is neither left out nor its sender told.
    let obligation = obligation_of(&wallet, &request, 0);
    mark_seen_paid(&mut wallet, obligation, &[(ATTEMPT, None)]).await;
    wallet.receive(None).await.unwrap();
    let parked = wallet.app_mut().parked_entries().await.unwrap();
    assert_eq!(parked.len(), 1);
    assert_eq!(
        parked[0].reason,
        pubky_dispatch_client::app::ParkReason::StoreRejected
    );
    assert!(told(&wallet).await.is_empty());
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"lo/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_open_requests_request_seen_signed_done_then_without_a_sighting_is_a_corrupt_store() {
    let w = World::new();
    let (mut wallet, request) = at_the_count(&w).await;
    // A valid signed `done` named first decides nothing alone: every attempt the record
    // names is read, and the next has no facts.
    let obligation = obligation_of(&wallet, &request, 0);
    mark_seen_paid(
        &mut wallet,
        obligation,
        &[(ATTEMPT, Some("signed_done")), (OTHER_ATTEMPT, None)],
    )
    .await;
    wallet.receive(None).await.unwrap();
    let parked = wallet.app_mut().parked_entries().await.unwrap();
    assert_eq!(parked.len(), 1);
    assert_eq!(
        parked[0].reason,
        pubky_dispatch_client::app::ParkReason::StoreRejected
    );
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_seen_signed_done_then_of_another_obligation_held() {
    let w = World::new();
    let (mut wallet, _other, request) =
        stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER, store()).await;
    // The record names a valid signed `done`, then an attempt whose facts are of another
    // obligation: the store breaks its rule, and the stored request stays stored.
    let obligation = obligation_of(&wallet, &request, 0);
    let another = obligation_of(&wallet, &request, 1_769_817_600);
    mark_seen_paid(
        &mut wallet,
        obligation,
        &[(ATTEMPT, Some("signed_done")), (OTHER_ATTEMPT, None)],
    )
    .await;
    mark_seen_paid(
        &mut wallet,
        another,
        &[(OTHER_ATTEMPT, Some("signed_done"))],
    )
    .await;
    assert!(wallet.receive(None).await.is_err());
    still_parked(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_recurring_request_with_a_period_seen_signed_done_written() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let body = json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "plan-1",
        "proposal_expires_at": pubky_dispatch_core::time::rfc3339(w.clock.now_ms() + 24 * HOUR_MS),
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" },
        "recurrence": {
            "anchor": "2026-01-31T00:00:00.000Z",
            "ends_at": null,
            "every": 1,
            "starts_at": "2026-01-31T00:00:00.000Z",
            "unit": "month"
        }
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
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    let parked = wallet.app_mut().parked_entries().await.unwrap();
    assert_eq!(parked.len(), 1);
    let request = paykit_sdk::RequestRef {
        payee: w.bob_id(),
        request_hash: parked[0].hash,
    };
    let other = w.wallet("other").await;
    requests(&w, &other, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    // A signed `done` of its first Billing Period, starting 2026-01-31.
    let obligation = obligation_of(&wallet, &request, 1_769_817_600);
    mark_seen_paid(&mut wallet, obligation, &[(ATTEMPT, Some("signed_done"))]).await;
    let mut other = other;
    other.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_written(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_request_with_its_obligation_seen_signed_done_recorded_past_the_count() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    // The wallet keeps a verified signed `done` of the obligation, and neither a claim view,
    // a SETTLED mark nor a journal entry of it: an attempt is shown.
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    mark_signed_done(&mut wallet, &request).await;
    wallet.receive(None).await.unwrap();
    assert_written(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_with_its_obligation_seen_signed_done_written_past_the_count(
) {
    let w = World::new();
    let (mut wallet, _other, request) =
        stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER, store()).await;
    mark_signed_done(&mut wallet, &request).await;
    wallet.receive(None).await.unwrap();
    assert_written(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_seen_paid_without_its_sighting_held_until_repaired() {
    let w = World::new();
    let (mut wallet, _other, request) =
        stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER, store()).await;
    // The record names an attempt with no facts: the store breaks its rule, the receive
    // fails, and the stored request is judged on none of it, neither written nor left out.
    let obligation = obligation_of(&wallet, &request, 0);
    mark_seen_paid(&mut wallet, obligation, &[(ATTEMPT, None)]).await;
    assert!(wallet.receive(None).await.is_err());
    still_parked(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
    // Once the facts are back, the signed `done` they hold counts, and the request is
    // written.
    mark_seen_paid(&mut wallet, obligation, &[(ATTEMPT, Some("signed_done"))]).await;
    wallet.receive(None).await.unwrap();
    assert_written(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_request_with_its_obligation_marked_settled_recorded_past_the_count() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    wallet.receive(None).await.unwrap();
    // The wallet holds the obligation's SETTLED mark and neither a claim view nor a journal
    // entry of it: an attempt is shown, so the request isn't left out.
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    mark_settled(&mut wallet, &request).await;
    wallet.receive(None).await.unwrap();
    assert_written(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_with_its_obligation_marked_settled_written_past_the_count(
) {
    let w = World::new();
    let (mut wallet, _other, request) =
        stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER, store()).await;
    mark_settled(&mut wallet, &request).await;
    wallet.receive(None).await.unwrap();
    assert_written(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_waits_while_the_spam_rule_holds_its_sender() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // The copy of the lists shows bob flagged: the stored request isn't judged, stays
    // stored, and nothing is told.
    lists.flag(&w.bob_id());
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    assert!(told(&wallet).await.is_empty());
    // Admitted again, it is judged: left out by bob's count, and told.
    lists.unflag(&w.bob_id());
    wallet.receive(None).await.unwrap();
    assert!(wallet.request(&request).await.is_err());
    assert_eq!(told(&wallet).await.len(), 1);
}

#[tokio::test]
async fn test_open_requests_stored_request_waits_while_the_flagged_copy_isnt_kept() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // Bob is flagged, and the wallet's copy of the flagged senders reads as not kept, as one
    // past its bound does: the stored request isn't judged, nor told.
    lists.flag(&w.bob_id());
    lists.flagged_unknown(true);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    assert!(told(&wallet).await.is_empty());
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_open_requests_stored_request_with_the_flagged_copy_past_its_bound_given_up() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER - 1,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // A copy that is never kept doesn't hold the request for good: it is given up at its 30
    // days, as any write not made, the host told.
    lists.flagged_unknown(true);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert!(lacks_request(&wallet, &request).await);
    assert!(wallet
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == paykit_sdk::NoticeKind::MessageGivenUp));
}

#[tokio::test]
async fn test_open_requests_stored_request_waits_while_the_lists_arent_read() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER - 1,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // The copy of the lists reads as a restore leaves it, not known to be complete: the
    // receive step would wait, and so does the stored request's later write. Outside a step
    // Paykit judges by its own read of the lists, which no restore or provider loss keeps.
    lists.lists_restored(true);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    lists.lists_restored(false);
    wallet.receive(None).await.unwrap();
    assert!(holds_request(&wallet, &request).await);
}

#[tokio::test]
async fn test_open_requests_stored_request_judged_by_the_flagged_senders_of_the_gaps_read() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER - 1,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // Bob is flagged in a read of the lists Paykit doesn't take: the client's own, whose
    // deny list gap is told with the same deny list. The stored request isn't judged on
    // the flagged senders of the read before it: the lists are read again first.
    lists.flag_from_next_copy(&w.bob_id());
    wallet.app_mut().allow_list().await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_waits_while_the_lists_dont_fit_a_commit() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER - 1,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // A gap is told while the lists are too large for one commit: neither the client's
    // copy nor this app's is taken from the gap's read, and the stored request waits.
    lists.lists_too_large(true);
    let _ = wallet.app_mut().allow_list().await;
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    // Once a read of the lists fits, the request is judged on it and recorded.
    lists.lists_too_large(false);
    wallet.receive(None).await.unwrap();
    assert!(holds_request(&wallet, &request).await);
}

#[tokio::test]
async fn test_open_requests_stored_request_given_up_at_its_days_while_the_lists_arent_read() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER - 1,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // Lists that are never read don't keep the request past its 30 days: it is given up
    // then, as any write not made, the host told.
    lists.lists_restored(true);
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    assert!(lacks_request(&wallet, &request).await);
    assert!(wallet
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == paykit_sdk::NoticeKind::MessageGivenUp));
}

#[tokio::test]
async fn test_open_requests_stored_request_held_while_an_own_unblock_isnt_shown() {
    let w = World::new();
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        0,
        store(),
        AppScopes::new().pay().manage_contacts().build().unwrap(),
    )
    .await;
    wallet.block(&w.bob_id()).await.unwrap();
    // The wallet's unblock of bob, after the floor's raise, and the receive's retry of it are
    // kept unanswered: the list still holds bob, so the spam rule still does.
    for after in [1, 0] {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/ops".into(),
                after,
            });
    }
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_judged_by_the_flagged_senders_the_host_read() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        0,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // Bob is flagged since the wallet last read the lists, and its host reads them: the
    // wallet keeps the flagged senders that read shows, so the stored request isn't
    // admitted by the copy read before.
    lists.flag_from_next_copy(&w.bob_id());
    wallet.allow_list().await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_open_requests_stored_request_held_while_a_stopped_receive_owes_the_lists() {
    let w = World::new();
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        0,
        store(),
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // Another own app blocks bob, and the host reads the lists through the client, which
    // owes Paykit the change. The next receive stops before the client tells it: the
    // stored request isn't judged on the copy this app kept before.
    let mut blocker = w
        .join_with(
            &w.alice,
            "blocker",
            AppScopes::new()
                .pay()
                .contacts()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    blocker.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().allow_list().await.unwrap();
    allow_unreachable(&w);
    let stopped = wallet.receive(None).await.unwrap();
    assert!(stopped.report.stopped);
    still_parked(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_open_requests_stored_request_held_while_an_unfinished_listing_owes_the_lists() {
    let w = World::new();
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        0,
        store(),
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // A `missed` item leaves a listing of the collections owed, which takes more than one
    // read. Another own app blocks bob, and the host reads the lists through the client.
    let earlier = w.alice.dispatch().tip_seq();
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    let mut blocker = w
        .join_with(
            &w.alice,
            "blocker",
            AppScopes::new()
                .pay()
                .contacts()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    crate::common::delay_listing_pages(&w.alice, earlier);
    wallet.receive(None).await.unwrap();
    blocker.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().allow_list().await.unwrap();
    // The next read's listing is unfinished: the client skips its owed calls and tells
    // nothing, and the read doesn't stop. The stored request isn't judged on the copy this
    // app kept before.
    // As a listing an upload makes the client owe, which marks none of this app's records
    // unlisted: the `missed` item's own mark goes.
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Delete {
                key: b"ml".to_vec(),
            }],
        )
        .await
        .unwrap();
    crate::common::delay_listing_pages(&w.alice, earlier);
    let unfinished = wallet.receive(None).await.unwrap();
    assert!(!unfinished.report.stopped);
    assert!(wallet.app().listing_owed().await.unwrap());
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
    // Once the listing finishes and the lists are told, the request is judged on them: bob
    // is blocked, and it stays stored.
    crate::common::finish_listing(&mut wallet).await;
    still_parked(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_open_requests_stored_request_held_while_this_app_finishes_the_listing_owing_the_lists(
) {
    let w = World::new();
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        0,
        store(),
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // A `missed` item leaves a listing of the collections owed, unfinished at the read.
    let earlier = w.alice.dispatch().tip_seq();
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    let mut blocker = w
        .join_with(
            &w.alice,
            "blocker",
            AppScopes::new()
                .pay()
                .contacts()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    stale_listing_page(&w, earlier);
    wallet.receive(None).await.unwrap();
    // Another own app blocks bob, and the host reads the lists through the client.
    blocker.block(&w.bob_id()).await.unwrap();
    wallet.app_mut().allow_list().await.unwrap();
    // This app's records listed under no certificate yet, as before its first listing ends:
    // after the client's read, which leaves its listing unfinished and tells nothing, the
    // receive lists them itself, and that finishes the client's listing. Nothing is owed
    // once the receive ends, yet the lists were never told.
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[
                LocalWrite::Delete {
                    key: b"ml".to_vec(),
                },
                LocalWrite::Delete {
                    key: b"lc".to_vec(),
                },
            ],
        )
        .await
        .unwrap();
    stale_listing_page(&w, earlier);
    let read = wallet.receive(None).await.unwrap();
    assert!(!read.report.stopped);
    assert!(read.report.more);
    assert!(read.records_unlisted.is_none(), "{read:?}");
    assert!(!wallet.app().listing_owed().await.unwrap());
    // The request isn't judged on the copy this app kept before.
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
    assert!(told(&wallet).await.is_empty());
    // The next read tells the lists: bob is blocked, and it stays stored.
    crate::common::finish_listing(&mut wallet).await;
    still_parked(&mut wallet, &request).await;
    assert!(told(&wallet).await.is_empty());
}

/// The next page of a listing answers under a head from before `earlier`'s newer
/// directory, which leaves the listing that reads it unfinished.
fn stale_listing_page(w: &World, earlier: u64) {
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Head {
            path: "records?collection".into(),
            at: Some(earlier),
            forked: false,
        });
}

/// The wallet's own `GET /allow` in its next read can't be reached.
fn allow_unreachable(w: &World) {
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/allow".into(),
            after: 0,
        });
}

/// The stored request waits, Unrecorded, with its entry still parked.
async fn still_parked(wallet: &mut Paykit, request: &paykit_sdk::RequestRef) {
    assert_eq!(
        wallet.request(request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_open_requests_stored_request_judged_by_the_host_read_flagged_while_allow_unreachable()
{
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        0,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // The host reads lists flagging bob; the next read of them can't be reached, so the
    // client's deny list gap isn't told: the stored request is still judged on what the
    // host's read showed.
    lists.flag_from_next_copy(&w.bob_id());
    wallet.allow_list().await.unwrap();
    allow_unreachable(&w);
    let _ = wallet.receive(None).await;
    still_parked(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_open_requests_stored_request_judged_by_the_host_read_deny_while_allow_unreachable() {
    let w = World::new();
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        0,
        store(),
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // Another own app blocks bob; the host reads the lists that deny him, and the next
    // read of them can't be reached.
    let mut blocker = w
        .join_with(
            &w.alice,
            "blocker",
            AppScopes::new()
                .pay()
                .contacts()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    blocker.block(&w.bob_id()).await.unwrap();
    wallet.allow_list().await.unwrap();
    allow_unreachable(&w);
    let _ = wallet.receive(None).await;
    still_parked(&mut wallet, &request).await;
}

#[tokio::test]
async fn test_open_requests_stored_request_given_up_at_its_days_while_the_lists_dont_fit() {
    let w = World::new();
    let lists = Arc::new(crate::common::ListsStore::default());
    let (mut wallet, _other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER - 1,
        Arc::clone(&lists) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // Lists too large for one commit through the request's 30 days: every receive goes
    // on, and the request is given up at its days, the host told.
    lists.lists_too_large(true);
    let _ = wallet.app_mut().allow_list().await;
    wallet.receive(None).await.unwrap();
    still_parked(&mut wallet, &request).await;
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(24 * HOUR_MS);
    wallet.receive(None).await.unwrap();
    // Given up: no longer a request of the wallet's, its entry left for the host.
    assert!(wallet.request(&request).await.is_err());
    assert!(wallet
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == paykit_sdk::NoticeKind::MessageGivenUp));
}

#[tokio::test]
async fn test_open_requests_stored_one_time_request_held_while_its_senders_raise_is_owed() {
    let w = World::new();
    let (mut wallet, mut other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER,
        store(),
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    // Another own app's unblock of bob left the wallet owing the block floor's raise. The
    // floor reads, so it needs no rewrite, but this receive's batches meet `409 conflict`,
    // the raise's retry included, as other apps writing meanwhile give them: the raise stays
    // owed (Paykit wire 5.6, Raising). Bob's one-time requests wait for it, at the count of
    // his requests too, rather than being left out.
    other
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    owe_raise_for_bob(&w, &mut wallet).await;
    for _ in 0..4 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_get("paykit", b"bf")
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Unrecorded
    );
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_one_time_request_counted_once_a_floor_that_doesnt_read_is_rewritten(
) {
    // Paykit wire 5.6, Rewriting the floor: a block floor that doesn't read needs rewriting,
    // and the wallet writes the rewrite at its receive with the raise it owes folded in, so
    // nothing is owed afterwards. Bob's stored request then waits for nothing and is judged
    // at the count: bob already has the most open requests a sender may have, so it is left
    // out and told, as any request over the count is (Paykit spec 8.1).
    let w = World::new();
    let (mut wallet, mut other, request) = stored_request_with(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER,
        store(),
        AppScopes::new().pay().contacts().build().unwrap(),
    )
    .await;
    other
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    owe_raise_for_bob(&w, &mut wallet).await;
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_get("paykit", b"bf")
        .await
        .unwrap()
        .is_none());
    assert!(wallet.request(&request).await.is_err());
    assert!(wallet.app_mut().parked_entries().await.unwrap().is_empty());
    assert_eq!(told(&wallet).await.len(), 1);
}

/// The identity's `block_floor` record.
fn floor_record(w: &World) -> pubky_dispatch_client::app::RecordTarget {
    pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            "paykit.block_floor",
            paykit_lib::collections::Collection::BlockFloor.fixed_policy(),
        ),
        &paykit_lib::derive::natural_key::block_floor(&w.alice_id()),
    )
}

/// The wallet owes the block floor's raise for bob, to now, as another own app's unblock of
/// him leaves it.
async fn owe_raise_for_bob(w: &World, wallet: &mut Paykit) {
    let pending = json!({ "v": 10, "d": {
        "to_ms": w.clock.now_ms(),
        "senders": [w.bob_id()]
    } });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: b"bf".to_vec(),
                value: serde_json::to_vec(&pending).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_open_requests_stored_request_left_out_through_a_crash_before_its_entry_goes() {
    let w = World::new();
    let failing = Arc::new(crate::common::FailingRecordReads::default());
    let (mut wallet, _other, request) = stored_request(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER,
        Arc::clone(&failing) as Arc<dyn pubky_dispatch_client::store::StateStore>,
    )
    .await;
    // Left out, notice and mark committed with the note marked placed; the entry's forget
    // fails, as a crash right before it would.
    failing.fail_forgets(true);
    wallet.receive(None).await.unwrap();
    assert_eq!(told(&wallet).await.len(), 1);
    assert!(lacks_request(&wallet, &request).await);
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
    // The next receive forgets the entry, never judging it again: told once, not recorded.
    failing.fail_forgets(false);
    wallet.receive(None).await.unwrap();
    assert!(wallet.app_mut().parked_entries().await.unwrap().is_empty());
    assert!(wallet.request(&request).await.is_err());
    assert_eq!(told(&wallet).await.len(), 1);
    assert!(lacks_request(&wallet, &request).await);
}

#[tokio::test]
async fn test_open_requests_stored_request_left_out_and_sent_again_while_its_entry_stays() {
    let w = World::new();
    let failing = Arc::new(crate::common::FailingRecordReads::default());
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&failing) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    let mut other = w.wallet("other").await;
    requests(&w, &other, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    other.receive(None).await.unwrap();
    // Left out; its entry's forget fails, as a crash right before it would, so the entry
    // stays parked.
    failing.fail_forgets(true);
    wallet.receive(None).await.unwrap();
    failing.fail_forgets(false);
    assert_eq!(told(&wallet).await.len(), 1);
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
    // A slot frees and the shop sends the same message again before the entry goes: the
    // receive step judges the copy first, and it stays left out.
    let paid = other.requests().await.unwrap()[0].request;
    other
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    send_request_again(&w, &mut shop, &request).await;
    wallet.receive(None).await.unwrap();
    assert!(lacks_request(&wallet, &request).await);
    assert!(wallet.app_mut().parked_entries().await.unwrap().is_empty());
    assert_eq!(told(&wallet).await.len(), 1);
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"lo/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_left_out_stays_out_across_a_backup() {
    let w = World::new();
    let failing = Arc::new(crate::common::FailingRecordReads::default());
    let (mut wallet, mut other, request) = stored_request(
        &w,
        MAX_OPEN_REQUESTS_PER_SENDER,
        Arc::clone(&failing) as Arc<dyn pubky_dispatch_client::store::StateStore>,
    )
    .await;
    // Left out; its entry's forget fails, and a backup is taken before the entry goes.
    failing.fail_forgets(true);
    wallet.receive(None).await.unwrap();
    assert_eq!(told(&wallet).await.len(), 1);
    assert_eq!(wallet.app_mut().parked_entries().await.unwrap().len(), 1);
    let backup = wallet.backup().await.unwrap();
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    drop(wallet);
    // A slot frees before the restore: the restored app, told of the entry again, doesn't
    // judge the request again, and forgets it.
    let paid = other.requests().await.unwrap()[0].request;
    other
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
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
    restored.finish_restore().await.unwrap();
    restored.receive(None).await.unwrap();
    assert!(restored
        .app_mut()
        .parked_entries()
        .await
        .unwrap()
        .is_empty());
    assert!(lacks_request(&restored, &request).await);
    assert!(restored.request(&request).await.is_err());
    assert_eq!(told(&restored).await.len(), 1);
    assert!(restored
        .app()
        .protocol_scan("paykit", b"lo/")
        .await
        .unwrap()
        .is_empty());
}

/// Whether the wallet's index holds any of the entries [`seed_counted`] wrote, `seeded`.
async fn holds_seeded(wallet: &Paykit, seeded: &[Vec<u8>]) -> bool {
    wallet
        .app()
        .protocol_scan("paykit", b"oc/")
        .await
        .unwrap()
        .into_iter()
        .any(|(key, _)| seeded.contains(&key))
}

fn allowance_terms() -> paykit_lib::allowances::AllowanceTerms {
    paykit_lib::allowances::AllowanceTerms::from_json(&json!({
        "asset": "btc",
        "per_payment_amount": { "minimum": "0.0001", "maximum": "0.01" },
        "period_limits": [],
        "lifetime_amount_limit": "0.10",
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap()
}

#[tokio::test]
async fn test_open_requests_allowee_left_out_of_the_total_while_its_allowance_is_in_force() {
    let w = World::new();
    let mut wallet = w
        .join(
            &w.alice,
            "wallet",
            AppScopes::new().pay().allowance().build().unwrap(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new().request().allowance().build().unwrap(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    // Alice's executor app accepts and ends her Allowances.
    let mut executor = w
        .join(
            &w.alice,
            "executor",
            AppScopes::new().allowance_execute().build().unwrap(),
        )
        .await;
    executor.app_mut().invite(&w.bob_id()).await.unwrap();
    // Bob asks to be paid under an Allowance; alice, the Allower, hasn't accepted it yet.
    shop.propose_allowance(
        w.alice_id(),
        paykit_sdk::AllowanceRole::Allowee,
        allowance_terms(),
    )
    .await
    .unwrap();
    wallet.receive(None).await.unwrap();
    let record = wallet.allowances().await.unwrap()[0].record;
    let (_senders, _kept) = fill_total(&w, &mut wallet).await;
    // Not accepted: bob is under the total, and his request is left out by it.
    requests(&w, &wallet, 1, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS);
    let notices = told(&wallet).await;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].request_count, Some(RequestCount::AllSenders));
    wallet.acknowledge_notice(&notices[0].id).await.unwrap();
    // In force, bob is bound by his own count alone.
    executor.receive(None).await.unwrap();
    executor
        .accept_executable_allowance(&record, UserConfirmed::new())
        .await
        .unwrap();
    requests(&w, &wallet, 2, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS + 2);
    // Ended, his counted requests add to the total, and his next one is left out by it.
    w.clock.advance_ms(1_000);
    executor.end_allowance(&record).await.unwrap();
    requests(&w, &wallet, 1, "c");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS + 2);
    let notices = told(&wallet).await;
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].request_count, Some(RequestCount::AllSenders));
}

#[tokio::test]
async fn test_open_requests_sender_the_deny_list_copy_holds_left_out_of_the_total() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    let _shop = w.shop().await;
    let (senders, _kept) = fill_total(&w, &mut wallet).await;
    requests(&w, &wallet, 1, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS);
    // Another own app blocks one of them: the wallet's copy of the lists shows it, with no
    // mark of its own, and the total leaves that sender out.
    contacts.block(&senders[0]).await.unwrap();
    wallet.receive(None).await.unwrap();
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS + 1);
    assert!(wallet
        .app()
        .protocol_get("paykit", format!("bk/{}", b64(&senders[0])).as_bytes())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn test_open_requests_recurring_request_left_out_as_the_129th() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    let body = json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "plan-1",
        "proposal_expires_at": pubky_dispatch_core::time::rfc3339(w.clock.now_ms() + 24 * HOUR_MS),
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" },
        "recurrence": {
            "anchor": "2026-01-31T00:00:00.000Z",
            "ends_at": null,
            "every": 1,
            "starts_at": "2026-01-31T00:00:00.000Z",
            "unit": "month"
        }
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
    wallet.receive(None).await.unwrap();
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.len(), MAX_OPEN_REQUESTS_PER_SENDER);
    assert!(views.iter().all(|v| !v.recurring));
    assert_eq!(told(&wallet).await.len(), 1);
}

#[tokio::test]
async fn test_open_requests_entries_of_records_gone_after_a_missed_item_dropped_at_the_count() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    requests(&w, &wallet, 1, "a");
    wallet.receive(None).await.unwrap();
    // Entries of records the app no longer holds.
    let seeded = seed_counted(
        &mut wallet,
        &[w.bob_id()],
        MAX_OPEN_REQUESTS_PER_SENDER,
        w.clock.now_ms(),
    )
    .await;
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    crate::common::finish_listing(&mut wallet).await;
    // The index shows bob's count reached; the records read again show one, so the entries
    // of records gone are dropped and the request is recorded.
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, 2);
    assert!(told(&wallet).await.is_empty());
    assert!(!holds_seeded(&wallet, &seeded).await);
    assert_eq!(
        wallet
            .app()
            .protocol_scan("paykit", b"oc/")
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn test_open_requests_entries_of_records_gone_after_a_provider_loss_dropped_at_the_count() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let seeded = seed_counted(
        &mut wallet,
        &[w.bob_id()],
        MAX_OPEN_REQUESTS_PER_SENDER,
        w.clock.now_ms(),
    )
    .await;
    w.clock.advance_ms(60_000);
    crate::provider_loss::declare_loss(&w);
    let uncertain_until_ms = crate::provider_loss::follow_loss(&mut wallet).await;
    let now = w.clock.now_ms();
    w.clock
        .advance_ms(uncertain_until_ms.saturating_sub(now) + 6 * HOUR_MS);
    let held = recorded(&wallet).await;
    request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, held + 1);
    assert!(told(&wallet).await.is_empty());
    assert!(!holds_seeded(&wallet, &seeded).await);
}

#[tokio::test]
async fn test_open_requests_restore_in_place_keeps_the_latest_notice_time() {
    let w = World::new();
    let kept = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&kept)).await;
    let mut shop = w.shop().await;
    // Each comes before what follows it, so paying it ends its own count alone.
    let first_paid = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    w.clock.advance_ms(1);
    let second_paid = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    w.clock.advance_ms(1);
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER - 2, "a");
    wallet.receive(None).await.unwrap();
    requests(&w, &wallet, 1, "b");
    wallet.receive(None).await.unwrap();
    let first = told(&wallet).await;
    assert_eq!(first.len(), 1);
    let backup = wallet.backup().await.unwrap();
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    // After the backup, at the same service time: the first notice is acknowledged, a slot
    // frees and fills, and a second notice is raised and acknowledged.
    wallet.acknowledge_notice(&first[0].id).await.unwrap();
    wallet
        .pay_request(&first_paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    requests(&w, &wallet, 1, "c");
    wallet.receive(None).await.unwrap();
    requests(&w, &wallet, 1, "d");
    wallet.receive(None).await.unwrap();
    let second = told(&wallet).await;
    assert_eq!(second.len(), 1);
    wallet.acknowledge_notice(&second[0].id).await.unwrap();
    drop(wallet);
    // The backup restored in place: the replayed first notice is acknowledged, another app
    // pays a request, the slot fills, and a third notice is raised. It is its own: acknowledging the second
    // again leaves it.
    let mut restored = Paykit::restore(
        w.env(&w.alice, kept),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    restored.receive(None).await.unwrap();
    for notice in told(&restored).await {
        restored.acknowledge_notice(&notice.id).await.unwrap();
    }
    let mut payer = w.wallet("payer").await;
    payer.receive(None).await.unwrap();
    payer
        .pay_request(&second_paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    requests(&w, &restored, 1, "e");
    restored.receive(None).await.unwrap();
    requests(&w, &restored, 1, "f");
    restored.receive(None).await.unwrap();
    let third = told(&restored).await;
    assert_eq!(third.len(), 1);
    assert!(third[0].raised_at_ms > second[0].raised_at_ms);
    let _ = restored.acknowledge_notice(&second[0].id).await;
    assert_eq!(told(&restored).await.len(), 1);
}

#[tokio::test]
async fn test_open_requests_left_out_mark_without_its_entry_dropped_after_a_restore() {
    let w = World::new();
    let failing = Arc::new(crate::common::FailingRecordReads::default());
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().build().unwrap(),
            PaykitConfig::default(),
            Arc::clone(&failing) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    let mut other = w.wallet("other").await;
    requests(&w, &other, MAX_OPEN_REQUESTS_PER_SENDER, "a");
    other.receive(None).await.unwrap();
    failing.fail_forgets(true);
    wallet.receive(None).await.unwrap();
    failing.fail_forgets(false);
    let marks = wallet.app().protocol_scan("paykit", b"lo/").await.unwrap();
    assert_eq!(marks.len(), 1);
    wallet.receive(None).await.unwrap();
    assert!(wallet.app_mut().parked_entries().await.unwrap().is_empty());
    // A backup taken after the entry was forgotten and before its note and mark went: it
    // carries the mark alone.
    let writes: Vec<_> = marks
        .into_iter()
        .map(|(key, value)| pubky_dispatch_client::app::LocalWrite::Put { key, value })
        .collect();
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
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
    restored.finish_restore().await.unwrap();
    restored.receive(None).await.unwrap();
    assert!(restored
        .app()
        .protocol_scan("paykit", b"lo/")
        .await
        .unwrap()
        .is_empty());
    // A slot frees and the same message comes again: the restored client holds its pair
    // processed, so the copy is a duplicate, and nothing opens a record for it (Paykit spec
    // 8.1, "Requests not yet accepted").
    let paid = other.requests().await.unwrap()[0].request;
    other
        .pay_request(&paid, PayOptions::default())
        .await
        .outcome
        .unwrap();
    restored.receive(None).await.unwrap();
    send_request_again(&w, &mut shop, &request).await;
    let report = restored.receive(None).await.unwrap().report;
    assert!(
        report
            .events
            .iter()
            .any(|e| matches!(e, pubky_dispatch_client::app::AppEvent::Duplicate { .. })),
        "{:?}",
        report.events
    );
    assert!(lacks_request(&restored, &request).await);
}

#[tokio::test]
async fn test_open_requests_left_out_sweep_failing_leaves_reconcile_open_until_finished_again() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let backup = wallet.backup().await.unwrap();
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    drop(wallet);
    let failing = Arc::new(crate::common::FailingRecordReads::default());
    let mut restored = Paykit::restore(
        w.env(
            &w.alice,
            Arc::clone(&failing) as Arc<dyn pubky_dispatch_client::store::StateStore>,
        ),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    restored.reconcile().await.unwrap();
    // The sweep of the left-out marks fails: reconcile mode stays open, and the next finish
    // sweeps and ends it.
    failing.fail_next_scan(b"lo/");
    assert!(restored.finish_restore().await.is_err());
    assert!(restored.app().reconcile_mode());
    restored.finish_restore().await.unwrap();
    assert!(!restored.app().reconcile_mode());
}

#[tokio::test]
async fn test_open_requests_restore_in_place_keeps_no_entry_of_the_installation() {
    let w = World::new();
    let kept = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&kept)).await;
    let _shop = w.shop().await;
    requests(&w, &wallet, 1, "a");
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    // After the backup, the installation holds entries of records gone.
    let seeded = seed_counted(
        &mut wallet,
        &[w.bob_id()],
        MAX_OPEN_REQUESTS_PER_SENDER,
        w.clock.now_ms(),
    )
    .await;
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, kept),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert!(!holds_seeded(&restored, &seeded).await);
    restored.reconcile().await.unwrap();
    restored.finish_restore().await.unwrap();
    requests(&w, &restored, 1, "b");
    restored.receive(None).await.unwrap();
    assert_eq!(recorded(&restored).await, 2);
}

/// Bob's shop sends alice a one-time request, a millisecond after everything before it, and
/// `wallet` takes and pays it.
async fn pay_one(w: &World, shop: &mut Paykit, wallet: &mut Paykit) {
    w.clock.advance_ms(1);
    let request = request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
}

/// 127 requests of bob's `wallet` leaves unpaid, and a later one it pays.
async fn pay_the_latest_of_128(w: &World, shop: &mut Paykit, wallet: &mut Paykit) {
    requests(w, wallet, MAX_OPEN_REQUESTS_PER_SENDER - 1, "a");
    pay_one(w, shop, wallet).await;
    assert_eq!(recorded(wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
}

/// None of bob's requests `app` holds counts, all accepted no later than the latest one alice
/// paid or accepted: it records 128 later ones, and leaves the 129th out.
async fn assert_counts_since_the_last_paid(w: &World, app: &mut Paykit) {
    let before = recorded(app).await;
    w.clock.advance_ms(1);
    requests(w, app, MAX_OPEN_REQUESTS_PER_SENDER, "later");
    app.receive(None).await.unwrap();
    assert_eq!(recorded(app).await, before + MAX_OPEN_REQUESTS_PER_SENDER);
    assert!(told(app).await.is_empty());
    requests(w, app, 1, "past");
    app.receive(None).await.unwrap();
    assert_eq!(recorded(app).await, before + MAX_OPEN_REQUESTS_PER_SENDER);
    assert_eq!(told(app).await.len(), 1);
}

/// The entries of counted requests the wallet's index holds.
async fn indexed(wallet: &Paykit) -> usize {
    wallet
        .app()
        .protocol_scan("paykit", b"oc/")
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn test_open_requests_buyer_paying_one_checkout_of_six_never_held_up() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // Six checkouts at a time, the last one paid: 150 stay unpaid within 30 days.
    for round in 1..=30 {
        w.clock.advance_ms(1);
        requests(&w, &wallet, 5, &format!("round-{round}"));
        pay_one(&w, &mut shop, &mut wallet).await;
        assert_eq!(recorded(&wallet).await, 6 * round);
    }
    assert!(told(&wallet).await.is_empty());
    // The index holds no more than the limit: a count reached drops what the payments cover.
    assert!(indexed(&wallet).await <= MAX_OPEN_REQUESTS_PER_SENDER);
}

#[tokio::test]
async fn test_open_requests_paid_request_ends_the_count_of_the_earlier_ones_only() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pay_the_latest_of_128(&w, &mut shop, &mut wallet).await;
    assert_counts_since_the_last_paid(&w, &mut wallet).await;
    // The entries of the earlier ones are gone from the index; their records stay.
    assert_eq!(indexed(&wallet).await, MAX_OPEN_REQUESTS_PER_SENDER);
}

#[tokio::test]
async fn test_open_requests_older_request_paid_later_keeps_the_latest_paid_one() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let older = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    w.clock.advance_ms(1);
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER - 2, "a");
    pay_one(&w, &mut shop, &mut wallet).await;
    wallet
        .pay_request(&older, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert_counts_since_the_last_paid(&w, &mut wallet).await;
}

#[tokio::test]
async fn test_open_requests_subscription_the_user_accepts_ends_the_earlier_count() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER - 1, "a");
    w.clock.advance_ms(1);
    let request = request_from(
        &mut shop,
        w.alice_id(),
        crate::periods::monthly(w.clock.now_ms(), None),
    )
    .await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    assert_counts_since_the_last_paid(&w, &mut wallet).await;
}

#[tokio::test]
async fn test_open_requests_paid_request_ends_the_earlier_count_after_a_restart() {
    let w = World::new();
    let kept = store();
    let mut wallet = w.wallet_on("wallet", Arc::clone(&kept)).await;
    let mut shop = w.shop().await;
    pay_the_latest_of_128(&w, &mut shop, &mut wallet).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let mut wallet = w
        .load_with(
            &w.alice,
            kept,
            app_id,
            Arc::clone(&w.clock),
            PaykitConfig::default(),
        )
        .await;
    assert_counts_since_the_last_paid(&w, &mut wallet).await;
}

#[tokio::test]
async fn test_open_requests_paid_request_ends_the_earlier_count_after_a_restore() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    // The backup is from before the payment: only the listed records show it.
    let backup = wallet.backup().await.unwrap();
    let backup = PaykitBackup::from_bytes(&backup.to_bytes().unwrap()).unwrap();
    pay_the_latest_of_128(&w, &mut shop, &mut wallet).await;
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
    restored.finish_restore().await.unwrap();
    assert_counts_since_the_last_paid(&w, &mut restored).await;
}

#[tokio::test]
async fn test_open_requests_request_another_own_app_paid_ends_the_earlier_count() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut other = w.wallet("other").await;
    let mut shop = w.shop().await;
    pay_the_latest_of_128(&w, &mut shop, &mut wallet).await;
    // The other app takes the wallet's records, the paid one among them.
    other.receive(None).await.unwrap();
    assert_counts_since_the_last_paid(&w, &mut other).await;
}

#[tokio::test]
async fn test_open_requests_paid_request_ends_the_earlier_count_after_a_provider_loss() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    pay_the_latest_of_128(&w, &mut shop, &mut wallet).await;
    w.clock.advance_ms(60_000);
    crate::provider_loss::declare_loss(&w);
    let uncertain_until_ms = crate::provider_loss::follow_loss(&mut wallet).await;
    let now = w.clock.now_ms();
    w.clock
        .advance_ms(uncertain_until_ms.saturating_sub(now) + 6 * HOUR_MS);
    // The 127 left unpaid would leave room for one more request only.
    let held = recorded(&wallet).await;
    for value in ["2", "3"] {
        request_from(&mut shop, w.alice_id(), draft(value, w.clock.now_ms())).await;
    }
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, held + 2);
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_stored_request_written_once_the_count_is_ended_by_a_paid_one() {
    let w = World::new();
    let (mut wallet, mut other, request) =
        stored_request(&w, MAX_OPEN_REQUESTS_PER_SENDER, store()).await;
    // The other app pays one of the 128 it holds, all accepted at one time: none of them
    // counts any more. It records a later one, with which the 127 unpaid would reach the
    // count.
    let held = other.requests().await.unwrap().into_iter().next().unwrap();
    other
        .pay_request(&held.request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    w.clock.advance_ms(1);
    requests(&w, &other, 1, "later");
    other.receive(None).await.unwrap();
    assert_eq!(recorded(&other).await, MAX_OPEN_REQUESTS_PER_SENDER + 1);
    wallet.receive(None).await.unwrap();
    assert!(holds_request(&wallet, &request).await);
    assert!(told(&wallet).await.is_empty());
}

#[tokio::test]
async fn test_open_requests_requests_before_a_paid_one_leave_the_total() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _shop = w.shop().await;
    let (senders, _kept) = fill_total(&w, &mut wallet).await;
    requests(&w, &wallet, 1, "a");
    wallet.receive(None).await.unwrap();
    assert_eq!(recorded(&wallet).await, MAX_OPEN_REQUESTS);
    assert_eq!(
        told(&wallet).await[0].request_count,
        Some(RequestCount::AllSenders)
    );
    // One of the four is paid, the last of its 128: they leave the total, which has room for
    // 128 of bob's again.
    let paid = wallet
        .requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|view| view.request.payee == senders[0])
        .max_by_key(|view| view.created_at_ms)
        .unwrap();
    wallet
        .pay_request(&paid.request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    requests(&w, &wallet, MAX_OPEN_REQUESTS_PER_SENDER, "b");
    wallet.receive(None).await.unwrap();
    assert_eq!(
        recorded(&wallet).await,
        MAX_OPEN_REQUESTS + MAX_OPEN_REQUESTS_PER_SENDER
    );
}
