//! Messages dropped for the user's block come back once the sender is unblocked (Paykit
//! spec 8.1, "Blocked counterparties"; Paykit wire 4.1): dropped as never processed, marked,
//! asked for again, and a request that comes back is held for the user.

use std::sync::Arc;

use paykit_sdk::{AppScopes, NoticeKind, Paykit, PaykitConfig};
use pubky_dispatch_client::app::Initiator;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::transport::Transport;
use pubky_dispatch_core::message::MessagePlaintext;

use crate::common::{
    asked, draft, received_request, refuse_writes, request_from, store, FinishRestore, ListsStore,
    ReadHook, World,
};
use crate::stored::kept;

const MINUTE_MS: u64 = 60_000;

fn assert_paykit_backup_error(bytes: &[u8], expected: &str) {
    let paykit = paykit_sdk::PaykitBackup::from_bytes(bytes).unwrap_err();
    assert!(
        matches!(
            &paykit,
            paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::InvalidData(message)
            ) if message == expected
        ),
        "{paykit:?}"
    );
}

fn assert_backup_error(bytes: &[u8], expected: &str) {
    let base = pubky_dispatch_client::app::AppBackup::from_bytes(bytes).unwrap_err();
    assert!(
        matches!(
            &base,
            pubky_dispatch_client::app::AppError::InvalidData(message) if message == expected
        ),
        "{base:?}"
    );
    assert_paykit_backup_error(bytes, expected);
}

/// The members of the client's `AppBackup`, in the order its positional form lists them.
const BACKUP_FIELDS: [&str; 48] = [
    "v",
    "meta",
    "keys",
    "cert",
    "cert_evidence",
    "record",
    "accepted",
    "naming",
    "naming_part",
    "scope_keys",
    "own_doc",
    "receive_keys",
    "known",
    "rotation",
    "device",
    "cursor",
    "chain",
    "chain_at",
    "chain_batches",
    "departed",
    "bundle",
    "stored_next",
    "waiting",
    "deletions",
    "put_backs",
    "record_settlements",
    "peers",
    "loss_lists",
    "loss_answers",
    "finished_list_upload",
    "duties",
    "duties_left_behind",
    "cert_refused",
    "taken_ms",
    "taken_service_ms",
    "outbox",
    "outbox_left_out",
    "held_counterparties",
    "held_messages",
    "restore_held_messages",
    "record_expiries",
    "record_members",
    "record_changes",
    "layers",
    "beyond_cursor",
    "owed",
    "seen_marks",
    "seen_marks_incomplete",
];

/// The position of `field` in the positional form of a backup.
fn backup_position(field: &str) -> usize {
    BACKUP_FIELDS
        .iter()
        .position(|name| *name == field)
        .unwrap()
}

fn backup_sequence(encoded: &serde_json::Value) -> serde_json::Value {
    let object = encoded.as_object().unwrap();
    serde_json::Value::Array(
        BACKUP_FIELDS
            .into_iter()
            .map(|field| {
                object.get(field).cloned().unwrap_or_else(|| match field {
                    "cert_evidence" | "accepted" | "beyond_cursor" => serde_json::Value::Null,
                    "record_changes" => serde_json::json!({ "accepts": null, "policies": {} }),
                    _ => serde_json::json!([]),
                })
            })
            .collect(),
    )
}

/// Alice's wallet holding `paykit_pay` and `paykit_manage_contacts`, on `store`, inviting bob.
pub(crate) async fn contacts_wallet(w: &World, store: Arc<dyn StateStore>) -> Paykit {
    contacts_wallet_with(w, store, PaykitConfig::default()).await
}

/// [`contacts_wallet`], with `config`.
async fn contacts_wallet_with(
    w: &World,
    store: Arc<dyn StateStore>,
    config: PaykitConfig,
) -> Paykit {
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new().pay().manage_contacts().build().unwrap(),
            config,
            store,
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    wallet
}

/// How many lost-messages notices `app` shows.
async fn lost_count(app: &Paykit) -> usize {
    app.notices()
        .await
        .unwrap()
        .iter()
        .filter(|n| n.kind == NoticeKind::BlockedMessagesLost)
        .count()
}

/// Bob's request dropped for the block, bob unblocked, asked, and the request back.
async fn came_back(w: &World, wallet: &mut Paykit, shop: &mut Paykit) {
    dropped_for_the_block(w, wallet, shop).await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(wallet, &w.bob_id()).await.len(), 1);
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
}

/// The marks of messages dropped for a block that `app` keeps.
async fn block_marks(app: &Paykit) -> usize {
    app.app()
        .protocol_scan("paykit", b"bd/")
        .await
        .unwrap()
        .len()
}

/// How many of the payer records `app` holds carry `manual_only`.
async fn held_for_the_user_count(app: &Paykit) -> usize {
    let records = app.app().records_of("paykit.payer_activity").await.unwrap();
    records
        .iter()
        .filter(|record| {
            record.content.value().is_some_and(|value| {
                serde_json::from_slice::<serde_json::Value>(value)
                    .map(|v| v["manual_only"] == serde_json::Value::Bool(true))
                    .unwrap_or(false)
            })
        })
        .count()
}

/// Whether a payer record `app` holds carries `manual_only`.
async fn held_for_the_user(app: &Paykit) -> bool {
    held_for_the_user_count(app).await > 0
}

/// Bob's request reaches alice's inbox, then she blocks him through the client: her wallet
/// drops it for the block, as never processed.
async fn dropped_for_the_block(w: &World, wallet: &mut Paykit, shop: &mut Paykit) {
    request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 1);
    assert_eq!(block_marks(wallet).await, 1);
}

#[tokio::test]
async fn test_blocked_return_request_comes_back_held_for_the_user() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    // Blocked, bob is asked nothing.
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    // Unblocked, and a read of the lists shows it: he is asked to send it again.
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    // His shop answers; the request comes back, taken as new, and held for the user.
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
    assert!(held_for_the_user(&wallet).await);
    // The host sees that it is paid only by hand.
    assert!(wallet.requests().await.unwrap()[0].manual_only);
    // A request bob makes later, after the block's messages, isn't held.
    w.clock.advance_ms(60 * MINUTE_MS);
    request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 2);
    assert_eq!(held_for_the_user_count(&wallet).await, 1);
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.iter().filter(|v| v.manual_only).count(), 1);
}

#[tokio::test]
async fn test_blocked_return_request_not_held_when_it_wasnt_dropped() {
    // A request no block dropped opens its record as any other: no `manual_only`.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
    assert!(!held_for_the_user(&wallet).await);
}

#[tokio::test]
async fn test_blocked_return_flagged_sender_only_counted() {
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut wallet = contacts_wallet(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    lists.flag(&w.bob_id());
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 1);
    // Counted only: no mark, nothing asked later.
    assert_eq!(block_marks(&wallet).await, 0);
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
}

#[tokio::test]
async fn test_blocked_return_flagged_and_blocked_asked_only_once_neither() {
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut wallet = contacts_wallet(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    lists.flag(&w.bob_id());
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 1);
    // Unblocked but still flagged: a copy sent again would be counted only, so no ask.
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lr")
        .await
        .unwrap()
        .is_some());
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    // No longer flagged either, at a later read of the lists: he is asked.
    lists.unflag(&w.bob_id());
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_return_flagged_state_unknown_holds_the_ask() {
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut wallet = contacts_wallet(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    // Unblocked, but whether bob is flagged isn't known: no ask.
    lists.flagged_unknown(true);
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    // Known again: he is asked.
    lists.flagged_unknown(false);
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_return_own_unblock_unanswered_asks_nothing() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    // The wallet unblocks bob while its Dispatch doesn't answer: the lists still show him
    // blocked. The own unblock isn't enough to ask for his messages, the permissive
    // direction: no ask.
    // One for the unblock's own call, one for the receive's call again.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
    }
    let error = wallet.unblock(&w.bob_id()).await.unwrap_err();
    assert!(floor_waits(&wallet, &error).await);
    w.clock.advance_ms(11 * MINUTE_MS);
    let _ = wallet.receive(None).await;
    // No ask queued, delivered or not: the unfinished raise didn't write the unblock.
    let mark = format!("bd/{}", pubky_dispatch_core::enc::b64(&w.bob_id()));
    let mark: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", mark.as_bytes())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(mark["d"]["queued"].is_null(), "{mark}");
    assert!(mark["d"]["asked_at_ms"].is_null(), "{mark}");
    // No unblock was submitted before the raise applied.
    let own_unblock = format!("bk/{}", pubky_dispatch_core::enc::b64(&w.bob_id()));
    assert!(wallet
        .app()
        .protocol_get("paykit", own_unblock.as_bytes())
        .await
        .unwrap()
        .is_none());
    assert!(wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
}

#[tokio::test]
async fn test_blocked_return_mark_past_its_30_days_told_lost() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    // Still blocked past the 30 days bob keeps it: it can no longer come back, and the
    // host is told, once, with no content.
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS + 11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 0);
    let notices = wallet.notices().await.unwrap();
    let lost: Vec<_> = notices
        .iter()
        .filter(|n| n.kind == NoticeKind::BlockedMessagesLost)
        .collect();
    assert_eq!(lost.len(), 1, "{notices:?}");
    assert_eq!(lost[0].counterparty, Some(w.bob_id()));
    assert!(lost[0].lost_from_ms.is_some() && lost[0].lost_until_ms.is_some());
    // Unblocked then, bob is asked nothing.
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    // Acknowledged, it goes.
    wallet.acknowledge_notice(&lost[0].id).await.unwrap();
    assert!(wallet
        .notices()
        .await
        .unwrap()
        .iter()
        .all(|n| n.kind != NoticeKind::BlockedMessagesLost));
}

#[tokio::test]
async fn test_blocked_return_restore_marks_every_blocked_counterparty() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let _shop = w.shop().await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let mut restored = restored;
    // The first read of the lists after the restore marks bob, blocked, from the backup's
    // time on.
    crate::common::restore_with_unknown_cursor(&mut restored).await;
    restored.receive(None).await.unwrap();
    assert_eq!(block_marks(&restored).await, 1);
    assert_eq!(
        shared_floor(&restored).await,
        restored.app().highest_service_time()
    );
}

#[tokio::test]
async fn test_blocked_return_missed_window_marks_every_blocked_counterparty() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 0);
    // The inbox lost entries in a window while bob was blocked: any may have been his, so
    // he is marked over that window.
    let now = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, now - 1_000, now + MINUTE_MS);
    wallet.receive(None).await.unwrap();
    // The window is kept, and applied at the next read of the lists.
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 1);
    assert_eq!(shared_floor(&wallet).await, Some(now));
    // Still blocked, nothing is asked; unblocked, he is asked over that window.
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let asks = asked(&wallet, &w.bob_id()).await;
    assert_eq!(asks.len(), 1, "{asks:?}");
    let (from, until) = asks[0];
    assert!(from.is_some_and(|from| from <= now - 1_000), "{asks:?}");
    assert!(until.is_some_and(|until| until >= now), "{asks:?}");
}

#[tokio::test]
async fn test_blocked_return_missed_floor_uses_the_window_end_only_when_a_sender_is_marked() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.receive(None).await.unwrap();
    let start = w.clock.now_ms();
    w.clock.advance_ms(MINUTE_MS);
    w.alice.dispatch().push_missed(1, start, start + 1_000);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 0);
    assert_eq!(shared_floor(&wallet).await, None);

    wallet.block(&w.bob_id()).await.unwrap();
    let end = w.clock.now_ms();
    w.clock.advance_ms(MINUTE_MS);
    w.alice.dispatch().push_missed(1, start, end);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 1);
    assert_eq!(shared_floor(&wallet).await, Some(end));
}

#[tokio::test]
async fn test_blocked_return_window_widened_by_the_pass_read_is_not_expired_with_the_old_mark() {
    // Bob stays blocked, and his mark is about to expire. In one receive the inbox tells of a
    // window of entries it lost, and carol's mark, ready to ask, makes the pass read the
    // lists: that read applies the window to bob's mark, which now runs to the window's end.
    // The pass then judges the mark as it is kept after the read: it isn't expired by the
    // times it held before, so the window can still be asked for once bob is unblocked.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut shop = w.shop().await;
    let mut carol_shop = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    assert_eq!(block_marks(&wallet).await, 1);
    // Half an hour before bob's mark expires, carol's request is dropped for a block too,
    // and she is unblocked.
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS - 30 * MINUTE_MS);
    request_from(&mut carol_shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 2);
    wallet.unblock(&w.carol_id()).await.unwrap();
    // Past the expiry of bob's mark as it stands, the inbox tells of the lost window.
    w.clock.advance_ms(31 * MINUTE_MS);
    let now = w.clock.now_ms();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.carol_id()).await.len(), 1);
    // Bob's mark is kept with the window, and nothing is told as lost.
    assert_eq!(block_marks(&wallet).await, 2);
    assert_eq!(lost_count(&wallet).await, 0);
    // Unblocked, he is asked over the window.
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let asks = asked(&wallet, &w.bob_id()).await;
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert!(asks[0].1.is_some_and(|until| until >= now), "{asks:?}");
}

#[tokio::test]
async fn test_blocked_return_proof_comes_back_credited_without_a_hold() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    crate::public::publish(
        &w,
        serde_json::json!({
            "capabilities": { "endpoint_identifiers": ["btc-lightning-bolt12"] },
            "public_endpoints": { "btc-lightning-bolt12": "lno1tips" }
        }),
        Some(w.clock.now_ms() + 30 * 24 * 60 * MINUTE_MS),
    );
    let payment = paykit_sdk::UnrequestedPayment::new(w.bob_id(), crate::common::btc("0.001"))
        .with_options(paykit_sdk::PayOptions::default().with_mode(
            paykit_sdk::PaymentMode::Public(pubky_dispatch_client::app::UserConfirmed::new()),
        ));
    let outcome = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(
        matches!(outcome, paykit_sdk::PayOutcome::Paid { .. }),
        "{outcome:?}"
    );
    // The proof reaches bob's inbox, then he blocks alice: it is dropped, marked.
    shop.app_mut().deny(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert_eq!(block_marks(&shop).await, 1);
    // Unblocked: alice is asked, her wallet sends it again, and it is credited, with no
    // hold: only a request that comes back is held.
    shop.unblock(&w.alice_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(asked(&shop, &w.alice_id()).await.len(), 1);
    wallet.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].status, paykit_sdk::PayeeStatus::ProofReceived);
    // The mark stays until it expires, asking no more than daily.
    w.clock.advance_ms(11 * MINUTE_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(asked(&shop, &w.alice_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_return_mark_evicted_at_the_bound_told_lost() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let before = w.clock.now_ms() - 1_000;
    let seeded =
        crate::common::seed_marks(&mut wallet, "bd/", paykit_sdk::MAX_DROPPED_MARKS, before).await;
    dropped_for_the_block_past_the_bound(&w, &mut wallet, &mut shop).await;
    // The bound holds: the oldest mark goes, and its sender's lost window is told.
    assert_eq!(block_marks(&wallet).await, paykit_sdk::MAX_DROPPED_MARKS);
    let lost: Vec<_> = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.kind == NoticeKind::BlockedMessagesLost)
        .collect();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(lost[0].counterparty, Some(seeded[0]));
    let senders = crate::common::mark_senders(&wallet, "bd/").await;
    assert!(senders.contains(&w.bob_id()));
    assert!(!senders.contains(&seeded[0]));
}

/// As [`dropped_for_the_block`], with the bound on marks already full.
async fn dropped_for_the_block_past_the_bound(w: &World, wallet: &mut Paykit, shop: &mut Paykit) {
    request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 1);
}

#[tokio::test]
async fn test_blocked_return_late_start_asks_what_is_kept_and_tells_the_rest_lost() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    // A mark of bob's whose earliest message is past the 30 days he keeps, as after an app
    // that wasn't run for a month, and that hasn't asked yet; he is no longer blocked.
    let now = w.clock.now_ms();
    let earliest = now - paykit_sdk::KEPT_MESSAGE_MS - 24 * 60 * MINUTE_MS;
    let mark = serde_json::json!({
        "v": 11,
        "d": {
            "sender": pubky_dispatch_core::enc::b64(&w.bob_id()),
            "earliest_ms": earliest,
            "latest_ms": now - 1_000,
            "due": false,
            "asked_at_ms": null,
            "queued": null,
        }
    });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("bd/{}", pubky_dispatch_core::enc::b64(&w.bob_id())).into_bytes(),
                value: serde_json::to_vec(&mark).unwrap(),
            }],
        )
        .await
        .unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    // The part he still keeps is asked for; the part before it is told lost, once.
    let asks = asked(&wallet, &w.bob_id()).await;
    assert_eq!(asks.len(), 1, "{asks:?}");
    let (from, _) = asks[0];
    assert!(from.is_some_and(|from| from > earliest), "{asks:?}");
    let lost: Vec<_> = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.kind == NoticeKind::BlockedMessagesLost)
        .collect();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(lost[0].lost_from_ms, Some(earliest));
    assert!(lost[0].lost_until_ms.is_some_and(|until| until > earliest));
}

#[tokio::test]
async fn test_blocked_return_no_ask_while_the_deny_list_holds_the_sender() {
    // The client's view shows bob blocked, as a block another own app made, which the client
    // learned from the feed, while this app's copy of the deny list, read after the
    // message's acceptance but before the block, doesn't: no ask may go to him.
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut wallet = contacts_wallet(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    wallet.receive(None).await.unwrap();
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    // The client's copy isn't known: the entry waits; Paykit reads the lists, bob not
    // blocked.
    lists.lists_unknown(true);
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lr")
        .await
        .unwrap()
        .is_some());
    // Bob is blocked at the client, with no own block mark of Paykit's.
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    lists.lists_unknown(false);
    w.clock.advance_ms(MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 1);
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    // Unblocked: once the copy that showed him denied is due for a refresh, the ask reads
    // the lists and he is asked.
    wallet.app_mut().undeny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_return_late_start_told_once() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let now = w.clock.now_ms();
    let earliest = now - paykit_sdk::KEPT_MESSAGE_MS - 24 * 60 * MINUTE_MS;
    seed_block_mark(&mut wallet, &w.bob_id(), earliest, now - 1_000).await;
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(lost_count(&wallet).await, 1);
    for _ in 0..3 {
        w.clock.advance_ms(MINUTE_MS);
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(lost_count(&wallet).await, 1);
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_return_asked_window_not_told_lost_at_expiry() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    came_back(&w, &mut wallet, &mut shop).await;
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS + 11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 0);
    assert_eq!(lost_count(&wallet).await, 0);
}

/// Write bob's mark back as it stands when its request was delivered and the delivery isn't
/// written into it yet, as after a crash, or a flush by the host between two mark passes:
/// `queued` names the delivered request, `asked_at_ms` is null and `delivered` isn't set.
/// `speculative` as a widening's mark.
async fn delivery_not_written_into_the_mark(w: &World, wallet: &mut Paykit, speculative: bool) {
    let sent = wallet
        .app()
        .sent_to(&w.bob_id(), 0, u64::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.kind == "paykit.resend_request")
        .expect("the request");
    let key = format!("bd/{}", pubky_dispatch_core::enc::b64(&w.bob_id()));
    let marks = wallet
        .app()
        .protocol_scan("paykit", key.as_bytes())
        .await
        .unwrap();
    let mut mark: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
    assert!(mark["d"]["asked_at_ms"].is_u64(), "{mark}");
    mark["d"]["asked_at_ms"] = serde_json::Value::Null;
    let delivered = mark["d"].as_object_mut().unwrap().remove("delivered");
    assert_eq!(delivered, Some(serde_json::Value::Bool(true)));
    mark["d"]["queued"] = serde_json::json!({
        "msg_id": sent.msg_id,
        "hash": pubky_dispatch_core::enc::b64(&sent.plaintext.hash()),
    });
    if speculative {
        mark["d"]["speculative"] = serde_json::Value::Bool(true);
    }
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: key.into_bytes(),
                value: serde_json::to_vec(&mark).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_blocked_return_window_delivered_before_a_crash_not_told_lost_at_expiry() {
    // Bob's mark asks and the request is delivered, but the app stops before it writes the
    // delivery into the mark. Past the mark's expiry, the outbox shows the request delivered
    // in time: the mark goes, and its window isn't told lost.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    Box::pin(came_back(&w, &mut wallet, &mut shop)).await;
    delivery_not_written_into_the_mark(&w, &mut wallet, false).await;
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS - 11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 0);
    assert_eq!(lost_count(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_return_window_delivered_not_told_lost_when_a_widening_drops_it() {
    // Bob's mark asked and its request was delivered. The mark is then written back by hand
    // as it stands before the delivery is written into it, and made speculative (a
    // widening's) so the bound picks it. With the bound on marks full, a `missed` item's
    // widening marks carol, whom the deny list holds, and the bound drops bob's mark: the
    // outbox shows his request delivered, so his window isn't told lost.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut shop = w.shop().await;
    Box::pin(came_back(&w, &mut wallet, &mut shop)).await;
    delivery_not_written_into_the_mark(&w, &mut wallet, true).await;
    let now = w.clock.now_ms();
    crate::common::seed_marks(&mut wallet, "bd/", paykit_sdk::MAX_DROPPED_MARKS - 1, now).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    w.alice.dispatch().push_missed(1, now - 1_000, now);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let senders = crate::common::mark_senders(&wallet, "bd/").await;
    assert!(senders.contains(&w.carol_id()));
    assert!(!senders.contains(&w.bob_id()));
    assert_eq!(lost_count(&wallet).await, 0);
}

/// A store whose reads of one message's delivery fail while a `msg_id` is set: the outbox's
/// answer on that message can't be read.
#[derive(Default)]
struct FailingDeliveryReads {
    inner: pubky_dispatch_client::store::MemoryStore,
    msg_id: std::sync::Mutex<Option<String>>,
}

impl FailingDeliveryReads {
    /// Fail every read of `msg_id`'s delivery, or none.
    fn fail(&self, msg_id: Option<&str>) {
        *self.msg_id.lock().unwrap() = msg_id.map(str::to_owned);
    }
}

impl StateStore for FailingDeliveryReads {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        if let Some(id) = self.msg_id.lock().unwrap().as_deref() {
            if key.ends_with(format!("out/{id}").as_bytes())
                || key.ends_with(format!("sent/{id}").as_bytes())
            {
                return Err(pubky_dispatch_client::error::StoreError::Unavailable);
            }
        }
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
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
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
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}
impl FailingDeliveryReads {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        apply(batch)
    }
}

/// A `msg_id` the outbox keeps nothing under: a request not delivered.
const UNDELIVERED: &str = "6f1c2b8e-3d4a-4f5b-9c6d-7e8f9a0b1c2d";

/// How many lost-messages notices `app` shows for `counterparty`.
async fn lost_for(app: &Paykit, counterparty: &[u8; 32]) -> usize {
    app.notices()
        .await
        .unwrap()
        .iter()
        .filter(|n| {
            n.kind == NoticeKind::BlockedMessagesLost && n.counterparty == Some(*counterparty)
        })
        .count()
}

/// The notices of lost messages `app` keeps owed.
async fn lost_owed(app: &Paykit) -> usize {
    app.app()
        .protocol_scan("paykit", b"bl/")
        .await
        .unwrap()
        .len()
}

/// Bob's mark asked and its request was delivered ([`came_back`]); the mark is written back
/// as it stands before the delivery is written into it, made speculative so the bound picks
/// it ([`delivery_not_written_into_the_mark`]), naming as queued `undelivered` in place of
/// the delivered request when given. The bound on marks is then filled, and carol, whom
/// alice blocks, sends a request: the next receive step counts it in a new mark, and the
/// bound drops bob's there.
async fn bound_drops_bob_at_the_next_receive_step(
    w: &World,
    wallet: &mut Paykit,
    shop: &mut Paykit,
    undelivered: Option<&str>,
) {
    came_back(w, wallet, shop).await;
    delivery_not_written_into_the_mark(w, wallet, true).await;
    if let Some(msg_id) = undelivered {
        let key = format!("bd/{}", pubky_dispatch_core::enc::b64(&w.bob_id()));
        let marks = wallet
            .app()
            .protocol_scan("paykit", key.as_bytes())
            .await
            .unwrap();
        let mut mark: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
        mark["d"]["queued"]["msg_id"] = serde_json::Value::String(msg_id.to_owned());
        wallet
            .app_mut()
            .protocol_commit(
                "paykit",
                &[pubky_dispatch_client::app::LocalWrite::Put {
                    key: key.into_bytes(),
                    value: serde_json::to_vec(&mark).unwrap(),
                }],
            )
            .await
            .unwrap();
    }
    Box::pin(bound_filled_and_carol_sends(w, wallet)).await;
}

/// The bound on marks filled, and carol, whom alice blocks, sends a request: the next
/// receive step counts it in a new mark, and the bound drops the speculative one.
async fn bound_filled_and_carol_sends(w: &World, wallet: &mut Paykit) {
    let now = w.clock.now_ms();
    crate::common::seed_marks(wallet, "bd/", paykit_sdk::MAX_DROPPED_MARKS - 1, now).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut carol = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    request_from(&mut carol, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
}

/// The bound held at the receive step that dropped bob's mark for carol's.
async fn bob_dropped_for_carol(w: &World, wallet: &Paykit) {
    let senders = crate::common::mark_senders(wallet, "bd/").await;
    assert!(senders.contains(&w.carol_id()));
    assert!(!senders.contains(&w.bob_id()));
    assert_eq!(senders.len(), paykit_sdk::MAX_DROPPED_MARKS);
}

#[tokio::test]
async fn test_blocked_return_window_delivered_before_eviction_not_told_lost_at_the_receive_step() {
    // Bob's mark names as queued a request the outbox shows delivered, the delivery not yet
    // written into it. The receive step that counts carol's request drops bob's mark for the
    // bound: the pass after the read finds the request delivered, so his window isn't told
    // lost, and nothing stays owed.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    Box::pin(bound_drops_bob_at_the_next_receive_step(
        &w,
        &mut wallet,
        &mut shop,
        None,
    ))
    .await;
    Box::pin(wallet.receive(None)).await.unwrap();
    bob_dropped_for_carol(&w, &wallet).await;
    assert_eq!(lost_count(&wallet).await, 0);
    assert_eq!(lost_owed(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_return_window_not_delivered_told_lost_after_the_receive_step() {
    // Bob's mark names as queued a request the outbox keeps nothing of: not delivered. The
    // receive step drops the mark for the bound, and the pass after the read tells his
    // window lost, once.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    Box::pin(bound_drops_bob_at_the_next_receive_step(
        &w,
        &mut wallet,
        &mut shop,
        Some(UNDELIVERED),
    ))
    .await;
    Box::pin(wallet.receive(None)).await.unwrap();
    bob_dropped_for_carol(&w, &wallet).await;
    assert_eq!(lost_for(&wallet, &w.bob_id()).await, 1);
    assert_eq!(lost_owed(&wallet).await, 0);
    w.clock.advance_ms(11 * MINUTE_MS);
    Box::pin(wallet.receive(None)).await.unwrap();
    assert_eq!(lost_for(&wallet, &w.bob_id()).await, 1);
}

/// [`bound_drops_bob_at_the_next_receive_step`] on a store whose read of the delivery of
/// the request bob's mark names fails at the receive that drops it: the receive fails after
/// the step, the bound held and the notice still owed, told of nothing. Once the read
/// passes, the next receive settles it. Returns the wallet then.
async fn owed_through_a_failed_delivery_read(
    w: &World,
    undelivered: Option<&str>,
) -> (Paykit, Arc<FailingDeliveryReads>) {
    let failing = Arc::new(FailingDeliveryReads::default());
    let mut wallet = contacts_wallet(w, Arc::clone(&failing) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    Box::pin(bound_drops_bob_at_the_next_receive_step(
        w,
        &mut wallet,
        &mut shop,
        undelivered,
    ))
    .await;
    let named = match undelivered {
        Some(msg_id) => msg_id.to_owned(),
        None => {
            wallet
                .app()
                .sent_to(&w.bob_id(), 0, u64::MAX)
                .await
                .unwrap()
                .into_iter()
                .find(|m| m.kind == "paykit.resend_request")
                .expect("the request")
                .msg_id
        }
    };
    failing.fail(Some(&named));
    assert!(Box::pin(wallet.receive(None)).await.is_err());
    bob_dropped_for_carol(w, &wallet).await;
    assert_eq!(lost_for(&wallet, &w.bob_id()).await, 0);
    assert_eq!(lost_owed(&wallet).await, 1);
    failing.fail(None);
    w.clock.advance_ms(11 * MINUTE_MS);
    Box::pin(wallet.receive(None)).await.unwrap();
    assert_eq!(lost_owed(&wallet).await, 0);
    (wallet, failing)
}

#[tokio::test]
async fn test_blocked_return_delivery_read_failed_at_the_first_pass_delivered_not_told_lost() {
    let w = World::new();
    let (wallet, _store) = Box::pin(owed_through_a_failed_delivery_read(&w, None)).await;
    assert_eq!(lost_count(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_return_delivery_read_failed_at_the_first_pass_undelivered_told_lost_once() {
    let w = World::new();
    let (mut wallet, _store) =
        Box::pin(owed_through_a_failed_delivery_read(&w, Some(UNDELIVERED))).await;
    assert_eq!(lost_for(&wallet, &w.bob_id()).await, 1);
    w.clock.advance_ms(11 * MINUTE_MS);
    Box::pin(wallet.receive(None)).await.unwrap();
    assert_eq!(lost_for(&wallet, &w.bob_id()).await, 1);
}

/// [`bound_drops_bob_at_the_next_receive_step`] naming `undelivered` as queued, on a store
/// whose read of its delivery fails at the receive that drops bob's mark: the notice stays
/// owed, and the backup taken then carries it. Returns the backup.
async fn backup_owing_a_lost_notice(w: &World, undelivered: &str) -> paykit_sdk::PaykitBackup {
    let failing = Arc::new(FailingDeliveryReads::default());
    let mut wallet = contacts_wallet(w, Arc::clone(&failing) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    Box::pin(bound_drops_bob_at_the_next_receive_step(
        w,
        &mut wallet,
        &mut shop,
        Some(undelivered),
    ))
    .await;
    failing.fail(Some(undelivered));
    assert!(Box::pin(wallet.receive(None)).await.is_err());
    failing.fail(None);
    bob_dropped_for_carol(w, &wallet).await;
    assert_eq!(lost_for(&wallet, &w.bob_id()).await, 0);
    assert_eq!(lost_owed(&wallet).await, 1);
    wallet.backup().await.unwrap()
}

#[tokio::test]
async fn test_blocked_return_restore_owed_lost_notice_settled_once_after_the_restore() {
    // A backup carries the notice owed on bob's dropped mark, whose request the outbox
    // holds nothing of. The restored outbox holds what the backup's did, nothing under that
    // `msg_id`: the first receive tells bob's window lost and keeps nothing owed, and the
    // next doesn't tell it again.
    let w = World::new();
    let backup = Box::pin(backup_owing_a_lost_notice(&w, UNDELIVERED)).await;
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(lost_owed(&restored).await, 1);
    w.clock.advance_ms(11 * MINUTE_MS);
    Box::pin(restored.receive(None)).await.unwrap();
    assert_eq!(lost_for(&restored, &w.bob_id()).await, 1);
    assert_eq!(lost_owed(&restored).await, 0);
    w.clock.advance_ms(11 * MINUTE_MS);
    Box::pin(restored.receive(None)).await.unwrap();
    assert_eq!(lost_for(&restored, &w.bob_id()).await, 1);
}

#[tokio::test]
async fn test_blocked_return_restore_owed_lost_notice_delivered_after_the_restore_not_told() {
    // The request bob's mark names is still queued when the bound drops the mark, its
    // delivery held, and the backup taken then carries the owed notice and the outbox. The
    // in-place restore still owes that same request; once it is delivered, the
    // receive after finds it delivered within the window: nothing is told, nothing owed.
    let w = World::new();
    let failing = Arc::new(FailingDeliveryReads::default());
    let mut wallet = contacts_wallet(&w, Arc::clone(&failing) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.app_mut().hold_queued(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let key = format!("bd/{}", pubky_dispatch_core::enc::b64(&w.bob_id()));
    let marks = wallet
        .app()
        .protocol_scan("paykit", key.as_bytes())
        .await
        .unwrap();
    let mut mark: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
    let msg_id = mark["d"]["queued"]["msg_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{mark}"))
        .to_owned();
    mark["d"]["speculative"] = serde_json::Value::Bool(true);
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: key.into_bytes(),
                value: serde_json::to_vec(&mark).unwrap(),
            }],
        )
        .await
        .unwrap();
    Box::pin(bound_filled_and_carol_sends(&w, &mut wallet)).await;
    failing.fail(Some(&msg_id));
    assert!(Box::pin(wallet.receive(None)).await.is_err());
    failing.fail(None);
    bob_dropped_for_carol(&w, &wallet).await;
    assert_eq!(lost_owed(&wallet).await, 1);
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, failing),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    assert_eq!(lost_owed(&restored).await, 1);
    // This host delivers before the SDK's notice-settlement pass. It first confirms the
    // own identity and reads the restored client's page; a raw flush must not skip those.
    restored.app_mut().refresh_identity().await.unwrap();
    restored.app_mut().receive_and_look_up(None).await.unwrap();
    assert!(restored.app().restore_held_cursor().is_some());
    assert_eq!(lost_owed(&restored).await, 1);
    restored
        .app_mut()
        .release_queued(&w.bob_id())
        .await
        .unwrap();
    Box::pin(restored.flush()).await.unwrap();
    assert!(matches!(
        restored.app().delivery(&msg_id).await.unwrap(),
        Some(pubky_dispatch_client::app::Delivery::Accepted { .. })
    ));
    w.clock.advance_ms(11 * MINUTE_MS);
    Box::pin(restored.receive(None)).await.unwrap();
    assert_eq!(lost_for(&restored, &w.bob_id()).await, 0);
    assert_eq!(lost_owed(&restored).await, 0);
}

#[tokio::test]
async fn test_blocked_return_asked_window_not_told_lost_near_its_end() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let t0 = w.clock.now_ms();
    came_back(&w, &mut wallet, &mut shop).await;
    // Near the end of the 30 days, then past them.
    let target = t0 + paykit_sdk::KEPT_MESSAGE_MS - 2 * MINUTE_MS;
    w.clock.advance_ms(target - w.clock.now_ms());
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(lost_count(&wallet).await, 0);
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(lost_count(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_return_new_window_after_an_ask_told_lost_alone() {
    // Asked and back, bob is blocked again and sends another request: a new window, which
    // expires unasked and alone is told lost.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    came_back(&w, &mut wallet, &mut shop).await;
    w.clock.advance_ms(60 * MINUTE_MS);
    let second = w.clock.now_ms();
    request_from(&mut shop, w.alice_id(), draft("2", second)).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
    w.clock
        .advance_ms(paykit_sdk::KEPT_MESSAGE_MS + 11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let lost: Vec<_> = wallet
        .notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.kind == NoticeKind::BlockedMessagesLost)
        .collect();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert!(lost[0].lost_from_ms.is_some_and(|from| from >= second));
}

#[tokio::test]
async fn test_blocked_return_queued_ask_not_flushed_by_a_receive_once_blocked_again() {
    // Unblocked, the ask is queued and bob's inbox doesn't take it yet; the user blocks him
    // again: no receive delivers it while he is blocked. (A host's own `Paykit::flush`
    // delivers what the client's outbox holds, as for every queued message.)
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/inbox".into(),
            code: pubky_dispatch_core::http::ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        });
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    wallet.block(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        w.clock.advance_ms(11 * MINUTE_MS);
        wallet.receive(None).await.unwrap();
    }
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
}

#[tokio::test]
async fn test_blocked_return_sixty_five_in_one_read_all_come_back() {
    // 65 messages from one blocked sender in one read: 64 marked, the 65th held, none lost.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    for i in 0..65 {
        request_from(
            &mut shop,
            w.alice_id(),
            draft(&format!("{}", i + 1), w.clock.now_ms()),
        )
        .await;
    }
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 64);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 65);
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 65);
}

