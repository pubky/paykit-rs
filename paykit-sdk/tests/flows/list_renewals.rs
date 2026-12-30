//! A publishing app keeps its counterparties' lists fresh by itself, without putting back
//! what another copy of the app replaced or withdrew, and without one list keeping another
//! from its turn (Paykit spec 8.4, 8.4.1; Paykit wire 4.13, Renewal).

use crate::common::{
    draft, endpoint, inject_raw_value, receive_and_send, request_from, share_keys, store,
    FailingRecordReads, World, BOB_ORIGIN, HOUR_MS,
};
use crate::crash::{every_commit, load};
use crate::list_delivery::share;
use crate::list_reads::ReadStore;
use crate::publishing::{
    ask_shop, contacts_shop, give_up_withdrawal, lists_signed_to, offered, pays, proof_naming,
    published, request_list, reusable, send_list_request, target, two_recipients, unknown_list,
    version, HALF_LIFETIME_MS, RENEWALS_PER_RECEIVE,
};
use paykit_lib::bodies::{ListEndpoint, PRIVATE_LIST_MAX_AGE_MS};
use paykit_lib::records::ListPublicationRecord;
use paykit_lib::ListVersion;
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitBackup, PaykitConfig, PaykitError,
    WaitingCalls,
};
use pubky_dispatch_client::app::{AppError, AppEvent, RecordApplication};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::{StoreError, TransportError};
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::{Fault, Router, ScriptedDispatch};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::json::MAX_INT;
use pubky_dispatch_core::ops::{Condition, OpKind};
use pubky_dispatch_core::records::Inbox;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// Bob's account moved from `service` to its next service, in `generation`.
pub(crate) fn moved(
    w: &World,
    service: &ScriptedDispatch,
    generation: u64,
) -> Arc<ScriptedDispatch> {
    let next = service.change_key_into([70 + generation as u8; 32]);
    w.router.add_dispatch(BOB_ORIGIN, &next);
    let doc = w
        .bob
        .sign_next(|body| {
            body.generation = generation;
            body.inbox = Inbox::new(BOB_ORIGIN, next.service_key());
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    next
}

pub(crate) async fn follow(shop: &mut Paykit) {
    shop.app_mut().refresh_identity().await.unwrap();
    shop.app_mut().follow_provider().await.unwrap();
}

/// The shop's own app writes the counter of `to` in the first generation with another message
/// at its version, or with a value that doesn't read.
pub(crate) async fn break_counter(w: &World, shop: &mut Paykit, to: &[u8; 32], conflicting: bool) {
    let at = target(shop, to, 1);
    let mut value = serde_json::json!({});
    if conflicting {
        let held = shop.app_mut().read_record(&at).await.unwrap().unwrap();
        value = serde_json::from_slice(held.content.value().unwrap()).unwrap();
        value["msg_id"] = "123e4567-e89b-42d3-a456-426614174000".into();
    }
    let value = serde_json::to_vec(&value).unwrap();
    inject_raw_value(&w.bob, "shop", shop, &at, &value).await;
}

/// The payload `buyer` pays now without a request, from the list it holds, if it can pay.
async fn paid(w: &World, buyer: &mut Paykit) -> Option<String> {
    if !pays(w, buyer).await {
        return None;
    }
    let selections = w.rail.selections();
    let (candidates, _) = selections.last().unwrap();
    Some(candidates[0].payload.as_str().to_owned())
}

#[derive(Clone, Copy, Debug)]
enum Asked {
    /// The renewal falls due.
    Renewal,
    /// The payer names the list the shop published as used.
    Request,
    /// The payer names no list.
    Unnamed,
}

impl Asked {
    /// The version a request names.
    fn held(self) -> Option<ListVersion> {
        matches!(self, Self::Request).then(|| version(1))
    }
}

#[derive(Clone, Copy, Debug)]
enum Ended {
    /// The other copy withdraws the list. The account doesn't move.
    Withdrawn,
    /// The other copy replaces the list. The account doesn't move.
    Replaced,
    /// The account moves, then the other copy withdraws the list.
    WithdrawnAfterAMove,
    /// The other copy withdraws the list, then the account moves.
    WithdrawnThenMoved,
    /// The other copy replaces the list, then the account moves.
    ReplacedThenMoved,
    /// The account moves, the other copy withdraws the list, then the account moves again.
    WithdrawnBetweenMoves,
}

/// A shop shares a list, and another copy of the app ends it, before the shop's own version
/// would go again. With `read`, the shop receives in between. With `deleted`, the other copy
/// also deletes the counter of the first generation, as it may after the move, so nothing
/// shows the shop that its list is the newest one there.
async fn ended_by_another_copy(ended: Ended, asked: Asked, read: bool, deleted: bool) {
    let case = format!("{ended:?}, {asked:?}, read {read}, deleted {deleted}");
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1old"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    let backup = shop.backup().await.unwrap();
    let mut service = Arc::clone(w.bob.dispatch());
    let mut generation = 1;
    if matches!(
        ended,
        Ended::WithdrawnAfterAMove | Ended::WithdrawnBetweenMoves
    ) {
        generation = 2;
        service = moved(&w, &service, generation);
        follow(&mut shop).await;
    }
    let mut other = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    // A restored copy owes the payer a withdrawal; its host may then set a list.
    receive_and_send(&mut other).await;
    share_keys(&mut shop, &other).await;
    let mut left = None;
    if matches!(ended, Ended::Replaced | Ended::ReplacedThenMoved) {
        other
            .publish_list_to(payer, offered("lno1new"))
            .await
            .unwrap();
        left = Some("lno1new".to_owned());
    }
    assert!(!lists_signed_to(&other, &payer).await.is_empty());
    if read {
        receive_and_send(&mut shop).await;
    }
    if matches!(
        ended,
        Ended::WithdrawnThenMoved | Ended::ReplacedThenMoved | Ended::WithdrawnBetweenMoves
    ) {
        moved(&w, &service, generation + 1);
        follow(&mut shop).await;
    }
    if deleted {
        follow(&mut other).await;
        let first = target(&other, &payer, 1);
        other
            .app_mut()
            .delete_record(&first, Vec::new())
            .await
            .unwrap();
    }
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    if !matches!(asked, Asked::Renewal) {
        let publisher = shop.app_id();
        request_list(&mut buyer, &mut shop, publisher, asked.held()).await;
    }
    for _ in 0..3 {
        receive_and_send(&mut shop).await;
        assert_eq!(
            lists_signed_to(&shop, &payer).await,
            [(version(1), vec!["lno1old".to_owned()])],
            "{case}"
        );
    }
    buyer.receive(None).await.unwrap();
    assert_eq!(paid(&w, &mut buyer).await, left, "{case}");
    // Nor once every bound on its answers has passed: a version named is remembered longest.
    w.clock.advance_ms(2 * PRIVATE_LIST_MAX_AGE_MS);
    receive_and_send(&mut shop).await;
    let signed = lists_signed_to(&shop, &payer).await;
    assert!(signed.iter().all(|(v, ..)| *v == version(1)), "{case}");
}

async fn stays_ended(ended: Ended, asked: Asked) {
    for (read, deleted) in [(true, false), (false, false), (true, true), (false, true)] {
        // The counter of the account's current generation can't be deleted.
        if deleted && matches!(ended, Ended::Withdrawn | Ended::Replaced) {
            continue;
        }
        ended_by_another_copy(ended, asked, read, deleted).await;
    }
}

#[tokio::test]
async fn test_list_answer_never_puts_back_a_list_another_copy_withdrew() {
    stays_ended(Ended::Withdrawn, Asked::Request).await;
}

#[tokio::test]
async fn test_list_answer_naming_no_version_never_puts_back_a_list_another_copy_withdrew() {
    stays_ended(Ended::Withdrawn, Asked::Unnamed).await;
}

#[tokio::test]
async fn test_list_answer_never_puts_back_a_list_another_copy_replaced() {
    stays_ended(Ended::Replaced, Asked::Request).await;
}

#[tokio::test]
async fn test_list_answer_naming_no_version_never_puts_back_a_list_another_copy_replaced() {
    stays_ended(Ended::Replaced, Asked::Unnamed).await;
}

/// How often a receive of `shop` reads the counter `key` at its service.
async fn counter_reads(w: &World, shop: &mut Paykit, key: &[u8; 32]) -> usize {
    let name = pubky_dispatch_core::enc::b64(key);
    let before = w.router.log().len();
    shop.receive(None).await.unwrap();
    w.router.log()[before..]
        .iter()
        .filter(|line| line.starts_with("GET ") && line.contains(&name))
        .count()
}

/// Another copy of `shop`, restored from `backup`, replaces the payer's list.
async fn replaced_by_another_copy(
    w: &World,
    shop: &mut Paykit,
    backup: &PaykitBackup,
    payer: [u8; 32],
) -> Paykit {
    let mut other = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    receive_and_send(&mut other).await;
    share_keys(shop, &other).await;
    other
        .publish_list_to(payer, offered("lno1new"))
        .await
        .unwrap();
    other
}

/// A request both copies receive is answered once, by the one whose version is the newest.
#[tokio::test]
async fn test_list_request_is_answered_only_by_the_copy_that_published_last() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1old"))
        .await
        .unwrap();
    let backup = shop.backup().await.unwrap();
    let mut other = replaced_by_another_copy(&w, &mut shop, &backup, payer).await;
    ask_shop(&w, &shop, None);
    // Both read it before either moves the cursor they share.
    shop.receive(None).await.unwrap();
    receive_and_send(&mut other).await;
    receive_and_send(&mut shop).await;
    assert_eq!(
        lists_signed_to(&shop, &payer).await,
        [(version(1), vec!["lno1old".to_owned()])]
    );
    assert_eq!(
        lists_signed_to(&other, &payer).await.pop().unwrap(),
        (version(4), vec!["lno1new".to_owned()])
    );
    buyer.receive(None).await.unwrap();
    assert_eq!(paid(&w, &mut buyer).await.as_deref(), Some("lno1new"));
}

/// A request held, as the shop's newest list went on the counterparty's word already, is left
/// to the copy that published since: the shop reads the counter once, when it would answer,
/// and nothing after that.
#[tokio::test]
async fn test_list_request_held_is_left_to_the_copy_that_published_since() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1old"))
        .await
        .unwrap();
    let backup = shop.backup().await.unwrap();
    for named in [version(1), version(2)] {
        ask_shop(&w, &shop, Some(named));
        receive_and_send(&mut shop).await;
    }
    let signed = published(&shop, &buyer).await;
    assert_eq!(signed.last().unwrap().version, version(2));
    replaced_by_another_copy(&w, &mut shop, &backup, payer).await;
    buyer.receive(None).await.unwrap();
    assert_eq!(paid(&w, &mut buyer).await.as_deref(), Some("lno1new"));
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    receive_and_send(&mut shop).await;
    // The shop would answer once its newest list expired.
    for (later, reads) in [
        (HOUR_MS, 0),
        (HALF_LIFETIME_MS, 0),
        (HALF_LIFETIME_MS, 1),
        (HOUR_MS, 0),
    ] {
        w.clock.advance_ms(later);
        assert_eq!(counter_reads(&w, &mut shop, &key).await, reads, "{later}");
        assert_eq!(published(&shop, &buyer).await, signed);
    }
    // The host's own change still goes, over the other copy's version.
    shop.publish_list_to(payer, offered("lno1changed"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert_eq!(paid(&w, &mut buyer).await.as_deref(), Some("lno1changed"));
}

/// A request that the shop's newest list would answer sent again is left to the copy that
/// published since, too.
#[tokio::test]
async fn test_list_repeat_is_left_to_the_copy_that_published_since() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    for offer in ["lno1first", "lno1second"] {
        shop.publish_list_to(payer, offered(offer)).await.unwrap();
    }
    let signed = published(&shop, &buyer).await;
    let backup = shop.backup().await.unwrap();
    replaced_by_another_copy(&w, &mut shop, &backup, payer).await;
    shop.receive(None).await.unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    ask_shop(&w, &shop, Some(version(1)));
    for reads in [1, 0] {
        w.clock.advance_ms(2 * HOUR_MS);
        assert_eq!(counter_reads(&w, &mut shop, &key).await, reads);
        assert_eq!(published(&shop, &buyer).await, signed);
    }
}

/// An answer the service applied, but whose result was lost, is the shop's own version: the
/// next request gets it sent again.
#[tokio::test]
async fn test_list_answer_whose_result_was_lost_still_counts_as_the_shops_own() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1offer"))
        .await
        .unwrap();
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    ask_shop(&w, &shop, None);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &key), 2, "applied");
    assert_eq!(
        lists_signed_to(&shop, &payer).await.len(),
        1,
        "not yet told"
    );
    ask_shop(&w, &shop, None);
    for _ in 0..3 {
        receive_and_send(&mut shop).await;
        w.clock.advance_ms(1_000);
    }
    let offer = |counter| (version(counter), vec!["lno1offer".to_owned()]);
    assert_eq!(lists_signed_to(&shop, &payer).await, [offer(1), offer(2)]);
    assert_eq!(published(&shop, &buyer).await[1].repeats, 1);
    buyer.receive(None).await.unwrap();
    assert_eq!(paid(&w, &mut buyer).await.as_deref(), Some("lno1offer"));
}

#[tokio::test]
async fn test_list_renewal_never_puts_back_a_list_another_copy_withdrew_after_a_move() {
    stays_ended(Ended::WithdrawnAfterAMove, Asked::Renewal).await;
}

#[tokio::test]
async fn test_list_renewal_never_puts_back_a_list_another_copy_withdrew_before_a_move() {
    stays_ended(Ended::WithdrawnThenMoved, Asked::Renewal).await;
}

#[tokio::test]
async fn test_list_renewal_never_puts_back_a_list_another_copy_replaced_before_a_move() {
    stays_ended(Ended::ReplacedThenMoved, Asked::Renewal).await;
}

#[tokio::test]
async fn test_list_renewal_never_puts_back_a_list_another_copy_withdrew_between_moves() {
    stays_ended(Ended::WithdrawnBetweenMoves, Asked::Renewal).await;
}

#[tokio::test]
async fn test_list_answer_never_puts_back_a_list_another_copy_withdrew_after_a_move() {
    stays_ended(Ended::WithdrawnAfterAMove, Asked::Request).await;
}

#[tokio::test]
async fn test_list_answer_never_puts_back_a_list_another_copy_withdrew_before_a_move() {
    stays_ended(Ended::WithdrawnThenMoved, Asked::Request).await;
}

#[tokio::test]
async fn test_list_answer_never_puts_back_a_list_another_copy_replaced_before_a_move() {
    stays_ended(Ended::ReplacedThenMoved, Asked::Request).await;
}

#[tokio::test]
async fn test_list_answer_never_puts_back_a_list_another_copy_withdrew_between_moves() {
    stays_ended(Ended::WithdrawnBetweenMoves, Asked::Request).await;
}