#[tokio::test]
async fn test_blocked_return_repeat_of_a_request_paid_only_by_hand_not_made() {
    // The request that came back is paid by hand; its handoff is left in flight, and a
    // resume makes no repeat: a repeat is an automatic payment.
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let mut wallet = contacts_wallet_with(&w, store(), crate::common::day_window()).await;
    let mut shop = w.shop().await;
    came_back(&w, &mut wallet, &mut shop).await;
    let request = wallet.requests().await.unwrap()[0].request;
    assert!(wallet.requests().await.unwrap()[0].manual_only);
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    w.clock.advance_ms(60_000);
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_blocked_return_entry_held_while_no_mark_may_go() {
    // Past the bound on marks, with every mark naming pairs still to forget, bob's message
    // waits: no mark goes with its pairs unforgotten. Once they are forgotten, it is marked.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let mut writes = Vec::new();
    let now = w.clock.now_ms();
    for i in 0..paykit_sdk::MAX_DROPPED_MARKS {
        let sender = [u8::try_from(i + 100).unwrap(); 32];
        let value = serde_json::json!({
            "v": 11,
            "d": {
                "sender": pubky_dispatch_core::enc::b64(&sender),
                "earliest_ms": now - 2_000 - i as u64,
                "latest_ms": now - 1_000 - i as u64,
                "due": true,
                "asked_at_ms": now,
                "delivered": true,
                "queued": null,
                "pending_forget": ["123e4567-e89b-42d3-a456-426614174000"],
            }
        });
        writes.push(pubky_dispatch_client::app::LocalWrite::Put {
            key: format!("bd/{}", pubky_dispatch_core::enc::b64(&sender)).into_bytes(),
            value: serde_json::to_vec(&value).unwrap(),
        });
    }
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    let senders = crate::common::mark_senders(&wallet, "bd/").await;
    assert!(!senders.contains(&w.bob_id()));
    assert_eq!(wallet.spam_count(&w.bob_id()).await.unwrap(), 0);
    // The pass after that read forgot the seeded pairs: the next read marks bob.
    wallet.receive(None).await.unwrap();
    let senders = crate::common::mark_senders(&wallet, "bd/").await;
    assert!(senders.contains(&w.bob_id()));
    assert_eq!(senders.len(), paykit_sdk::MAX_DROPPED_MARKS);
}

/// A block mark of `sender`, unasked, from `earliest` to `latest`.
async fn seed_block_mark(app: &mut Paykit, sender: &[u8; 32], earliest: u64, latest: u64) {
    let mark = serde_json::json!({
        "v": 11,
        "d": {
            "sender": pubky_dispatch_core::enc::b64(sender),
            "earliest_ms": earliest,
            "latest_ms": latest,
            "due": false,
            "asked_at_ms": null,
            "queued": null,
        }
    });
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("bd/{}", pubky_dispatch_core::enc::b64(sender)).into_bytes(),
                value: serde_json::to_vec(&mark).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_blocked_return_request_written_later_still_paid_only_by_hand() {
    // The request comes back, and its record's write is refused for good: it is shown
    // unrecorded, paid only by hand, and the record written later holds the hold.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    shop.receive(None).await.unwrap();
    crate::common::refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].status, paykit_sdk::RequestStatus::Unrecorded);
    assert!(views[0].manual_only);
    assert!(!held_for_the_user(&wallet).await);
    wallet.receive(None).await.unwrap();
    assert!(held_for_the_user(&wallet).await);
    let views = wallet.requests().await.unwrap();
    assert_eq!(views[0].status, paykit_sdk::RequestStatus::Open);
    assert!(views[0].manual_only);
}

#[tokio::test]
async fn test_blocked_return_marks_and_widenings_dated_past_the_backup_bounded_at_a_restore() {
    // A backup carries a block mark, a widening and an unblock cutoff dated two days past any
    // service time it verified: a restore bounds them by that time plus the clock tolerance.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let ahead = w.clock.now_ms() + 2 * 24 * 60 * MINUTE_MS;
    crate::common::seed_marks(&mut wallet, "bd/", 1, ahead).await;
    let id = pubky_dispatch_core::enc::b64(&[19; 16]);
    let widening = serde_json::json!({ "v": 11, "d": {
        "id": id, "deny": null,
        "windows": [{ "from_ms": ahead, "until_ms": ahead, "floor_ms": ahead }]
    } });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("bw/{id}").into_bytes(),
                value: serde_json::to_vec(&widening).unwrap(),
            }],
        )
        .await
        .unwrap();
    put_pending_unblocks(&mut wallet, ahead, &[w.bob_id()]).await;
    let backup = wallet.backup().await.unwrap();
    let bound = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let backup_bytes = backup.to_bytes().unwrap();
    let protocols: pubky_dispatch_client::app::ProtocolSet = Arc::clone(wallet.protocol()).into();
    let checked = pubky_dispatch_client::app::App::restore(
        w.env(&w.alice, store()),
        protocols,
        PaykitConfig::default().app,
        &pubky_dispatch_client::app::AppBackup::from_bytes(&backup_bytes).unwrap(),
    )
    .await
    .unwrap();
    let pending = checked
        .protocol_get("paykit", b"bf")
        .await
        .unwrap()
        .unwrap();
    let pending: serde_json::Value = serde_json::from_slice(&pending).unwrap();
    assert_eq!(pending["d"]["to_ms"], bound);
    drop(checked);

    let encoded: serde_json::Value = serde_json::from_slice(&backup_bytes).unwrap();
    let service_ms = encoded["taken_service_ms"].as_u64().unwrap();
    assert_eq!(
        bound,
        service_ms + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS
    );
    let device_ms = service_ms + MINUTE_MS;
    let mut map = encoded.clone();
    map["taken_ms"] = serde_json::Value::from(device_ms);
    let map_bytes = std::str::from_utf8(&backup_bytes)
        .unwrap()
        .replacen(
            &format!("\"taken_ms\":{service_ms}"),
            &format!("\"taken_ms\":{device_ms}"),
            1,
        )
        .into_bytes();
    assert_ne!(map_bytes, backup_bytes);
    let map_backup = paykit_sdk::PaykitBackup::from_bytes(&map_bytes).unwrap();
    assert_eq!(map_backup.to_bytes().unwrap(), map_bytes);

    let wrong = pubky_dispatch_client::app::SCHEMA_VERSION.saturating_add(1);
    let sequence = backup_sequence(&map);
    let (taken, taken_service) = (
        backup_position("taken_ms"),
        backup_position("taken_service_ms"),
    );
    assert_eq!(sequence[taken], serde_json::Value::from(device_ms));
    assert_eq!(sequence[taken_service], serde_json::Value::from(service_ms));
    assert_ne!(sequence[taken], sequence[taken_service]);
    let sequence_bytes = serde_json::to_vec(&sequence).unwrap();
    let _: pubky_dispatch_client::app::AppBackup = serde_json::from_slice(&sequence_bytes).unwrap();
    let positional_backup = paykit_sdk::PaykitBackup::from_bytes(&sequence_bytes).unwrap();
    assert_eq!(positional_backup.to_bytes().unwrap(), map_bytes);

    let mut with_unknown = encoded.clone();
    with_unknown["unknown"] = serde_json::json!({ "future": [1, 2, 3] });
    let with_unknown =
        paykit_sdk::PaykitBackup::from_bytes(&serde_json::to_vec(&with_unknown).unwrap()).unwrap();
    assert_eq!(with_unknown.to_bytes().unwrap(), backup_bytes);

    let mut bad_time = encoded.clone();
    bad_time["taken_service_ms"] = serde_json::Value::String("later".into());
    assert_backup_error(
        &serde_json::to_vec(&bad_time).unwrap(),
        "the backup doesn't read",
    );

    let mut wrong_version = encoded.clone();
    wrong_version["v"] = serde_json::Value::from(wrong);
    assert_backup_error(
        &serde_json::to_vec(&wrong_version).unwrap(),
        "the backup is of another schema version",
    );

    let mut wrong_sequence = sequence;
    wrong_sequence[0] = serde_json::Value::from(wrong);
    assert_paykit_backup_error(
        &serde_json::to_vec(&wrong_sequence).unwrap(),
        "the backup is of another schema version",
    );

    // The version-only read ignores the malformed member before rejecting the version.
    let mut malformed_before_version = encoded;
    malformed_before_version["meta"] = serde_json::Value::String("bad".into());
    malformed_before_version["v"] = serde_json::Value::from(wrong);
    assert_backup_error(
        &serde_json::to_vec(&malformed_before_version).unwrap(),
        "the backup is of another schema version",
    );

    let text = std::str::from_utf8(&backup_bytes).unwrap();
    let duplicate_version = text.replacen(
        &format!("{{\"v\":{}", pubky_dispatch_client::app::SCHEMA_VERSION),
        &format!(
            "{{\"v\":{wrong},\"v\":{}",
            pubky_dispatch_client::app::SCHEMA_VERSION
        ),
        1,
    );
    assert_ne!(duplicate_version, text);
    assert_backup_error(duplicate_version.as_bytes(), "the backup doesn't read");

    let mut trailing = backup_bytes.clone();
    trailing.extend_from_slice(b"null");
    assert_backup_error(&trailing, "the backup doesn't read");
    drop(wallet);
    for (form, backup) in [
        ("direct", backup),
        ("map", map_backup),
        ("positional", positional_backup),
    ] {
        let restored = Paykit::restore(
            w.env(&w.alice, store()),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        )
        .await
        .unwrap();
        assert_eq!(
            pending_unblocks(&restored).await["d"]["to_ms"],
            bound,
            "{form}"
        );
        let marks = restored
            .app()
            .protocol_scan("paykit", b"bd/")
            .await
            .unwrap();
        assert_eq!(marks.len(), 1, "{form}");
        let mark: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
        assert!(
            mark["d"]["latest_ms"].as_u64().unwrap() <= bound,
            "{form}: {mark}"
        );
        for (key, value) in restored
            .app()
            .protocol_scan("paykit", b"bw/")
            .await
            .unwrap()
        {
            let group: serde_json::Value = serde_json::from_slice(&value).unwrap();
            assert_eq!(
                String::from_utf8(key).unwrap(),
                format!("bw/{id}"),
                "{form}"
            );
            let window = &group["d"]["windows"][0];
            assert_eq!(window["from_ms"], bound, "{form}");
            assert_eq!(window["until_ms"], bound, "{form}");
            assert_eq!(window["floor_ms"], bound, "{form}");
        }
    }
}

#[tokio::test]
async fn test_blocked_return_mark_of_a_sender_still_blocked_spares_the_lists_read() {
    // While bob stays blocked and the copy of the lists is fresh, his mark makes no receive
    // read the lists beyond its own 10-minute refresh: a read armed to fail isn't made.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 1);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lr")
        .await
        .unwrap()
        .is_some());
    for _ in 0..3 {
        w.clock.advance_ms(MINUTE_MS);
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/allow".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
        wallet.receive(None).await.unwrap();
        assert!(wallet
            .app()
            .protocol_get("paykit", b"lr")
            .await
            .unwrap()
            .is_some());
        // The armed fault stays for the next read; this one takes it.
        wallet.receive(None).await.unwrap();
    }
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
}

/// Bob's request dropped for the block, bob unblocked and asked: the ask is delivered, and
/// his shop hasn't answered yet.
async fn asked_not_answered(w: &World, wallet: &mut Paykit, shop: &mut Paykit) {
    dropped_for_the_block(w, wallet, shop).await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(wallet, &w.bob_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_return_request_after_its_mark_went_for_the_bound_paid_only_by_hand() {
    // Bob was asked; before his request comes back, the bound on marks drops his mark for
    // another sender's. The request that then comes back still opens paid only by hand.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    asked_not_answered(&w, &mut wallet, &mut shop).await;
    // 128 newer marks, asked already, and carol's message dropped for her block.
    let now = w.clock.now_ms();
    let mut writes = Vec::new();
    for i in 0..paykit_sdk::MAX_DROPPED_MARKS {
        let sender = [u8::try_from(i + 100).unwrap(); 32];
        let value = serde_json::json!({
            "v": 11,
            "d": {
                "sender": pubky_dispatch_core::enc::b64(&sender),
                "earliest_ms": now - 1_000 + i as u64,
                "latest_ms": now - 1_000 + i as u64,
                "due": true,
                "asked_at_ms": now,
                "delivered": true,
                "queued": null,
            }
        });
        writes.push(pubky_dispatch_client::app::LocalWrite::Put {
            key: format!("bd/{}", pubky_dispatch_core::enc::b64(&sender)).into_bytes(),
            value: serde_json::to_vec(&value).unwrap(),
        });
    }
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
    let mut carol = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    request_from(&mut carol, w.alice_id(), draft("7", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    let senders = crate::common::mark_senders(&wallet, "bd/").await;
    assert!(senders.contains(&w.carol_id()));
    assert!(
        !senders.contains(&w.bob_id()),
        "bob's mark went for the bound"
    );
    // Bob's shop answers; his request comes back with no mark of his.
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert!(views[0].manual_only);
    assert!(held_for_the_user(&wallet).await);
}

#[tokio::test]
async fn test_blocked_return_request_after_its_mark_expired_paid_only_by_hand() {
    // Bob is asked near the end of his mark's 30 days; his request comes back, and waits
    // while the copy of the lists isn't known, past the mark's expiry. Taken then, it still
    // opens paid only by hand.
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut wallet = contacts_wallet(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    w.clock.advance_ms(29 * 24 * 60 * MINUTE_MS);
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    shop.receive(None).await.unwrap();
    lists.lists_unknown(true);
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    // Past the mark's 30 days, the request still waits; the mark goes.
    w.clock.advance_ms(2 * 24 * 60 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 0);
    lists.lists_unknown(false);
    wallet.receive(None).await.unwrap();
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert!(views[0].manual_only);
}

#[tokio::test]
async fn test_blocked_return_older_request_judged_by_a_newer_window() {
    // Bob is asked for his first request; before it comes back he is blocked again, and a
    // second request is dropped: a new window. Both come back, the first judged by the
    // newer window's latest time, and both open paid only by hand.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    asked_not_answered(&w, &mut wallet, &mut shop).await;
    w.clock.advance_ms(60 * MINUTE_MS);
    request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap().is_empty());
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 2);
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.len(), 2, "{views:?}");
    assert!(views.iter().all(|view| view.manual_only), "{views:?}");
}

/// A recurring request that bob signs now, which can be accepted at any time.
fn recurring_request(w: &World) -> MessagePlaintext {
    let body = serde_json::json!({
        "amount": { "asset": "btc", "value": "1" },
        "payment_reference": "plan-1",
        "proposal_expires_at": null,
        "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" },
        "recurrence": {
            "anchor": "2026-01-31T00:00:00.000Z",
            "ends_at": null,
            "every": 1,
            "starts_at": "2026-01-31T00:00:00.000Z",
            "unit": "month"
        }
    });
    let body = body.as_object().cloned().unwrap();
    let kind = "paykit.payment_request";
    w.sign_as(&w.bob, "shop", &w.alice, kind, Vec::new(), body)
}

#[tokio::test]
async fn test_blocked_return_recurring_request_kept_until_it_is_old_opens_by_hand() {
    // Bob's recurring request comes back in time after the unblock, and the service refuses
    // its record. The wallet writes it once it can, 30 days after the request's date. The
    // block gives it no mark, but its date does (Paykit spec 6.1, "A request that arrives").
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let recurring = recurring_request(&w);
    asked_not_answered(&w, &mut wallet, &mut shop).await;
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &recurring);
    refuse_writes(&w.alice, 2);
    wallet.receive(None).await.unwrap();
    assert_eq!(kept(&wallet, "se/").await.len(), 1);
    w.clock.advance_ms(30 * 24 * 60 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(kept(&wallet, "se/").await.is_empty());
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert!(views[0].recurring);
    assert!(views[0].manual_only);
    assert!(held_for_the_user(&wallet).await);
}

#[tokio::test]
async fn test_blocked_return_recurring_request_dated_in_a_window_opens_with_no_mark() {
    // The control: a recurring request of bob's dated inside his block's window opens with
    // no mark, where a one-time one would be paid only by hand. This base pays no recurring
    // request automatically; the executor takes the mark for it (Paykit spec 8.2).
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let recurring = recurring_request(&w);
    asked_not_answered(&w, &mut wallet, &mut shop).await;
    w.deliver(&w.bob, "shop", &w.alice, &[wallet.app_id()], &recurring);
    wallet.receive(None).await.unwrap();
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert!(views[0].recurring);
    assert!(!views[0].manual_only);
    assert!(!held_for_the_user(&wallet).await);
}

#[tokio::test]
async fn test_blocked_return_request_dropped_between_backup_and_restore_paid_only_by_hand() {
    // After the backup, bob's request is dropped for a block and bob is unblocked again; the
    // device is then lost. The backup holds no mark of his, and the lists don't show him at
    // the restore. The restore's re-send to the counterparty of an open request asks him,
    // and the request that comes back opens paid only by hand: the restore raised the block
    // floor to its first read.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
    let backup = wallet.backup().await.unwrap();
    w.clock.advance_ms(60 * MINUTE_MS);
    request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.requests().await.unwrap().len(), 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    drop(wallet);
    let mut wallet = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    w.clock.advance_ms(MINUTE_MS);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    // No mark of bob's: the lists don't hold him.
    assert_eq!(block_marks(&wallet).await, 0);
    shop.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    let views = wallet.requests().await.unwrap();
    assert_eq!(views.len(), 2, "{views:?}");
    // The request that came back is the one opened with the mark.
    assert_eq!(held_for_the_user_count(&wallet).await, 1);
    // The request the backup held is still open, under the restore's hold, and dated before
    // the floor the restore raised: its view shows it paid only by hand too, whatever its
    // status shows.
    assert!(
        views
            .iter()
            .all(|view| view.status == paykit_sdk::RequestStatus::Held && view.manual_only),
        "{views:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_open_request_the_floor_holds_shows_manual_only_while_blocked() {
    // Carol's request opens as any other. Bob's request is then dropped for a block and asked
    // for again, which raises the floor past carol's request: it is paid only by hand, and
    // its view says so. Blocking carol changes the status shown, not that: the request is
    // still open, and still one no app pays automatically.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut shop = w.shop().await;
    let mut carol_shop = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let carols = request_from(&mut carol_shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let view = wallet.request(&carols).await.unwrap();
    assert_eq!(view.status, paykit_sdk::RequestStatus::Open);
    assert!(!view.manual_only);
    w.clock.advance_ms(MINUTE_MS);
    wallet_raises_the_floor(&w, &mut wallet, &mut shop).await;
    let view = wallet.request(&carols).await.unwrap();
    assert_eq!(view.status, paykit_sdk::RequestStatus::Open);
    assert!(view.manual_only);
    assert!(!held_for_the_user(&wallet).await);
    wallet.block(&w.carol_id()).await.unwrap();
    let view = crate::common::as_listed(&wallet, &carols).await;
    assert_eq!(view.status, paykit_sdk::RequestStatus::Blocked);
    assert!(view.manual_only, "{view:?}");
}

/// The block floor `app` holds in the identity's `block_floor` record (Paykit wire 5.6).
async fn shared_floor(app: &Paykit) -> Option<u64> {
    app.app()
        .records_of("paykit.block_floor")
        .await
        .unwrap()
        .iter()
        .find_map(|record| {
            let value = record.content.value()?;
            paykit_lib::records::BlockFloorRecord::read(value)
                .ok()
                .map(|record| record.floor_ms)
        })
}

/// Whether the client of `app` keeps an own write of the floor, by its marker (`fb`).
async fn floor_batch_kept(app: &Paykit) -> bool {
    let kept = app.app().protocol_get("paykit", b"fb").await;
    kept.unwrap().is_some()
}

/// Whether `error` says that the floor can't be read while `app` keeps an own write of it,
/// and names no batch as the call's own.
async fn floor_waits(app: &Paykit, error: &paykit_sdk::PaykitError) -> bool {
    floor_batch_kept(app).await
        && error.kept_batch().is_none()
        && matches!(
            error.refusal(),
            Some(paykit_sdk::Refusal::NotNow(
                paykit_sdk::NotNowReason::FloorUnreadable
            ))
        )
}

/// The pending unblocks `app` holds (`bf`).
async fn pending_unblocks(app: &Paykit) -> serde_json::Value {
    serde_json::from_slice(
        &app.app()
            .protocol_get("paykit", b"bf")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap()
}

/// Set the pending unblocks `app` holds (`bf`) to one cutoff and its senders.
async fn put_pending_unblocks(app: &mut Paykit, to_ms: u64, senders: &[[u8; 32]]) {
    let pending = serde_json::json!({ "v": 11, "d": {
        "to_ms": to_ms,
        "senders": senders
    } });
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"bf".to_vec(),
                value: serde_json::to_vec(&pending).unwrap(),
            }],
        )
        .await
        .unwrap();
}

/// An automatic attempt on `request` stays floor-held before the payment method.
async fn automatic_floor_held(w: &World, app: &mut Paykit, request: &paykit_sdk::RequestRef) {
    let outcome = app
        .pay_request_automatically(request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("expected a floor-held automatic payment, got {outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    let payment = app.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_blocked_return_payer_records_another_apps_unblock_with_the_floor() {
    let w = World::new();
    let mut payer = contacts_wallet(&w, store()).await;
    let mut contacts = w
        .join(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
        )
        .await;
    contacts.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    payer.receive(None).await.unwrap();
    assert_eq!(shared_floor(&payer).await, None);

    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    payer.receive(None).await.unwrap();
    let expected = payer
        .app()
        .highest_service_time()
        .unwrap()
        .saturating_add(pubky_dispatch_core::records::CLOCK_TOLERANCE_MS);
    assert_eq!(shared_floor(&payer).await, Some(expected));

    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    payer.receive(None).await.unwrap();
    assert_eq!(shared_floor(&payer).await, Some(expected));
}

#[tokio::test]
async fn test_blocked_return_observed_unblock_retries_its_original_cutoff_after_reload() {
    let w = World::new();
    let storage = store();
    let mut payer = contacts_wallet(&w, Arc::clone(&storage)).await;
    let mut contacts = w
        .join(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
        )
        .await;
    contacts.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    payer.receive(None).await.unwrap();
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    let expected = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    assert!(payer.receive(None).await.is_err());
    assert!(asked(&payer, &w.bob_id()).await.is_empty());
    assert_eq!(shared_floor(&payer).await, None);
    let app_id = payer.app_id();
    drop(payer);

    w.clock.advance_ms(MINUTE_MS);
    let mut payer = w
        .load_on_clock(&w.alice, storage, app_id, w.clock.clone())
        .await;
    payer.receive(None).await.unwrap();
    assert_eq!(shared_floor(&payer).await, Some(expected));
}

#[tokio::test]
async fn test_blocked_return_observed_unblock_and_a_later_own_block_survive_a_lost_answer() {
    let w = World::new();
    let mut payer = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut payer, &mut shop).await;
    let mut contacts = w
        .join(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    let expected = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    // The raise, and sending it again in the same receive.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
    }
    payer.receive(None).await.unwrap();
    assert!(floor_batch_kept(&payer).await);
    assert!(asked(&payer, &w.bob_id()).await.is_empty());

    payer.block(&w.carol_id()).await.unwrap();
    w.clock.advance_ms(MINUTE_MS);
    payer.receive(None).await.unwrap();
    assert_eq!(shared_floor(&payer).await, Some(expected));
    assert!(payer
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.carol_id()));
    assert_eq!(asked(&payer, &w.bob_id()).await.len(), 1);
    shop.receive(None).await.unwrap();
    payer.receive(None).await.unwrap();
    assert!(payer.requests().await.unwrap()[0].manual_only);
    assert_eq!(asked(&payer, &w.bob_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_return_own_unblock_raises_once_without_a_dropped_message() {
    let w = World::new();
    let base = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&base)).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    let ahead = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        w.clock.now_ms() + crate::common::HOUR_MS,
    ));
    let mut wallet = w.load_on_clock(&w.alice, base, app_id, ahead).await;
    assert_eq!(shared_floor(&wallet).await, None);
    assert_eq!(block_marks(&wallet).await, 0);
    let at = w.clock.now_ms();
    wallet.unblock(&w.bob_id()).await.unwrap();
    let floor = Some(at + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS);
    assert_eq!(shared_floor(&wallet).await, floor);
    assert!(!wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, floor);
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
}