/// The only copy of the app goes on with its list after `moves`, in the new generation, and
/// its batch applies only while the version it repeats is still the record's current one.
async fn continued_after(moves: u64, asked: Asked) {
    let case = format!("{moves} moves, {asked:?}");
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1offer"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    let mut service = Arc::clone(w.bob.dispatch());
    for generation in 2..=1 + moves {
        service = moved(&w, &service, generation);
        follow(&mut shop).await;
    }
    let first = target(&shop, &payer, 1);
    let RecordApplication {
        record,
        application,
        ..
    } = shop
        .app_mut()
        .read_record_application(&first)
        .await
        .unwrap()
        .unwrap();
    let required = Condition::RecordCurrent {
        key: record.key,
        revision: application,
        deleted: false,
    };
    match asked {
        Asked::Renewal => w.clock.advance_ms(HALF_LIFETIME_MS + 1),
        Asked::Request | Asked::Unnamed => {
            let publisher = shop.app_id();
            request_list(&mut buyer, &mut shop, publisher, asked.held()).await;
        }
    }
    // After several moves the first receive can still owe the listing that shows every
    // generation between.
    for _ in 0..3 {
        receive_and_send(&mut shop).await;
    }
    let newest = ListVersion::new(1 + moves, 1).unwrap();
    assert_eq!(
        lists_signed_to(&shop, &payer).await,
        [
            (version(1), vec!["lno1offer".to_owned()]),
            (newest, vec!["lno1offer".to_owned()]),
        ],
        "{case}"
    );
    let key = shop
        .app()
        .record_key(&target(&shop, &payer, 1 + moves))
        .unwrap();
    assert!(
        service.applied().iter().any(|op| {
            matches!(&op.body().kind, OpKind::RecordPut(put) if put.key == key)
                && op.body().conditions.contains(&required)
        }),
        "{case}"
    );
    buyer.receive(None).await.unwrap();
    assert_eq!(
        paid(&w, &mut buyer).await.as_deref(),
        Some("lno1offer"),
        "{case}"
    );
}

/// The list repeated after a move went, then its withdrawal never reached the payer. The
/// withdrawal is due again only while a list the payer may hold can still be paid, the one of
/// the earlier generation included (Paykit spec 8.4, "Withdrawing a list").
async fn withdrawn_after_a_move(asked: Asked, expired: bool) {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1offer"))
        .await
        .unwrap();
    let service = moved(&w, w.bob.dispatch(), 2);
    follow(&mut shop).await;
    match asked {
        Asked::Renewal => w.clock.advance_ms(HALF_LIFETIME_MS + 1),
        Asked::Request | Asked::Unnamed => {
            let publisher = shop.app_id();
            request_list(&mut buyer, &mut shop, publisher, asked.held()).await;
        }
    }
    receive_and_send(&mut shop).await;
    assert_eq!(give_up_withdrawal(&mut shop, payer).await.counter, 2);
    w.clock.advance_ms(if expired {
        PRIVATE_LIST_MAX_AGE_MS + HOUR_MS
    } else {
        HOUR_MS
    });
    receive_and_send(&mut shop).await;
    let key = shop.app().record_key(&target(&shop, &payer, 2)).unwrap();
    let writes = service
        .applied()
        .iter()
        .filter(|op| matches!(&op.body().kind, OpKind::RecordPut(put) if put.key == key))
        .count();
    assert_eq!(writes, if expired { 2 } else { 3 }, "{asked:?}");
}

#[tokio::test]
async fn test_list_withdrawal_after_a_move_is_retried_only_while_a_list_can_be_paid() {
    for asked in [Asked::Renewal, Asked::Request] {
        for expired in [false, true] {
            withdrawn_after_a_move(asked, expired).await;
        }
    }
}

#[tokio::test]
async fn test_list_goes_on_in_the_new_generation_after_the_account_moves() {
    for moves in [1, 2] {
        for asked in [Asked::Renewal, Asked::Request] {
            continued_after(moves, asked).await;
        }
    }
}

/// A shop that shares a list with alice and one with carol, and moved since. Alice's counter
/// of the first generation doesn't verify any more ([`break_counter`]).
async fn moved_beside_a_broken_counter(w: &World, conflicting: bool) -> (Paykit, [Paykit; 2]) {
    let (mut shop, alice, carol) = two_recipients(w, store()).await;
    break_counter(w, &mut shop, &w.alice_id(), conflicting).await;
    moved(w, w.bob.dispatch(), 2);
    follow(&mut shop).await;
    (shop, [alice, carol])
}

/// Another copy of the shop may have withdrawn alice's list where its counter doesn't verify,
/// so neither a renewal nor an answer goes to her. Carol's list goes in the same receive.
#[tokio::test]
async fn test_list_repeat_after_a_move_waits_beside_an_earlier_counter_that_does_not_verify() {
    for conflicting in [true, false] {
        for asked in [Asked::Renewal, Asked::Request] {
            let w = World::new();
            let (mut shop, wallets) = moved_beside_a_broken_counter(&w, conflicting).await;
            if matches!(asked, Asked::Renewal) {
                w.clock.advance_ms(HALF_LIFETIME_MS + 1);
            } else {
                for mut wallet in wallets {
                    send_list_request(&mut wallet, &shop, shop.app_id(), asked.held()).await;
                }
            }
            let case = format!("{asked:?}, conflicting {conflicting}");
            let of = |payload: &str| vec![payload.to_owned()];
            let next = ListVersion::new(2, 1).unwrap();
            for _ in 0..3 {
                receive_and_send(&mut shop).await;
                let to_alice = lists_signed_to(&shop, &w.alice_id()).await;
                assert_eq!(to_alice, [(version(1), of("lno1alice"))], "{case}");
                let to_carol = lists_signed_to(&shop, &w.carol_id()).await;
                let both = [(version(1), of("lno1carol")), (next, of("lno1carol"))];
                assert_eq!(to_carol, both, "{case}");
            }
        }
    }
}

/// A list the host sets goes past that counter, and is renewed by the counter of the new
/// generation.
#[tokio::test]
async fn test_list_set_after_a_move_goes_past_an_earlier_counter_that_does_not_verify() {
    for conflicting in [true, false] {
        let w = World::new();
        let (mut shop, _wallets) = moved_beside_a_broken_counter(&w, conflicting).await;
        shop.publish_list_to(w.alice_id(), offered("lno1new"))
            .await
            .unwrap();
        w.clock.advance_ms(HALF_LIFETIME_MS + 1);
        receive_and_send(&mut shop).await;
        let signed = lists_signed_to(&shop, &w.alice_id()).await;
        let new = |counter| {
            let version = ListVersion::new(2, counter).unwrap();
            (version, vec!["lno1new".to_owned()])
        };
        let first = (version(1), vec!["lno1alice".to_owned()]);
        assert_eq!(signed, [first, new(1), new(2)], "conflicting {conflicting}");
    }
}

/// A transport that can't reach the records whose keys it is given.
struct UnreachableRecords {
    inner: Arc<Router>,
    keys: Mutex<Vec<String>>,
}

impl UnreachableRecords {
    fn set(&self, keys: &[[u8; 32]]) {
        *self.keys.lock().unwrap() = keys
            .iter()
            .map(|key| pubky_dispatch_core::enc::b64(key))
            .collect();
    }
}

impl Transport for UnreachableRecords {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let hidden = request.method == "GET"
            && self
                .keys
                .lock()
                .unwrap()
                .iter()
                .any(|key| request.path_and_query.contains(key.as_str()));
        if hidden {
            return Box::pin(async { Err(TransportError::Connect("unreachable".into())) });
        }
        self.inner.send(request)
    }
}

/// A contact of its own for the shop, `n`th of its name: its identity and its wallet's
/// admission of the shop.
pub(crate) async fn contact(w: &World, shop: &mut Paykit, name: &str) -> [u8; 32] {
    let signer = w.signer(name, &format!("https://{name}.example"));
    let to = signer.identity().public();
    let scopes = AppScopes::new().pay().build().unwrap();
    let mut wallet = w.join(&signer, "wallet", scopes).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&to).await.unwrap();
    to
}

/// Share a list with a new contact, a moment after the last one, and return its record key
/// in `generation`.
async fn shared_with_new_contact(
    w: &World,
    shop: &mut Paykit,
    name: &str,
    generation: u64,
) -> [u8; 32] {
    let to = contact(w, shop, name).await;
    w.clock.advance_ms(1);
    shop.publish_list_to(to, offered(&format!("lno1{name}")))
        .await
        .unwrap();
    shop.app()
        .record_key(&target(shop, &to, generation))
        .unwrap()
}