#[tokio::test]
async fn test_blocked_return_own_unblock_waits_for_a_refused_raise() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    crate::common::refuse_writes(&w.alice, 1);
    let result = wallet.unblock(&w.bob_id()).await;
    assert!(wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert!(result.is_err());
    assert_eq!(shared_floor(&wallet).await, None);
    wallet.unblock(&w.bob_id()).await.unwrap();
    assert!(!wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert_eq!(
        shared_floor(&wallet).await,
        Some(w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS)
    );
}

#[tokio::test]
async fn test_blocked_return_own_unblock_waits_for_applied_evidence_after_a_lost_answer() {
    let w = World::new();
    let base = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&base)).await;
    let app_id = wallet.app_id();
    wallet.block(&w.bob_id()).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
    let result = wallet.unblock(&w.bob_id()).await;
    assert!(wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert!(floor_waits(&wallet, &result.unwrap_err()).await);
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, base, app_id, Arc::clone(&w.clock))
        .await;
    wallet.receive(None).await.unwrap();
    assert!(wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    let floor = shared_floor(&wallet).await;
    assert_eq!(
        floor,
        Some(w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS)
    );
    wallet.unblock(&w.bob_id()).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, floor);
    assert!(!wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
}

#[tokio::test]
async fn test_blocked_return_contacts_only_unblock_needs_no_floor() {
    let w = World::new();
    let mut contacts = w
        .join(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
        )
        .await;
    contacts.block(&w.bob_id()).await.unwrap();
    contacts.unblock(&w.bob_id()).await.unwrap();
    assert!(!contacts
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert_eq!(shared_floor(&contacts).await, None);
    contacts.receive(None).await.unwrap();
    assert_eq!(shared_floor(&contacts).await, None);
}

#[tokio::test]
async fn test_blocked_return_own_unblock_reads_a_concurrent_floor_first() {
    // The phone raises the floor; the wallet's copy doesn't hold it yet. The unblock reads the
    // floor from the Dispatch before it writes, so it builds on the phone's floor, which already
    // covers its window: nothing is written over it, and the floor stays the phone's.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let mut phone = payer_app(&w, "phone").await;
    let higher = w.clock.now_ms() + crate::common::HOUR_MS;
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(higher)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(shared_floor(&wallet).await, None);
    wallet.unblock(&w.bob_id()).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(higher));
    assert!(!wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
}

#[tokio::test]
async fn test_blocked_return_own_unblock_over_a_floor_that_doesnt_read_goes_with_the_rewrite() {
    // Paykit wire 5.6, Rewriting the floor: a floor record that doesn't read, with no floor
    // seen before it, needs rewriting. An unblock made before a receive rewrites it carries
    // the rewrite with its raise, and goes once it succeeds.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    wallet
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    assert!(!wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert_eq!(
        shared_floor(&wallet).await,
        Some(w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS)
    );
}

/// Alice's second payer app, `name`, joined now.
async fn payer_app(w: &World, name: &str) -> Paykit {
    w.join_with(
        &w.alice,
        name,
        AppScopes::new().pay().build().unwrap(),
        PaykitConfig::default(),
        store(),
    )
    .await
}

#[tokio::test]
async fn test_blocked_return_request_reaching_a_new_payer_app_first_paid_only_by_hand() {
    // The wallet drops bob's request for the block and keeps the mark; alice then adds a
    // phone, a payer app with no mark of bob's. Once bob is unblocked, the wallet raises the
    // identity's block floor in the batch of its ask; the request comes back and the phone
    // reads it first: it opens the record with `manual_only`, which the wallet then sees.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(&w, "phone").await;
    assert_eq!(shared_floor(&phone).await, None);
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    assert!(shared_floor(&wallet).await.is_some());
    shop.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    let views = phone.requests().await.unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert!(views[0].manual_only, "{views:?}");
    assert!(held_for_the_user(&phone).await);
    wallet.receive(None).await.unwrap();
    assert!(wallet.requests().await.unwrap()[0].manual_only);
    // A request bob makes later is dated above the floor: no app holds it.
    w.clock.advance_ms(60 * MINUTE_MS);
    request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    let views = phone.requests().await.unwrap();
    assert_eq!(views.iter().filter(|view| view.manual_only).count(), 1);
}

#[tokio::test]
async fn test_blocked_return_floor_raised_again_before_the_new_app_reads_still_pays_only_by_hand() {
    // The wallet asks bob, raising the floor; bob's request comes back; then the wallet asks
    // carol, raising it again before the phone reads. The phone's feed shows the first raise
    // only as its stub, so at bob's entry it holds no floor yet and opens the record without
    // `manual_only`; by the end of the read it holds the second raise, which covers bob's
    // request: the request shows as paid only by hand, and a resume makes no repeat of it.
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut shop = w.shop().await;
    let mut carol_shop = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    w.clock.advance_ms(MINUTE_MS);
    request_from(&mut carol_shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 2);
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().build().unwrap(),
            crate::common::day_window(),
            store(),
        )
        .await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    assert!(asked(&wallet, &w.carol_id()).await.is_empty());
    let first = shared_floor(&wallet).await.unwrap();
    shop.receive(None).await.unwrap();
    // Carol asked without a read of the feed, so the wallet doesn't take bob's request first.
    wallet.unblock(&w.carol_id()).await.unwrap();
    wallet
        .request_resend(
            w.carol_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(0),
        )
        .await
        .unwrap();
    assert!(shared_floor(&wallet).await.unwrap() > first);
    phone.receive(None).await.unwrap();
    let views = phone.requests().await.unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert!(views[0].manual_only, "{views:?}");
    let request = views[0].request;
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = phone
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    w.clock.advance_ms(MINUTE_MS);
    phone.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_blocked_return_floor_that_does_not_read_holds_every_one_time_request() {
    // The identity's floor record holds a value no app can read, with none seen before: it
    // needs rewriting, so a payer app that joins then opens every one-time request paid only
    // by hand, and rewrites the floor above it.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let target = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            "paykit.block_floor",
            paykit_lib::collections::Collection::BlockFloor.fixed_policy(),
        ),
        &paykit_lib::derive::natural_key::block_floor(&w.alice_id()),
    );
    wallet
        .app_mut()
        .put_record(&target, br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    let mut phone = payer_app(&w, "phone").await;
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    let views = phone.requests().await.unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert!(views[0].manual_only, "{views:?}");
    assert!(held_for_the_user(&phone).await);
}

/// The identity's `block_floor` record.
pub(crate) fn floor_record(w: &World) -> pubky_dispatch_client::app::RecordTarget {
    pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            "paykit.block_floor",
            paykit_lib::collections::Collection::BlockFloor.fixed_policy(),
        ),
        &paykit_lib::derive::natural_key::block_floor(&w.alice_id()),
    )
}

/// The value of the `block_floor` record as `app` holds it.
async fn floor_value(app: &Paykit) -> serde_json::Value {
    let records = app.app().records_of("paykit.block_floor").await.unwrap();
    let value = records[0].content.value().expect("a value");
    serde_json::from_slice(value).unwrap()
}

#[tokio::test]
async fn test_blocked_return_floor_rewritten_over_a_value_that_does_not_read_keeps_unknown_members()
{
    // Paykit wire 5.6, Rewriting the floor: a value that doesn't read is rewritten from the
    // floor seen, every member the writer doesn't know written back as read (Paykit wire 5).
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    let target = floor_record(&w);
    let mut first: serde_json::Value = serde_json::from_slice(
        &paykit_lib::records::BlockFloorRecord::new(1)
            .to_json()
            .unwrap(),
    )
    .unwrap();
    let unknown = serde_json::json!({"since": "2", "kinds": ["a", {"b": null}]});
    first["later_member"] = unknown.clone();
    phone
        .app_mut()
        .put_record(&target, &serde_json::to_vec(&first).unwrap(), Vec::new())
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(1));
    phone
        .app_mut()
        .put_record(&target, br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let rewritten = floor_value(&wallet).await;
    assert_eq!(rewritten["later_member"], unknown, "{rewritten}");
    assert_eq!(
        shared_floor(&wallet).await,
        Some(w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS)
    );
    // Nothing but the floor changed: the value is the one seen, rewritten.
    let mut expected = first;
    expected["floor"] = rewritten["floor"].clone();
    assert_eq!(rewritten, expected);
}

#[tokio::test]
async fn test_blocked_return_floor_delete_refused_and_the_floor_kept() {
    // Paykit wire 5.6: `block_floor` is permanent. No app deletes it, so the floor stays and
    // an unblock still goes.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    let target = floor_record(&w);
    let value = paykit_lib::records::BlockFloorRecord::new(1)
        .to_json()
        .unwrap();
    phone
        .app_mut()
        .put_record(&target, &value, Vec::new())
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(1));
    wallet.block(&w.carol_id()).await.unwrap();
    assert!(phone
        .app_mut()
        .delete_record(&target, Vec::new())
        .await
        .is_err());
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(1));
    wallet.unblock(&w.carol_id()).await.unwrap();
    assert!(!wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.carol_id()));
}

/// The key of the identity's `block_floor` record, as `app` derives it.
fn floor_key(w: &World, app: &Paykit) -> [u8; 32] {
    app.app().record_key(&floor_record(w)).unwrap()
}

/// Whether `app` keeps a divergence of the floor not yet followed by a later write (`fk`,
/// Paykit wire 5.6, Rewriting the floor).
async fn floor_divergence_kept(app: &Paykit) -> bool {
    app.app()
        .protocol_get("paykit", b"fk")
        .await
        .unwrap()
        .is_some_and(|bytes| {
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            !value["d"]["divergent_at"].is_null()
        })
}

/// `phone` writes a floor that reads, and `wallet` reads it; then the identity moves to a new
/// data epoch whose scope key `phone` is given and `wallet` isn't: the wallet still reads the
/// floor but can't write it, so a raise it owes stays unwritten until [`key_reaches`] it
/// (Paykit wire 5.6, Raising).
async fn floor_only_phone_writes(w: &World, wallet: &mut Paykit, phone: &mut Paykit) {
    phone
        .app_mut()
        .put_record(
            &floor_record(w),
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
    let epoch = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    crate::unrequested::store_bundle_from(w, phone.app_id(), &phone.app().cert().clone(), epoch);
    for _ in 0..2 {
        phone.receive(None).await.unwrap();
    }
}

/// The current data epoch's scope key reaches `app` ([`floor_only_phone_writes`]).
fn key_reaches(w: &World, app: &Paykit) {
    let epoch = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    crate::unrequested::store_bundle_from(w, app.app_id(), &app.app().cert().clone(), epoch);
}

/// Move the identity to a new data epoch whose scope keys no app holds yet: until an app
/// holds them it can't write the floor, so a raise it owes stays unwritten (Paykit wire 5.6,
/// Raising).
fn floor_unwritable(w: &World) {
    w.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
}

#[tokio::test]
async fn test_blocked_return_divergent_floor_rewritten_without_confirmation() {
    // Paykit wire 5.6, Rewriting the floor: once the wallet sees the floor divergent the floor
    // needs rewriting. It writes it again by itself at that receive, with no confirmation,
    // at the service time of its read plus the clock tolerance, which clears the view and
    // ends the mark it kept. A one-time request dated before the rewritten floor is paid only
    // by hand; a later one goes automatically, and an unblock raises the floor as usual.
    let w = World::new();
    let storage = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
    let mut phone = payer_app(&w, "phone").await;
    let mut shop = w.shop().await;
    let target = floor_record(&w);
    phone
        .app_mut()
        .put_record(
            &target,
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let first = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let key = floor_key(&w, &wallet);

    let seen_at = w.clock.now_ms();
    w.alice
        .dispatch()
        .make_divergent([0x5a; 16], key, [1; 32])
        .unwrap();
    wallet.receive(None).await.unwrap();
    let rewritten = shared_floor(&wallet).await.unwrap();
    assert!(
        rewritten >= seen_at + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS,
        "{rewritten}"
    );
    assert!(!floor_divergence_kept(&wallet).await);
    let held = wallet.app().records_of("paykit.block_floor").await.unwrap();
    assert!(held.iter().all(|record| !record.divergent));
    // The user isn't asked: the floor is no record shown as divergent.
    assert!(!wallet
        .divergent_records()
        .await
        .unwrap()
        .iter()
        .any(|shown| shown.record == key));
    // Dated before the rewritten floor: paid only by hand.
    automatic_floor_held(&w, &mut wallet, &first).await;

    // A later request goes automatically, and the unblock raises the floor as usual.
    w.clock.advance_ms(
        rewritten - w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS,
    );
    let later = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request_automatically(&later, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
    wallet.unblock(&w.carol_id()).await.unwrap();
    assert!(shared_floor(&wallet)
        .await
        .is_some_and(|floor| floor > rewritten));
}

#[tokio::test]
async fn test_blocked_return_divergence_reported_is_kept_until_a_later_write() {
    // Paykit wire 5.6, Rewriting the floor: the client's report of a divergence is kept before
    // the report is taken, also when the view shows it cleared, through a backup, and ends
    // only once the app reads a strictly later write, here its own rewrite.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    let target = floor_record(&w);
    phone
        .app_mut()
        .put_record(
            &target,
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .make_divergent([0x5a; 16], floor_key(&w, &wallet), [1; 32])
        .unwrap();
    wallet.app_mut().read_record(&target).await.unwrap();
    phone.receive(None).await.unwrap();
    phone
        .app_mut()
        .put_record(
            &target,
            &paykit_lib::records::BlockFloorRecord::new(2)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    let cleared = wallet.app_mut().read_record(&target).await.unwrap();
    assert!(cleared.is_some_and(|record| !record.divergent));
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Box::pin(Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    assert!(floor_divergence_kept(&restored).await);
    // Its first receive rewrites the floor, a strictly later write, which ends the mark.
    restored.receive(None).await.unwrap();
    assert!(!floor_divergence_kept(&restored).await);
    assert!(shared_floor(&restored).await.is_some_and(|floor| floor > 2));
}

#[tokio::test]
async fn test_blocked_return_handoff_of_a_request_dated_before_the_floor_not_repeated() {
    // Carol's request opens as any other, and its payment is left in flight. Bob's request
    // is then dropped for a block and asked for again, which raises the floor past carol's
    // request. Whatever its record holds, no app pays automatically a one-time request
    // dated before the floor: another app may have opened it before it held the floor. So
    // a resume makes no repeat of its handoff.
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let mut wallet = contacts_wallet_with(&w, store(), crate::common::day_window()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut shop = w.shop().await;
    let mut carol_shop = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let carols = request_from(&mut carol_shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(!wallet.request(&carols).await.unwrap().manual_only);
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = wallet
        .pay_request(&carols, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap()
    else {
        panic!("in flight");
    };
    w.clock.advance_ms(MINUTE_MS);
    request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(&wallet).await, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    assert!(shared_floor(&wallet).await.is_some());
    w.clock.advance_ms(MINUTE_MS);
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// Alice's wallet and phone, carol's request opened on the phone, and bob's request on its
/// way to being dropped for the block: the setup of the floor's two windows at a handoff.
async fn phone_paying_carol(w: &World) -> (Paykit, Paykit, Paykit, paykit_sdk::RequestRef) {
    // On the heap: the setup nests deep.
    Box::pin(phone_paying_carol_on(w, store())).await
}

/// [`phone_paying_carol`], the phone on `phone_store`.
async fn phone_paying_carol_on(
    w: &World,
    phone_store: Arc<dyn StateStore>,
) -> (Paykit, Paykit, Paykit, paykit_sdk::RequestRef) {
    let router = Arc::clone(&w.router) as Arc<dyn Transport>;
    Box::pin(phone_paying_carol_through(w, phone_store, router)).await
}

/// [`phone_paying_carol_on`], the phone's requests going through `transport`.
async fn phone_paying_carol_through(
    w: &World,
    phone_store: Arc<dyn StateStore>,
    transport: Arc<dyn Transport>,
) -> (Paykit, Paykit, Paykit, paykit_sdk::RequestRef) {
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let mut wallet = contacts_wallet(w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut phone = w
        .join_through(
            &w.alice,
            "phone",
            AppScopes::new().pay().build().unwrap(),
            crate::common::day_window(),
            phone_store,
            transport,
        )
        .await;
    let mut carol_shop = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let carols = request_from(&mut carol_shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    assert!(!phone.request(&carols).await.unwrap().manual_only);
    w.clock.advance_ms(MINUTE_MS);
    (wallet, phone, w.shop().await, carols)
}

/// A hook [`PayingStore`] runs once.
type StoreHook = Box<dyn FnOnce() + Send>;

/// A store that runs a hook once, during the commit of the first journal write at a stage:
/// `attempted`, before a first handoff's reads, or `paying`, after them and before the
/// payment method's call; and another once, during the next commit that keeps the deny list
/// as read from the dispatch.
#[derive(Default)]
pub(crate) struct PayingStore {
    inner: pubky_dispatch_client::store::MemoryStore,
    fail_payer_activity_read: std::sync::atomic::AtomicBool,
    hook: std::sync::Mutex<Option<(&'static str, StoreHook)>>,
    lists_hook: std::sync::Mutex<Option<StoreHook>>,
}

impl PayingStore {
    pub(crate) fn fail_next_payer_activity_read(&self) {
        self.fail_payer_activity_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn on_paying(&self, hook: impl FnOnce() + Send + 'static) {
        self.on_stage("paying", hook);
    }

    fn on_stage(&self, stage: &'static str, hook: impl FnOnce() + Send + 'static) {
        *self.hook.lock().unwrap() = Some((stage, Box::new(hook)));
    }

    fn on_deny_list_read(&self, hook: impl FnOnce() + Send + 'static) {
        *self.lists_hook.lock().unwrap() = Some(Box::new(hook));
    }
}

impl StateStore for PayingStore {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        let value = self.inner.get(ns, key)?;
        if self
            .fail_payer_activity_read
            .load(std::sync::atomic::Ordering::SeqCst)
            && key.starts_with(b"rec/")
            && value.as_deref().is_some_and(|bytes| {
                serde_json::from_slice::<serde_json::Value>(bytes).unwrap()["d"]["collection"]
                    == paykit_lib::collections::Collection::PayerActivity.name()
            })
        {
            self.fail_payer_activity_read
                .store(false, std::sync::atomic::Ordering::SeqCst);
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        Ok(value)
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
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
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
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}
impl PayingStore {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        let armed = self.hook.lock().unwrap().as_ref().map(|(stage, _)| *stage);
        let due = armed.is_some_and(|stage| {
            let marker = format!("\"stage\":\"{stage}\"");
            batch.writes().iter().any(|write| {
                matches!(write, pubky_dispatch_client::store::Write::Put { key, value, .. }
                    if key.starts_with(b"p/paykit/j/")
                        && value.windows(marker.len()).any(|w| w == marker.as_bytes()))
            })
        });
        let deny_list = batch.writes().iter().any(|write| {
            matches!(write, pubky_dispatch_client::store::Write::Put { key, .. } if key == b"p/paykit/dl")
        });
        let applied = apply(batch)?;
        if applied != pubky_dispatch_client::store::CommitOutcome::Applied {
            return Ok(applied);
        }
        if due {
            let hook = self.hook.lock().unwrap().take();
            if let Some((_, hook)) = hook {
                hook();
            }
        }
        if deny_list {
            if let Some(hook) = self.lists_hook.lock().unwrap().take() {
                hook();
            }
        }
        Ok(pubky_dispatch_client::store::CommitOutcome::Applied)
    }
}

/// The wallet drops bob's request and keeps him blocked until the timed unblock.
async fn wallet_about_to_raise_the_floor(w: &World, wallet: &mut Paykit, shop: &mut Paykit) {
    request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(wallet).await, 1);
    w.clock.advance_ms(11 * MINUTE_MS);
}

/// The phone starts carol's payment automatically, a first handoff, twice, each time in a
/// world of its own, the wallet about to raise the floor when `about_to_raise`. `write` runs
/// once carol's attempt is open, before the handoff's one pass of reads: the method isn't
/// called, and the attempt is known unsubmitted. Then it runs while the journal write of
/// `Paying` commits, after the pass: too late for this payment, which is made once (Paykit
/// spec 14, "Payment checks").
async fn held_before_the_reads_and_paid_after(
    about_to_raise: bool,
    write: impl Fn(&World, Paykit, Paykit) + Clone + Send + 'static,
) {
    for before in [true, false] {
        let w = Arc::new(World::new());
        let phone_store = Arc::new(PayingStore::default());
        // On the heap: the setup nests deep.
        let (mut wallet, mut phone, mut shop, carols) = Box::pin(phone_paying_carol_on(
            &w,
            Arc::clone(&phone_store) as Arc<dyn StateStore>,
        ))
        .await;
        if about_to_raise {
            Box::pin(wallet_about_to_raise_the_floor(&w, &mut wallet, &mut shop)).await;
        }
        assert_eq!(shared_floor(&wallet).await, None);
        let (world, write) = (Arc::clone(&w), write.clone());
        let stage = if before { "attempted" } else { "paying" };
        phone_store.on_stage(stage, move || write(&world, wallet, shop));
        let outcome =
            Box::pin(phone.pay_request_automatically(&carols, paykit_sdk::PayOptions::default()))
                .await
                .outcome
                .unwrap();
        if before {
            assert_first_handoff_held(&w, &phone, &outcome).await;
        } else {
            assert_first_handoff_paid(&w, &outcome);
        }
    }
}

/// The first handoff was held: the method isn't called, and the attempt is known unsubmitted.
async fn assert_first_handoff_held(w: &World, phone: &Paykit, outcome: &paykit_sdk::PayOutcome) {
    assert!(
        matches!(outcome, paykit_sdk::PayOutcome::Pending { .. }),
        "{outcome:?}"
    );
    assert_eq!(w.rail.pay_calls(&outcome.attempt_id()), 0);
    let payment = phone.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
}

/// The first handoff went: the method is called once, and paid once.
fn assert_first_handoff_paid(w: &World, outcome: &paykit_sdk::PayOutcome) {
    assert!(
        matches!(outcome, paykit_sdk::PayOutcome::Paid { .. }),
        "{outcome:?}"
    );
    assert_eq!(w.rail.pay_calls(&outcome.attempt_id()), 1);
    assert_eq!(w.rail.all_executions().len(), 1);
}

#[tokio::test]
async fn test_blocked_return_floor_raised_before_the_handoff_reads_holds_a_first_handoff() {
    // The wallet asks for bob's request again, raising the floor past carol's request.
    held_before_the_reads_and_paid_after(true, |w, mut wallet, _shop| {
        let bob = w.bob_id();
        // The wallet runs on its own thread while the phone's commit waits for it.
        let raised = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    wallet.unblock(&bob).await.unwrap();
                    wallet.receive(None).await.unwrap();
                    assert_eq!(asked(&wallet, &bob).await.len(), 1);
                    shared_floor(&wallet).await
                })
        })
        .join()
        .unwrap();
        assert!(raised.is_some());
    })
    .await;
}

#[tokio::test]
async fn test_blocked_return_floor_read_that_fails_holds_a_first_handoff() {
    // No raise at all, but the read of the floor before `Paying` fails: it never counts as a
    // floor that doesn't hold the request. Once `Paying` is journaled nothing is read, so a
    // read that would fail then stops nothing.
    held_before_the_reads_and_paid_after(false, |w, _wallet, _shop| {
        // The request record is read first, then the floor, which fails.
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/records/".into(),
                after: 1,
            });
    })
    .await;
}

#[tokio::test]
async fn test_blocked_return_request_back_by_a_live_mark_not_paid_automatically() {
    // Bob's request is dropped for the block and he is unblocked; whether he is flagged
    // isn't known, so nothing asks him. The unblock has already raised the floor. He sends
    // a request again on his own: its record is `manual_only`. An automatic first
    // handoff reads the record and holds: the method isn't called. The user pays it by
    // hand.
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut wallet = contacts_wallet(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    Box::pin(dropped_for_the_block(&w, &mut wallet, &mut shop)).await;
    lists.flagged_unknown(true);
    wallet.unblock(&w.bob_id()).await.unwrap();
    let again = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    assert!(shared_floor(&wallet).await.is_some());
    assert!(wallet.request(&again).await.unwrap().manual_only);
    assert!(held_for_the_user(&wallet).await);
    let outcome = wallet
        .pay_request_automatically(&again, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    let payment = wallet.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Attempted);
    // The resume ends the held attempt, known unsubmitted; by hand, the request is paid.
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 0);
    let paid = wallet
        .pay_request(&again, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(paid, paykit_sdk::PayOutcome::Paid { .. }),
        "{paid:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_request_marked_manual_only_before_the_handoff_reads_not_paid() {
    // Another payer app marks carol's record `manual_only`, raising no floor.
    held_before_the_reads_and_paid_after(false, |w, mut wallet, _shop| {
        let carol = w.carol_id();
        // The wallet runs on its own thread while the phone's commit waits for it.
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    wallet.receive(None).await.unwrap();
                    mark_manual_only(&mut wallet, &carol).await;
                    assert_eq!(shared_floor(&wallet).await, None);
                })
        })
        .join()
        .unwrap();
    })
    .await;
}

#[tokio::test]
async fn test_blocked_return_payee_blocked_before_the_handoff_reads_not_paid() {
    // Another payer app blocks carol.
    held_before_the_reads_and_paid_after(false, |w, mut wallet, _shop| {
        let carol = w.carol_id();
        // The wallet runs on its own thread while the phone's commit waits for it.
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async { wallet.app_mut().deny(&carol).await.unwrap() })
        })
        .join()
        .unwrap();
    })
    .await;
}

#[tokio::test]
async fn test_blocked_return_request_marked_manual_only_before_the_repeat_reads_it_not_repeated() {
    // At the resume, once the repeat has read the deny list, another payer app marks carol's
    // record `manual_only`, raising no floor. The record, read after that, holds the repeat.
    let w = World::new();
    Box::pin(repeat_while_the_wallet_writes(&w, OwnWrite::ManualOnly)).await;
}

#[tokio::test]
async fn test_blocked_return_request_cancelled_before_the_repeat_reads_it_not_repeated() {
    // Carol cancels her request, and no payer app has received the cancellation yet. At the
    // resume, once the repeat has read the deny list, another payer app receives it and
    // records it. The record, read after that, holds the repeat.
    let w = World::new();
    Box::pin(repeat_while_the_wallet_writes(&w, OwnWrite::Cancellation)).await;
}

#[tokio::test]
async fn test_blocked_return_request_cancelled_before_the_handoff_reads_not_paid() {
    // Carol cancels her request, and another payer app receives the cancellation and records
    // it.
    held_before_the_reads_and_paid_after(false, |w, mut wallet, _shop| {
        let carol = w.carol_id();
        // Carol and the wallet run on their own thread while the phone's commit waits.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(async {
                        Box::pin(carol_cancels(w)).await;
                        OwnWrite::Cancellation.run(&mut wallet, &carol).await;
                    })
            });
        });
    })
    .await;
}

/// What another payer app writes to carol's request record while the phone pays it.
#[derive(Clone, Copy)]
enum OwnWrite {
    /// Marks it `manual_only`, raising no floor.
    ManualOnly,
    /// Records carol's cancellation, sent before.
    Cancellation,
}

impl OwnWrite {
    /// `app` reads its messages, then writes this to `payee`'s one request it holds.
    async fn run(self, app: &mut Paykit, payee: &[u8; 32]) {
        app.receive(None).await.unwrap();
        match self {
            Self::ManualOnly => {
                mark_manual_only(app, payee).await;
                assert_eq!(shared_floor(app).await, None);
            }
            Self::Cancellation => {
                let request = app
                    .requests()
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|view| view.request.payee == *payee)
                    .expect("the request")
                    .request;
                assert_eq!(
                    app.request(&request).await.unwrap().status,
                    paykit_sdk::RequestStatus::Cancelled
                );
            }
        }
    }
}

/// Carol cancels her one request to alice, from another app of hers.
async fn carol_cancels(w: &World) {
    let mut seller_wallet = w
        .join(
            &w.carol,
            "seller-wallet",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let record = seller_wallet.payee_activity().await.unwrap()[0].record;
    seller_wallet
        .cancel_sent_request(&record, None)
        .await
        .unwrap();
}

/// The phone leaves an automatic payment of carol's request in flight. At the resume, while
/// the phone keeps the deny list it read, before it reads her record, the wallet makes
/// `write` (carol's cancellation is sent before the resume). The method isn't called again,
/// and the attempt stays open for the method's history or a receipt, at this resume and the
/// next.
async fn repeat_while_the_wallet_writes(w: &World, write: OwnWrite) {
    let phone_store = Arc::new(PayingStore::default());
    // On the heap: the setup nests deep.
    let (mut wallet, mut phone, _shop, carols) = Box::pin(phone_paying_carol_on(
        w,
        Arc::clone(&phone_store) as Arc<dyn StateStore>,
    ))
    .await;
    let attempt_id = paid_in_flight(w, &mut phone, &carols, Initiator::Automatic).await;
    w.clock.advance_ms(MINUTE_MS);
    if matches!(write, OwnWrite::Cancellation) {
        Box::pin(carol_cancels(w)).await;
    }
    let carol = w.carol_id();
    phone_store.on_deny_list_read(move || {
        // The wallet runs on its own thread while the phone's commit waits for it.
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(write.run(&mut wallet, &carol))
        })
        .join()
        .unwrap();
    });
    Box::pin(phone.resume_payments()).await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    let payment = phone.payments().await.unwrap().remove(0);
    assert_eq!(payment.stage, paykit_sdk::Stage::Paying);
    Box::pin(phone.resume_payments()).await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