#[tokio::test]
async fn test_list_renewals_that_fail_keep_no_other_list_from_its_turn() {
    let w = World::new();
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
    // More lists than one receive renews, all expiring before the last one.
    let mut failing = Vec::new();
    for n in 0..=RENEWALS_PER_RECEIVE {
        let name = format!("failing{n}");
        failing.push(shared_with_new_contact(&w, &mut shop, &name, 1).await);
    }
    let healthy = shared_with_new_contact(&w, &mut shop, "healthy", 1).await;
    let app_id = shop.app_id();
    drop(shop);
    let records = Arc::new(UnreachableRecords {
        inner: Arc::clone(&w.router),
        keys: Mutex::default(),
    });
    let mut shop = w
        .load_with_transport(&w.bob, storage, app_id, records.clone())
        .await;
    records.set(&failing);
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    // The first receive spends its renewals on the lists that expire first. The next one
    // tries the others before them.
    for renewed in [false, true, true] {
        shop.receive(None).await.unwrap();
        assert_eq!(
            w.record_writes(&w.bob, &healthy),
            1 + usize::from(renewed),
            "the healthy list is renewed at the second receive"
        );
    }
    // Each of the failing ones still gets its own turn.
    records.set(&[]);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    for key in &failing {
        assert_eq!(w.record_writes(&w.bob, key), 2);
    }
}

/// Read while a call waits all the time. Returns whether the report says `more`.
pub(crate) async fn receive_while_called(app: &mut Paykit) -> bool {
    let calls = WaitingCalls::default();
    let _call = calls.add();
    let read = Box::pin(app.receive_until_called(&calls)).await.unwrap();
    assert!(!read.report.stopped);
    assert_eq!(app.reads_on(), read.report.more);
    read.report.more
}

/// A shop on `device` that hasn't noted yet that its lists reached `count` contacts, with the
/// record key of each list.
async fn lists_just_arrived(
    w: &World,
    device: Arc<dyn StateStore>,
    count: usize,
) -> (Paykit, Vec<[u8; 32]>) {
    let mut shop = contacts_shop(w, device).await;
    let mut lists = Vec::new();
    for n in 0..count {
        let to = contact(w, &mut shop, &format!("contact{n}")).await;
        lists.push(shop.app().record_key(&target(&shop, &to, 1)).unwrap());
        let list = share(to, &format!("lno1contact{n}"));
        shop.queue_list(list).await.unwrap();
    }
    shop.receive(None).await.unwrap();
    shop.flush().await.unwrap();
    (shop, lists)
}

/// How many lists the shop on `device` looked for among the messages it sent, since the last
/// call.
fn looked_for(device: &ReadStore) -> usize {
    let reads = device.take();
    let sent = reads.iter().filter(|key| key.starts_with("sent/"));
    sent.collect::<BTreeSet<_>>().len()
}

/// The lists that arrived since are noted eight in one commit.
#[tokio::test]
async fn test_list_arrivals_are_noted_eight_in_one_commit() {
    let mut commits = Vec::new();
    for count in [1, 8, 9] {
        let w = World::new();
        let reads = Arc::new(ReadStore::default());
        let device = Arc::new(FaultStore::new(reads.clone(), StoreFault::None));
        let (mut shop, _) = lists_just_arrived(&w, device.clone(), count).await;
        let before = device.commits();
        looked_for(&reads);
        shop.receive(None).await.unwrap();
        commits.push(device.commits() - before);
        assert_eq!(looked_for(&reads), count);
        shop.receive(None).await.unwrap();
        assert_eq!(looked_for(&reads), 0, "all {count} are noted");
    }
    assert_eq!(commits[1..], [commits[0], commits[0] + 1]);
}

/// Have nine lists arrive and the shop's store stop at `fault` in the receive that notes them in
/// two commits, then receive again on what was committed. Returns whether the fault was hit.
async fn stop_while_arrivals_are_noted(fault: StoreFault) -> bool {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let (shop, lists) = lists_just_arrived(&w, reads.clone(), 9).await;
    let id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(reads.clone(), fault));
    let mut stopping = load(&w, &w.bob, faulty.clone(), id).await;
    let _ = stopping.receive(None).await;
    let hit = faulty.stopped();
    drop(stopping);

    let mut shop = load(&w, &w.bob, reads.clone(), id).await;
    shop.receive(None).await.unwrap();
    looked_for(&reads);
    shop.receive(None).await.unwrap();
    assert_eq!(looked_for(&reads), 0, "all are noted");
    for list in &lists {
        assert_eq!(w.record_writes(&w.bob, list), 1);
    }
    hit
}

/// The app stops before or after each commit of the receive that notes the lists that arrived: the
/// next receive looks for them again, and none is signed anew.
#[tokio::test]
async fn test_list_arrivals_are_noted_after_a_crash_at_every_commit() {
    let points = every_commit(stop_while_arrivals_are_noted).await;
    assert!(points > 1, "what arrived: {points}");
}

/// A call that waits all the time goes after one list was looked for, and the next receive looks for
/// the next one, so each is noted in its turn.
#[tokio::test]
async fn test_list_arrivals_let_a_waiting_call_go_after_one() {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let (mut shop, lists) = lists_just_arrived(&w, reads.clone(), 4).await;
    looked_for(&reads);
    for left in (0..lists.len()).rev() {
        assert_eq!(receive_while_called(&mut shop).await, left > 0);
        assert_eq!(looked_for(&reads), 1, "{left} left");
    }
    shop.receive(None).await.unwrap();
    assert_eq!(looked_for(&reads), 0, "all are noted");
}

/// Lists still on their way to contacts that can't be reached keep no renewal from its turn while
/// calls wait all the time.
#[tokio::test]
async fn test_list_arrivals_looked_for_keep_no_renewal_from_its_turn() {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let (mut shop, lists) = lists_just_arrived(&w, reads.clone(), 1).await;
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS - HOUR_MS);
    for name in ["away0", "away1", "away2"] {
        let away = contact(&w, &mut shop, name).await;
        w.router.remove(&format!("https://{name}.example"));
        let list = share(away, &format!("lno1{name}"));
        shop.queue_list(list).await.unwrap();
    }
    shop.flush().await.unwrap();
    assert!(!shop.receive(None).await.unwrap().report.more);
    w.clock.advance_ms(2 * HOUR_MS);
    reads.take();
    assert!(receive_while_called(&mut shop).await);
    assert_eq!(w.record_writes(&w.bob, &lists[0]), 2);
    // Each of the others is looked for in its turn, once the feed is read to its end again.
    for _ in 0..4 {
        receive_while_called(&mut shop).await;
    }
    assert!(looked_for(&reads) >= 3);
}

#[tokio::test]
async fn test_list_renewals_let_a_waiting_call_go_after_one_counterparty() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut lists = Vec::new();
    for n in 0..4 {
        lists.push(shared_with_new_contact(&w, &mut shop, &format!("contact{n}"), 1).await);
    }
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    let renewed = || -> Vec<bool> {
        lists
            .iter()
            .map(|key| w.record_writes(&w.bob, key) == 2)
            .collect()
    };
    assert!(receive_while_called(&mut shop).await);
    assert_eq!(renewed(), [true, false, false, false]);
    assert!(receive_while_called(&mut shop).await);
    assert_eq!(renewed(), [true, true, false, false]);
    // With no call waiting the next read brings all that is left, and none goes twice.
    for _ in 0..2 {
        let read = shop.receive(None).await.unwrap();
        assert!(!read.report.more);
        assert_eq!(renewed(), [true; 4]);
    }
}