/// `app` writes the payer record of `payee`'s one request it holds with `manual_only`.
async fn mark_manual_only(app: &mut Paykit, payee: &[u8; 32]) {
    let request = app
        .requests()
        .await
        .unwrap()
        .into_iter()
        .find(|view| view.request.payee == *payee)
        .expect("the request")
        .request;
    let collection = paykit_lib::collections::Collection::PayerActivity;
    let target = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::request_record(payee, &request.request_hash),
    );
    let key = app.app().record_key(&target).unwrap();
    let records = app.app().records_of(collection.name()).await.unwrap();
    let held = records
        .iter()
        .find(|record| record.key == key)
        .expect("the record");
    let mut value: serde_json::Value =
        serde_json::from_slice(held.content.value().expect("a value")).unwrap();
    value["manual_only"] = serde_json::Value::Bool(true);
    app.app_mut()
        .put_record(&target, &serde_json::to_vec(&value).unwrap(), Vec::new())
        .await
        .unwrap();
}

/// Which of the phone's reads at an automatic handoff another payer app's write lands
/// around: of the deny list, carol's request record, or the block floor.
#[derive(Clone, Copy)]
enum AroundRead {
    /// The wallet blocks carol.
    DenyList,
    /// The wallet marks carol's request record `manual_only`, raising no floor.
    Record,
    /// The wallet raises the floor past carol's request.
    Floor,
}

impl AroundRead {
    /// A part of the path of the phone's read.
    fn path(self, w: &World, phone: &Paykit, carols: &paykit_sdk::RequestRef) -> String {
        let target = |collection: paykit_lib::collections::Collection, natural: Vec<u8>| {
            let target = pubky_dispatch_client::app::RecordTarget::new(
                pubky_dispatch_client::app::Collection::new(
                    collection.name(),
                    collection.policy(None),
                ),
                &natural,
            );
            let key = phone.app().record_key(&target).unwrap();
            format!("/records/{}", pubky_dispatch_core::enc::b64(&key))
        };
        match self {
            Self::DenyList => "/allow".into(),
            Self::Record => target(
                paykit_lib::collections::Collection::PayerActivity,
                paykit_lib::derive::natural_key::request_record(
                    &carols.payee,
                    &carols.request_hash,
                ),
            ),
            Self::Floor => target(
                paykit_lib::collections::Collection::BlockFloor,
                paykit_lib::derive::natural_key::block_floor(&w.alice_id()),
            ),
        }
    }

    /// The wallet makes the write, on its own thread while the phone waits for it.
    fn write(self, w: &World, mut wallet: Paykit) {
        let carol = w.carol_id();
        let bob = w.bob_id();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    match self {
                        Self::DenyList => wallet.app_mut().deny(&carol).await.unwrap(),
                        Self::Record => OwnWrite::ManualOnly.run(&mut wallet, &carol).await,
                        Self::Floor => {
                            wallet.unblock(&bob).await.unwrap();
                            wallet.receive(None).await.unwrap();
                            assert_eq!(asked(&wallet, &bob).await.len(), 1);
                            assert!(shared_floor(&wallet).await.is_some());
                        }
                    }
                })
        })
        .join()
        .unwrap();
    }
}

/// The phone starts carol's payment automatically, a first handoff; once her attempt is open,
/// the wallet makes `write` right after the phone's one read of what it changes: too late for
/// this payment, which is made once (Paykit spec 14, "Payment checks"). The same writes before
/// the reads are [`held_before_the_reads_and_paid_after`]'s.
async fn first_handoff_with_a_write_after_its_read(w: &Arc<World>, write: AroundRead) {
    let phone_store = Arc::new(PayingStore::default());
    let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    // On the heap: the setup nests deep.
    let (mut wallet, mut phone, mut shop, carols) = Box::pin(phone_paying_carol_through(
        w,
        Arc::clone(&phone_store) as Arc<dyn StateStore>,
        Arc::clone(&reads) as Arc<dyn Transport>,
    ))
    .await;
    if matches!(write, AroundRead::Floor) {
        Box::pin(wallet_about_to_raise_the_floor(w, &mut wallet, &mut shop)).await;
    }
    assert_eq!(shared_floor(&wallet).await, None);
    let path = write.path(w, &phone, &carols);
    let world = Arc::clone(w);
    let armed = Arc::clone(&reads);
    phone_store.on_stage("attempted", move || {
        armed.after_read(&path, move || write.write(&world, wallet));
    });
    let outcome =
        Box::pin(phone.pay_request_automatically(&carols, paykit_sdk::PayOptions::default()))
            .await
            .outcome
            .unwrap();
    assert!(reads.fired());
    assert_first_handoff_paid(w, &outcome);
}

/// The phone leaves an automatic payment of carol's request in flight, and the wallet makes
/// `write`. `before` the resume, the method isn't called again, and the attempt stays open, at
/// this resume and the next. Right after the read of it in the repeat's pass, which starts
/// with the deny list, it is too late for this repeat, which goes under the attempt's key,
/// paid once (Paykit spec 14, "Payment checks").
async fn repeat_with_a_write_around_its_read(write: AroundRead, before: bool) {
    let w = Arc::new(World::new());
    let phone_store = Arc::new(PayingStore::default());
    let reads = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    // On the heap: the setup nests deep.
    let (mut wallet, mut phone, mut shop, carols) = Box::pin(phone_paying_carol_through(
        &w,
        Arc::clone(&phone_store) as Arc<dyn StateStore>,
        Arc::clone(&reads) as Arc<dyn Transport>,
    ))
    .await;
    let attempt_id = paid_in_flight(&w, &mut phone, &carols, Initiator::Automatic).await;
    if matches!(write, AroundRead::Floor) {
        Box::pin(wallet_about_to_raise_the_floor(&w, &mut wallet, &mut shop)).await;
    }
    w.clock.advance_ms(MINUTE_MS);
    if before {
        write.write(&w, wallet);
    } else {
        let world = Arc::clone(&w);
        let path = write.path(&w, &phone, &carols);
        let armed = Arc::clone(&reads);
        let hook = move || write.write(&world, wallet);
        if matches!(write, AroundRead::DenyList) {
            armed.after_read(&path, hook);
        } else {
            phone_store.on_deny_list_read(move || armed.after_read(&path, hook));
        }
    }
    Box::pin(phone.resume_payments()).await.unwrap();
    let payment = phone.payments().await.unwrap().remove(0);
    if before {
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
        assert_eq!(payment.stage, paykit_sdk::Stage::Paying);
        Box::pin(phone.resume_payments()).await.unwrap();
        assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    } else {
        assert!(reads.fired());
        assert_eq!(w.rail.pay_calls(&attempt_id), 2);
        assert_eq!(w.rail.all_executions().len(), 1);
    }
}

#[tokio::test]
async fn test_blocked_return_payee_blocked_after_the_deny_list_read_paid_once() {
    // The phone reads the deny list, which doesn't hold carol; right after that read, another
    // payer app blocks her.
    let w = Arc::new(World::new());
    Box::pin(first_handoff_with_a_write_after_its_read(
        &w,
        AroundRead::DenyList,
    ))
    .await;
}

#[tokio::test]
async fn test_blocked_return_request_marked_manual_only_after_the_record_read_paid_once() {
    // The phone reads carol's record, open and not `manual_only`; right after that read,
    // another payer app marks it `manual_only`.
    let w = Arc::new(World::new());
    Box::pin(first_handoff_with_a_write_after_its_read(
        &w,
        AroundRead::Record,
    ))
    .await;
}

#[tokio::test]
async fn test_blocked_return_floor_raised_after_the_floor_read_paid_once() {
    // The phone reads the floor, which no app has raised; right after that read, another
    // payer app raises it past carol's request.
    let w = Arc::new(World::new());
    Box::pin(first_handoff_with_a_write_after_its_read(
        &w,
        AroundRead::Floor,
    ))
    .await;
}

#[tokio::test]
async fn test_blocked_return_payee_blocked_around_the_repeat_deny_list_read() {
    // Another payer app blocks carol before the repeat reads the deny list, or right after.
    for before in [true, false] {
        Box::pin(repeat_with_a_write_around_its_read(
            AroundRead::DenyList,
            before,
        ))
        .await;
    }
}

#[tokio::test]
async fn test_blocked_return_request_marked_manual_only_around_the_repeat_record_read() {
    // Another payer app marks carol's record `manual_only` before the repeat reads it, or
    // right after.
    for before in [true, false] {
        Box::pin(repeat_with_a_write_around_its_read(
            AroundRead::Record,
            before,
        ))
        .await;
    }
}

#[tokio::test]
async fn test_blocked_return_floor_raised_around_the_repeat_floor_read() {
    // Another payer app raises the floor past carol's request before the repeat reads it, or
    // right after.
    for before in [true, false] {
        Box::pin(repeat_with_a_write_around_its_read(
            AroundRead::Floor,
            before,
        ))
        .await;
    }
}

#[tokio::test]
async fn test_blocked_return_floor_kept_copy_not_taken_for_the_dispatch_at_a_handoff() {
    // The phone holds the floor of a first raise, under carol's request. The wallet raises it
    // again, past her request, and the phone reads nothing meanwhile. At the phone's
    // automatic handoff, the Dispatch answers the floor's reads `404`: the copy the phone keeps
    // isn't taken for the Dispatch's write, and the absence of a permanent floor it holds live
    // is the rollback alarm, so the method isn't called.
    let w = World::new();
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut phone = w
        .join_with(
            &w.alice,
            "phone",
            AppScopes::new().pay().build().unwrap(),
            crate::common::day_window(),
            store(),
        )
        .await;
    let mut shop = w.shop().await;
    Box::pin(wallet_raises_the_floor(&w, &mut wallet, &mut shop)).await;
    phone.receive(None).await.unwrap();
    let first = shared_floor(&phone).await.expect("the first raise");
    w.clock.advance_ms(MINUTE_MS);
    let mut carol_shop = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let carols = request_from(&mut carol_shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    phone.receive(None).await.unwrap();
    assert!(!phone.request(&carols).await.unwrap().manual_only);
    w.clock.advance_ms(MINUTE_MS);
    request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(shared_floor(&wallet)
        .await
        .is_some_and(|floor| floor > first));
    assert_eq!(shared_floor(&phone).await, Some(first));
    let path = AroundRead::Floor.path(&w, &phone, &carols);
    for _ in 0..4 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: path.clone(),
                code: pubky_dispatch_core::http::ErrorCode::NotFound,
                current: serde_json::Value::Null,
            });
    }
    // The floor is permanent: a `404` for the floor the phone holds live is the rollback
    // alarm (Paykit wire 5.6, Seen floor and permanence), and the method isn't called.
    let outcome = phone
        .pay_request_automatically(&carols, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    assert!(
        matches!(
            outcome,
            Err(paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Alarm(_)
            ))
        ),
        "{outcome:?}"
    );
    assert!(phone.app().alarm().is_some());
    assert!(w.rail.all_pay_calls().is_empty());
}

/// The wallet drops bob's request for the block and asks for it again, raising the floor
/// past carol's request; the phone reads nothing meanwhile.
async fn wallet_raises_the_floor(w: &World, wallet: &mut Paykit, shop: &mut Paykit) {
    request_from(shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(block_marks(wallet).await, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(wallet, &w.bob_id()).await.len(), 1);
    assert!(shared_floor(wallet).await.is_some());
}

/// Start the named kind of attempt and leave its handoff in flight.
async fn paid_in_flight(
    w: &World,
    phone: &mut Paykit,
    carols: &paykit_sdk::RequestRef,
    by: Initiator,
) -> paykit_lib::AttemptId {
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let options = paykit_sdk::PayOptions::default();
    let paid = if by == Initiator::User {
        phone.pay_request(carols, options).await
    } else {
        phone.pay_request_automatically(carols, options).await
    };
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = paid.outcome.unwrap() else {
        panic!("in flight");
    };
    attempt_id
}

/// [`shared_floor_wallet`], once it can't write the identity's floor ([`floor_unwritable`]).
async fn unwritable_floor_wallet(
    w: &World,
    storage: Arc<dyn StateStore>,
) -> (Paykit, Paykit, paykit_sdk::RequestRef) {
    let (mut wallet, shop, subscription) = shared_floor_wallet(w, storage).await;
    floor_unwritable(w);
    wallet.receive(None).await.unwrap();
    (wallet, shop, subscription)
}

/// Alice's wallet, holding `paykit_pay` and contacts, on `storage`, with carol blocked, a
/// subscription of bob's accepted, and the floor the identity shares. Returns the wallet,
/// bob's shop and the subscription.
async fn shared_floor_wallet(
    w: &World,
    storage: Arc<dyn StateStore>,
) -> (Paykit, Paykit, paykit_sdk::RequestRef) {
    let mut wallet = contacts_wallet(w, storage).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let mut shop = w.shop().await;
    let sent = shop
        .send_request(
            w.alice_id(),
            crate::periods::monthly(w.clock.now_ms(), None),
        )
        .await
        .unwrap();
    let subscription = sent.request.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&subscription).await.unwrap();
    shop.receive(None).await.unwrap();
    let mut phone = payer_app(w, "phone").await;
    phone
        .app_mut()
        .put_record(
            &floor_record(w),
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    (wallet, shop, subscription)
}

#[tokio::test]
async fn test_blocked_return_restore_widening_held_asks_no_one() {
    // Paykit wire 5.6, Raising: restored in place with its cursor not known, the wallet owes
    // the widening's raise and can't write it over a floor it can't write. The widening names no
    // sender, so no one is asked to re-send while it is owed, and its re-send request waits.
    let w = World::new();
    let storage = store();
    let (mut wallet, _shop, _subscription) = shared_floor_wallet(&w, Arc::clone(&storage)).await;
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let since = w.clock.now_ms();
    let mut restored = Box::pin(Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut restored).await;
    floor_unwritable(&w);
    for _ in 0..2 {
        restored.receive(None).await.unwrap();
        w.clock.advance_ms(11 * MINUTE_MS);
    }
    assert!(widening_owed(&restored).await);
    assert_eq!(asked_since(&restored, &w.bob_id(), since).await, 0);
    restored.flush().await.unwrap();
    assert_eq!(asked_since(&restored, &w.bob_id(), since).await, 0);
    let error = restored
        .request_resend(
            w.bob_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(0),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.refusal(),
            Some(paykit_sdk::Refusal::NotNow(
                paykit_sdk::NotNowReason::EarlierWriteUnresolved(_)
            ))
        ),
        "{error}"
    );
}

/// How many re-send requests `app` delivered to `to` since `since_ms`.
async fn asked_since(app: &Paykit, to: &[u8; 32], since_ms: u64) -> usize {
    app.app()
        .sent_to(to, since_ms, u64::MAX)
        .await
        .unwrap()
        .iter()
        .filter(|m| m.kind == "paykit.resend_request")
        .count()
}

/// The reconciliation a restore owes before any payment, done.
async fn reconciled(app: &mut Paykit) {
    let mut done = app.reconcile().await;
    for _ in 0..4 {
        if done.is_ok() {
            break;
        }
        app.receive(None).await.unwrap();
        done = app.reconcile().await;
    }
    done.unwrap();
    app.finish_restore().await.unwrap();
}

#[tokio::test]
async fn test_blocked_return_floor_seen_then_gone_after_a_restore_holds() {
    // Paykit wire 5.6, Seen floor and permanence: restored on a fresh device, the wallet
    // holds no copy of the floor it saw live; the Dispatch then answers that it has none, with
    // no provider loss. The highest floor seen doesn't make that absence lawful: every
    // one-time request counts as dated before the floor.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    wallet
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
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    let key = floor_key(&w, &wallet);
    drop(wallet);
    w.alice.dispatch().drop_record(&key).unwrap();
    let storage = store();
    let mut restored = Box::pin(Paykit::restore(
        w.env(&w.alice, Arc::clone(&storage)),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    // Listed after the restore, the floor seen live is gone: the rollback alarm. The app
    // stops, so no one-time request is paid automatically, and the alarm is kept across a
    // reopen.
    let _ = restored.receive(None).await;
    assert!(restored.app().alarm().is_some());
    let request = request_from(&mut shop, w.alice_id(), draft("5", w.clock.now_ms())).await;
    let outcome = restored
        .pay_request_automatically(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    assert!(
        !matches!(outcome, Ok(paykit_sdk::PayOutcome::Paid { .. })),
        "{outcome:?}"
    );
    assert!(w.rail.all_executions().is_empty());
    let app_id = restored.app().app_id();
    drop(restored);
    let reopened = w
        .load_on_clock(&w.alice, storage, app_id, Arc::clone(&w.clock))
        .await;
    assert!(reopened.app().alarm().is_some());
}

#[tokio::test]
async fn test_blocked_return_missed_item_under_the_hold_asks_no_one() {
    // Paykit wire 5.6, Raising: a `missed` item's widening is owed from the commit that
    // writes it. Under the hold, its raise can't be written: no one is asked to re-send, in
    // the receive that takes the item or after, and a re-send request waits.
    let w = World::new();
    let (mut wallet, _shop, _subscription) = unwritable_floor_wallet(&w, store()).await;
    let since = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert_eq!(asked_since(&wallet, &w.bob_id(), since).await, 0);
    // Its read of the lists is due at once, the hold notwithstanding.
    assert!(missed_widening_read(&wallet).await);
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    wallet.flush().await.unwrap();
    assert!(widening_owed(&wallet).await);
    assert_eq!(asked_since(&wallet, &w.bob_id(), since).await, 0);
    let error = wallet
        .request_resend(
            w.bob_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(0),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.refusal(),
            Some(paykit_sdk::Refusal::NotNow(
                paykit_sdk::NotNowReason::EarlierWriteUnresolved(_)
            ))
        ),
        "{error}"
    );
}

#[tokio::test]
async fn test_blocked_return_missed_item_holds_a_due_mark_ask_until_its_raise() {
    // Paykit wire 5.6, Raising: with no hold, a `missed` item comes while carol is blocked and
    // bob's mark is due. Its widening is owed before its read of the lists, so bob's ask
    // waits for that read, which the receive taking the item makes after the feed: the
    // widening and its raise applied, bob is asked in that receive.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let _shop = w.shop().await;
    let since = w.clock.now_ms();
    due_mark(&mut wallet, &w.bob_id(), since - 2_000).await;
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(!widening_owed(&wallet).await);
    assert!(shared_floor(&wallet).await.is_some());
    assert!(mark_asked(&wallet).await);
}

#[tokio::test]
async fn test_blocked_return_conflicting_widening_raise_keeps_the_receive_going() {
    // Paykit wire 5.6, Raising: a `missed` item comes while carol is blocked. Its widening's
    // raise meets `409 conflict` on its write and again on its retry: the widening stays owed,
    // the read of the lists stands, and the next read applies it with its raise.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let since = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    // The receive that takes the item reads the lists for it, and its raise conflicts twice.
    wallet.receive(None).await.unwrap();
    assert!(missed_widening_read(&wallet).await);
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(!widening_owed(&wallet).await);
    assert!(shared_floor(&wallet).await.is_some());
}

#[tokio::test]
async fn test_blocked_return_missed_item_with_nothing_to_ask_read_in_its_receive() {
    // Paykit wire 5.6, Raising: a `missed` item comes while carol is blocked, with no mark due
    // and no ask queued. Its widening's read of the lists is made in the receive that takes
    // it, so the widening and its raise are applied there.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let since = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(!widening_owed(&wallet).await);
    assert!(shared_floor(&wallet).await.is_some());
}

#[tokio::test]
async fn test_blocked_return_missed_item_under_the_hold_read_in_its_receive() {
    // Paykit wire 5.6, Raising: over a floor the wallet can't write, with nothing to ask, a
    // `missed` item's read of the lists is still made in the receive that takes it; its raise
    // waits.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let mut phone = payer_app(&w, "phone").await;
    phone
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
    wallet.receive(None).await.unwrap();
    floor_unwritable(&w);
    wallet.receive(None).await.unwrap();
    let since = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(missed_widening_read(&wallet).await);
}

#[tokio::test]
async fn test_blocked_return_missed_item_holds_a_due_mark_ask_while_its_read_fails() {
    // Paykit wire 5.6, Raising: with no hold, a `missed` item comes while carol is blocked and
    // bob's mark is due. Its widening is owed before its read of the lists, so bob's ask
    // waits; the reads failing in that receive, its own after the feed included, nothing is
    // raised and no ask is made. Once a read applies the widening and its raise, bob's ask is
    // made.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let _shop = w.shop().await;
    let since = w.clock.now_ms();
    due_mark(&mut wallet, &w.bob_id(), since - 2_000).await;
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    for _ in 0..6 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/allow".into(),
                after: 0,
            });
    }
    let _ = wallet.receive(None).await;
    assert!(widening_owed(&wallet).await);
    assert!(!mark_asked(&wallet).await);
    assert_eq!(asked_since(&wallet, &w.bob_id(), since).await, 0);
    for _ in 0..6 {
        let _ = wallet.app_mut().allow_list().await;
    }
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(!widening_owed(&wallet).await);
    assert!(shared_floor(&wallet).await.is_some());
    assert!(mark_asked(&wallet).await);
}

#[tokio::test]
async fn test_blocked_return_missed_item_read_in_its_receive_at_a_contacts_only_app() {
    // Paykit wire 5.6, Raising: an app holding `paykit_contacts` alone, which writes no
    // floor, takes a `missed` item while carol is blocked: the item's read of the lists is
    // made in that receive, and carol is marked from it.
    let w = World::new();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.block(&w.carol_id()).await.unwrap();
    contacts.receive(None).await.unwrap();
    let since = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    contacts.receive(None).await.unwrap();
    assert!(!widening_owed(&contacts).await);
    assert!(block_marks(&contacts).await > 0);
}

#[tokio::test]
async fn test_blocked_return_missed_item_over_a_refused_lower_write_applied_with_no_notice() {
    // Paykit wire 5.6, Raising; Seen floor and permanence: the wallet refused a lower floor
    // write and keeps the higher. A `missed` item comes while carol is blocked: its read of
    // the lists, made once the records are listed again, writes the held floor over the
    // lower write in that receive, and the host is told of no raise waiting.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let high = w.clock.now_ms() + 24 * 60 * MINUTE_MS;
    let mut phone = payer_app(&w, "phone").await;
    for floor in [high, 1] {
        phone
            .app_mut()
            .put_record(
                &floor_record(&w),
                &paykit_lib::records::BlockFloorRecord::new(floor)
                    .to_json()
                    .unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(shared_floor(&wallet).await, Some(high));
    let since = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(!widening_owed(&wallet).await);
    assert_eq!(raise_waiting_notices(&wallet).await, 0);
}

/// Whether the unverified mark's ask was made: its request signed and queued.
async fn mark_asked(app: &Paykit) -> bool {
    app.app()
        .protocol_scan("paykit", b"ud/")
        .await
        .unwrap()
        .iter()
        .any(|(_, value)| {
            let value: serde_json::Value = serde_json::from_slice(value).unwrap();
            !value["d"]["queued"].is_null()
        })
}

/// Whether every `missed` item's widening `app` keeps holds its read of the lists.
async fn missed_widening_read(app: &Paykit) -> bool {
    let widenings = app.app().protocol_scan("paykit", b"bw/").await.unwrap();
    !widenings.is_empty()
        && widenings.iter().all(|(_, value)| {
            let value: serde_json::Value = serde_json::from_slice(value).unwrap();
            !value["d"]["deny"].is_null()
        })
}

/// A mark of an entry from `sender` dropped unverified, due to be asked for again.
async fn due_mark(app: &mut Paykit, sender: &[u8; 32], at: u64) {
    let value = serde_json::json!({
        "v": 11,
        "d": {
            "sender": pubky_dispatch_core::enc::b64(sender),
            "earliest_ms": at,
            "latest_ms": at,
            "due": true,
            "asked_at_ms": null,
            "queued": null,
        }
    });
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("ud/{}", pubky_dispatch_core::enc::b64(sender)).into_bytes(),
                value: serde_json::to_vec(&value).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_blocked_return_unwritten_raise_told_once_and_gone_once_written() {
    // Paykit wire 5.6, Raising: another app unblocks bob while the wallet can't write the
    // floor, so its raise can't be written. The host is told once, over later receives, each reading the lists
    // once; acknowledged after a reopen, it isn't told again in that load, and after the next
    // reopen it is.
    // Once the key reaches the wallet, the raise is written and the notice goes.
    let w = World::new();
    let storage = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(&w, "phone").await;
    floor_only_phone_writes(&w, &mut wallet, &mut phone).await;
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        w.clock.advance_ms(11 * MINUTE_MS);
        wallet.receive(None).await.unwrap();
    }
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(raise_waiting_notices(&wallet).await, 1);
    let reads = |w: &World| {
        w.router
            .log()
            .iter()
            .filter(|line| line.contains("/allow"))
            .count()
    };
    for _ in 0..3 {
        let before = reads(&w);
        w.clock.advance_ms(5_000);
        wallet.receive(None).await.unwrap();
        // The raise is tried with one read of the lists; the client reads them once more
        // before the feed, after the copy it took.
        assert!(reads(&w) <= before + 2);
    }
    assert_eq!(raise_waiting_notices(&wallet).await, 1);
    // Reopened, it is still shown; acknowledged before the first receive, it isn't told again
    // in this load.
    let app_id = wallet.app().app_id();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&storage), app_id, Arc::clone(&w.clock))
        .await;
    let shown = wallet.notices().await.unwrap();
    let notice = shown
        .iter()
        .find(|notice| notice.kind == paykit_sdk::NoticeKind::FloorRaiseWaiting)
        .unwrap();
    wallet.acknowledge_notice(&notice.id).await.unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_waiting_notices(&wallet).await, 0);
    // Reopened again, the raise still unwritten: it is told again.
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, Arc::clone(&storage), app_id, Arc::clone(&w.clock))
        .await;
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_waiting_notices(&wallet).await, 1);
    // The key reaches the wallet: the next receive writes the raise, and the notice goes with
    // it.
    key_reaches(&w, &wallet);
    for _ in 0..2 {
        w.clock.advance_ms(5_000);
        wallet.receive(None).await.unwrap();
    }
    assert!(!unblock_raise_owed(&wallet).await);
    assert_eq!(raise_waiting_notices(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_return_unwritten_raise_waits_from_its_second_try() {
    // Paykit wire 5.6, Raising: without the current data epoch's scope key, the wallet's
    // raise for another app's unblock can't be written. After the first such try it
    // tries again at the next receive; after the second in a row it waits a minute, reading
    // neither the lists nor the floor for it meanwhile, then doubles the wait. A change to the
    // floor record ends the wait, and the tries start over.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(&w, "phone").await;
    floor_only_phone_writes(&w, &mut wallet, &mut phone).await;
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, Some((1, 0)));
    // The first retry goes at the next receive; the second unwritten try starts the wait.
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((2, 60_000)));
    // While it waits, neither the lists nor the floor is read for it.
    let reads_for_the_raise = |w: &World, from: usize| {
        w.router.log()[from..]
            .iter()
            .filter(|line| line.contains("/allow") || line.contains("/records/"))
            .count()
    };
    let before = w.router.log().len();
    w.clock.advance_ms(30_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(reads_for_the_raise(&w, before), 0);
    assert_eq!(raise_retry(&wallet).await, Some((2, 60_000)));
    // Once it passes, the raise is tried, and the next wait is twice as long.
    w.clock.advance_ms(31_000);
    let before = w.router.log().len();
    wallet.receive(None).await.unwrap();
    assert!(reads_for_the_raise(&w, before) > 0);
    assert_eq!(raise_retry(&wallet).await, Some((3, 120_000)));
    // A change to the floor record ends the wait: tried at the next receive, from one again.
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(2)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((1, 0)));
}

#[tokio::test]
async fn test_blocked_return_raise_waiting_on_a_sealed_floor_tried_once_the_key_is_held() {
    // Paykit wire 5.6, Raising: a floor record sealed under a data epoch whose scope key the
    // wallet doesn't hold can't be read, so the raise waits from its second try. The key
    // arriving ends the wait with no change to the record: the raise goes at the next receive.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(&w, "phone").await;
    w.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
    let epoch = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    crate::unrequested::store_bundle_from(&w, phone.app_id(), &phone.app().cert().clone(), epoch);
    phone.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    phone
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
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, Some((2, 60_000)));
    crate::unrequested::store_bundle_from(&w, wallet.app_id(), &wallet.app().cert().clone(), epoch);
    w.clock.advance_ms(5_000);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert!(!unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, None);
}

#[tokio::test]
async fn test_blocked_return_raise_waiting_for_the_current_scope_key_tried_once_it_is_held() {
    // Paykit wire 5.6, Raising: the wallet still opens the floor record sealed at an earlier
    // data epoch, but without the current epoch's scope key it can't write the raise, so the
    // raise waits from its second try. The key arriving ends the wait, the record unchanged.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(&w, "phone").await;
    phone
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
    wallet.receive(None).await.unwrap();
    w.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
    let epoch = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, Some((2, 60_000)));
    crate::unrequested::store_bundle_from(&w, wallet.app_id(), &wallet.app().cert().clone(), epoch);
    w.clock.advance_ms(5_000);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert!(!unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, None);
}

/// A wallet owing the raise for another app's unblock of bob over a floor value that doesn't
/// read, left unwritten twice in a row: it waits a minute (Paykit wire 5.6, Raising). Carol is
/// invited and, with `carol_blocked`, blocked, as the wallet's lists show.
async fn waiting_raise(w: &World, carol_blocked: bool) -> (Paykit, Paykit, Paykit, Paykit) {
    waiting_raise_in(w, carol_blocked, store()).await
}

/// [`waiting_raise`], the wallet's state in `storage`.
async fn waiting_raise_in(
    w: &World,
    carol_blocked: bool,
    storage: Arc<dyn StateStore>,
) -> (Paykit, Paykit, Paykit, Paykit) {
    let mut wallet = contacts_wallet(w, storage).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut shop = w.shop().await;
    dropped_for_the_block(w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(w, "phone").await;
    floor_only_phone_writes(w, &mut wallet, &mut phone).await;
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    if carol_blocked {
        contacts.block(&w.carol_id()).await.unwrap();
    }
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, Some((2, 60_000)));
    (wallet, shop, phone, contacts)
}

#[tokio::test]
async fn test_blocked_return_waiting_raise_not_tried_by_a_read_for_another_cause() {
    // Paykit wire 5.6, Raising: while bob's raise waits, the user unblocks carol. That call
    // reads the lists, and its own raise meets the floor that doesn't read, but bob's raise
    // isn't tried by that read: its tries and wait stay as they were.
    let w = World::new();
    let (mut wallet, _shop, _phone, _contacts) = waiting_raise(&w, true).await;
    w.clock.advance_ms(5_000);
    let before = w.router.log().len();
    assert!(wallet.unblock(&w.carol_id()).await.is_err());
    assert!(w.router.log()[before..]
        .iter()
        .any(|line| line.contains("/allow")));
    assert_eq!(raise_retry(&wallet).await, Some((2, 60_000)));
}

#[tokio::test]
async fn test_blocked_return_raise_owed_to_a_later_time_starts_its_tries_anew() {
    // Paykit wire 5.6, Raising: while bob's raise waits, another app unblocks carol. Once the
    // wait passes, the read of the lists owes the raise to carol's later time: a new raise,
    // its tries counted from one again.
    let w = World::new();
    let (mut wallet, _shop, _phone, mut contacts) = waiting_raise(&w, true).await;
    contacts.unblock(&w.carol_id()).await.unwrap();
    w.clock.advance_ms(61_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((1, 0)));
}

#[tokio::test]
async fn test_blocked_return_one_read_leaving_two_raises_unwritten_counts_one_try() {
    // Paykit wire 5.6, Raising: a `missed` item comes while carol is blocked, and its read of
    // the lists fails; then another app unblocks bob. The next read leaves both the
    // widening's raise and bob's unwritten, the scope key awaited: one try,
    // tried again at the next receive.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let mut phone = payer_app(&w, "phone").await;
    floor_only_phone_writes(&w, &mut wallet, &mut phone).await;
    wallet.receive(None).await.unwrap();
    let since = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, since - 1_000, since + MINUTE_MS);
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/allow".into(),
                after: 0,
            });
    }
    let _ = wallet.receive(None).await;
    assert!(!missed_widening_read(&wallet).await);
    for _ in 0..2 {
        let _ = wallet.app_mut().allow_list().await;
    }
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert!(missed_widening_read(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, Some((1, 0)));
}

#[tokio::test]
async fn test_blocked_return_waiting_raise_tried_once_the_clock_goes_back() {
    // Paykit wire 5.6, Raising: the raise waits a minute; the wallet's device clock then goes
    // back two hours. The time since the last try can't be told, so the wait is over: the
    // raise is tried at the next receive, and no wait outlasts its own length.
    let w = World::new();
    let storage = store();
    let (wallet, _shop, _phone, _contacts) =
        waiting_raise_in(&w, false, Arc::clone(&storage)).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let behind = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        w.clock.now_ms() - 2 * 60 * MINUTE_MS,
    ));
    let mut wallet = w.load_on_clock(&w.alice, storage, app_id, behind).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((3, 120_000)));
}

#[tokio::test]
async fn test_blocked_return_raise_retry_that_does_not_read_is_taken_as_none() {
    // The retry record only paces the tries: one that doesn't read fails no receive; the
    // raise is tried at once and a fresh record written. Once nothing is owed, a record that
    // doesn't read is deleted.
    let w = World::new();
    let (mut wallet, _shop, _phone, _contacts) = waiting_raise(&w, false).await;
    let damage = |value: &'static [u8]| {
        vec![pubky_dispatch_client::app::LocalWrite::Put {
            key: b"rr".to_vec(),
            value: value.to_vec(),
        }]
    };
    wallet
        .app_mut()
        .protocol_commit("paykit", &damage(br#"{"v":11,"d":{"tries":"many"}}"#))
        .await
        .unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((1, 0)));
    wallet
        .app_mut()
        .protocol_commit("paykit", &damage(b"not a record"))
        .await
        .unwrap();
    key_reaches(&w, &wallet);
    for _ in 0..2 {
        w.clock.advance_ms(5_000);
        wallet.receive(None).await.unwrap();
    }
    assert!(!unblock_raise_owed(&wallet).await);
    assert!(wallet
        .app()
        .protocol_get("paykit", b"rr")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn test_blocked_return_raise_retry_not_restored() {
    // The retry record is the installation's alone: neither a restore into a fresh store
    // nor one in place brings it back, and the owed raise is tried at once.
    for in_place in [false, true] {
        let w = World::new();
        let storage = store();
        let (mut wallet, _shop, _phone, _contacts) =
            waiting_raise_in(&w, false, Arc::clone(&storage)).await;
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let target = if in_place { storage } else { store() };
        let restored = Box::pin(Paykit::restore(
            w.env(&w.alice, target),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        assert!(unblock_raise_owed(&restored).await, "in place: {in_place}");
        assert_eq!(raise_retry(&restored).await, None, "in place: {in_place}");
    }
}

#[tokio::test]
async fn test_blocked_return_conflict_leaves_the_retry_record_as_it_is() {
    // Paykit wire 5.6, Raising: the wallet waits for the current data epoch's scope key, so
    // its raise waits from its second try. The key arrives, ending the wait, and the try that
    // follows meets `409 conflict` on its write and its retry: it neither counts nor starts a
    // new series, the record stays as it was, and the next receive writes the raise.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(&w, "phone").await;
    phone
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
    wallet.receive(None).await.unwrap();
    w.alice.next_doc(|doc| doc.data_epoch += 1).unwrap();
    let epoch = w.alice.dispatch().identity_doc().unwrap().data_epoch();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((2, 60_000)));
    crate::unrequested::store_bundle_from(&w, wallet.app_id(), &wallet.app().cert().clone(), epoch);
    for _ in 0..4 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    w.clock.advance_ms(5_000);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, Some((2, 60_000)));
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(!unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, None);
}

#[tokio::test]
async fn test_blocked_return_new_widening_below_a_waiting_raise_tried_at_once() {
    // Paykit wire 5.6, Raising: bob's raise waits a minute. A `missed` item then owes a
    // widening for carol, still blocked, below bob's time. The wait paces only raises already
    // tried: the widening's raise is tried at the read of the lists it needs, and the tries
    // start anew.
    let w = World::new();
    let (mut wallet, _shop, _phone, _contacts) = waiting_raise(&w, true).await;
    let now = w.clock.now_ms();
    w.alice
        .dispatch()
        .push_missed(1, now - 20 * MINUTE_MS, now - 19 * MINUTE_MS);
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(missed_widening_read(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, Some((1, 0)));
}

#[tokio::test]
async fn test_blocked_return_wait_ended_by_a_clock_put_back_part_of_the_way() {
    // Paykit wire 5.6, Raising: reopened, the wallet can't tell how long its raise waited, so
    // it tries at once and waits two minutes. 100 seconds in, its device clock goes back 80
    // seconds: the wallet saw a later time, so the wait is over and the raise is tried at
    // that receive. The next wait counts from that try. No wait outlasts its length.
    let w = World::new();
    let storage = store();
    let (wallet, _shop, _phone, _contacts) =
        waiting_raise_in(&w, false, Arc::clone(&storage)).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let device = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        w.clock.now_ms(),
    ));
    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, Arc::clone(&device) as _)
        .await;
    // The first receive is the reopened wallet's first read; the raise goes at the next.
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(raise_retry(&wallet).await, Some((3, 120_000)));
    device.advance_ms(100_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((3, 120_000)));
    device.set_ms(device.now_ms() - 80_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((4, 240_000)));
    device.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((4, 240_000)));
}

#[tokio::test]
async fn test_blocked_return_new_widening_at_a_waiting_raise_time_tried_at_once() {
    // Paykit wire 5.6, Raising: bob's raise waits a minute. A `missed` item of another hold
    // then owes a widening for carol, still blocked, to exactly bob's time. It is another
    // raise, not tried yet: it is tried at the read of the lists it needs, and the tries
    // start anew.
    let w = World::new();
    let (mut wallet, _shop, _phone, _contacts) = waiting_raise(&w, true).await;
    let owed: serde_json::Value = serde_json::from_slice(
        &wallet
            .app()
            .protocol_get("paykit", b"bf")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let to_ms = owed["d"]["to_ms"].as_u64().unwrap();
    let hold = pubky_dispatch_core::enc::b64(&[0x61; 16]);
    let widening = serde_json::json!({
        "v": 11,
        "d": {
            "id": hold,
            "windows": [{"from_ms": to_ms - 60_000, "until_ms": to_ms, "floor_ms": to_ms}],
            "deny": null,
        }
    });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("bw/{hold}").into_bytes(),
                value: serde_json::to_vec(&widening).unwrap(),
            }],
        )
        .await
        .unwrap();
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(missed_widening_read(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, Some((1, 0)));
}

#[tokio::test]
async fn test_blocked_return_wait_ended_by_a_clock_set_back_between_receives() {
    // Paykit wire 5.6, Raising: a try starts a two-minute wait. No receive comes for 121
    // seconds, and in that gap the device clock goes back 40 seconds, so the next receive's
    // clock shows only 81 seconds since the try. The monotonic clock shows 121: the wait is
    // over and the raise is tried at that receive.
    let w = World::new();
    let storage = store();
    let (wallet, _shop, _phone, _contacts) =
        waiting_raise_in(&w, false, Arc::clone(&storage)).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let device = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        w.clock.now_ms(),
    ));
    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, Arc::clone(&device) as _)
        .await;
    // The first receive is the reopened wallet's first read; the raise goes at the next.
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(raise_retry(&wallet).await, Some((3, 120_000)));
    wallet.age_raise_try(121_000);
    device.advance_ms(81_000);
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_retry(&wallet).await, Some((4, 240_000)));
}

#[tokio::test]
async fn test_blocked_return_conflicting_raise_starts_no_wait() {
    // Paykit wire 5.6, Raising: a `409 conflict` on the raise neither starts nor ends a wait:
    // the wallet has read the newer record, and builds anew at its next receive.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(&w, "phone").await;
    phone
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
    wallet.receive(None).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(raise_retry(&wallet).await, None);
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(!unblock_raise_owed(&wallet).await);
}

/// The tries in a row and the wait of the raise `app` left unwritten (`rr`).
async fn raise_retry(app: &Paykit) -> Option<(u64, u64)> {
    let bytes = app.app().protocol_get("paykit", b"rr").await.unwrap()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let tries = value["d"]["tries"].as_u64().unwrap();
    // The wait its tries give (Paykit wire 5.6, Raising).
    let wait = match tries {
        0 | 1 => 0,
        tries => (60_000u64 << (tries - 2).min(8)).min(600_000),
    };
    Some((tries, wait))
}

/// How many floor raise waiting notices `app` shows.
async fn raise_waiting_notices(app: &Paykit) -> usize {
    app.notices()
        .await
        .unwrap()
        .into_iter()
        .filter(|notice| notice.kind == paykit_sdk::NoticeKind::FloorRaiseWaiting)
        .count()
}