#[tokio::test]
async fn test_list_renewals_go_while_calls_keep_a_read_from_the_feeds_end() {
    // One list arrived. The other is still on its way: its counterparty's server is away.
    let w = World::new();
    let _buyer = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let arrived = shared_with_new_contact(&w, &mut shop, "arrived", 1).await;
    let away = contact(&w, &mut shop, "away").await;
    w.router.remove("https://away.example");
    shop.publish_list_to(away, offered("lno1away"))
        .await
        .unwrap();
    let away = shop.app().record_key(&target(&shop, &away, 1)).unwrap();
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    for _ in 0..3 {
        ask_shop(&w, &shop, None);
    }
    let renewed = || [&arrived, &away].map(|key| w.record_writes(&w.bob, key) == 2);
    // One renewal goes at each read before the call that waits.
    for count in 1..=2 {
        assert!(receive_while_called(&mut shop).await);
        let gone = renewed().into_iter().filter(|gone| *gone).count();
        assert_eq!(gone, count);
    }
    // Neither read got to the feed's end.
    let rest = shop.receive(None).await.unwrap();
    let message = |event: &AppEvent| matches!(event, AppEvent::MessageReceived { .. });
    assert!(rest.report.events.iter().any(message), "{rest:?}");
}

#[tokio::test]
async fn test_list_upkeep_goes_on_after_the_counterparty_a_call_ended_it_at() {
    // Five lists the shop's host chose while its Dispatch showed none of their records: all are
    // owed. One stays so, whichever comes first.
    for failing in 0..5 {
        let w = World::new();
        let storage = store();
        let scopes = AppScopes::new().request().build().unwrap();
        let config = PaykitConfig::default();
        let mut shop = w
            .join_with(&w.bob, "shop", scopes, config, storage.clone())
            .await;
        let mut contacts = Vec::new();
        for n in 0..5 {
            contacts.push(contact(&w, &mut shop, &format!("contact{n}")).await);
        }
        contacts.sort_unstable();
        let lists: Vec<_> = contacts
            .iter()
            .map(|to| shop.app().record_key(&target(&shop, to, 1)).unwrap())
            .collect();
        let app_id = shop.app_id();
        drop(shop);
        let records = Arc::new(UnreachableRecords {
            inner: Arc::clone(&w.router),
            keys: Mutex::default(),
        });
        let mut shop = w
            .load_with_transport(&w.bob, storage.clone(), app_id, records.clone())
            .await;
        shop.receive(None).await.unwrap();
        records.set(&lists);
        for to in &contacts {
            let chosen = shop.publish_list_to(*to, offered("lno1offer")).await;
            assert!(chosen.is_err());
        }
        let published = |w: &World| -> Vec<usize> {
            let writes = |key| w.record_writes(&w.bob, key);
            lists.iter().map(writes).collect()
        };
        assert_eq!(published(&w), [0; 5]);

        records.set(&lists[failing..=failing]);
        for reads in 1..=5 {
            receive_while_called(&mut shop).await;
            let sent: usize = published(&w).iter().sum();
            assert_eq!(sent, reads - usize::from(reads > failing), "{failing}");
        }
        let mut all_but_one = [1; 5];
        all_but_one[failing] = 0;
        assert_eq!(published(&w), all_but_one);

        // What failed is owed still, also after a load.
        drop(shop);
        records.set(&[]);
        let mut shop = w
            .load_with_transport(&w.bob, storage, app_id, records.clone())
            .await;
        for _ in 0..2 {
            assert!(!shop.receive(None).await.unwrap().report.more);
            assert_eq!(published(&w), [1; 5]);
        }
    }
}

/// What a call left counts for the read that left it alone: once a read that fails before the
/// lists replaced it, nothing says there is more to read at once. The next read brings it.
#[tokio::test]
async fn test_list_upkeep_left_by_a_read_ends_with_the_next_read() {
    let w = World::new();
    let storage = Arc::new(FailingRecordReads::default());
    let scopes = AppScopes::new().request().build().unwrap();
    let config = PaykitConfig::default();
    let mut shop = w
        .join_with(&w.bob, "shop", scopes, config, storage.clone())
        .await;
    let mut lists = Vec::new();
    for n in 0..2 {
        lists.push(shared_with_new_contact(&w, &mut shop, &format!("contact{n}"), 1).await);
    }
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    assert!(receive_while_called(&mut shop).await);
    // The feed is read; the pass over the proofs' batches after it meets the failing store.
    storage.fail_next_scan(b"p/paykit/ob/");
    let error = shop.receive(None).await.unwrap_err();
    assert!(
        matches!(
            error,
            PaykitError::Client(AppError::Store(StoreError::Unavailable))
        ),
        "{error}"
    );
    assert!(!shop.reads_on());
    assert!(!shop.receive(None).await.unwrap().report.more);
    for list in lists {
        assert_eq!(w.record_writes(&w.bob, &list), 2);
    }
}

/// Lists that can't be brought keep no renewal from its turn while calls wait all the time,
/// wherever they come in the order.
#[tokio::test]
async fn test_list_renewals_go_on_beside_lists_that_fail_while_calls_wait() {
    for failing in [[0, 1], [0, 2], [0, 3], [1, 2], [1, 3], [2, 3]] {
        let w = World::new();
        let storage = store();
        let scopes = AppScopes::new().request().build().unwrap();
        let config = PaykitConfig::default();
        let mut shop = w
            .join_with(&w.bob, "shop", scopes, config, storage.clone())
            .await;
        let mut contacts = Vec::new();
        for n in 0..4 {
            contacts.push(contact(&w, &mut shop, &format!("contact{n}")).await);
        }
        contacts.sort_unstable();
        for to in &contacts {
            shop.publish_list_to(*to, offered("lno1offer"))
                .await
                .unwrap();
        }
        let lists: Vec<_> = contacts
            .iter()
            .map(|to| shop.app().record_key(&target(&shop, to, 1)).unwrap())
            .collect();
        let app_id = shop.app_id();
        drop(shop);
        let records = Arc::new(UnreachableRecords {
            inner: Arc::clone(&w.router),
            keys: Mutex::default(),
        });
        let mut shop = w
            .load_with_transport(&w.bob, storage, app_id, records.clone())
            .await;
        shop.receive(None).await.unwrap();
        records.set(&failing.map(|n| lists[n]));
        for n in failing {
            let chosen = shop
                .publish_list_to(contacts[n], offered("lno1other"))
                .await;
            assert!(chosen.is_err());
        }
        w.clock.advance_ms(HALF_LIFETIME_MS + 1);
        // Each read ends at one of the two that fail, so three rounds over both renew the rest.
        for _ in 0..6 {
            assert!(receive_while_called(&mut shop).await);
        }
        for (n, key) in lists.iter().enumerate() {
            let writes = if failing.contains(&n) { 1 } else { 2 };
            assert_eq!(w.record_writes(&w.bob, key), writes, "{failing:?}: {n}");
        }
    }
}

#[tokio::test]
async fn test_list_upkeep_a_call_ended_holds_no_automatic_payment() {
    let w = World::new();
    let scopes = || AppScopes::new().pay().request().build().unwrap();
    let mut wallet = w.join(&w.bob, "wallet", scopes()).await;
    let mut shop = w.join(&w.alice, "shop", scopes()).await;
    wallet.app_mut().invite(&w.alice_id()).await.unwrap();
    shop.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut lists = Vec::new();
    for n in 0..3 {
        lists.push(shared_with_new_contact(&w, &mut wallet, &format!("contact{n}"), 1).await);
    }
    let mut asked = draft("1", w.clock.now_ms());
    asked.proposal_expires_at_ms = None;
    let request = Box::pin(request_from(&mut shop, w.bob_id(), asked)).await;
    wallet.receive(None).await.unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    // The feed holds nothing more, and lists are still to renew.
    assert!(receive_while_called(&mut wallet).await);
    assert_eq!(w.record_writes(&w.bob, &lists[2]), 1);
    let paid = Box::pin(wallet.pay_request_automatically(&request, PayOptions::default())).await;
    let paid = paid.outcome.unwrap();
    assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    assert!(!wallet.receive(None).await.unwrap().report.more);
    assert_eq!(w.record_writes(&w.bob, &lists[2]), 2);
}

#[tokio::test]
async fn test_list_renewals_pass_over_lists_another_copy_took_to_a_later_generation() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut ended = Vec::new();
    for n in 0..RENEWALS_PER_RECEIVE {
        let to = contact(&w, &mut shop, &format!("ended{n}")).await;
        shop.publish_list_to(to, offered("lno1old")).await.unwrap();
        ended.push(to);
    }
    let backup = shop.backup().await.unwrap();
    let service = moved(&w, w.bob.dispatch(), 2);
    let mut other = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        other.receive(None).await.unwrap();
    }
    share_keys(&mut shop, &other).await;
    follow(&mut shop).await;
    let healthy = shared_with_new_contact(&w, &mut shop, "healthy", 2).await;
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    // The shop already read that the older lists were withdrawn, so they take no place among
    // the renewals of its first receive.
    shop.receive(None).await.unwrap();
    let writes = |key: [u8; 32]| {
        service
            .applied()
            .iter()
            .filter(|op| matches!(&op.body().kind, OpKind::RecordPut(put) if put.key == key))
            .count()
    };
    assert_eq!(writes(healthy), 2);
    for to in ended {
        let key = shop.app().record_key(&target(&shop, &to, 2)).unwrap();
        assert_eq!(writes(key), 1, "only the other copy's withdrawal");
    }
}

#[tokio::test]
async fn test_list_renewals_pass_over_counters_another_app_wrote() {
    let w = World::new();
    let mut shop = w.shop().await;
    let scopes = AppScopes::new().request().build().unwrap();
    let mut second = w.join(&w.bob, "second", scopes).await;
    let mut taken = Vec::new();
    for n in 0..RENEWALS_PER_RECEIVE {
        let to = contact(&w, &mut shop, &format!("taken{n}")).await;
        shop.publish_list_to(to, offered("lno1offer"))
            .await
            .unwrap();
        let at = target(&shop, &to, 1);
        let key = shop.app().record_key(&at).unwrap();
        let held = shop.app().shared_record(&key).await.unwrap().unwrap();
        let value = held.content.value().unwrap().to_vec();
        inject_raw_value(&w.bob, "second", &mut second, &at, &value).await;
        taken.push(key);
    }
    let healthy = shared_with_new_contact(&w, &mut shop, "healthy", 1).await;
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &healthy), 2);
    for key in taken {
        assert_eq!(
            w.record_writes(&w.bob, &key),
            2,
            "the shop's and the second app's"
        );
    }
}

#[tokio::test]
async fn test_list_renewals_pass_over_counters_with_no_version_left() {
    let w = World::new();
    let mut shop = w.shop().await;
    let mut last = Vec::new();
    for n in 0..RENEWALS_PER_RECEIVE {
        let to = contact(&w, &mut shop, &format!("last{n}")).await;
        shop.publish_list_to(to, offered("lno1old")).await.unwrap();
        // Another copy of the shop took every counter but the last.
        let at = target(&shop, &to, 1);
        let key = shop.app().record_key(&at).unwrap();
        let held = shop.app().shared_record(&key).await.unwrap().unwrap();
        let mut taken = ListPublicationRecord::read(held.content.value().unwrap()).unwrap();
        taken.counter = MAX_INT - 1;
        taken.message_hash = [9; 32];
        inject_raw_value(&w.bob, "shop", &mut shop, &at, &taken.to_json().unwrap()).await;
        shop.receive(None).await.unwrap();
        shop.publish_list_to(to, offered("lno1new")).await.unwrap();
        let (version, _) = lists_signed_to(&shop, &to).await.pop().unwrap();
        assert_eq!(version.counter(), MAX_INT);
        last.push(key);
    }
    let healthy = shared_with_new_contact(&w, &mut shop, "healthy", 1).await;
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    shop.receive(None).await.unwrap();
    assert_eq!(w.record_writes(&w.bob, &healthy), 2);
    for key in last {
        assert_eq!(w.record_writes(&w.bob, &key), 3);
    }
}

#[tokio::test]
async fn test_list_answer_replaces_a_given_up_list_once_for_an_older_version() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Ended {
        /// No try of it was made.
        Undelivered,
        /// A try got no answer.
        Unknown,
        /// A try got no answer, and a proof shows later that it arrived.
        Proved,
    }
    for ended in [Ended::Undelivered, Ended::Unknown, Ended::Proved] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        let publisher = shop.app_id();
        shop.app_mut().invite(&payer).await.unwrap();
        shop.publish_list_to(payer, offered("lno1first"))
            .await
            .unwrap();
        // The older version was answered once, by one that arrived.
        request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        assert_eq!(published(&shop, &buyer).await.len(), 2);

        if ended == Ended::Undelivered {
            shop.app_mut().hold_queued(&payer).await.unwrap();
            shop.publish_list_to(payer, offered("lno1changed"))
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
            shop.app_mut().release_queued(&payer).await.unwrap();
        } else {
            unknown_list(&w, &mut shop, payer, async |shop| {
                shop.publish_list_to(payer, offered("lno1changed"))
                    .await
                    .unwrap();
            })
            .await;
        }
        shop.receive(None).await.unwrap();
        if ended == Ended::Proved {
            proof_naming(&w, publisher, Some(version(3)), "t1");
            shop.receive(None).await.unwrap();
        }
        let (answer, key) = unknown_list(&w, &mut shop, payer, async |shop| {
            ask_shop(&w, shop, Some(version(1)));
            receive_and_send(shop).await;
        })
        .await;
        assert_eq!(answer.counter, 4, "{ended:?}");
        // That answer is given up too: the payer's word brings no further one.
        for elapsed in [HOUR_MS, 24 * HOUR_MS] {
            w.clock.advance_ms(elapsed);
            ask_shop(&w, &shop, Some(version(1)));
            receive_and_send(&mut shop).await;
            assert_eq!(w.record_writes(&w.bob, &key), 4, "{ended:?}");
        }
        // The app's own next list goes.
        shop.publish_list_to(payer, offered("lno1next"))
            .await
            .unwrap();
        assert_eq!(w.record_writes(&w.bob, &key), 5, "{ended:?}");
    }
}

/// The newest version arrived, and sending it again failed for good. It counts as accepted all
/// the same, so a request naming an older version brings no newer one, while a request naming
/// the newest does (Paykit spec 8.4, "Answering a list request"; 9).
#[tokio::test]
async fn test_list_answer_replaces_no_accepted_list_after_a_failed_repeat() {
    for refused in [true, false] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        let publisher = shop.app_id();
        shop.app_mut().invite(&payer).await.unwrap();
        for offer in ["lno1first", "lno1second"] {
            shop.publish_list_to(payer, offered(offer)).await.unwrap();
        }
        let sent = published(&shop, &buyer).await;
        let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
        if refused {
            // The payer's Dispatch refuses the repeat for good.
            w.alice.dispatch().fail_next(Fault::Error {
                path: "/inbox".into(),
                code: ErrorCode::BadRequest,
                current: serde_json::Value::Null,
            });
            request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        } else {
            // The app gave up a repeat of its own, so the client makes no other.
            shop.app_mut().hold_queued(&payer).await.unwrap();
            shop.app_mut().resend(&sent[1].id).await.unwrap();
            assert!(shop
                .app_mut()
                .withdraw_message("paykit", &sent[1].id)
                .await
                .unwrap());
            shop.app_mut().release_queued(&payer).await.unwrap();
        }
        for _ in 0..2 {
            w.clock.advance_ms(HOUR_MS);
            request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
            receive_and_send(&mut shop).await;
            assert_eq!(w.record_writes(&w.bob, &key), 2, "refused {refused}");
        }
        request_list(&mut buyer, &mut shop, publisher, Some(version(2))).await;
        receive_and_send(&mut shop).await;
        let answered = published(&shop, &buyer).await;
        assert_eq!(answered.len(), 3, "refused {refused}: {answered:?}");
        assert_eq!(answered[2].version, version(3));
    }
}