#[tokio::test]
async fn test_blocked_return_divergent_floor_holds_a_repeat_the_user_started() {
    // Paykit wire 5.6, Rewriting the floor: no resume repeats a one-time payment over a floor
    // seen divergent, rewritten above the request's date, the user's own included.
    let w = World::new();
    let (mut wallet, mut phone, _shop, request) = phone_paying_carol(&w).await;
    wallet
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
    phone.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let outcome = phone
        .pay_request(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("expected a pending payment, got {outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    w.alice
        .dispatch()
        .make_divergent([0x5a; 16], floor_key(&w, &phone), [1; 32])
        .unwrap();
    phone.receive(None).await.unwrap();
    assert!(!floor_divergence_kept(&phone).await);
    w.clock.advance_ms(MINUTE_MS);
    phone.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_blocked_return_in_place_restore_keeps_installation_pending_unblock() {
    // The backup predates the observed unblock. Restoring it in place must retain the
    // installation's owed raise and its exact pending unblock.
    let w = World::new();
    let storage = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let created = w.clock.now_ms();
    let request = request_from(&mut shop, w.alice_id(), draft("1", created)).await;
    wallet.receive(None).await.unwrap();
    assert!(!wallet.request(&request).await.unwrap().manual_only);
    let backup = wallet.backup().await.unwrap();

    // Block through the client so this request predates every floor, and observe that block.
    // Another app's unblock is then observed, but one retryable failure leaves its raise owed
    // by this installation alone.
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    // For the raise, and for sending it again in the same receive.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
    }
    w.clock.advance_ms(11 * MINUTE_MS);
    let _ = wallet.receive(None).await;
    assert!(unblock_raise_owed(&wallet).await);
    let cutoff = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let _ = wallet
        .pay_request_automatically(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    assert!(w.rail.all_pay_calls().is_empty());
    assert!(unblock_raise_owed(&wallet).await);
    drop(wallet);

    let mut restored = Box::pin(Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    let pending = pending_unblocks(&restored).await;
    assert_eq!(pending["d"]["to_ms"], cutoff);
    assert_eq!(pending["d"]["senders"], serde_json::json!([w.bob_id()]));
    assert!(unblock_raise_owed(&restored).await);
    reconciled(&mut restored).await;
    assert!(restored.request(&request).await.unwrap().manual_only);
    let _ = restored
        .pay_request_automatically(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_blocked_return_in_place_restore_merges_pending_unblocks() {
    for (installation_higher, overlap) in [(true, false), (false, false), (false, true)] {
        let w = World::new();
        let storage = store();
        let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
        wallet.app_mut().invite(&w.carol_id()).await.unwrap();
        let mut shop = w.shop().await;
        let mut carol_shop = w
            .join(
                &w.carol,
                "shop",
                AppScopes::new().request().build().unwrap(),
            )
            .await;
        let created = w.clock.now_ms();
        let bobs = request_from(&mut shop, w.alice_id(), draft("1", created)).await;
        let carols = request_from(&mut carol_shop, w.alice_id(), draft("2", created)).await;
        wallet.receive(None).await.unwrap();
        let lower = created + MINUTE_MS;
        let backup_bound = created + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
        let higher = backup_bound + MINUTE_MS;
        let (backup_cutoff, installation_cutoff, expected_cutoff) = if installation_higher {
            (lower, higher, higher)
        } else {
            (higher, lower, backup_bound)
        };
        put_pending_unblocks(&mut wallet, backup_cutoff, &[w.bob_id()]).await;
        let backup = wallet.backup().await.unwrap();
        let mut installation_senders = if overlap {
            vec![w.carol_id(), w.bob_id()]
        } else {
            vec![w.carol_id()]
        };
        installation_senders.sort_unstable();
        put_pending_unblocks(&mut wallet, installation_cutoff, &installation_senders).await;
        drop(wallet);

        let mut restored = Box::pin(Paykit::restore(
            w.env(&w.alice, storage),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        let pending = pending_unblocks(&restored).await;
        assert_eq!(
            pending["d"]["to_ms"], expected_cutoff,
            "installation higher: {installation_higher}"
        );
        let mut senders = [w.bob_id(), w.carol_id()];
        senders.sort_unstable();
        assert_eq!(
            pending["d"]["senders"],
            serde_json::json!(senders),
            "installation higher: {installation_higher}"
        );
        assert!(unblock_raise_owed(&restored).await);
        // The restored app registers its own key and moves its cursor before the raise.
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/ops".into(),
                after: 2,
            });
        let _ = restored.receive(None).await;
        assert!(unblock_raise_owed(&restored).await);
        for request in [&bobs, &carols] {
            assert!(restored.request(request).await.unwrap().manual_only);
            let _ = restored
                .pay_request_automatically(request, paykit_sdk::PayOptions::default())
                .await
                .outcome;
        }
        assert!(w.rail.all_pay_calls().is_empty());
        assert!(unblock_raise_owed(&restored).await);
    }
}

#[tokio::test]
async fn test_blocked_return_in_place_restore_refuses_unreadable_retained_unblocks() {
    // A retained `bf` that can't be scanned or decoded is no absence of pending unblocks:
    // the restore writes nothing, and the original installation still holds its own bytes.
    // A scan the store fails answers as the store's failure; a value that doesn't read, as
    // the layer's refusal.
    for (case, fail_scan, malformed, expected) in [
        ("scan", true, false, None),
        (
            "malformed",
            false,
            true,
            Some("the backup layer of `paykit`: invalid retained pending unblocks"),
        ),
    ] {
        let w = World::new();
        let storage = store();
        let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
        let backup = wallet.backup().await.unwrap();
        let cutoff = w.clock.now_ms() + MINUTE_MS;
        put_pending_unblocks(&mut wallet, cutoff, &[w.bob_id()]).await;
        if malformed {
            wallet
                .app_mut()
                .protocol_commit(
                    "paykit",
                    &[pubky_dispatch_client::app::LocalWrite::Put {
                        key: b"bf".to_vec(),
                        value: b"not a record".to_vec(),
                    }],
                )
                .await
                .unwrap();
        }
        let app_id = wallet.app_id();
        let retained = wallet.app().protocol_get("paykit", b"bf").await.unwrap();
        drop(wallet);

        let target = Arc::new(FaultStore::new(Arc::clone(&storage), StoreFault::None));
        if fail_scan {
            target.fail_scan(b"p/paykit/bf", 0);
        }
        let result = Box::pin(Paykit::restore(
            w.env(&w.alice, Arc::clone(&target) as Arc<dyn StateStore>),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        ))
        .await;
        let Err(error) = result else {
            panic!("an unreadable retained pending unblock refuses restore: {case}")
        };
        let answered = match expected {
            Some(expected) => matches!(
                &error,
                paykit_sdk::PaykitError::Client(
                    pubky_dispatch_client::app::AppError::InvalidData(message)
                ) if message == expected
            ),
            None => matches!(
                &error,
                paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Store(
                    pubky_dispatch_client::error::StoreError::Unavailable
                ))
            ),
        };
        assert!(answered, "{case}: {error:?}");
        assert_eq!(target.commits(), 0, "{case}");

        let original = w
            .load_on_clock(&w.alice, storage, app_id, Arc::clone(&w.clock))
            .await;
        assert_eq!(
            original.app().protocol_get("paykit", b"bf").await.unwrap(),
            retained,
            "{case}"
        );
        assert!(unblock_raise_owed(&original).await, "{case}");
        if !malformed {
            let pending = pending_unblocks(&original).await;
            assert_eq!(pending["d"]["to_ms"], cutoff, "{case}");
            assert_eq!(
                pending["d"]["senders"],
                serde_json::json!([w.bob_id()]),
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn test_blocked_return_fresh_restore_preserves_backup_unblock_cutoff_with_lagging_clock() {
    // The backup's service-time-derived cutoff must survive a restore onto a fresh device
    // whose clock is behind it, including the delayed request that the cutoff covers.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    // For the raise, and for sending it again in the same receive.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
    }
    w.clock.advance_ms(11 * MINUTE_MS);
    let _ = wallet.receive(None).await;
    assert!(unblock_raise_owed(&wallet).await);
    let cutoff = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let backup = wallet.backup().await.unwrap();
    let delayed = request_from(&mut shop, w.alice_id(), draft("1", cutoff - MINUTE_MS)).await;
    drop(wallet);

    let lagging = w.device_clock(w.clock.now_ms() - 2 * crate::common::HOUR_MS);
    let mut env = w.env(&w.alice, store());
    env.clock = Arc::clone(&lagging) as Arc<dyn Clock>;
    let mut restored = Box::pin(Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    let pending = pending_unblocks(&restored).await;
    assert_eq!(pending["d"]["to_ms"], cutoff);
    assert_eq!(pending["d"]["senders"], serde_json::json!([w.bob_id()]));

    // Remove the device skew after the restore checks so the clock guard cannot mask the floor.
    lagging.set_ms(cutoff - pubky_dispatch_core::records::CLOCK_TOLERANCE_MS);
    reconciled(&mut restored).await;
    restored.receive(None).await.unwrap();
    assert!(!unblock_raise_owed(&restored).await);
    assert_eq!(shared_floor(&restored).await, Some(cutoff));
    assert!(restored.request(&delayed).await.unwrap().manual_only);
    automatic_floor_held(&w, &mut restored, &delayed).await;
}

#[tokio::test]
async fn test_blocked_return_rebackup_preserves_unblock_cutoff_with_lagging_clock() {
    // A restore clears the app's verified service time. Its immediate backup must not let a
    // second fresh restore bound the pending unblock by the restoring device's lagging clock,
    // whether that absent time is implicit or explicit null in either backup representation.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    // For the raise, and for sending it again in the same receive.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
    }
    w.clock.advance_ms(11 * MINUTE_MS);
    let _ = wallet.receive(None).await;
    assert!(unblock_raise_owed(&wallet).await);
    let cutoff = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let backup = wallet.backup().await.unwrap();
    let backup_bytes = backup.to_bytes().unwrap();
    let backup = paykit_sdk::PaykitBackup::from_bytes(&backup_bytes).unwrap();
    assert_eq!(backup.to_bytes().unwrap(), backup_bytes);
    let delayed = request_from(&mut shop, w.alice_id(), draft("1", cutoff - MINUTE_MS)).await;
    drop(wallet);

    let mut first = Box::pin(Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    let rebackup = first.backup().await.unwrap();
    let rebackup_bytes = rebackup.to_bytes().unwrap();
    let rebackup = paykit_sdk::PaykitBackup::from_bytes(&rebackup_bytes).unwrap();
    drop(first);

    let encoded: serde_json::Value = serde_json::from_slice(&rebackup_bytes).unwrap();
    let mut map = encoded.clone();
    map["taken_service_ms"] = serde_json::Value::Null;
    let mut positional = backup_sequence(&encoded);
    positional[backup_position("taken_service_ms")] = serde_json::Value::Null;
    for (form, encoded) in [("map", map), ("positional", positional)] {
        let backup =
            paykit_sdk::PaykitBackup::from_bytes(&serde_json::to_vec(&encoded).unwrap()).unwrap();
        let lagging = w.device_clock(w.clock.now_ms() - 2 * crate::common::HOUR_MS);
        let mut env = w.env(&w.alice, store());
        env.clock = lagging as Arc<dyn Clock>;
        let restored = Box::pin(Paykit::restore(
            env,
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        let pending = pending_unblocks(&restored).await;
        assert_eq!(pending["d"]["to_ms"], cutoff, "{form}");
        assert_eq!(
            pending["d"]["senders"],
            serde_json::json!([w.bob_id()]),
            "{form}"
        );
    }

    let lagging = w.device_clock(w.clock.now_ms() - 2 * crate::common::HOUR_MS);
    let mut env = w.env(&w.alice, store());
    env.clock = Arc::clone(&lagging) as Arc<dyn Clock>;
    let mut restored = Box::pin(Paykit::restore(
        env,
        PaykitConfig::default(),
        &rebackup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    let pending = pending_unblocks(&restored).await;
    assert_eq!(pending["d"]["to_ms"], cutoff);
    assert_eq!(pending["d"]["senders"], serde_json::json!([w.bob_id()]));

    // Remove the device skew after the restore checks so the clock guard cannot mask the floor.
    lagging.set_ms(cutoff - pubky_dispatch_core::records::CLOCK_TOLERANCE_MS);
    reconciled(&mut restored).await;
    restored.receive(None).await.unwrap();
    assert!(!unblock_raise_owed(&restored).await);
    assert_eq!(shared_floor(&restored).await, Some(cutoff));
    let view = restored.request(&delayed).await.unwrap();
    assert!(view.manual_only);
    restored
        .confirm_possibly_cancelled(
            &delayed,
            &view.held.unwrap(),
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    assert!(restored.request(&delayed).await.unwrap().manual_only);
    automatic_floor_held(&w, &mut restored, &delayed).await;
}

#[tokio::test]
async fn test_blocked_return_restore_preserves_unblock_cutoff_with_a_lagging_clock() {
    // The installation's service-time-derived cutoff must survive a restore and reload on a
    // device whose clock is behind it, including the delayed request that the cutoff covers.
    let w = World::new();
    let storage = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let backup = wallet.backup().await.unwrap();
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    // For the raise, and for sending it again in the same receive.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Unavailable,
                current: serde_json::Value::Null,
            });
    }
    w.clock.advance_ms(11 * MINUTE_MS);
    let _ = wallet.receive(None).await;
    assert!(unblock_raise_owed(&wallet).await);
    let cutoff = w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let delayed = request_from(&mut shop, w.alice_id(), draft("1", cutoff - MINUTE_MS)).await;
    drop(wallet);

    let lagging = w.device_clock(w.clock.now_ms() - 2 * crate::common::HOUR_MS);
    let mut env = w.env(&w.alice, Arc::clone(&storage));
    env.clock = lagging.clone() as Arc<dyn Clock>;
    let restored = Box::pin(Paykit::restore(
        env,
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    let app_id = restored.app_id();
    drop(restored);
    let mut restored = w
        .load_on_clock(&w.alice, storage, app_id, Arc::clone(&lagging))
        .await;
    let pending = pending_unblocks(&restored).await;
    assert_eq!(pending["d"]["to_ms"], cutoff);

    // Remove the device skew after the restore checks so the clock guard cannot mask the floor.
    lagging.set_ms(cutoff - pubky_dispatch_core::records::CLOCK_TOLERANCE_MS);
    reconciled(&mut restored).await;
    restored.receive(None).await.unwrap();
    assert!(!unblock_raise_owed(&restored).await);
    assert_eq!(shared_floor(&restored).await, Some(cutoff));
    let shown = restored.request(&delayed).await.unwrap();
    assert!(shown.manual_only);
    // The installation read more than its backup holds: the user confirms the restore's hold.
    restored
        .confirm_possibly_cancelled(
            &delayed,
            &shown.held.unwrap(),
            pubky_dispatch_client::app::UserConfirmed::new(),
        )
        .await
        .unwrap();
    automatic_floor_held(&w, &mut restored, &delayed).await;
}

#[tokio::test]
async fn test_blocked_return_in_place_restore_keeps_the_highest_floor_seen() {
    // The wallet sees the floor at the hour; its backup is from before. Restored in place,
    // it keeps the floor it saw, so a request from before the hour is paid only by hand.
    let w = World::new();
    let storage = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let backup = wallet.backup().await.unwrap();
    let before = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    let higher = w.clock.now_ms() + crate::common::HOUR_MS;
    wallet
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(higher)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    drop(wallet);
    let mut restored = Box::pin(Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    let kept: serde_json::Value = serde_json::from_slice(
        &restored
            .app()
            .protocol_get("paykit", b"fk")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(kept["d"]["seen_ms"], serde_json::json!(higher));
    assert!(!floor_divergence_kept(&restored).await);
    restored.receive(None).await.unwrap();
    assert!(restored.request(&before).await.unwrap().manual_only);
}

#[tokio::test]
async fn test_blocked_return_in_place_restore_holds_only_requests_dated_before_its_floor() {
    // Paykit wire 5.6, Raising; spec 8.1: no counterparty was ever blocked. The wallet pays
    // twice after its backup and is restored in place: the restore isn't clean, so its first
    // read of the lists raises the floor to that read's time. A one-time request created within
    // the clock tolerance after it opens `manual_only` by the floor, with no block mark; one
    // created after the floor plus the tolerance opens without it.
    let w = World::new();
    let storage = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
    let mut shop = w.shop().await;
    let backup = wallet.backup().await.unwrap();
    for amount in ["1", "2"] {
        let request = request_from(&mut shop, w.alice_id(), draft(amount, w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let outcome = wallet
            .pay_request(&request, paykit_sdk::PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(
            matches!(outcome, paykit_sdk::PayOutcome::Paid { .. }),
            "{outcome:?}"
        );
    }
    drop(wallet);
    let mut restored = Box::pin(Paykit::restore(
        w.env(&w.alice, storage),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    for _ in 0..2 {
        restored.receive(None).await.unwrap();
    }
    let floor = shared_floor(&restored).await;
    let inside = request_from(&mut shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    restored.receive(None).await.unwrap();
    assert_eq!(block_marks(&restored).await, 0);
    assert!(restored.request(&inside).await.unwrap().manual_only);
    let floor = floor.expect("the restore raised the floor");
    w.clock.advance_ms(
        (floor + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS).saturating_sub(w.clock.now_ms())
            + 1_000,
    );
    let after = request_from(&mut shop, w.alice_id(), draft("4", w.clock.now_ms())).await;
    restored.receive(None).await.unwrap();
    assert!(!restored.request(&after).await.unwrap().manual_only);
    assert_eq!(block_marks(&restored).await, 0);
}

/// Whether `app` still owes a widening: a `missed` item's (`bw/`) or a restore's (`rh`).
async fn widening_owed(app: &Paykit) -> bool {
    let missed = !app
        .app()
        .protocol_scan("paykit", b"bw/")
        .await
        .unwrap()
        .is_empty();
    let restore = app
        .app()
        .protocol_get("paykit", b"rh")
        .await
        .unwrap()
        .is_some_and(|bytes| {
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            !value["d"]["widening_read"].is_null() || !value["d"]["earlier_widening"].is_null()
        });
    missed || restore
}

#[tokio::test]
async fn test_blocked_return_owed_raise_asks_the_unblocked_sender_nothing() {
    // Paykit wire 5.6, Raising: another app unblocks bob, and the wallet can't write the
    // raise it owes. Its lists stay read, but bob is asked nothing
    // while the raise is owed, so no copy he re-sends reaches an own app with no raised floor.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let mut phone = payer_app(&w, "phone").await;
    phone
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
    wallet.receive(None).await.unwrap();
    floor_unwritable(&w);
    wallet.receive(None).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        w.clock.advance_ms(11 * MINUTE_MS);
        wallet.receive(None).await.unwrap();
    }
    assert!(wallet
        .app()
        .protocol_get("paykit", b"bf")
        .await
        .unwrap()
        .is_some());
    assert!(wallet
        .app()
        .protocol_get("paykit", b"lr")
        .await
        .unwrap()
        .is_some());
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    // The floor it can't write keeps the raise from being written, and its tries are counted.
    assert!(raise_retry(&wallet).await.is_some());
    let error = wallet
        .request_resend(
            w.bob_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(0),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.refusal(),
            Some(paykit_sdk::Refusal::NotNow(
                paykit_sdk::NotNowReason::EarlierWriteUnresolved(_)
            ))
        ),
        "{error}"
    );
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    // Bob's block mark, whose ask the raise holds, reads no lists at each receive: the hold
    // keeps the raise from being written whatever the lists show.
    let reads = |w: &World| {
        w.router
            .log()
            .iter()
            .filter(|line| line.contains("/allow"))
            .count()
    };
    let before = reads(&w);
    for _ in 0..3 {
        w.clock.advance_ms(5_000);
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(reads(&w), before);
}

#[tokio::test]
async fn test_blocked_return_owed_raise_holds_an_ask_already_queued() {
    // An ask to bob queued before he was blocked again waits in the outbox. Under the floor's
    // hold another app unblocks him and the wallet can't write the raise it owes: neither its
    // receive nor a flush delivers that ask (Paykit wire 5.6, Raising).
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let before = asked(&wallet, &w.bob_id()).await.len();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/inbox".into(),
            after: 0,
        });
    let _ = wallet
        .request_resend(
            w.bob_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(0),
        )
        .await;
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), before);
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let mut phone = payer_app(&w, "phone").await;
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(w.clock.now_ms())
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    floor_unwritable(&w);
    wallet.receive(None).await.unwrap();
    contacts.unblock(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        w.clock.advance_ms(11 * MINUTE_MS);
        wallet.receive(None).await.unwrap();
    }
    assert!(wallet
        .app()
        .protocol_get("paykit", b"bf")
        .await
        .unwrap()
        .is_some());
    wallet.flush().await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), before);
}

/// Whether `app` owes the raise of an unblock (`bf`).
async fn unblock_raise_owed(app: &Paykit) -> bool {
    app.app()
        .protocol_get("paykit", b"bf")
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn test_blocked_return_owed_raise_counts_no_queued_ask_as_sent() {
    // An ask the wallet kept for bob, its request queued and not delivered before he was
    // blocked again: while the raise for another app's unblock of him is owed and unwritten,
    // the receive neither sends it nor counts it as sent (Paykit wire 5.6, Raising).
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    wallet.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let before = asked(&wallet, &w.bob_id()).await.len();
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/inbox".into(),
            after: 0,
        });
    let _ = wallet
        .request_resend(
            w.bob_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(5),
        )
        .await;
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), before);
    let queued = wallet.app().queued_messages("paykit").await.unwrap();
    let [queued] = queued.as_slice() else {
        panic!("one request queued: {queued:?}");
    };
    let queued = queued.clone();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.block(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let mut phone = payer_app(&w, "phone").await;
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(w.clock.now_ms())
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    floor_unwritable(&w);
    wallet.receive(None).await.unwrap();
    contacts.unblock(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        w.clock.advance_ms(11 * MINUTE_MS);
        wallet.receive(None).await.unwrap();
    }
    assert!(wallet
        .app()
        .protocol_get("paykit", b"bf")
        .await
        .unwrap()
        .is_some());
    // As a stop between queuing an ask's request and dropping the ask leaves it.
    keep_queued_ask(&mut wallet, &w.bob_id(), 5, &queued).await;
    let summary = wallet.receive(None).await.unwrap();
    assert_eq!(summary.resends, 0);
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), before);
}

#[tokio::test]
async fn test_blocked_return_raise_writes_the_floor_held_over_a_lower_write_refused() {
    // Paykit wire 5.6, Seen floor and permanence: the wallet holds a floor and another app
    // writes a lower one, which the wallet refuses, keeping the higher. The Dispatch holds the
    // lower write, so the raise the wallet owes for another app's unblock isn't spared by the
    // floor it holds: it writes that higher floor over the lower write.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let high = w.clock.now_ms() + 24 * 60 * MINUTE_MS;
    let mut phone = payer_app(&w, "phone").await;
    for floor in [high, 1] {
        phone
            .app_mut()
            .put_record(
                &floor_record(&w),
                &paykit_lib::records::BlockFloorRecord::new(floor)
                    .to_json()
                    .unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(shared_floor(&wallet).await, Some(high));
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    for _ in 0..2 {
        w.clock.advance_ms(11 * MINUTE_MS);
        wallet.receive(None).await.unwrap();
    }
    assert!(!unblock_raise_owed(&wallet).await);
    let mut reader = payer_app(&w, "reader").await;
    reader.receive(None).await.unwrap();
    assert_eq!(shared_floor(&reader).await, Some(high));
}

#[tokio::test]
async fn test_blocked_return_conflicting_background_raise_keeps_the_receive_going() {
    // Paykit wire 5.6, Raising: another app unblocks bob, and the wallet's raise for it meets
    // `409 conflict` on its write and again on its retry. The lists read stands, the raise
    // stays owed for the next receive, the host told, and the feed is read: bob's period
    // details are taken.
    let w = World::new();
    let mut shop = w.shop().await;
    let mut wallet = contacts_wallet(&w, store()).await;
    let sent = shop
        .send_request(
            w.alice_id(),
            crate::periods::monthly(pubky_dispatch_client::testing::START_MS, None),
        )
        .await
        .unwrap();
    let subscription = sent.request.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&subscription).await.unwrap();
    shop.receive(None).await.unwrap();
    let sale = shop.payee_activity().await.unwrap()[0].record;
    wallet.block(&w.bob_id()).await.unwrap();
    let mut phone = payer_app(&w, "phone").await;
    phone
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
    wallet.receive(None).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        crate::common::endpoint("btc-lightning-bolt11"),
        paykit_lib::PaymentEndpointPayload::new("lnbc1period").unwrap(),
    );
    shop.send_period_details(
        &sale,
        paykit_lib::bodies::PeriodDetails {
            billing_period: crate::periods::january(),
            payment_endpoints: Some(endpoints),
            rates: None,
            expires_at: w.clock.now_ms() + 24 * 60 * MINUTE_MS,
        },
    )
    .await
    .unwrap();
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(
        wallet.request(&subscription).await.unwrap().periods.len(),
        1
    );
    // The host is told the raise waits, once in this load whatever the conflicts that follow,
    // and the notice goes once the raise is written.
    assert_eq!(raise_waiting_notices(&wallet).await, 1);
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(raise_waiting_notices(&wallet).await, 1);
    w.clock.advance_ms(5_000);
    wallet.receive(None).await.unwrap();
    assert!(!unblock_raise_owed(&wallet).await);
    assert_eq!(raise_waiting_notices(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_return_divergent_floor_holds_an_automatic_repeat() {
    // Paykit wire 5.6, Rewriting the floor: no resume repeats a one-time payment while the
    // floor needs rewriting, whatever the floor the view shows, nor once it is rewritten
    // above the request's date.
    let w = World::new();
    let (mut wallet, mut phone, _shop, request) = phone_paying_carol(&w).await;
    let target = floor_record(&w);
    wallet
        .app_mut()
        .put_record(
            &target,
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    phone.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let outcome = phone
        .pay_request_automatically(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("expected a pending automatic payment, got {outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);

    let key = floor_key(&w, &phone);
    w.alice
        .dispatch()
        .make_divergent([0x5a; 16], key, [1; 32])
        .unwrap();
    w.clock.advance_ms(MINUTE_MS);
    phone.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    phone.receive(None).await.unwrap();
    assert!(!floor_divergence_kept(&phone).await);
    phone.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_blocked_return_floor_gone_in_continuous_history_holds_a_repeat() {
    // Paykit wire 5.6, Seen floor and permanence: a permanent floor the phone saw live that
    // reads absent with no provider loss is the rollback alarm, and no repeat goes.
    let w = World::new();
    let phone_store = store();
    let (mut wallet, mut phone, _shop, request) =
        Box::pin(phone_paying_carol_on(&w, Arc::clone(&phone_store))).await;
    let target = floor_record(&w);
    wallet
        .app_mut()
        .put_record(
            &target,
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    phone.receive(None).await.unwrap();
    w.rail.next(paykit_sdk::rail::Behaviour::Hang);
    let outcome = phone
        .pay_request_automatically(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome
        .unwrap();
    let paykit_sdk::PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("expected a pending automatic payment, got {outcome:?}");
    };
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);

    w.alice
        .dispatch()
        .drop_record(&floor_key(&w, &phone))
        .unwrap();
    w.clock.advance_ms(MINUTE_MS);
    // The read before the repeat meets the absence: the client's rollback alarm, and no
    // repeat.
    let resumed = phone.resume_payments().await;
    assert!(
        matches!(
            resumed,
            Err(paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Alarm(_)
            ))
        ),
        "{resumed:?}"
    );
    assert!(phone.app().alarm().is_some());
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    // Reopened, the alarm and the hold stay.
    let app_id = phone.app().app_id();
    drop(phone);
    let mut phone = w
        .load_on_clock(&w.alice, phone_store, app_id, Arc::clone(&w.clock))
        .await;
    assert!(phone.app().alarm().is_some());
    let _ = phone.resume_payments().await;
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_blocked_return_floor_raised_before_the_attempt_read_again_at_the_repeat() {
    // The wallet raises the floor past carol's request before the phone's attempt on it is
    // committed; the phone's copy doesn't hold the raise. At the resume, the floor read
    // again immediately before the repeat holds it: no repeat.
    let w = World::new();
    let (mut wallet, mut phone, mut shop, carols) = phone_paying_carol(&w).await;
    wallet_raises_the_floor(&w, &mut wallet, &mut shop).await;
    assert_eq!(shared_floor(&phone).await, None);
    let attempt_id = paid_in_flight(&w, &mut phone, &carols, Initiator::User).await;
    w.clock.advance_ms(MINUTE_MS);
    phone.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_blocked_return_floor_raised_after_the_attempt_read_again_at_the_repeat() {
    // The phone's attempt on carol's request is committed and handed off first; the wallet
    // then raises the floor past it, and the phone's copy doesn't hold the raise. At the
    // resume, the floor read again immediately before the repeat holds it: no repeat.
    let w = World::new();
    let (mut wallet, mut phone, mut shop, carols) = phone_paying_carol(&w).await;
    let attempt_id = paid_in_flight(&w, &mut phone, &carols, Initiator::User).await;
    wallet_raises_the_floor(&w, &mut wallet, &mut shop).await;
    assert_eq!(shared_floor(&phone).await, None);
    w.clock.advance_ms(MINUTE_MS);
    phone.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
}

#[tokio::test]
async fn test_blocked_return_floor_read_that_fails_at_the_repeat_holds_it() {
    // No raise at all, but the read of the floor before the repeat fails: it never counts as
    // a floor that doesn't hold the request, so no repeat on that read. A read that works
    // lets the next resume repeat.
    let w = World::new();
    let (_wallet, mut phone, _shop, carols) = phone_paying_carol(&w).await;
    let attempt_id = paid_in_flight(&w, &mut phone, &carols, Initiator::User).await;
    w.clock.advance_ms(MINUTE_MS);
    // The resume reads the request record again, then the floor, which fails.
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
            path: "/records/".into(),
            after: 1,
        });
    phone.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 1);
    phone.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 2);
}

#[tokio::test]
async fn test_blocked_return_floor_write_kept_by_the_client_isnt_the_unblocks_batch() {
    // A dropped-message window closes only after the unanswered raise has applied. The user
    // has to unblock again, so the raise's batch isn't named as the call's.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
    let error = wallet.unblock(&w.bob_id()).await.unwrap_err();
    assert!(floor_waits(&wallet, &error).await, "{error}");
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    assert!(shared_floor(&wallet).await.is_some());
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet
        .request_resend(
            w.bob_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(0),
        )
        .await
        .unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
}

#[tokio::test]
async fn test_blocked_return_floor_write_kept_at_unblock_is_asked_once_after_success() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
    let error = wallet.unblock(&w.bob_id()).await.unwrap_err();
    assert!(floor_waits(&wallet, &error).await);
    let marks = wallet.app().protocol_scan("paykit", b"bd/").await.unwrap();
    let mark: serde_json::Value = serde_json::from_slice(&marks[0].1).unwrap();
    assert!(mark["d"]["queued"].is_null(), "{mark}");
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    wallet.unblock(&w.bob_id()).await.unwrap();
    let floor = shared_floor(&wallet).await;
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    assert_eq!(shared_floor(&wallet).await, floor);
    assert_eq!(block_marks(&wallet).await, 1);
}

/// Alice's wallet with bob's request dropped for the block and bob unblocked; whether he is
/// flagged isn't known, so his mark asks nothing. The unblock has already raised the
/// floor. Returns the wallet's store.
async fn wallet_with_a_quiet_mark(w: &World) -> (Paykit, Paykit, Arc<ListsStore>) {
    let lists = Arc::new(ListsStore::default());
    let mut wallet = contacts_wallet(w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    let mut shop = w.shop().await;
    Box::pin(dropped_for_the_block(w, &mut wallet, &mut shop)).await;
    lists.flagged_unknown(true);
    wallet.unblock(&w.bob_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    assert!(shared_floor(&wallet).await.is_some());
    (wallet, shop, lists)
}

/// Keep an ask of `sender` from `from_ms` on (`ask/`), as entries the app couldn't read or
/// a `missed` item queue one.
async fn keep_queued_ask(
    app: &mut Paykit,
    sender: &[u8; 32],
    from_ms: u64,
    queued: &pubky_dispatch_client::app::QueuedMessage,
) {
    let ask = serde_json::json!({
        "v": 11,
        "d": {
            "sender": pubky_dispatch_core::enc::b64(sender),
            "from_ms": from_ms,
            "until_ms": null,
            "queued": {
                "msg_id": queued.msg_id,
                "hash": pubky_dispatch_core::enc::b64(&queued.hash),
            },
        }
    });
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!(
                    "ask/{}/{from_ms:020}",
                    pubky_dispatch_core::enc::b64(sender)
                )
                .into_bytes(),
                value: serde_json::to_vec(&ask).unwrap(),
            }],
        )
        .await
        .unwrap();
}

async fn keep_ask(app: &mut Paykit, sender: &[u8; 32], from_ms: u64) {
    let ask = serde_json::json!({
        "v": 11,
        "d": {
            "sender": pubky_dispatch_core::enc::b64(sender),
            "from_ms": from_ms,
            "until_ms": null,
            "queued": null,
        }
    });
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!(
                    "ask/{}/{from_ms:020}",
                    pubky_dispatch_core::enc::b64(sender)
                )
                .into_bytes(),
                value: serde_json::to_vec(&ask).unwrap(),
            }],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_blocked_return_ask_whose_answer_is_lost_asked_once_after_a_restart() {
    // The unblock already raised the floor. Bob accepts the ask but its answer is lost.
    // Reload and delivery retry retain the same queued identity: one accepted request.
    let w = World::new();
    let (mut wallet, _shop, lists) = Box::pin(wallet_with_a_quiet_mark(&w)).await;
    keep_ask(&mut wallet, &w.bob_id(), 5).await;
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
            path: "/inbox".into(),
        });
    let _ = wallet.receive(None).await;
    let wallet_id = wallet.app_id();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(
            &w.alice,
            Arc::clone(&lists) as Arc<dyn StateStore>,
            wallet_id,
            Arc::clone(&w.clock),
        )
        .await;
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    // Whatever the outbox still holds goes too.
    wallet.flush().await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await, vec![(Some(5), None)]);
    assert!(shared_floor(&wallet).await.is_some());
    assert!(wallet
        .app()
        .protocol_scan("paykit", b"ask/")
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn test_blocked_return_conflicting_unblock_raise_retries_before_any_ask() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    // The unblock's raise retries one `409 conflict` on the floor read again (Paykit wire
    // 5.6, Raising); a conflict on that retry too is the caller's.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    assert_eq!(
        wallet.unblock(&w.bob_id()).await.unwrap_err().code(),
        Some(pubky_dispatch_core::http::ErrorCode::Conflict)
    );
    assert!(wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert_eq!(shared_floor(&wallet).await, None);
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    wallet.unblock(&w.bob_id()).await.unwrap();
    let floor = shared_floor(&wallet).await;
    assert!(floor.is_some());
    keep_ask(&mut wallet, &w.bob_id(), 5).await;
    keep_ask(&mut wallet, &w.bob_id(), 6).await;
    wallet.receive(None).await.unwrap();
    let asks = asked(&wallet, &w.bob_id()).await;
    assert!(asks.contains(&(Some(5), None)));
    assert!(asks.contains(&(Some(6), None)));
    assert_eq!(shared_floor(&wallet).await, floor);
}

#[tokio::test]
async fn test_blocked_return_floor_write_that_fails_keeps_the_unblock_and_ask_waiting() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    crate::common::refuse_writes(&w.alice, 1);
    assert!(wallet.unblock(&w.bob_id()).await.is_err());
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    assert_eq!(shared_floor(&wallet).await, None);
    assert_eq!(block_marks(&wallet).await, 1);
    wallet.unblock(&w.bob_id()).await.unwrap();
    let floor = shared_floor(&wallet).await;
    wallet.receive(None).await.unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    assert_eq!(shared_floor(&wallet).await, floor);
}

#[tokio::test]
async fn test_blocked_return_floor_write_refused_for_good_returns_the_refusal() {
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    dropped_for_the_block(&w, &mut wallet, &mut shop).await;
    let code = pubky_dispatch_core::http::ErrorCode::PermissionMissing;
    crate::common::refuse_writes(&w.alice, 1);
    let error = wallet.unblock(&w.bob_id()).await.unwrap_err();
    assert!(error.refusal().is_none(), "{error}");
    assert!(error.kept_batch().is_none(), "{error}");
    assert_eq!(error.code(), Some(code), "{error}");
    assert!(wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.bob_id()));
    assert!(asked(&wallet, &w.bob_id()).await.is_empty());
    assert_eq!(shared_floor(&wallet).await, None);
    wallet.unblock(&w.bob_id()).await.unwrap();
    let floor = shared_floor(&wallet).await;
    wallet
        .request_resend(
            w.bob_id(),
            paykit_sdk::ResendSelection::default().with_accepted_from_ms(0),
        )
        .await
        .unwrap();
    assert_eq!(asked(&wallet, &w.bob_id()).await.len(), 1);
    assert_eq!(shared_floor(&wallet).await, floor);
}

#[tokio::test]
async fn test_blocked_return_entry_held_while_the_notices_owed_are_full() {
    // With as many notices of lost messages owed as the app keeps (`marks::MAX_LOST_OWED`),
    // carol's entry, whose count would drop bob's mark naming a request as queued, waits:
    // none owed is dropped. The pass after that read settles those owed, each told, and the
    // next read counts carol's entry, the bound dropping bob's mark.
    const MAX_LOST_OWED: u64 = 64;
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    Box::pin(bound_drops_bob_at_the_next_receive_step(
        &w,
        &mut wallet,
        &mut shop,
        None,
    ))
    .await;
    let other = [9u8; 32];
    let writes: Vec<_> = (0..MAX_LOST_OWED)
        .map(|i| {
            let msg_id = format!("6f1c2b8e-3d4a-4f5b-9c6d-{i:012x}");
            let value = serde_json::json!({
                "v": 11,
                "d": {
                    "sender": pubky_dispatch_core::enc::b64(&other),
                    "earliest_ms": i,
                    "latest_ms": i,
                    "raised_ms": i,
                    "msg_id": msg_id,
                    "hash": pubky_dispatch_core::enc::b64(&[3; 32]),
                }
            });
            pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("bl/{}/{msg_id}", pubky_dispatch_core::enc::b64(&other)).into_bytes(),
                value: serde_json::to_vec(&value).unwrap(),
            }
        })
        .collect();
    wallet
        .app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
    Box::pin(wallet.receive(None)).await.unwrap();
    let senders = crate::common::mark_senders(&wallet, "bd/").await;
    assert!(senders.contains(&w.bob_id()));
    assert!(!senders.contains(&w.carol_id()));
    assert_eq!(lost_for(&wallet, &other).await, 64);
    assert_eq!(lost_owed(&wallet).await, 0);
    w.clock.advance_ms(11 * MINUTE_MS);
    Box::pin(wallet.receive(None)).await.unwrap();
    bob_dropped_for_carol(&w, &wallet).await;
    assert_eq!(lost_for(&wallet, &w.bob_id()).await, 0);
    assert_eq!(lost_owed(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_return_kept_floor_raise_holds_the_restore_verdict() {
    // The restore's raise of the block floor goes unanswered and is kept, the batch carrying
    // the restore's hold as it was. Reconcile mode can't end while it is kept, so no verdict
    // is decided that the kept batch could later write back over.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let _shop = w.shop().await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut restored).await;
    // Every batch from here on goes unanswered, the floor's raise among them: the finish sends
    // the kept raise again too, and ends the mode once it lands.
    for _ in 0..5 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
    }
    let _ = restored.receive(None).await;
    let before = verdict(&restored).await;
    restored.reconcile().await.unwrap();
    assert_eq!(
        restored.finish_reconcile().await.unwrap(),
        paykit_sdk::ReconcileFinish::Later,
        "reconcile mode waits for the kept raise"
    );
    assert_eq!(verdict(&restored).await, before);
}

#[tokio::test]
async fn test_blocked_return_kept_floor_batch_holds_an_open_restore_verdict() {
    // The state set up directly: a restored wallet whose restore verdict is still open while
    // a floor batch is kept. A floor batch carries the hold as it was, so a verdict decided
    // while it is kept could be written back over when it lands. Neither reconcile, which
    // takes the verdict before it writes, nor ending reconcile mode decides it while the
    // batch is kept; once it lands, the verdict is decided (Paykit spec 7.2, 8.1).
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let _shop = w.shop().await;
    wallet.app_mut().deny(&w.bob_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut restored = Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    crate::common::restore_with_unknown_cursor(&mut restored).await;
    restored.receive(None).await.unwrap();
    // A batch the client keeps: a write to the deny list that can't be sent.
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
    }
    let kept = restored
        .app_mut()
        .deny(&[7; 32])
        .await
        .expect_err("the deny list's write can't be sent")
        .kept_batch()
        .expect("the client keeps the write");
    // That batch stands in for a kept floor batch, and the verdict is still open.
    let raw = restored
        .app()
        .protocol_get("paykit", b"rh")
        .await
        .unwrap()
        .unwrap();
    let mut hold: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    // An open hold as a restore holds it before its verdict: its own widening still owed,
    // no re-send asked yet, and no bound.
    hold["d"]["verdict"] = serde_json::json!("open");
    hold["d"]["bound_ms"] = serde_json::Value::Null;
    hold["d"]["asks_queued"] = serde_json::json!(false);
    hold["d"]["asked"] = serde_json::json!([]);
    if hold["d"]["widening_from_ms"].is_null() {
        hold["d"]["widening_from_ms"] = serde_json::json!(0);
        hold["d"]["widening_read"] = serde_json::Value::Null;
    }
    restored
        .app_mut()
        .protocol_commit(
            "paykit",
            &[
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: b"rh".to_vec(),
                    value: serde_json::to_vec(&hold).unwrap(),
                },
                pubky_dispatch_client::app::LocalWrite::Put {
                    key: b"fb".to_vec(),
                    value: kept.to_vec(),
                },
            ],
        )
        .await
        .unwrap();
    // The kept batch can't be sent again meanwhile.
    for _ in 0..4 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
    }
    let _ = restored.reconcile().await;
    assert_eq!(
        verdict(&restored).await,
        serde_json::json!("open"),
        "reconcile takes no verdict while the floor batch is kept"
    );
    assert_eq!(
        restored.finish_reconcile().await.unwrap(),
        paykit_sdk::ReconcileFinish::Later,
        "reconcile mode waits for the kept floor batch"
    );
    assert_eq!(verdict(&restored).await, serde_json::json!("open"));
    // Once the batch lands, the verdict is decided. Faults left unused keep it a few reads
    // more.
    for _ in 0..6 {
        let _ = restored.receive(None).await;
        let _ = restored.reconcile().await;
        if verdict(&restored).await != serde_json::json!("open") {
            break;
        }
    }
    assert!(
        restored
            .app()
            .protocol_get("paykit", b"fb")
            .await
            .unwrap()
            .is_none(),
        "the floor batch landed"
    );
    assert_ne!(verdict(&restored).await, serde_json::json!("open"));
}

/// The restore's verdict as Paykit keeps it (`rh`).
async fn verdict(app: &Paykit) -> serde_json::Value {
    let raw = app
        .app()
        .protocol_get("paykit", b"rh")
        .await
        .unwrap()
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&raw).unwrap()["d"]["verdict"].clone()
}

/// Another own app's phone writes a floor that reads, the wallet reads it, and then the
/// wallet can no longer write the floor, the identity's data epoch moving past the keys it
/// holds.
async fn floor_read_then_unwritable(w: &World, wallet: &mut Paykit) {
    let mut phone = payer_app(w, "phone").await;
    phone
        .app_mut()
        .put_record(
            &floor_record(w),
            &paykit_lib::records::BlockFloorRecord::new(1)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    floor_unwritable(w);
    wallet.receive(None).await.unwrap();
}

#[tokio::test]
async fn test_blocked_return_owed_raise_takes_a_cancellation_from_the_unblocked_payee() {
    // Paykit spec 8.1; Paykit wire 5.6, Raising: another app unblocks carol while the
    // wallet can't write the floor, so the raise is owed. Her new requests wait for it, but
    // her cancellation of a request she sent before the block is a stop, and goes.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    let mut carol_shop = w
        .join(
            &w.carol,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await;
    let request = request_from(&mut carol_shop, w.alice_id(), draft("3", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    floor_read_then_unwritable(&w, &mut wallet).await;
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.carol_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    let sale = carol_shop.payee_activity().await.unwrap()[0].record;
    carol_shop.cancel_sent_request(&sale, None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(
        wallet.request(&request).await.unwrap().status,
        paykit_sdk::RequestStatus::Cancelled
    );
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_blocked_return_allowance_accepted_while_a_raise_is_owed_pays_nothing_old() {
    // Paykit wire 5.6, Raising; spec 8.1: bob's one-time request is open before the block.
    // Another app unblocks him while the wallet's raise meets conflicts, so it is owed, and
    // he accepts the wallet's Allowance meanwhile. The acceptance is taken under its own rules, but the
    // request, dated before the raise owed, stays paid only by hand: nothing pays it.
    let w = World::new();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            AppScopes::new()
                .allowance_execute()
                .manage_contacts()
                .build()
                .unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new().allowance().request().build().unwrap(),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    Box::pin(
        wallet.propose_executable_allowance(
            w.bob_id(),
            paykit_lib::allowances::AllowanceTerms::from_json(&serde_json::json!({
                "asset": "btc", "lifetime_amount_limit": "100", "period_limits": [],
                "per_payment_amount": null, "active_from": null, "expires_at": null,
                "allowed_payment_endpoint_identifiers": null
            }))
            .unwrap(),
            pubky_dispatch_client::app::UserConfirmed::new(),
        ),
    )
    .await
    .unwrap();
    Box::pin(shop.receive(None)).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(!wallet.request(&request).await.unwrap().manual_only);
    wallet.block(&w.bob_id()).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.bob_id()).await.unwrap();
    // The receive's batches meet `409 conflict`, the raise's retry included: the raise is
    // owed, and the next try waits.
    w.clock.advance_ms(11 * MINUTE_MS);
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
    assert!(unblock_raise_owed(&wallet).await);
    let offer = shop.allowances().await.unwrap().entries.pop().unwrap();
    Box::pin(shop.accept_allowance(&offer.record))
        .await
        .unwrap();
    w.clock.advance_ms(1_000);
    wallet.receive(None).await.unwrap();
    let allowance = wallet.allowances().await.unwrap()[0].clone();
    assert_eq!(allowance.status, paykit_sdk::AllowanceStatus::Accepted);
    assert!(wallet.request(&request).await.unwrap().manual_only);
    let outcome = wallet
        .pay_request_automatically(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    assert!(
        !matches!(outcome, Ok(paykit_sdk::PayOutcome::Paid { .. })),
        "{outcome:?}"
    );
    let under = Box::pin(wallet.pay_under_allowance(&request, &allowance.record))
        .await
        .outcome;
    assert!(
        !matches!(under, Ok(paykit_sdk::PayOutcome::Paid { .. })),
        "{under:?}"
    );
    assert!(w.rail.all_pay_calls().is_empty());
}

#[tokio::test]
async fn test_blocked_return_owed_raise_holds_no_payment_by_hand() {
    // Paykit spec 8.1; Paykit wire 5.6, Raising: another app unblocks carol while the
    // wallet's raise meets conflicts, so it is owed. It holds carol's one-time requests from
    // automatic payment only: a new request from bob is paid by hand, a Billing Period by
    // hand, and a payment without a request goes.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let mut shop = w.shop().await;
    let subscription = shop
        .send_request(
            w.alice_id(),
            crate::periods::monthly(w.clock.now_ms(), None),
        )
        .await
        .unwrap()
        .request
        .unwrap();
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&subscription).await.unwrap();
    shop.receive(None).await.unwrap();
    let request = request_from(&mut shop, w.alice_id(), draft("9", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let mut contacts = w
        .join_with(
            &w.alice,
            "contacts",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    contacts.unblock(&w.carol_id()).await.unwrap();
    w.clock.advance_ms(11 * MINUTE_MS);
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
    assert!(unblock_raise_owed(&wallet).await);
    // A conflict the receive left unspent is answered by reading again, as a host does.
    let mut paid = None;
    for _ in 0..4 {
        let options = crate::common::over_hold(&wallet, &request).await;
        match wallet.pay_request(&request, options).await.outcome {
            Err(paykit_sdk::PaykitError::Conflict(_)) => continue,
            outcome => {
                paid = Some(outcome.unwrap());
                break;
            }
        }
    }
    assert!(
        matches!(paid, Some(paykit_sdk::PayOutcome::Paid { .. })),
        "{paid:?}"
    );
    assert!(unblock_raise_owed(&wallet).await);
    let options = crate::common::over_hold(&wallet, &subscription).await;
    let period = wallet
        .pay_period(&subscription, &crate::periods::january(), options)
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(period, paykit_sdk::PayOutcome::Paid { .. }),
        "{period:?}"
    );
    crate::public::publish(
        &w,
        serde_json::json!({
            "capabilities": { "endpoint_identifiers": ["btc-lightning-bolt12"] },
            "public_endpoints": { "btc-lightning-bolt12": "lno1tips" }
        }),
        Some(w.clock.now_ms() + 30 * 24 * 60 * MINUTE_MS),
    );
    let payment = paykit_sdk::UnrequestedPayment::new(w.bob_id(), crate::common::btc("0.001"))
        .with_options(paykit_sdk::PayOptions::default().with_mode(
            paykit_sdk::PaymentMode::Public(pubky_dispatch_client::app::UserConfirmed::new()),
        ));
    let unrequested = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(
        matches!(unrequested, paykit_sdk::PayOutcome::Paid { .. }),
        "{unrequested:?}"
    );
    assert!(unblock_raise_owed(&wallet).await);
    assert_eq!(w.rail.all_executions().len(), 3);
}

#[tokio::test]
async fn test_blocked_return_rewrite_for_one_raise_carries_every_raise_owed() {
    // Paykit wire 5.6, Rewriting the floor: a rewrite carries the highest raise this app
    // owes, whichever raise it is written for. The wallet saw a floor an hour ahead and owes
    // another app's unblock's raise two hours ahead, and the floor stops reading. The user's
    // unblock of carol writes its own raise, the latest read plus the tolerance, as the
    // rewrite: the floor another app reads after it is the owed raise's.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().invite(&w.carol_id()).await.unwrap();
    wallet.block(&w.carol_id()).await.unwrap();
    let mut other = w
        .join(
            &w.alice,
            "other",
            AppScopes::new().pay().contacts().build().unwrap(),
        )
        .await;
    let seen = w.clock.now_ms() + 60 * MINUTE_MS;
    let owed = w.clock.now_ms() + 120 * MINUTE_MS;
    other
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(seen)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(shared_floor(&wallet).await, Some(seen));
    other
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    put_pending_unblocks(&mut wallet, owed, &[w.bob_id()]).await;
    // The owed raise's own write fails, so only the unblock's write lands.
    for _ in 0..4 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
    let _ = wallet.receive(None).await;
    let _ = wallet.unblock(&w.carol_id()).await;
    other.receive(None).await.unwrap();
    let floor = shared_floor(&other).await;
    assert!(
        floor.is_some_and(|floor| floor >= owed),
        "{floor:?} below {owed}"
    );
}

#[tokio::test]
async fn test_blocked_return_divergence_ended_by_an_unopened_write_keeps_the_store_open() {
    // Paykit wire 5.6, Rewriting the floor: a divergence the wallet kept before it held any
    // floor record ends at a strictly later write, here one sealed under a key the wallet
    // doesn't hold. Nothing is left kept of the floor then, and the wallet's state still
    // reads: it receives again, backs up and reopens.
    let w = World::new();
    let storage = store();
    let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
    let divergence = serde_json::json!({ "v": 11, "d": {
        "seen_ms": null, "seen_in": null, "loss_bound_ms": null, "live_in": null,
        "divergent_at": [0, 0], "divergent_event": null
    } });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: b"fk".to_vec(),
                value: serde_json::to_vec(&divergence).unwrap(),
            }],
        )
        .await
        .unwrap();
    floor_unwritable(&w);
    let mut phone = payer_app(&w, "phone").await;
    phone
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
    let _ = wallet.receive(None).await;
    let again = wallet.receive(None).await;
    assert!(
        !matches!(
            again,
            Err(paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Store(_)
            ))
        ),
        "{again:?}"
    );
    let kept = wallet.app().protocol_get("paykit", b"fk").await.unwrap();
    assert_eq!(kept, None, "the divergence ended, and nothing is left kept");
    wallet.backup().await.unwrap();
    let app_id = wallet.app().app_id();
    drop(wallet);
    let mut wallet = w
        .load_on_clock(&w.alice, storage, app_id, Arc::clone(&w.clock))
        .await;
    let reopened = wallet.receive(None).await;
    assert!(
        !matches!(
            reopened,
            Err(paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Store(_)
            ))
        ),
        "{reopened:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_lower_write_with_no_loss_writes_no_rewrite() {
    // Paykit wire 5.6, Seen floor and permanence and Rewriting the floor: another app writes
    // a lower floor with no provider loss. The wallet refuses it and keeps the higher floor;
    // a refused lower floor stays ignored, so its receive writes nothing over it.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let high = w.clock.now_ms() + 60 * MINUTE_MS;
    let mut phone = payer_app(&w, "phone").await;
    for floor in [high, 1] {
        phone
            .app_mut()
            .put_record(
                &floor_record(&w),
                &paykit_lib::records::BlockFloorRecord::new(floor)
                    .to_json()
                    .unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(shared_floor(&wallet).await, Some(high));
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    assert_eq!(shared_floor(&phone).await, Some(1));
}

#[tokio::test]
async fn test_blocked_return_standalone_rewrite_left_unwritten_waits() {
    // Paykit wire 5.6, Rewriting the floor and Raising: a rewrite left unwritten, with no
    // raise owed and the lists read recently, follows the raise's retry wait: each receive's
    // try counts once, so the second try waits a minute, and a receive before then tries
    // nothing.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    phone
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    floor_unwritable(&w);
    let mut tries = Vec::new();
    for _ in 0..3 {
        let _ = wallet.receive(None).await;
        tries.push(raise_retry(&wallet).await.map(|(tries, _)| tries));
    }
    assert_eq!(tries, vec![Some(1), Some(2), Some(2)]);
}

#[tokio::test]
async fn test_blocked_return_unblock_over_a_divergent_floor_writes_once() {
    // Paykit wire 5.6, Rewriting the floor: the wallet's unblock reads the floor divergent
    // and writes it, its raise carried, before any receive. The client's report of that
    // divergence is of the write the unblock replaced: it marks nothing on the clean write,
    // so the next receive writes the floor no second time.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    phone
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
    wallet.receive(None).await.unwrap();
    wallet.block(&w.bob_id()).await.unwrap();
    let key = floor_key(&w, &wallet);
    w.alice
        .dispatch()
        .make_divergent([0x5a; 16], key, [1; 32])
        .unwrap();
    wallet.unblock(&w.bob_id()).await.unwrap();
    let written = w.alice.dispatch().record(&key).map(|held| held.revision);
    assert!(!floor_divergence_kept(&wallet).await);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    assert_eq!(
        w.alice.dispatch().record(&key).map(|held| held.revision),
        written
    );
    assert!(!floor_divergence_kept(&wallet).await);
}

#[tokio::test]
async fn test_blocked_return_lower_write_refused_in_the_requests_receive_leaves_it_automatic() {
    // Paykit wire 5.6, Seen floor and permanence: with no loss, a lower floor the wallet
    // refuses is ignored and the higher floor it holds governs. A request dated after that
    // floor plus the tolerance that arrives in the same receive as the lower write is judged
    // by what the client knows when the request is opened, the refusal it has just made
    // included: it is never marked for payment by hand only.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    let high = w.clock.now_ms() + 10 * MINUTE_MS;
    let mut phone = payer_app(&w, "phone").await;
    let put = |floor: u64| {
        paykit_lib::records::BlockFloorRecord::new(floor)
            .to_json()
            .unwrap()
    };
    phone
        .app_mut()
        .put_record(&floor_record(&w), &put(high), Vec::new())
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(
        high - w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS + 1_000,
    );
    phone
        .app_mut()
        .put_record(&floor_record(&w), &put(1), Vec::new())
        .await
        .unwrap();
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let key = floor_key(&w, &wallet);
    assert!(wallet
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .is_some_and(|held| held.flagged));
    let views = wallet.requests().await.unwrap();
    let view = views
        .iter()
        .find(|view| view.request == later)
        .expect("the later request");
    assert!(!view.manual_only, "{view:?}");
}

#[tokio::test]
async fn test_blocked_return_lower_write_refused_before_a_restart_leaves_a_request_automatic() {
    // Paykit wire 5.6, Seen floor and permanence: with no loss, a lower floor the wallet
    // refused stays ignored and the higher floor it holds governs, across a restart. After a
    // load, a restore in place, and a receive that failed, a request dated after that floor
    // plus the tolerance isn't marked for payment by hand. Its automatic payment waits, with
    // no call to the rail, while the refusal stands: the read before a handoff takes a
    // refused lower floor as telling nothing (Paykit wire 5.6, Final handoff authorization),
    // and a restore pays nothing before its reconcile ends.
    let mut failures = Vec::new();
    for start in ["load", "restore", "failed receive"] {
        let w = World::new();
        let storage = store();
        let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
        let mut shop = w.shop().await;
        request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
        let high = w.clock.now_ms() + 10 * MINUTE_MS;
        let mut phone = payer_app(&w, "phone").await;
        let put = |floor: u64| {
            paykit_lib::records::BlockFloorRecord::new(floor)
                .to_json()
                .unwrap()
        };
        phone
            .app_mut()
            .put_record(&floor_record(&w), &put(high), Vec::new())
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
        phone
            .app_mut()
            .put_record(&floor_record(&w), &put(1), Vec::new())
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
        let backup = wallet.backup().await.unwrap();
        let app_id = wallet.app_id();
        let mut wallet = match start {
            "load" => {
                drop(wallet);
                Box::pin(Paykit::load(
                    w.env(&w.alice, Arc::clone(&storage)),
                    PaykitConfig::default(),
                    app_id,
                    Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
                    w.timer(),
                ))
                .await
                .unwrap()
            }
            "restore" => {
                drop(wallet);
                let mut restored = Box::pin(Paykit::restore(
                    w.env(&w.alice, Arc::clone(&storage)),
                    PaykitConfig::default(),
                    &backup,
                    Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
                    w.timer(),
                ))
                .await
                .unwrap();
                crate::common::finish_listing(&mut restored).await;
                restored.receive(None).await.unwrap();
                restored
            }
            _ => {
                w.alice
                    .dispatch()
                    .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
                        path: "/feed".into(),
                        after: 0,
                    });
                let _ = wallet.receive(None).await;
                wallet
            }
        };
        w.clock.advance_ms(
            high - w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS + 1_000,
        );
        let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let manual_only = request_view(&wallet, &later).await.manual_only;
        let paid = wallet
            .pay_request_automatically(&later, paykit_sdk::PayOptions::default())
            .await
            .outcome;
        let calls = rail_calls(&w, &paid);
        // A restore is refused before its reconcile ends; the other starts wait at the handoff.
        let waits = if start == "restore" {
            paid.is_err()
        } else {
            matches!(paid, Ok(paykit_sdk::PayOutcome::Pending { .. }))
        };
        if manual_only || !waits || calls != 0 {
            failures.push(format!(
                "{start}: manual_only {manual_only}, {paid:?}, {calls} rail calls"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_blocked_return_unblock_retries_a_floor_write_another_app_won() {
    // Paykit wire 5.6, Raising: the wallet's unblock writes its raise, and another own app's
    // write of the floor wins first, so the wallet's meets `409 conflict`. The unblock reads
    // the floor again and writes once more over it, as a read of the lists does: the sender
    // leaves the deny list.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::Conflict,
            current: serde_json::Value::Null,
        });
    let unblocked = wallet.unblock(&w.carol_id()).await;
    let denied = wallet
        .app_mut()
        .allow_list()
        .await
        .unwrap()
        .deny
        .contains(&w.carol_id());
    assert!(
        unblocked.is_ok() && !denied,
        "{unblocked:?}, denied {denied}"
    );
}

/// Make the next `n` writes to the Dispatch meet `409 conflict`.
fn conflict_next(w: &World, n: usize) {
    for _ in 0..n {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
    }
}

/// Leave the next write to the Dispatch unanswered, so the client keeps its batch.
fn unanswer_next(w: &World) {
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
}

/// Whether `request` is shown held for payment by hand only, and what an automatic payment
/// of it gives.
async fn automatic_outcome(
    wallet: &mut Paykit,
    request: &paykit_sdk::RequestRef,
) -> (
    bool,
    std::result::Result<paykit_sdk::PayOutcome, paykit_sdk::PaykitError>,
) {
    let manual_only = request_view(wallet, request).await.manual_only;
    let paid = wallet
        .pay_request_automatically(request, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    (manual_only, paid)
}

/// The rail's pay calls for the attempt an automatic payment's outcome names, whatever the
/// outcome, 0 for a refusal.
fn rail_calls(
    w: &World,
    paid: &std::result::Result<paykit_sdk::PayOutcome, paykit_sdk::PaykitError>,
) -> u64 {
    match paid {
        Ok(outcome) => w.rail.pay_calls(&outcome.attempt_id()),
        Err(_) => 0,
    }
}

/// Whether an automatic payment's outcome is `Paid`, with the rail called exactly once for
/// its attempt.
fn paid_once(
    w: &World,
    paid: &std::result::Result<paykit_sdk::PayOutcome, paykit_sdk::PaykitError>,
) -> bool {
    matches!(paid, Ok(paykit_sdk::PayOutcome::Paid { .. })) && rail_calls(w, paid) == 1
}

#[tokio::test]
async fn test_blocked_return_refused_unblock_raise_leaves_later_requests_automatic() {
    // Paykit wire 5.6, Raising and Rewriting the floor: the wallet's unblock meets
    // `409 conflict` on its raise and on the retry, so the unblock is refused and no floor is
    // written. The next own write of the floor, a second unblock, is accepted, and a request
    // dated past the floor it wrote, arriving at the next receive, is paid automatically.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    conflict_next(&w, 2);
    let refused = wallet.unblock(&w.carol_id()).await;
    let again = wallet.unblock(&w.carol_id()).await;
    // Past the floor the second unblock raised, and its tolerance.
    let floor = shared_floor(&wallet).await.unwrap_or(0);
    w.clock.advance_ms(
        floor.saturating_sub(w.clock.now_ms())
            + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS
            + 1_000,
    );
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let (manual_only, paid) = automatic_outcome(&mut wallet, &later).await;
    assert!(
        refused.is_err() && again.is_ok() && !manual_only && paid_once(&w, &paid),
        "refused {refused:?}, again {again:?}, manual_only {manual_only}, {paid:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_rewrite_another_app_won_leaves_later_requests_automatic() {
    // Paykit wire 5.6, Rewriting the floor: a floor that doesn't read needs rewriting. The
    // wallet's rewrite meets `409 conflict`, and the phone's rewrite is the one that goes.
    // A request dated past that floor and its tolerance, arriving at the wallet's next
    // receive, is paid automatically.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    phone
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    conflict_next(&w, 1);
    let _ = wallet.receive(None).await;
    phone.receive(None).await.unwrap();
    let floor = shared_floor(&phone).await.expect("the phone's rewrite");
    w.clock.advance_ms(
        floor.saturating_sub(w.clock.now_ms())
            + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS
            + 1_000,
    );
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let (manual_only, paid) = automatic_outcome(&mut wallet, &later).await;
    assert!(
        !manual_only && paid_once(&w, &paid),
        "manual_only {manual_only}, {paid:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_kept_floor_write_refused_later_leaves_requests_automatic() {
    // Paykit wire 5.6, Raising: the wallet's unblock goes unanswered, so the client keeps its
    // raise. The client sends it again and it meets `409 conflict`, ending it unapplied: in
    // the same receive as a new request, or in a flush before the request's receive. Either
    // way the request is paid automatically, and the next own write of the floor is accepted.
    let mut failures = Vec::new();
    for in_flush in [false, true] {
        let w = World::new();
        let mut wallet = contacts_wallet(&w, store()).await;
        let mut shop = w.shop().await;
        request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
        wallet.app_mut().deny(&w.carol_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        unanswer_next(&w);
        let kept = wallet.unblock(&w.carol_id()).await;
        conflict_next(&w, 1);
        if in_flush {
            let _ = wallet.flush().await;
        }
        let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let _ = wallet.receive(None).await;
        let _ = wallet.receive(None).await;
        let (manual_only, paid) = automatic_outcome(&mut wallet, &later).await;
        // Carol is still denied: the unblock's raise never applied.
        let next = wallet.unblock(&w.carol_id()).await;
        if manual_only || !paid_once(&w, &paid) || next.is_err() {
            failures.push(format!(
                "in flush {in_flush}: kept {kept:?}, manual_only {manual_only}, {paid:?}, \
                 next {next:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_blocked_return_unblock_after_two_conflicts_tried_again_at_once() {
    // Paykit wire 5.6, Raising: the wallet's unblock meets `409 conflict` on its raise and on
    // the retry, and returns the conflict. An unblock made again at once builds a new raise,
    // never waiting on the first one's batch, which has ended: with nothing in its way it is
    // written; meeting two conflicts again, it returns the conflict.
    let conflict = |result: &paykit_sdk::Result<()>| {
        matches!(
            result,
            Err(error) if error.code() == Some(pubky_dispatch_core::http::ErrorCode::Conflict)
        )
    };
    let mut failures = Vec::new();
    for conflicts_again in [0, 2] {
        let w = World::new();
        let mut wallet = contacts_wallet(&w, store()).await;
        wallet.app_mut().deny(&w.carol_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        conflict_next(&w, 2);
        let first = wallet.unblock(&w.carol_id()).await;
        conflict_next(&w, conflicts_again);
        let again = wallet.unblock(&w.carol_id()).await;
        let again_as_meant = if conflicts_again == 0 {
            again.is_ok()
        } else {
            conflict(&again)
        };
        if !conflict(&first) || !again_as_meant {
            failures.push(format!(
                "conflicts again {conflicts_again}: first {first:?}, again {again:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_blocked_return_rewrite_kept_unanswered_leaves_the_rest_of_the_receive() {
    // Paykit wire 5.6, Rewriting the floor: a floor that doesn't read needs rewriting, and the
    // wallet's rewrite goes unanswered, so the client keeps it to send again. The receive goes
    // on past it and ends well; the next receive sends the kept rewrite, and the floor reads
    // again.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    phone.receive(None).await.unwrap();
    phone
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    unanswer_next(&w);
    let received = wallet.receive(None).await;
    let kept = wallet
        .app()
        .protocol_get("paykit", b"fb")
        .await
        .unwrap()
        .is_some();
    wallet.receive(None).await.unwrap();
    let floor = shared_floor(&wallet).await;
    assert!(
        received.is_ok() && kept && floor.is_some(),
        "{received:?}, kept {kept}, floor {floor:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_check_waits_for_a_raise_kept_later_in_the_same_receive() {
    // Paykit wire 5.6, Raising and Rewriting the floor: a receive opens a one-time request,
    // and later in that receive the wallet, holding a request kept for later, reads the
    // lists again before placing it. That read shows an unblock a contacts app made, and the wallet's raise for
    // it goes unanswered, so the client keeps it. The new request, signed past the floor that
    // raise writes plus the tolerance, has its check against the floor wait for that raise:
    // its note stays and it isn't marked.
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        pubky_dispatch_client::testing::START_MS,
    ));
    let w = World::on_clocks(
        Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        )),
        Arc::clone(&shop_clock),
    );
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut laptop = w
        .join_with(
            &w.alice,
            "laptop",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    // A floor is written first, so the floor the wallet holds is known.
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    wallet.unblock(&w.carol_id()).await.unwrap();
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    // A request whose record write is refused is kept for later.
    let parked = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    crate::common::refuse_writes(&w.alice, 2);
    let _ = wallet.receive(None).await;
    let parked_before = wallet.app_mut().parked_entries().await.unwrap().len();
    w.clock.advance_ms(MINUTE_MS);
    laptop.receive(None).await.unwrap();
    laptop.unblock(&w.carol_id()).await.unwrap();
    shop_clock.set_ms(w.clock.now_ms() + 4 * tolerance);
    let later = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
    w.alice
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
            path: "/ops".into(),
            after: 1,
        });
    let received = wallet.receive(None).await;
    let kept = wallet
        .app()
        .protocol_get("paykit", b"fb")
        .await
        .unwrap()
        .is_some();
    let notes = wallet
        .app()
        .protocol_scan("paykit", b"fo/")
        .await
        .unwrap()
        .len();
    let later_view = wallet.request(&later).await;
    let parked_view = wallet.request(&parked).await.map(|view| view.status);
    assert!(
        parked_before == 1
            && kept
            && notes == 1
            && later_view.as_ref().is_ok_and(|view| !view.manual_only),
        "parked before {parked_before}, {received:?}, kept {kept}, notes {notes}, \
         {later_view:?}, parked {parked_view:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_request_opened_while_an_unblock_raise_is_kept_settled() {
    // Paykit wire 5.6, Rewriting the floor and Raising: the wallet's unblock goes unanswered,
    // so the client keeps its raise, built before a later request opened. Nothing is paid
    // while the raise is kept, and the request's check waits. Once the raise applies, the
    // ordinary check against the floor it wrote decides: the request, dated before that floor
    // plus the tolerance, is marked for payment by hand.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    unanswer_next(&w);
    let kept = wallet.unblock(&w.carol_id()).await;
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    unanswer_next(&w);
    let _ = wallet.receive(None).await;
    let still_kept = wallet
        .app()
        .protocol_get("paykit", b"fb")
        .await
        .unwrap()
        .is_some();
    let held = wallet
        .pay_request_automatically(&later, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    let paid_while_kept = rail_calls(&w, &held);
    for _ in 0..2 {
        wallet.receive(None).await.unwrap();
    }
    let manual_only = request_view(&wallet, &later).await.manual_only;
    assert!(
        still_kept && paid_while_kept == 0 && manual_only && w.rail.all_executions().is_empty(),
        "kept {kept:?}, still kept {still_kept}, {held:?}, manual_only {manual_only}"
    );
}

#[tokio::test]
async fn test_blocked_return_requests_opened_under_a_kept_raise_checked_by_date_once_it_ends() {
    // Paykit wire 5.6, Raising and Rewriting the floor: the wallet's unblock goes unanswered,
    // so the client keeps its raise. Two requests open while it is kept, one signed before the
    // floor that raise writes plus the tolerance and one past it; their checks wait meanwhile.
    // Once the batch has ended, each is checked by date against the floor the wallet holds,
    // however it ended: the raise applies; it applies but the wallet stops before its next
    // check and is restored in place, the restore no longer knowing the batch; or it is
    // refused, so no floor is written and both go.
    let mut failures = Vec::new();
    for end in ["applied", "applied then restored", "refused"] {
        let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
        let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        ));
        let w = World::on_clocks(
            Arc::new(pubky_dispatch_client::clock::TestClock::new(
                pubky_dispatch_client::testing::START_MS,
            )),
            Arc::clone(&shop_clock),
        );
        let storage = store();
        let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
        let mut shop = w.shop().await;
        request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
        wallet.app_mut().deny(&w.carol_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        unanswer_next(&w);
        let _ = wallet.unblock(&w.carol_id()).await;
        let before = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        shop_clock.set_ms(w.clock.now_ms() + 4 * tolerance);
        let past = request_from(&mut shop, w.alice_id(), draft("2", w.clock.now_ms())).await;
        unanswer_next(&w);
        let _ = wallet.receive(None).await;
        let notes = wallet
            .app()
            .protocol_scan("paykit", b"fo/")
            .await
            .unwrap()
            .len();
        let mut wallet = match end {
            "applied" => {
                for _ in 0..2 {
                    wallet.receive(None).await.unwrap();
                }
                wallet
            }
            "applied then restored" => {
                // A write of the client's own sends the kept batch first, and it applies,
                // with no check of Paykit's after it: the notes still wait.
                wallet.app_mut().invite(&w.carol_id()).await.unwrap();
                let waiting = wallet
                    .app()
                    .protocol_scan("paykit", b"fo/")
                    .await
                    .unwrap()
                    .len();
                let applied = wallet
                    .app()
                    .protocol_get("paykit", b"fb")
                    .await
                    .unwrap()
                    .is_none();
                if waiting != 2 || !applied {
                    failures.push(format!(
                        "{end}: {waiting} notes before the restore, applied {applied}"
                    ));
                }
                let backup = wallet.backup().await.unwrap();
                drop(wallet);
                let mut restored = Box::pin(Paykit::restore(
                    w.env(&w.alice, Arc::clone(&storage)),
                    PaykitConfig::default(),
                    &backup,
                    Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
                    w.timer(),
                ))
                .await
                .unwrap();
                crate::common::finish_listing(&mut restored).await;
                restored.receive(None).await.unwrap();
                Box::pin(restored.reconcile()).await.unwrap();
                Box::pin(restored.finish_restore()).await.unwrap();
                restored.receive(None).await.unwrap();
                restored
            }
            _ => {
                conflict_next(&w, 1);
                for _ in 0..2 {
                    let _ = wallet.receive(None).await;
                }
                wallet
            }
        };
        let floor = shared_floor(&wallet).await;
        let (before_manual, before_paid) = automatic_outcome(&mut wallet, &before).await;
        let (past_manual, past_paid) = automatic_outcome(&mut wallet, &past).await;
        let before_calls = rail_calls(&w, &before_paid);
        let past_calls = rail_calls(&w, &past_paid);
        let floor_written = end != "refused";
        if notes != 2
            || floor.is_some() != floor_written
            || before_manual != floor_written
            || (floor_written && before_calls != 0)
            || (!floor_written && !paid_once(&w, &before_paid))
            || past_manual
            || !paid_once(&w, &past_paid)
        {
            failures.push(format!(
                "{end}: notes {notes}, floor {floor:?}, before manual_only {before_manual} {before_paid:?} calls {before_calls}, past manual_only \
                 {past_manual} {past_paid:?} calls {past_calls}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_blocked_return_terminal_refusal_answers_before_the_floor_hold() {
    // Paykit spec 8.1; Paykit wire 5.6, Rewriting the floor: a rejected request an own floor
    // write also settled as dated before the floor is refused for its rejection, as the
    // request list and an automatic wait answer, not for the floor.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    wallet.reject_request(&request, None).await.unwrap();
    crate::common::put_floor_note(&mut wallet, "fh/", &request).await;
    let refused = wallet
        .pay_request_automatically(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    assert!(
        matches!(
            refused,
            Err(paykit_sdk::PaykitError::Refused(
                paykit_sdk::Refusal::Rejected
            ))
        ),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_lower_write_refused_holds_the_handoff_read() {
    // Paykit wire 5.6, Final handoff authorization: the client's answer to the read before
    // a handoff, when the service shows the lower write it refused, can't be told from a
    // refusal of an answer about another record, so it is a read that tells nothing, and the
    // automatic handoff waits. A payment by hand goes on.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    let high = w.clock.now_ms() + 10 * MINUTE_MS;
    let mut phone = payer_app(&w, "phone").await;
    for floor in [high, 1] {
        phone
            .app_mut()
            .put_record(
                &floor_record(&w),
                &paykit_lib::records::BlockFloorRecord::new(floor)
                    .to_json()
                    .unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
    }
    w.clock.advance_ms(
        high - w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS + 1_000,
    );
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let paid = wallet
        .pay_request_automatically(&later, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    assert!(
        matches!(paid, Ok(paykit_sdk::PayOutcome::Pending { .. })),
        "{paid:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_rewrite_try_counted_once_per_read_of_any_pass() {
    // Paykit wire 5.6, Raising: each read counts its own try of a rewrite left unwritten,
    // whichever call makes the read, an Allowance proposal's included.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    phone
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    floor_unwritable(&w);
    let _ = wallet.receive(None).await;
    assert_eq!(raise_retry(&wallet).await.map(|(tries, _)| tries), Some(1));
    let terms = paykit_lib::allowances::AllowanceTerms::from_json(&serde_json::json!({
        "asset": "btc",
        "per_payment_amount": { "minimum": "0.0001", "maximum": "0.01" },
        "period_limits": [],
        "lifetime_amount_limit": "0.10",
        "active_from": null,
        "expires_at": null,
        "allowed_payment_endpoint_identifiers": null
    }))
    .unwrap();
    let _ =
        Box::pin(wallet.propose_allowance(w.bob_id(), paykit_sdk::AllowanceRole::Allower, terms))
            .await;
    assert_eq!(raise_retry(&wallet).await.map(|(tries, _)| tries), Some(2));
}

#[tokio::test]
async fn test_blocked_return_lower_write_named_only_in_continuous_history() {
    // Paykit wire 5.6, Seen floor and permanence: a lower floor is shown with its writer
    // only when no provider loss came since the floor seen. In continuous history the
    // wallet refuses the phone's lower write and names it.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    let high = w.clock.now_ms() + 10 * MINUTE_MS;
    for floor in [high, 1] {
        phone
            .app_mut()
            .put_record(
                &floor_record(&w),
                &paykit_lib::records::BlockFloorRecord::new(floor)
                    .to_json()
                    .unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
    }
    let key = floor_key(&w, &wallet);
    let flagged = wallet.app().flagged_writes().await.unwrap();
    assert!(flagged.iter().any(|write| write.key == key), "{flagged:?}");
}

#[tokio::test]
async fn test_blocked_return_lower_write_after_a_restore_named_in_continuous_history() {
    // Paykit wire 5.6, Seen floor and permanence: what the wallet has seen of the floor, the
    // generation it saw it in included, comes back with its backup. Restored on a fresh
    // device or in place, it refuses the phone's lower write in continuous history in the
    // first receive after the restore, and names it.
    let mut failures = Vec::new();
    for in_place in [false, true] {
        let w = World::new();
        let storage = store();
        let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
        let mut phone = payer_app(&w, "phone").await;
        let high = w.clock.now_ms() + 10 * MINUTE_MS;
        phone
            .app_mut()
            .put_record(
                &floor_record(&w),
                &paykit_lib::records::BlockFloorRecord::new(high)
                    .to_json()
                    .unwrap(),
                Vec::new(),
            )
            .await
            .unwrap();
        wallet.receive(None).await.unwrap();
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let mut restored = Box::pin(Paykit::restore(
            w.env(
                &w.alice,
                if in_place {
                    Arc::clone(&storage)
                } else {
                    store()
                },
            ),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        phone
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
        restored.receive(None).await.unwrap();
        let key = floor_key(&w, &restored);
        let flagged = restored.app().flagged_writes().await.unwrap();
        if !flagged.iter().any(|write| write.key == key) {
            failures.push(format!("in place {in_place}: {flagged:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_blocked_return_unblock_before_the_payer_listing_waits() {
    // Paykit wire 5.6, Rewriting the floor: a floor that needs rewriting is waited for while
    // the payer records aren't listed. An app that joins and unblocks before its first
    // receive writes no rewrite, and the unblock waits with it.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    wallet.block(&w.bob_id()).await.unwrap();
    let mut phone = payer_app(&w, "phone").await;
    phone
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    let key = floor_key(&w, &phone);
    let before = w.alice.dispatch().record(&key).map(|held| held.revision);
    let request = w.approve(
        &w.alice,
        "laptop",
        &AppScopes::new().pay().manage_contacts().build().unwrap(),
    );
    let mut laptop = Paykit::join(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        request,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    )
    .await
    .unwrap();
    let unblocked = laptop.unblock(&w.bob_id()).await;
    assert!(unblocked.is_err(), "{unblocked:?}");
    assert_eq!(
        w.alice.dispatch().record(&key).map(|held| held.revision),
        before
    );
}

/// A record of the floor's collection at a key other than the identity's floor.
fn other_floor_key_record() -> pubky_dispatch_client::app::RecordTarget {
    pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(
            "paykit.block_floor",
            paykit_lib::collections::Collection::BlockFloor.fixed_policy(),
        ),
        b"another key",
    )
}

/// Whether the payer's request record of `request`, as the client holds it, carries
/// `manual_only`.
async fn shared_manual_only(app: &Paykit, request: &paykit_sdk::RequestRef) -> bool {
    let collection = paykit_lib::collections::Collection::PayerActivity;
    let target = pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::request_record(&request.payee, &request.request_hash),
    );
    let key = app.app().record_key(&target).unwrap();
    app.app()
        .shared_record(&key)
        .await
        .unwrap()
        .and_then(|record| {
            let value = record.content.value()?;
            serde_json::from_slice::<serde_json::Value>(value).ok()
        })
        .is_some_and(|value| value["manual_only"] == serde_json::Value::Bool(true))
}

/// The view of the request `request` that `app` holds.
async fn request_view(app: &Paykit, request: &paykit_sdk::RequestRef) -> paykit_sdk::RequestView {
    app.requests()
        .await
        .unwrap()
        .into_iter()
        .find(|view| view.request == *request)
        .expect("the request")
}

#[tokio::test]
async fn test_blocked_return_lower_write_then_another_key_leaves_a_request_automatic() {
    // Paykit spec 6, Paykit wire 5.6: the floor's collection has one record, and a floor
    // written at any other key is refused by its binding. With no loss, a lower floor the
    // wallet refuses is ignored, and a higher floor at another key read after it in the same
    // receive changes nothing of that: a request dated after the floor plus the tolerance,
    // read last, is never marked for payment by hand.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    let high = w.clock.now_ms() + 10 * MINUTE_MS;
    let mut phone = payer_app(&w, "phone").await;
    let put = |floor: u64| {
        paykit_lib::records::BlockFloorRecord::new(floor)
            .to_json()
            .unwrap()
    };
    phone
        .app_mut()
        .put_record(&floor_record(&w), &put(high), Vec::new())
        .await
        .unwrap();
    crate::common::inject_raw_value(
        &w.alice,
        "phone",
        &mut phone,
        &other_floor_key_record(),
        &put(high),
    )
    .await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(
        high - w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS + 1_000,
    );
    phone
        .app_mut()
        .put_record(&floor_record(&w), &put(1), Vec::new())
        .await
        .unwrap();
    crate::common::inject_raw_value(
        &w.alice,
        "phone",
        &mut phone,
        &other_floor_key_record(),
        &put(high + 1),
    )
    .await;
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(!request_view(&wallet, &later).await.manual_only);
    // The other key's floor is no record of the identity's floor.
    let other = wallet.app().record_key(&other_floor_key_record()).unwrap();
    let held = wallet.app().shared_record(&other).await.unwrap();
    assert!(
        held.as_ref().is_none_or(|record| record.flagged),
        "{held:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_floor_that_does_not_read_at_another_key_refused() {
    // Paykit spec 6, Paykit wire 5.6: the floor's collection has one record, and a write at
    // any other key is refused by its binding, whatever its value: one that doesn't read as
    // a floor is no record of the identity's floor either.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    crate::common::inject_raw_value(
        &w.alice,
        "phone",
        &mut phone,
        &other_floor_key_record(),
        br#"{"not":"a floor"}"#,
    )
    .await;
    wallet.receive(None).await.unwrap();
    let other = wallet.app().record_key(&other_floor_key_record()).unwrap();
    let held = wallet.app().shared_record(&other).await.unwrap();
    assert!(
        held.as_ref().is_none_or(|record| record.flagged),
        "{held:?}"
    );
    let flagged = wallet.app().flagged_writes().await.unwrap();
    assert!(
        flagged.iter().any(|write| write.key == other),
        "{flagged:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_second_lower_write_holds_a_request() {
    // Paykit wire 5.6, Seen floor and permanence: a lower floor refused, then another lower
    // floor written over it, both read in the receive that reads a request: the check of
    // the second can't be matched to the write the wallet then holds as flagged, so it
    // counts as a write that needs rewriting, and the request is paid only by hand. Stricter
    // than the rule, which ignores both: the client's check is given no version of the
    // write it judges.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    let high = w.clock.now_ms() + 10 * MINUTE_MS;
    let mut phone = payer_app(&w, "phone").await;
    let put = |floor: u64| {
        paykit_lib::records::BlockFloorRecord::new(floor)
            .to_json()
            .unwrap()
    };
    phone
        .app_mut()
        .put_record(&floor_record(&w), &put(high), Vec::new())
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(
        high - w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS + 1_000,
    );
    for floor in [1, 2] {
        phone
            .app_mut()
            .put_record(&floor_record(&w), &put(floor), Vec::new())
            .await
            .unwrap();
    }
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(request_view(&wallet, &later).await.manual_only);
}

#[tokio::test]
async fn test_blocked_return_malformed_write_after_a_lower_one_holds_a_request() {
    // Paykit wire 5.6, Rewriting the floor: a lower floor refused is ignored, but a floor
    // value that doesn't read, written over it and read in the same receive, needs
    // rewriting, so a request read after both counts as dated before the floor.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    let high = w.clock.now_ms() + 10 * MINUTE_MS;
    let mut phone = payer_app(&w, "phone").await;
    phone
        .app_mut()
        .put_record(
            &floor_record(&w),
            &paykit_lib::records::BlockFloorRecord::new(high)
                .to_json()
                .unwrap(),
            Vec::new(),
        )
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(
        high - w.clock.now_ms() + pubky_dispatch_core::records::CLOCK_TOLERANCE_MS + 1_000,
    );
    // Both read in the receive that reads the request.
    phone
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
    phone
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(request_view(&wallet, &later).await.manual_only);
}

#[tokio::test]
async fn test_blocked_return_rewrite_meeting_conflicts_tells_the_host() {
    // Paykit wire 5.6, Rewriting the floor and Raising: a rewrite that meets `409 conflict`
    // after its retry, with no batch kept, and still needs writing after it tells the host
    // the floor waits. A conflict neither starts nor ends a wait: two in a row start none,
    // and the rewrite goes at the next receive; the notice goes once it is written.
    let w = World::new();
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut phone = payer_app(&w, "phone").await;
    phone
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
        let _ = wallet.receive(None).await;
        assert_eq!(raise_waiting_notices(&wallet).await, 1);
        assert_eq!(raise_retry(&wallet).await, None);
    }
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(raise_waiting_notices(&wallet).await, 0);
}

#[tokio::test]
async fn test_blocked_return_own_raise_settles_a_waiting_floor_check_by_its_date() {
    // Paykit wire 5.6, Raising and Rewriting the floor: two one-time requests are opened
    // without `manual_only`, one signed before the floor the next raise writes plus the
    // tolerance and one past it, and their checks against the floor still wait, as one does
    // whose mark met `409 conflict` (the notes are put back here). The wallet then raises the
    // floor, which it reads known, for an unrelated unblock: its own; one a contacts app with
    // no `paykit_pay` made, which the wallet's read of the lists takes; or that one again,
    // its first raise refused and retried with its first cutoff. Its write settles each check
    // by the date the check after a read uses: the earlier request is marked for payment by
    // hand and never paid automatically, and the later one is paid automatically.
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let mut failures = Vec::new();
    for unblock in ["own", "observed", "observed, retried"] {
        let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        ));
        let w = World::on_clocks(
            Arc::new(pubky_dispatch_client::clock::TestClock::new(
                pubky_dispatch_client::testing::START_MS,
            )),
            Arc::clone(&shop_clock),
        );
        let mut wallet = contacts_wallet(&w, store()).await;
        let mut laptop = w
            .join_with(
                &w.alice,
                "laptop",
                AppScopes::new().manage_contacts().build().unwrap(),
                PaykitConfig::default(),
                store(),
            )
            .await;
        let mut shop = w.shop().await;
        let before = request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
        wallet.app_mut().deny(&w.carol_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        shop_clock.set_ms(w.clock.now_ms() + 4 * tolerance);
        let past = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let opened_manual = request_view(&wallet, &before).await.manual_only
            || request_view(&wallet, &past).await.manual_only;
        match unblock {
            "own" => {
                for request in [&before, &past] {
                    crate::common::put_floor_note(&mut wallet, "fo/", request).await;
                }
                wallet.unblock(&w.carol_id()).await.unwrap();
            }
            _ => {
                laptop.receive(None).await.unwrap();
                laptop.unblock(&w.carol_id()).await.unwrap();
                if unblock == "observed, retried" {
                    crate::common::refuse_writes(&w.alice, 1);
                    let _ = wallet.receive(None).await;
                }
                for request in [&before, &past] {
                    crate::common::put_floor_note(&mut wallet, "fo/", request).await;
                }
            }
        }
        wallet.receive(None).await.unwrap();
        let floor = shared_floor(&wallet).await;
        let (before_manual, before_paid) = automatic_outcome(&mut wallet, &before).await;
        let (past_manual, past_paid) = automatic_outcome(&mut wallet, &past).await;
        let before_calls = rail_calls(&w, &before_paid);
        let past_calls = rail_calls(&w, &past_paid);
        if opened_manual
            || floor.is_none()
            || !before_manual
            || before_calls != 0
            || past_manual
            || !paid_once(&w, &past_paid)
        {
            failures.push(format!(
                "{unblock}: opened manual_only {opened_manual}, floor {floor:?}, before \
                 manual_only {before_manual} {before_paid:?} calls {before_calls}, past \
                 manual_only {past_manual} {past_paid:?} calls {past_calls}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_blocked_return_own_write_over_a_floor_needing_rewriting_settles_every_waiting_check()
{
    // Paykit wire 5.6, Rewriting the floor: two one-time requests are opened without
    // `manual_only`, one signed before the floor the next write writes plus the tolerance and
    // one past it, and their checks against the floor still wait. The floor record then
    // doesn't read, so the floor needs rewriting, and an unblock goes with the rewrite. That
    // write never turns a check that waits on a floor not known into one against the floor it
    // wrote: both requests are taken as dated before it, marked for payment by hand, and
    // never paid automatically.
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        pubky_dispatch_client::testing::START_MS,
    ));
    let w = World::on_clocks(
        Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        )),
        Arc::clone(&shop_clock),
    );
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    let before = request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    shop_clock.set_ms(w.clock.now_ms() + 4 * tolerance);
    let past = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    for request in [&before, &past] {
        crate::common::put_floor_note(&mut wallet, "fo/", request).await;
    }
    wallet
        .app_mut()
        .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    let unblocked = wallet.unblock(&w.carol_id()).await;
    let settled = wallet
        .app()
        .protocol_scan("paykit", b"fh/")
        .await
        .unwrap()
        .len();
    wallet.receive(None).await.unwrap();
    let floor = shared_floor(&wallet).await;
    let (before_manual, before_paid) = automatic_outcome(&mut wallet, &before).await;
    let (past_manual, past_paid) = automatic_outcome(&mut wallet, &past).await;
    let executed = w.rail.all_executions().values().sum::<u64>();
    assert!(
        unblocked.is_ok()
            && settled == 2
            && floor.is_some()
            && before_manual
            && past_manual
            && executed == 0,
        "{unblocked:?}, settled {settled}, floor {floor:?}, before manual_only {before_manual} \
         {before_paid:?}, past manual_only {past_manual} {past_paid:?}, {executed} executions"
    );
}

/// A wallet that can block and a contacts app with no `paykit_pay`, carol denied, and a
/// one-time request from bob signed at the wallet's time, before the floor the next raise
/// writes plus the tolerance, opened without `manual_only`, whose check against the floor
/// still waits (`fo/`).
async fn wallet_with_a_waiting_floor_check(
    storage: Arc<dyn StateStore>,
) -> (World, Paykit, Paykit, Paykit, paykit_sdk::RequestRef) {
    let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        pubky_dispatch_client::testing::START_MS,
    ));
    let w = World::on_clocks(
        Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        )),
        Arc::clone(&shop_clock),
    );
    let mut wallet = contacts_wallet(&w, storage).await;
    let laptop = w
        .join_with(
            &w.alice,
            "laptop",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    shop_clock.set_ms(w.clock.now_ms());
    let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(!request_view(&wallet, &later).await.manual_only);
    crate::common::put_floor_note(&mut wallet, "fo/", &later).await;
    (w, wallet, laptop, shop, later)
}

#[tokio::test]
async fn test_blocked_return_settled_request_shown_held_and_refused_up_front() {
    // Paykit wire 5.6, Rewriting the floor: the wallet's own raise for an unblock settles a
    // request whose check against the floor waits as dated before the floor. Before the check
    // after a read marks it, the request shows as held from automatic payment, and an
    // automatic payment of it is refused before any journal entry, claim or attempt.
    let (w, mut wallet, _laptop, _shop, later) = wallet_with_a_waiting_floor_check(store()).await;
    wallet.unblock(&w.carol_id()).await.unwrap();
    let shown = request_view(&wallet, &later).await.manual_only;
    let paid = wallet
        .pay_request_automatically(&later, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    let payments = wallet.payments().await.unwrap();
    assert!(
        shown && paid.is_err() && payments.is_empty() && w.rail.all_executions().is_empty(),
        "shown held {shown}, {paid:?}, payments {payments:?}"
    );
}

#[tokio::test]
async fn test_blocked_return_restore_after_a_lost_rewrite_answer_keeps_the_waiting_checks_held() {
    // Paykit wire 5.6, Rewriting the floor; Paykit spec 7.2: a one-time request signed past
    // any floor the wallet will write is opened without `manual_only`, and its check against
    // the floor still waits. The floor record then doesn't read, so the floor needs rewriting,
    // and an unblock goes with the rewrite. The service applies it but its answer is lost, and
    // the write stays kept, and a backup is taken before any check. Opened while the floor
    // needed rewriting was still waiting, the request is held whether or not that write
    // applies: no pay call is made at any point, a clean restore, on a fresh device or in
    // place, only waits on it, and it is marked for payment by hand on its shared record.
    let mut failures = Vec::new();
    for in_place in [false, true] {
        let storage = store();
        let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        ));
        let w = World::on_clocks(
            Arc::new(pubky_dispatch_client::clock::TestClock::new(
                pubky_dispatch_client::testing::START_MS,
            )),
            Arc::clone(&shop_clock),
        );
        let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
        let mut shop = w.shop().await;
        request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
        wallet.app_mut().deny(&w.carol_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        shop_clock.set_ms(w.clock.now_ms() + 20 * MINUTE_MS);
        let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        crate::common::put_floor_note(&mut wallet, "fo/", &later).await;
        wallet
            .app_mut()
            .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
            .await
            .unwrap();
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::LoseAnswer {
                path: "/ops".into(),
            });
        let unblocked = wallet.unblock(&w.carol_id()).await;
        let kept = match &unblocked {
            Ok(()) => false,
            Err(error) => floor_waits(&wallet, error).await,
        };
        let held_before = wallet
            .app()
            .protocol_scan("paykit", b"fh/")
            .await
            .unwrap()
            .len();
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let mut restored = Box::pin(Paykit::restore(
            w.env(
                &w.alice,
                if in_place {
                    Arc::clone(&storage)
                } else {
                    store()
                },
            ),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        crate::common::finish_listing(&mut restored).await;
        restored.receive(None).await.unwrap();
        Box::pin(restored.reconcile()).await.unwrap();
        Box::pin(restored.finish_restore()).await.unwrap();
        restored.receive(None).await.unwrap();
        let floor = shared_floor(&restored).await;
        let paid = restored
            .pay_request_automatically(&later, paykit_sdk::PayOptions::default())
            .await
            .outcome;
        restored.receive(None).await.unwrap();
        let marked = shared_manual_only(&restored, &later).await;
        let pay_calls = w.rail.all_pay_calls().len();
        let waits = matches!(paid, Ok(paykit_sdk::PayOutcome::Pending { .. }));
        if !kept || held_before != 1 || floor.is_none() || pay_calls != 0 || !waits || !marked {
            failures.push(format!(
                "in place {in_place}: kept {kept} {unblocked:?}, held before the write \
                 {held_before}, floor {floor:?}, {pay_calls} pay calls, {paid:?}, marked {marked}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_blocked_return_restore_keeps_a_settled_floor_check() {
    // Paykit wire 5.6, Rewriting the floor; Paykit spec 7.2: a one-time request signed past
    // the floor the next write writes plus the tolerance is opened without `manual_only`, and
    // its check against the floor still waits. The floor record then doesn't read, so the
    // floor needs rewriting, and the wallet's unblock goes with the rewrite, which settles the
    // request as dated before the floor (`fh/`). A backup taken before the check that marks
    // it carries that note. A clean restore, on a fresh device or in place, keeps it, so the
    // request isn't paid automatically, and the next check marks its shared record for
    // payment by hand. The request's own date would leave it payable: only the note holds it.
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let mut failures = Vec::new();
    for in_place in [false, true] {
        let storage = store();
        let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        ));
        let w = World::on_clocks(
            Arc::new(pubky_dispatch_client::clock::TestClock::new(
                pubky_dispatch_client::testing::START_MS,
            )),
            Arc::clone(&shop_clock),
        );
        let mut wallet = contacts_wallet(&w, Arc::clone(&storage)).await;
        let mut shop = w.shop().await;
        request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
        wallet.app_mut().deny(&w.carol_id()).await.unwrap();
        wallet.receive(None).await.unwrap();
        shop_clock.set_ms(w.clock.now_ms() + 4 * tolerance);
        let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        assert!(!shared_manual_only(&wallet, &later).await);
        crate::common::put_floor_note(&mut wallet, "fo/", &later).await;
        wallet
            .app_mut()
            .put_record(&floor_record(&w), br#"{"v":1}"#, Vec::new())
            .await
            .unwrap();
        wallet.unblock(&w.carol_id()).await.unwrap();
        let backup = wallet.backup().await.unwrap();
        drop(wallet);
        let mut restored = Box::pin(Paykit::restore(
            w.env(
                &w.alice,
                if in_place {
                    Arc::clone(&storage)
                } else {
                    store()
                },
            ),
            PaykitConfig::default(),
            &backup,
            Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
            w.timer(),
        ))
        .await
        .unwrap();
        let kept = restored
            .app()
            .protocol_scan("paykit", b"fh/")
            .await
            .unwrap()
            .len();
        crate::common::finish_listing(&mut restored).await;
        restored.receive(None).await.unwrap();
        Box::pin(restored.reconcile()).await.unwrap();
        Box::pin(restored.finish_restore()).await.unwrap();
        let paid = restored
            .pay_request_automatically(&later, paykit_sdk::PayOptions::default())
            .await
            .outcome;
        restored.receive(None).await.unwrap();
        let marked = shared_manual_only(&restored, &later).await;
        let pay_calls = w.rail.all_pay_calls().len();
        let waits = matches!(paid, Ok(paykit_sdk::PayOutcome::Pending { .. }));
        if kept != 1 || pay_calls != 0 || !waits || !marked {
            failures.push(format!(
                "in place {in_place}: kept {kept}, {pay_calls} pay calls, {paid:?}, \
                 marked {marked}"
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn test_blocked_return_request_waits_while_a_floor_write_is_kept() {
    // Paykit wire 5.6, Rewriting the floor: the wallet's raise for an unblock another app
    // made goes unanswered, so the client keeps the batch to send again, and its resend goes
    // unanswered too. A one-time request that arrives meanwhile isn't opened: the read
    // defers it until the lists are known again, so no check against the floor is noted
    // while that write is kept.
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
        pubky_dispatch_client::testing::START_MS,
    ));
    let w = World::on_clocks(
        Arc::new(pubky_dispatch_client::clock::TestClock::new(
            pubky_dispatch_client::testing::START_MS,
        )),
        Arc::clone(&shop_clock),
    );
    let mut wallet = contacts_wallet(&w, store()).await;
    let mut laptop = w
        .join_with(
            &w.alice,
            "laptop",
            AppScopes::new().manage_contacts().build().unwrap(),
            PaykitConfig::default(),
            store(),
        )
        .await;
    let mut shop = w.shop().await;
    request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
    wallet.app_mut().deny(&w.carol_id()).await.unwrap();
    wallet.receive(None).await.unwrap();
    laptop.receive(None).await.unwrap();
    laptop.unblock(&w.carol_id()).await.unwrap();
    for _ in 0..2 {
        w.alice
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unanswered {
                path: "/ops".into(),
                after: 0,
            });
        if wallet.requests().await.unwrap().len() == 1 {
            shop_clock.set_ms(w.clock.now_ms() + 4 * tolerance);
        }
        let _ = wallet.receive(None).await;
        if wallet.requests().await.unwrap().len() == 1 {
            request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        }
    }
    let kept = wallet
        .app()
        .protocol_get("paykit", b"fb")
        .await
        .unwrap()
        .is_some();
    let opened = wallet.requests().await.unwrap().len();
    let notes = wallet
        .app()
        .protocol_scan("paykit", b"fo/")
        .await
        .unwrap()
        .len()
        + wallet
            .app()
            .protocol_scan("paykit", b"fh/")
            .await
            .unwrap()
            .len();
    assert!(
        kept && opened == 1 && notes == 0,
        "kept {kept}, opened {opened}, notes {notes}"
    );
}

/// A write of the floor by `phone` built on the write it holds, whose value doesn't open:
/// sealed under a key no app holds.
async fn floor_write_that_does_not_open(w: &World, phone: &mut Paykit, floor: u64) {
    let target = floor_record(w);
    let value = paykit_lib::records::BlockFloorRecord::new(floor)
        .to_json()
        .unwrap();
    let (_, kind) = phone
        .app_mut()
        .record_op(&target, Some(&value), Vec::new())
        .await
        .unwrap();
    let pubky_dispatch_core::ops::OpKind::RecordPut(mut put) = kind else {
        panic!("a record write");
    };
    put.value_sealed = pubky_dispatch_core::sealed::SealedValue::seal(
        &[3; 32],
        &w.alice_id(),
        phone.app().data_epoch(),
        &target.collection.policy.read_scope,
        &put.key,
        &value,
    )
    .unwrap();
    w.alice
        .dispatch()
        .app_op(
            &w.alice.identity().app_keys("phone"),
            pubky_dispatch_core::ops::OpKind::RecordPut(put),
        )
        .unwrap();
}

#[tokio::test]
async fn test_blocked_return_floor_that_does_not_open_after_a_lower_one_holds_a_request() {
    // Paykit wire 5.6, Rewriting the floor: a lower floor refused is ignored, but a write
    // over it whose value doesn't open, read in the same receive, needs rewriting, so a
    // request read after both counts as dated before the floor and is paid only by hand. So
    // does a write that doesn't open with no lower one before it. A request signed ahead of
    // the clock, beyond what the rewrite gives, is held all the same, and so is one read
    // with the write that doesn't open in a later receive than the lower one.
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let mut failures = Vec::new();
    for (lower_first, lower_read_first) in [(true, false), (true, true), (false, false)] {
        for ahead in [0, 2 * tolerance + 1_000] {
            let shop_clock = Arc::new(pubky_dispatch_client::clock::TestClock::new(
                pubky_dispatch_client::testing::START_MS,
            ));
            let w = World::on_clocks(
                Arc::new(pubky_dispatch_client::clock::TestClock::new(
                    pubky_dispatch_client::testing::START_MS,
                )),
                Arc::clone(&shop_clock),
            );
            let mut wallet = contacts_wallet(&w, store()).await;
            let mut shop = w.shop().await;
            request_from(&mut shop, w.alice_id(), draft("0", w.clock.now_ms())).await;
            let high = w.clock.now_ms() + 10 * MINUTE_MS;
            let mut phone = payer_app(&w, "phone").await;
            phone
                .app_mut()
                .put_record(
                    &floor_record(&w),
                    &paykit_lib::records::BlockFloorRecord::new(high)
                        .to_json()
                        .unwrap(),
                    Vec::new(),
                )
                .await
                .unwrap();
            wallet.receive(None).await.unwrap();
            w.clock
                .advance_ms(high - w.clock.now_ms() + tolerance + 1_000);
            if lower_first {
                phone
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
                if lower_read_first {
                    wallet.receive(None).await.unwrap();
                }
            }
            floor_write_that_does_not_open(&w, &mut phone, high + MINUTE_MS).await;
            // The shop signs the request `ahead` of the wallet's clock.
            shop_clock.set_ms(w.clock.now_ms() + ahead);
            let later = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
            wallet.receive(None).await.unwrap();
            let manual_only = request_view(&wallet, &later).await.manual_only;
            let paid = wallet
                .pay_request_automatically(&later, paykit_sdk::PayOptions::default())
                .await
                .outcome;
            if !manual_only || matches!(paid, Ok(paykit_sdk::PayOutcome::Paid { .. })) {
                failures.push(format!(
                    "lower first {lower_first}, read first {lower_read_first}, ahead {ahead}: \
                     manual_only {manual_only}, {paid:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The target of the payer's record of `request`.
fn request_record_target(
    request: &paykit_sdk::RequestRef,
) -> pubky_dispatch_client::app::RecordTarget {
    let collection = paykit_lib::collections::Collection::PayerActivity;
    pubky_dispatch_client::app::RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::request_record(&request.payee, &request.request_hash),
    )
}

/// The number of requests an own write of the floor settled as dated before it, still
/// waiting for the check that marks them (`fh/`).
async fn settled_notes(app: &Paykit) -> usize {
    app.app()
        .protocol_scan("paykit", b"fh/")
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn test_blocked_return_settled_check_waits_for_a_record_that_does_not_read() {
    // Paykit wire 5.6, Rewriting the floor: a request an own write of the floor settled as
    // dated before it (`fh/`) waits for the check that marks it. Its record at the service
    // then holds a value that doesn't read, so no check can be made: the note stays, and once
    // the record reads again the next check marks it `manual_only`: an automatic payment of it
    // only waits, and no pay call is made.
    let w = World::new();
    let (mut wallet, _shop, request) = received_request(&w, "1").await;
    let target = request_record_target(&request);
    let key = wallet.app().record_key(&target).unwrap();
    let readable = wallet
        .app()
        .shared_record(&key)
        .await
        .unwrap()
        .and_then(|record| record.content.value().map(<[u8]>::to_vec))
        .unwrap();
    assert!(!shared_manual_only(&wallet, &request).await);
    wallet
        .app_mut()
        .put_record(&target, br#"{"v":1}"#, Vec::new())
        .await
        .unwrap();
    crate::common::put_floor_note(&mut wallet, "fh/", &request).await;
    wallet.receive(None).await.unwrap();
    let waiting = settled_notes(&wallet).await;
    wallet
        .app_mut()
        .put_record(&target, &readable, Vec::new())
        .await
        .unwrap();
    wallet.receive(None).await.unwrap();
    let marked = shared_manual_only(&wallet, &request).await;
    let left = settled_notes(&wallet).await;
    let paid = wallet
        .pay_request_automatically(&request, paykit_sdk::PayOptions::default())
        .await
        .outcome;
    let pay_calls = w.rail.all_pay_calls().len();
    assert!(
        waiting == 1
            && marked
            && left == 0
            && matches!(paid, Ok(paykit_sdk::PayOutcome::Pending { .. }))
            && pay_calls == 0,
        "waiting {waiting}, marked {marked}, left {left}, {paid:?}, {pay_calls} pay calls"
    );
}

#[tokio::test]
async fn test_blocked_return_settled_check_waits_while_the_app_lacks_pay() {
    // Paykit wire 5.6, Rewriting the floor: the check that marks a settled request
    // (`fh/`) is the payer's, and writes the payer's record. Renewed to `paykit_contacts`,
    // the app makes no check: every receive goes on, and the note waits. Renewed with
    // `paykit_pay` again, the next check marks the request `manual_only`.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let me = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    assert!(!shared_manual_only(&wallet, &request).await);
    let first = wallet.app().cert().clone();
    let reduced =
        crate::certificate::renew(&w, me, &AppScopes::new().contacts().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    crate::certificate::list(&w, me, &first, &reduced);
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), reduced.hash());
    crate::common::put_floor_note(&mut wallet, "fh/", &request).await;
    let narrowed = [
        wallet.receive(None).await.map(|_| ()),
        wallet.receive(None).await.map(|_| ()),
    ];
    let waiting = settled_notes(&wallet).await;
    let again = crate::certificate::renew(&w, me, &AppScopes::new().pay().build().unwrap(), 2_000);
    let _ = wallet.receive(None).await;
    crate::certificate::list(&w, me, &reduced, &again);
    crate::common::finish_listing(&mut wallet).await;
    assert_eq!(wallet.app().cert().hash(), again.hash());
    wallet.receive(None).await.unwrap();
    let marked = shared_manual_only(&wallet, &request).await;
    let left = settled_notes(&wallet).await;
    assert!(
        narrowed.iter().all(Result::is_ok) && waiting == 1 && marked && left == 0,
        "{narrowed:?}, waiting {waiting}, marked {marked}, left {left}"
    );
}