/// Bob's shop, whose first list alice's wallet holds, restored on `storage` from a backup.
async fn shop_restored_with_a_list(
    w: &World,
    storage: Arc<dyn pubky_dispatch_client::store::StateStore>,
) -> (Paykit, Paykit) {
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1first"))
        .await
        .unwrap();
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let shop = Paykit::restore(
        w.env(&w.bob, storage),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    (buyer, shop)
}

/// `buyer`, which names the first version, gets the third, the host's first after the restore,
/// `repeats` times more once `elapsed` has passed.
async fn asked_after_a_restore(
    w: &World,
    buyer: &mut Paykit,
    shop: &mut Paykit,
    (elapsed, repeats): (u64, usize),
) {
    w.clock.advance_ms(elapsed);
    let publisher = shop.app_id();
    request_list(buyer, shop, publisher, Some(version(1))).await;
    let newest = published(shop, buyer).await.pop().unwrap();
    assert_eq!((newest.version, newest.repeats), (version(3), repeats));
}

/// A backup misses the repeats sent after it. So the restored app sends no list again in its
/// first hour (Paykit spec 8.4, "Answering a list request").
#[tokio::test]
async fn test_list_answer_repeats_nothing_in_the_hour_after_a_restore() {
    let w = World::new();
    let (mut buyer, mut shop) = shop_restored_with_a_list(&w, store()).await;
    for _ in 0..2 {
        receive_and_send(&mut shop).await;
    }
    shop.publish_list_to(buyer.identity(), offered("lno1again"))
        .await
        .unwrap();
    for asked in [(1, 0), (HOUR_MS, 1)] {
        asked_after_a_restore(&w, &mut buyer, &mut shop, asked).await;
    }
}

/// The restored app stops once its withdrawal is recorded, before it notes so, and starts again
/// hours later: the hour counts from the restore, not from that start.
#[tokio::test]
async fn test_list_answer_counts_the_hour_from_the_restore_after_a_late_start() {
    use pubky_dispatch_client::store::{Fault, FaultStore};

    let mut stopped_there = 0;
    for writes in 1.. {
        let w = World::new();
        let storage = store();
        let (mut buyer, shop) = shop_restored_with_a_list(&w, storage.clone()).await;
        let (payer, app_id) = (buyer.identity(), shop.app_id());
        drop(shop);
        let stopping = Arc::new(FaultStore::new(storage.clone(), Fault::StopAfter(writes)));
        let clock = Arc::clone(&w.clock);
        let mut shop = w
            .load_on_clock(&w.bob, stopping.clone(), app_id, clock)
            .await;
        let _ = shop.receive(None).await;
        let _ = shop.receive(None).await;
        drop(shop);
        if !stopping.stopped() {
            break;
        }

        let clock = Arc::clone(&w.clock);
        let mut shop = w.load_on_clock(&w.bob, storage, app_id, clock).await;
        let recipient = list_state(&shop, "lrec", payer).await;
        let recorded = list_state(&shop, "lres", payer).await["counter"] == 2;
        if !recorded || recipient["withdraw"] != true {
            continue;
        }
        stopped_there += 1;
        w.clock.advance_ms(2 * HOUR_MS);
        for _ in 0..2 {
            receive_and_send(&mut shop).await;
        }
        shop.publish_list_to(payer, offered("lno1again"))
            .await
            .unwrap();
        asked_after_a_restore(&w, &mut buyer, &mut shop, (1, 1)).await;
    }
    assert!(stopped_there > 0);
}

/// The version before the newest went again, and the newest was given up before it left the app.
/// What is known of that repeat says nothing of the newest: it stays undelivered, so it is
/// renewed without the user (Paykit spec 8.4, "Publishing"; 9).
#[tokio::test]
async fn test_list_given_up_unsent_after_a_repeat_stays_undelivered() {
    for single_use in [false, true] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        let publisher = shop.app_id();
        shop.app_mut().invite(&payer).await.unwrap();
        for offer in ["lno1first", "lno1second"] {
            shop.publish_list_to(payer, offered(offer)).await.unwrap();
        }
        w.clock.advance_ms(HOUR_MS);
        request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        assert_eq!(published(&shop, &buyer).await[1].repeats, 1);

        shop.app_mut().hold_queued(&payer).await.unwrap();
        let mut set = offered("lno1second");
        if single_use {
            set = offered("lno1once");
            set.values_mut()
                .for_each(|endpoint| endpoint.single_use = true);
            shop.publish_list_to(payer, set.clone()).await.unwrap();
        } else {
            // The payer names the second version as used, and its word brings the third.
            ask_shop(&w, &shop, Some(version(2)));
            shop.receive(None).await.unwrap();
        }
        let queued = shop.app().queued_messages("paykit").await.unwrap();
        let [newest] = queued.as_slice() else {
            panic!("expected the third version alone: {queued:?}")
        };
        assert!(shop
            .app_mut()
            .withdraw_message("paykit", &newest.msg_id)
            .await
            .unwrap());
        shop.app_mut().release_queued(&payer).await.unwrap();
        for _ in 0..2 {
            ask_shop(&w, &shop, Some(version(1)));
            receive_and_send(&mut shop).await;
            assert_eq!(delivery_of(&shop, payer).await, "undelivered");
        }
        shop.publish_list_to(payer, set).await.unwrap();
        w.clock.advance_ms(HALF_LIFETIME_MS + 1);
        receive_and_send(&mut shop).await;
        let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
        let signed = if single_use { 3 } else { 4 };
        assert_eq!(w.record_writes(&w.bob, &key), signed);
    }
}

/// What `shop` keeps of the delivery of the version it signed last for `payer`.
async fn delivery_of(shop: &Paykit, payer: [u8; 32]) -> String {
    let held = list_state(shop, "lres", payer).await;
    held["delivery"].as_str().unwrap().to_owned()
}

/// What `shop` keeps of its list to `payer` under `family`; `null` when it keeps nothing.
async fn list_state(shop: &Paykit, family: &str, payer: [u8; 32]) -> serde_json::Value {
    let key = format!("{family}/{}", pubky_dispatch_core::enc::b64(&payer));
    let held = shop.app().protocol_scan("paykit", key.as_bytes()).await;
    let Some((_, value)) = held.unwrap().pop() else {
        return serde_json::Value::Null;
    };
    serde_json::from_slice::<serde_json::Value>(&value).unwrap()["d"].take()
}

#[tokio::test]
async fn test_list_answer_repeats_an_available_list_without_issuing_another() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    let publisher = shop.app_id();
    shop.app_mut().invite(&payer).await.unwrap();
    for offer in ["lno1first", "lno1second"] {
        shop.publish_list_to(payer, offered(offer)).await.unwrap();
    }
    let mut expected = published(&shop, &buyer).await;
    let key = shop.app().record_key(&target(&shop, &payer, 1)).unwrap();
    for (elapsed, repeats) in [(1, 1), (HOUR_MS - 1, 1), (1, 2)] {
        w.clock.advance_ms(elapsed);
        request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        expected.last_mut().unwrap().repeats = repeats;
        assert_eq!(published(&shop, &buyer).await, expected);
        assert_eq!(w.record_writes(&w.bob, &key), 2);
    }
}

#[tokio::test]
async fn test_list_renewal_goes_before_an_unchanged_repeat() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let payer = wallet.identity();
    let mut shop = w.shop().await;
    let publisher = shop.app_id();
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1offer"))
        .await
        .unwrap();
    // The payer names the first version as used, and gets the second.
    w.clock.advance_ms(24 * HOUR_MS);
    request_list(&mut wallet, &mut shop, publisher, Some(version(1))).await;
    assert_eq!(published(&shop, &wallet).await.len(), 2);
    // The shop is away until the second list expired and the client no longer keeps it, and
    // the payer names the first again, which only a repeat of the second would answer.
    w.clock.advance_ms(PRIVATE_LIST_MAX_AGE_MS + 24 * HOUR_MS);
    ask_shop(&w, &shop, Some(version(1)));
    for _ in 0..2 {
        receive_and_send(&mut shop).await;
        let newest = published(&shop, &wallet).await.pop().unwrap();
        assert_eq!((newest.version, newest.repeats), (version(3), 0));
    }
    // The newer version answered the request: nothing goes again for it.
    w.clock.advance_ms(2 * HOUR_MS);
    receive_and_send(&mut shop).await;
    let newest = published(&shop, &wallet).await.pop().unwrap();
    assert_eq!((newest.version, newest.repeats), (version(3), 0));
    wallet.receive(None).await.unwrap();
    assert!(pays(&w, &mut wallet).await);
}

#[tokio::test]
async fn test_list_is_renewed_after_a_repeat_whose_sent_copy_is_gone() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let payer = wallet.identity();
    let mut shop = w.shop().await;
    let publisher = shop.app_id();
    shop.app_mut().invite(&payer).await.unwrap();
    for offer in ["lno1first", "lno1second"] {
        shop.publish_list_to(payer, offered(offer)).await.unwrap();
    }
    // The payer names the first version, and gets the second one again.
    w.clock.advance_ms(2 * HOUR_MS);
    request_list(&mut wallet, &mut shop, publisher, Some(version(1))).await;
    let newest = published(&shop, &wallet).await.pop().unwrap();
    assert_eq!((newest.version, newest.repeats), (version(2), 1));
    // The shop is away until the list expired and the client dropped its sent copy.
    w.clock.advance_ms(PRIVATE_LIST_MAX_AGE_MS + 24 * HOUR_MS);
    shop.flush().await.unwrap();
    assert!(published(&shop, &wallet).await.is_empty());
    for _ in 0..3 {
        receive_and_send(&mut shop).await;
        let renewed = published(&shop, &wallet).await;
        assert_eq!(renewed.len(), 1);
        assert_eq!((renewed[0].version, renewed[0].repeats), (version(3), 0));
    }
    wallet.receive(None).await.unwrap();
    assert_eq!(paid(&w, &mut wallet).await.as_deref(), Some("lno1second"));
}

/// A list and its withdrawal go although the device clock is past the list's expiry: the
/// service's time judges it.
#[tokio::test]
async fn test_list_delivery_judges_the_expiry_by_the_service_time() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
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
    shop.app_mut().invite(&payer).await.unwrap();
    let app_id = shop.app_id();
    drop(shop);
    let ahead = w.clock.now_ms() + PRIVATE_LIST_MAX_AGE_MS + 24 * HOUR_MS;
    let device = w.device_clock(ahead);
    let mut shop = w.load_on_clock(&w.bob, storage, app_id, device).await;
    shop.publish_list_to(payer, offered("lno1offer"))
        .await
        .unwrap();
    shop.flush().await.unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    shop.withdraw_list_from(payer).await.unwrap();
    shop.flush().await.unwrap();
    buyer.receive(None).await.unwrap();
    assert!(!pays(&w, &mut buyer).await);
}

#[tokio::test]
async fn test_list_withdrawal_goes_past_its_own_expiry() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1offer"))
        .await
        .unwrap();
    shop.app_mut().hold_queued(&payer).await.unwrap();
    shop.withdraw_list_from(payer).await.unwrap();
    w.clock.advance_ms(PRIVATE_LIST_MAX_AGE_MS + HOUR_MS);
    shop.app_mut().release_queued(&payer).await.unwrap();
    shop.flush().await.unwrap();
    assert_eq!(
        lists_signed_to(&shop, &payer).await.pop().unwrap(),
        (version(2), Vec::new())
    );
}

#[tokio::test]
async fn test_list_expired_by_the_service_time_is_not_sent_again() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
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
    shop.app_mut().invite(&payer).await.unwrap();
    let app_id = shop.app_id();
    drop(shop);
    // The device clock stops a day ahead, so by it the list never expires.
    let device = w.device_clock(w.clock.now_ms() + 24 * HOUR_MS);
    let mut shop = w.load_on_clock(&w.bob, storage, app_id, device).await;
    shop.app_mut().hold_queued(&payer).await.unwrap();
    // One with a single-use endpoint, which no receive renews.
    let set = [(
        endpoint("btc-lightning-bolt12"),
        ListEndpoint {
            single_use: true,
            ..reusable("lno1offer")
        },
    )];
    shop.publish_list_to(payer, set.into()).await.unwrap();
    // The client keeps a sent list for 30 days from its acceptance, here a day longer than the
    // list lasts.
    w.clock.advance_ms(24 * HOUR_MS);
    shop.app_mut().release_queued(&payer).await.unwrap();
    shop.flush().await.unwrap();
    let id = shop.app().sent_to(&payer, 0, u64::MAX).await.unwrap()[0]
        .msg_id
        .clone();
    // An hour later it goes again. Past its expiry it doesn't, though the client keeps it.
    for later in [HOUR_MS, PRIVATE_LIST_MAX_AGE_MS - 24 * HOUR_MS] {
        w.clock.advance_ms(later);
        shop.receive(None).await.unwrap();
        shop.app_mut().resend(&id).await.unwrap();
        assert_eq!(published(&shop, &buyer).await[0].repeats, 1);
    }
}

#[tokio::test]
async fn test_list_renewals_refuse_an_unresolved_publication_key_that_names_none() {
    // The key of a list whose fate isn't known lost its end. Read as the counterparty's
    // alone, it would hold no batch, and the list would go out as if none were unresolved
    // (Paykit spec 8.4.1).
    let w = World::new();
    let mut shop = w.shop().await;
    let payer = w.alice_id();
    shop.app_mut().invite(&payer).await.unwrap();
    shop.publish_list_to(payer, offered("lno1offer"))
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    let cut = format!("lp/{}", pubky_dispatch_core::enc::b64(&payer));
    let put = pubky_dispatch_client::app::LocalWrite::Put {
        key: cut.into_bytes(),
        value: vec![7; 16],
    };
    shop.app_mut()
        .protocol_commit("paykit", &[put])
        .await
        .unwrap();
    let error = shop.receive(None).await.unwrap_err();
    assert!(crate::local_state::corrupt(&error), "{error:?}");
}

#[tokio::test]
async fn test_list_renewals_refuse_an_unresolved_publication_to_the_own_identity() {
    // No list goes to the own identity, so the key of an unresolved one that names it is a
    // corrupt store. The same key naming another identity stops nothing (Paykit spec 8.4.1).
    for own in [true, false] {
        let w = World::new();
        let mut shop = w.shop().await;
        let payer = w.alice_id();
        shop.app_mut().invite(&payer).await.unwrap();
        shop.publish_list_to(payer, offered("lno1offer"))
            .await
            .unwrap();
        shop.receive(None).await.unwrap();
        let recipient = if own { w.bob_id() } else { w.carol_id() };
        let b64 = pubky_dispatch_core::enc::b64;
        let key = format!("lp/{}/{:020}/{}", b64(&recipient), 1, b64(&[7; 32]));
        let put = pubky_dispatch_client::app::LocalWrite::Put {
            key: key.into_bytes(),
            value: vec![7; 16],
        };
        shop.app_mut()
            .protocol_commit("paykit", &[put])
            .await
            .unwrap();
        let read = shop.receive(None).await;
        if own {
            let error = read.unwrap_err();
            assert!(crate::local_state::corrupt(&error), "{error:?}");
        } else {
            read.unwrap();
        }
    }
}
