//! Many Private Payment Lists shared or taken back in one call (Paykit spec 8.4, 8.4.1): each
//! with an answer of its own, by the rules of a call for one.

use crate::blocked::AgingStore;
use crate::common::{
    inject_raw_value, put_sealed_at, store, ListsStore, ReadHook, World, BOB_ORIGIN, HOUR_MS,
};
use crate::crash::{every_commit, load};
use crate::list_delivery::share;
use crate::list_renewals::{break_counter, contact, follow, moved, receive_while_called};
use crate::many_contacts::{renew_shop, send_kept};
use crate::publishing::{
    ask_shop, contacts_shop, give_up_withdrawal, lists_signed_to, offered, published, request_list,
    target, unknown_list, unknown_shown, version,
};
use crate::resume::SilentHomeserver;
use crate::sends::{asked, nobody};
use paykit_lib::records::ListPublicationRecord;
use paykit_sdk::{
    AppScopes, HeldForUserReason, ListAnswer, ListCall, ListsCall, MessageDelivery, Paykit,
    PaykitConfig, PaykitError, Refusal, UserConfirmed, LISTS_REFRESH_MS,
};
use pubky_dispatch_client::app::HomeserverReader;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::http::ErrorCode;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const MINUTE_MS: u64 = HOUR_MS / 60;

/// `count` counterparties that have published no `identity.json`.
fn payers(w: &World, count: usize) -> Vec<[u8; 32]> {
    (0..count)
        .map(|n| nobody(w, &format!("payer{n}")))
        .collect()
}

/// A list for each of `to`, each with a payload of its own.
fn share_all(to: &[[u8; 32]]) -> Vec<ListCall> {
    let each = to.iter().enumerate();
    each.map(|(n, to)| share(*to, &format!("lno1offer{n}")))
        .collect()
}

/// A list for `recipient` with `payload` as a single-use endpoint.
fn share_once(recipient: [u8; 32], payload: &str) -> ListCall {
    let mut endpoints = offered(payload);
    for endpoint in endpoints.values_mut() {
        endpoint.single_use = true;
    }
    ListCall::Publish {
        recipient,
        endpoints,
    }
}

fn withdraw_all(from: &[[u8; 32]]) -> Vec<ListCall> {
    let withdraw = |recipient: &[u8; 32]| ListCall::Withdraw {
        recipient: *recipient,
    };
    from.iter().map(withdraw).collect()
}

/// Another list for each of `to`.
fn change_all(to: &[[u8; 32]]) -> Vec<ListCall> {
    let each = to.iter().enumerate();
    each.map(|(n, to)| share(*to, &format!("lno1changed{n}")))
        .collect()
}

/// Make `calls`, whose answers have to be for `to`, in that order.
async fn queue(shop: &mut Paykit, to: &[[u8; 32]], calls: Vec<ListCall>) -> Vec<ListAnswer> {
    let (mut call, mut answers) = (ListsCall::new(calls), Vec::new());
    while !call.is_done() {
        answers.extend(shop.lists_turn(&mut call).await.unwrap());
    }
    let named: Vec<_> = answers.iter().map(|answer| answer.recipient).collect();
    assert_eq!(named, to);
    answers
}

/// A call that keeps anything of the certificate its first turn had, and so fails or leaves
/// lists unanswered once the app takes a renewal, is caught here.
#[tokio::test]
async fn test_many_lists_go_on_after_a_certificate_renewal() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let to = payers(&w, 12);
    let mut call = ListsCall::new(share_all(&to));
    let mut answers = shop.lists_turn(&mut call).await.unwrap();
    assert_eq!(answers.len(), 8);
    renew_shop(&w, &mut shop).await;
    while !call.is_done() {
        answers.extend(shop.lists_turn(&mut call).await.unwrap());
    }
    let named: Vec<_> = answers.iter().map(|answer| answer.recipient).collect();
    assert_eq!(named, to);
    assert!(errors(answers).is_empty());
}

/// The message each answer names: every call was made, and had something to send.
fn messages(answers: Vec<ListAnswer>) -> Vec<String> {
    let message = |answer: ListAnswer| answer.answer.unwrap().unwrap();
    answers.into_iter().map(message).collect()
}

fn errors(answers: Vec<ListAnswer>) -> Vec<(usize, PaykitError)> {
    let places = answers.into_iter().enumerate();
    places
        .filter_map(|(place, answer)| Some((place, answer.answer.err()?)))
        .collect()
}

/// The newest version reserved for `to`, as the shop holds it.
async fn reserved(shop: &Paykit, to: &[u8; 32]) -> ListPublicationRecord {
    let at = shop.app().record_key(&target(shop, to, 1)).unwrap();
    let held = shop.app().shared_record(&at).await.unwrap().unwrap();
    ListPublicationRecord::read(held.content.value().unwrap()).unwrap()
}

/// The counter of the newest version reserved for `to`, as the shop's Dispatch and the shop
/// hold it.
async fn counter(w: &World, shop: &Paykit, to: &[u8; 32]) -> u64 {
    let at = shop.app().record_key(&target(shop, to, 1)).unwrap();
    let held = shop.app().shared_record(&at).await.unwrap().unwrap();
    let stored = w.bob.dispatch().record(&at).unwrap();
    assert_eq!(held.version, stored.state.version);
    reserved(shop, to).await.counter
}

/// Share a list with each of `count` new contacts, who hold it.
async fn share_with_contacts(w: &World, shop: &mut Paykit, count: usize) -> Vec<[u8; 32]> {
    let mut to = Vec::new();
    for n in 0..count {
        to.push(contact(w, shop, &format!("contact{n}")).await);
    }
    messages(queue(shop, &to, share_all(&to)).await);
    shop.flush().await.unwrap();
    to
}

/// `msg_id`, still queued, never leaves the shop, which knows it.
async fn undelivered(shop: &mut Paykit, msg_id: &str) {
    let taken = shop.app_mut().withdraw_message("paykit", msg_id).await;
    assert!(taken.unwrap());
    shop.receive(None).await.unwrap();
}

/// How often a single counter was read since the log had `from` entries.
fn counters_read(w: &World, from: usize) -> usize {
    let log = w.router.log();
    let reads = log[from..].iter();
    reads
        .filter(|made| made.starts_with("GET ") && made.contains("/records/"))
        .count()
}

async fn delivery(shop: &Paykit, msg_id: &str) -> MessageDelivery {
    shop.message_delivery(msg_id).await.unwrap().unwrap()
}

/// The messages of the lists still queued.
async fn queued(shop: &Paykit) -> BTreeSet<String> {
    let queued = shop.app().queued_messages("paykit").await.unwrap();
    queued.into_iter().map(|message| message.msg_id).collect()
}

/// A shop whose reads go through the returned hook, with a list shared with each payer. It was
/// opened again since, so it listed its counters in no call yet.
async fn hooked(w: &World, count: usize) -> (Paykit, Arc<ReadHook>, Vec<[u8; 32]>) {
    hooked_on(w, store(), count).await
}

/// [`hooked`], with the shop on `store`.
async fn hooked_on(
    w: &World,
    store: Arc<dyn StateStore>,
    count: usize,
) -> (Paykit, Arc<ReadHook>, Vec<[u8; 32]>) {
    let hook = Arc::new(ReadHook::new(Arc::clone(&w.router)));
    let through = Arc::clone(&hook) as Arc<dyn Transport>;
    let scopes = AppScopes::new().request().build().unwrap();
    let config = PaykitConfig::default();
    let on = Arc::clone(&store);
    let mut shop = w
        .join_through(&w.bob, "shop", scopes, config, on, Arc::clone(&through))
        .await;
    let payers = payers(w, count);
    messages(queue(&mut shop, &payers, share_all(&payers)).await);
    let id = shop.app_id();
    drop(shop);
    let shop = w.load_with_transport(&w.bob, store, id, through).await;
    (shop, hook, payers)
}

/// The next version of the counter of `to`, as another copy of the shop would reserve it: it is
/// applied when the returned function is called.
async fn overtake(w: &World, shop: &Paykit, to: &[u8; 32]) -> impl FnOnce() + Send + 'static {
    let mut issue = reserved(shop, to).await;
    issue.counter += 1;
    reserve_elsewhere(w, shop, issue)
}

/// `issue`, as another copy of the shop would reserve it for a message of its own: it is applied
/// when the returned function is called.
fn reserve_elsewhere(
    w: &World,
    shop: &Paykit,
    mut issue: ListPublicationRecord,
) -> impl FnOnce() + Send + 'static {
    issue.msg_id = "123e4567-e89b-42d3-a456-426614174000".into();
    issue.message_hash = [9; 32];
    let at = target(shop, &issue.recipient, 1);
    let key = shop.app().record_key(&at).unwrap();
    let write = put_sealed_at(&w.bob, shop, &at, &issue.to_json().unwrap(), &key);
    let keys = w.bob.identity().app_keys("shop");
    let service = Arc::clone(w.bob.dispatch());
    move || {
        service.app_op(&keys, write).unwrap();
    }
}

/// Each of `payers` has one new version, above that of another copy for those `overtaken`.
/// Its counter names the message that `answers` gives for it, which is queued or has arrived.
async fn each_reserved_once(
    w: &World,
    shop: &Paykit,
    payers: &[[u8; 32]],
    overtaken: impl IntoIterator<Item = usize>,
    answers: Vec<ListAnswer>,
) {
    let overtaken = BTreeSet::from_iter(overtaken);
    let waiting = queued(shop).await;
    for (place, msg_id) in messages(answers).into_iter().enumerate() {
        let to = &payers[place];
        let above = if overtaken.contains(&place) { 3 } else { 2 };
        assert_eq!(counter(w, shop, to).await, above, "list {place}");
        assert_eq!(reserved(shop, to).await.msg_id, msg_id, "list {place}");
        let arrived = matches!(
            delivery(shop, &msg_id).await,
            MessageDelivery::Accepted { .. }
        );
        assert!(arrived || waiting.contains(&msg_id), "list {place}");
    }
}

/// Four new lists or more take one listing in place of a read for each counter, and every one is
/// signed once: the same calls again answer with the same messages and ask the Dispatch nothing.
/// The calls after that take no listing for the counters the app holds, until it is opened again.
#[tokio::test]
async fn test_many_lists_read_the_counters_with_one_listing() {
    let w = World::new();
    let base = store();
    let mut shop = contacts_shop(&w, Arc::clone(&base)).await;
    let payers = payers(&w, 12);
    for version in 1..=4 {
        if version == 3 {
            let id = shop.app_id();
            drop(shop);
            shop = load(&w, &w.bob, Arc::clone(&base), id).await;
        }
        let calls = if version % 2 == 1 {
            share_all
        } else {
            change_all
        };
        let from = w.router.log().len();
        let sent = messages(queue(&mut shop, &payers, calls(&payers)).await);
        let listings = if version % 2 == 1 { 1 } else { 0 };
        assert_eq!(asked(&w, from, "records?collection"), listings);
        assert_eq!(counters_read(&w, from), 0);
        assert_eq!(BTreeSet::from_iter(sent.clone()), queued(&shop).await);
        for to in &payers {
            assert_eq!(counter(&w, &shop, to).await, version);
        }
        let from = w.router.log().len();
        let again = queue(&mut shop, &payers, calls(&payers)).await;
        assert_eq!(messages(again), sent);
        assert_eq!(w.router.log().len(), from);
    }
    // Fewer than four are read one by one, and none that is signed already is read.
    let from = w.router.log().len();
    let mut calls = share_all(&payers[..3]);
    calls.extend(change_all(&payers).split_off(3));
    messages(queue(&mut shop, &payers, calls).await);
    assert_eq!(asked(&w, from, "records?collection"), 0);
    assert_eq!(counters_read(&w, from), 3);
}

/// Each answer to a withdrawal names the message that carries it: the next flush delivers it, and
/// its counterparty has no list any longer. One that never had a list gets nothing.
#[tokio::test]
async fn test_many_lists_answers_name_the_withdrawal_of_each() {
    let w = World::new();
    let mut alice = w.wallet("wallet").await;
    alice.app_mut().invite(&w.bob_id()).await.unwrap();
    let scopes = AppScopes::new().pay().build().unwrap();
    let mut carol = w.join(&w.carol, "wallet", scopes).await;
    carol.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = contacts_shop(&w, store()).await;
    let to = [w.alice_id(), w.carol_id()];
    messages(queue(&mut shop, &to, share_all(&to)).await);
    shop.flush().await.unwrap();

    let from = [to[0], nobody(&w, "never"), to[1]];
    let mut answers = queue(&mut shop, &from, withdraw_all(&from)).await;
    assert_eq!(answers.remove(1).answer, Ok(None));
    let sent = messages(answers);
    for msg_id in &sent {
        let untried = delivery(&shop, msg_id).await;
        assert!(matches!(untried, MessageDelivery::Queued { tries: 0, .. }));
    }
    shop.flush().await.unwrap();
    for (to, msg_id) in to.iter().zip(&sent) {
        let accepted = delivery(&shop, msg_id).await;
        assert!(matches!(accepted, MessageDelivery::Accepted { .. }));
        let signed = lists_signed_to(&shop, to).await;
        assert_eq!(signed.last().unwrap(), &(version(2), Vec::new()));
    }
}

/// Two counters another copy of the app moves after the listing refuse the batch with the versions
/// built on them, and nothing of that batch is reserved. Each of its lists then goes alone, on its
/// counter read again, so those that moved hold up no other, and get their list as well. One that
/// was refused before keeps its answer, in its place, also with its endpoint free by then.
#[tokio::test]
async fn test_many_lists_counter_moved_after_the_listing_is_read_again() {
    let w = World::new();
    let (mut shop, hook, payers) = hooked(&w, 10).await;
    let one = overtake(&w, &shop, &payers[5]).await;
    let other = overtake(&w, &shop, &payers[6]).await;
    hook.after_read("/directory", || {
        one();
        other();
    });
    // Held for one whose list changes later in the same turn.
    let (mut to, mut calls) = (payers.clone(), change_all(&payers));
    to.insert(2, nobody(&w, "new"));
    calls.insert(2, share_once(to[2], "lno1offer5"));
    let from = w.router.log().len();
    let mut answers = queue(&mut shop, &to, calls).await;
    assert!(hook.fired());
    let refused = answers.remove(2).answer.unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::EndpointReused { .. })
    ));
    assert_eq!(asked(&w, from, "records?collection"), 1);
    // The refused batch, its seven lists, and the batch of the last three.
    assert_eq!(asked(&w, from, "/ops"), 9);
    assert_eq!(counters_read(&w, from), 7);
    each_reserved_once(&w, &shop, &payers, [5, 6], answers).await;
}

/// Another copy of the app moves a counter between two calls, and the app hasn't heard of it. The
/// second call takes no listing, and its batch, built on the version the app knew, is refused
/// whole: nothing goes over the other copy's version. Each list then goes out on its counter
/// read again. More can have moved, so the next call lists them all.
#[tokio::test]
async fn test_many_lists_counter_moved_between_two_calls_is_not_overwritten() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let payers = payers(&w, 8);
    messages(queue(&mut shop, &payers, share_all(&payers)).await);
    let moves = overtake(&w, &shop, &payers[5]).await;
    moves();
    let from = w.router.log().len();
    let answers = queue(&mut shop, &payers, change_all(&payers)).await;
    assert_eq!(asked(&w, from, "records?collection"), 0);
    // The refused batch and its eight lists.
    assert_eq!(asked(&w, from, "/ops"), 9);
    assert_eq!(counters_read(&w, from), 8);
    each_reserved_once(&w, &shop, &payers, Some(5), answers).await;
    for listings in [1, 0] {
        let from = w.router.log().len();
        let calls = if listings == 1 { share_all } else { change_all };
        messages(queue(&mut shop, &payers, calls(&payers)).await);
        assert_eq!(asked(&w, from, "records?collection"), listings);
        assert_eq!(asked(&w, from, "/ops"), 1);
    }
}

/// Another copy of the app published to counterparties this app never had a list for, after this
/// one listed its counters. That listing doesn't show that they have none (Dispatch spec 10.3.1,
/// "Absence"), so a call with one of them or more takes a listing of its own.
#[tokio::test]
async fn test_many_lists_listing_of_an_earlier_call_shows_no_first_version() {
    for new in [1, 4] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let payers = payers(&w, 8);
        let (known, others) = payers.split_at(8 - new);
        messages(queue(&mut shop, known, share_all(known)).await);
        for to in others {
            let mut first = reserved(&shop, &known[0]).await;
            first.recipient = *to;
            reserve_elsewhere(&w, &shop, first)();
        }
        let from = w.router.log().len();
        let answers = queue(&mut shop, &payers, change_all(&payers)).await;
        assert_eq!(asked(&w, from, "records?collection"), 1);
        assert_eq!(counters_read(&w, from), 0);
        assert_eq!(asked(&w, from, "/ops"), 1);
        each_reserved_once(&w, &shop, &payers, None, answers).await;
    }
}

/// Another copy's write cuts the call's own listing short, so that one decides nothing. The counters
/// the app holds are those of the earlier listing, and that of a new counterparty is read alone.
#[tokio::test]
async fn test_many_lists_first_version_is_read_alone_after_a_listing_cut_short() {
    let w = World::new();
    let (mut shop, hook, known) = hooked(&w, 7).await;
    messages(queue(&mut shop, &known, change_all(&known)).await);
    let new = nobody(&w, "new");
    let mut first = reserved(&shop, &known[0]).await;
    (first.recipient, first.counter) = (new, 1);
    hook.after_read("records?collection", reserve_elsewhere(&w, &shop, first));
    let payers = [&known[..], &[new]].concat();
    let from = w.router.log().len();
    messages(queue(&mut shop, &payers, share_all(&payers)).await);
    assert!(hook.fired());
    assert_eq!(asked(&w, from, "records?collection"), 1);
    assert_eq!(counters_read(&w, from), 1);
    assert_eq!(asked(&w, from, "/ops"), 1);
    for (to, version) in payers.iter().zip([3, 3, 3, 3, 3, 3, 3, 2]) {
        assert_eq!(counter(&w, &shop, to).await, version);
    }
}

/// Known and new counterparties in every turn of a call, with few new ones in each: one listing
/// serves all its turns.
#[tokio::test]
async fn test_many_lists_with_new_counterparties_in_every_turn_take_one_listing() {
    for new in [1, 3] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let payers = payers(&w, 16);
        let turns = payers.chunks(8);
        let known: Vec<_> = turns.flat_map(|turn| &turn[new..]).copied().collect();
        messages(queue(&mut shop, &known, share_all(&known)).await);
        let from = w.router.log().len();
        let answers = queue(&mut shop, &payers, change_all(&payers)).await;
        assert_eq!(messages(answers).len(), 16);
        assert_eq!(asked(&w, from, "records?collection"), 1);
        assert_eq!(counters_read(&w, from), 0);
        assert_eq!(asked(&w, from, "/ops"), 2);
    }
}

/// An earlier listing serves the first turn, which changes eight known lists. Each later turn has
/// three new counterparties and five lists that stay as they are: the first of them lists anew for
/// its three, and that listing serves the rest.
#[tokio::test]
async fn test_many_lists_with_new_counterparties_after_the_first_turn_take_one_listing() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let payers = payers(&w, 24);
    let (mut known, mut lists) = (Vec::new(), Vec::new());
    for (n, list) in share_all(&payers).into_iter().enumerate() {
        if n < 8 || n % 8 >= 3 {
            known.push(payers[n]);
            lists.push(list);
        }
    }
    messages(queue(&mut shop, &known, lists).await);
    let mut calls = change_all(&payers[..8]);
    calls.extend(share_all(&payers).split_off(8));
    let from = w.router.log().len();
    assert_eq!(messages(queue(&mut shop, &payers, calls).await).len(), 24);
    assert_eq!(asked(&w, from, "records?collection"), 1);
    assert_eq!(counters_read(&w, from), 0);
    assert_eq!(asked(&w, from, "/ops"), 3);
}

/// The listing a call uses has served its time before the last turn: that one lists anew, also for
/// a single counter.
#[tokio::test]
async fn test_many_lists_take_another_listing_once_theirs_has_served_its_time() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let payers = payers(&w, 16);
    messages(queue(&mut shop, &payers, share_all(&payers)).await);
    let mut calls = change_all(&payers[..9]);
    calls.extend(share_all(&payers).split_off(9));
    let mut call = ListsCall::new(calls);
    for listings in [0, 1] {
        let from = w.router.log().len();
        messages(shop.lists_turn(&mut call).await.unwrap());
        assert_eq!(asked(&w, from, "records?collection"), listings);
        assert_eq!(counters_read(&w, from), 0);
        assert_eq!(asked(&w, from, "/ops"), 1);
        w.clock.advance_ms(LISTS_REFRESH_MS);
    }
    assert!(call.is_done());
}

/// A listing serves the later calls for ten minutes, and after a longer pause the next call takes
/// one of its own. A withdrawal it decided that doesn't arrive goes again an hour after the end of
/// those ten minutes: never within an hour, and at most ten minutes after it (Paykit spec 8.4,
/// "Withdrawing a list").
#[tokio::test]
async fn test_many_lists_withdrawn_by_a_listing_go_again_an_hour_after_its_time() {
    for (pause, listings) in [
        (0, 0),
        (9 * MINUTE_MS, 0),
        (LISTS_REFRESH_MS - 1, 0),
        (LISTS_REFRESH_MS, 1),
        (3 * HOUR_MS, 1),
    ] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let to = share_with_contacts(&w, &mut shop, 4).await;
        w.clock.advance_ms(pause);
        let from = w.router.log().len();
        let sent = messages(queue(&mut shop, &to, withdraw_all(&to)).await);
        assert_eq!(asked(&w, from, "records?collection"), listings);
        undelivered(&mut shop, &sent[0]).await;
        // The withdrawal is as old as its listing, or made right after its own.
        let age = if listings == 0 { pause } else { 0 };
        for (wait, newest) in [(HOUR_MS + LISTS_REFRESH_MS - age - 1, 2), (1, 3)] {
            w.clock.advance_ms(wait);
            shop.receive(None).await.unwrap();
            let newest_now = counter(&w, &shop, &to[0]).await;
            assert_eq!(newest_now, newest, "after {pause} ms");
        }
    }
}

/// A call goes by an earlier listing, and one of its withdrawals is to be sent again. That one
/// reads its counter, so its next try goes exactly an hour later.
#[tokio::test]
async fn test_many_lists_withdrawal_that_read_its_counter_goes_again_in_an_hour() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let to = share_with_contacts(&w, &mut shop, 1).await;
    let sent = messages(queue(&mut shop, &to, withdraw_all(&to)).await);
    undelivered(&mut shop, &sent[0]).await;
    w.clock.advance_ms(HOUR_MS);
    let payers = payers(&w, 8);
    let mut call = ListsCall::new([share_all(&payers), withdraw_all(&to)].concat());
    messages(shop.lists_turn(&mut call).await.unwrap());
    let sent = messages(shop.lists_turn(&mut call).await.unwrap());
    assert!(call.is_done());
    undelivered(&mut shop, &sent[0]).await;
    for (wait, newest) in [(HOUR_MS - 1, 3), (1, 4)] {
        w.clock.advance_ms(wait);
        shop.receive(None).await.unwrap();
        assert_eq!(counter(&w, &shop, &to[0]).await, newest);
    }
}

/// The device clock alone jumped nine minutes ahead since the listing that decides a withdrawal.
/// Its hourly tries are over a day after it was made all the same, and the next goes a day after
/// the last (Paykit spec 8.4, "Withdrawing a list").
#[tokio::test]
async fn test_many_lists_withdrawn_go_again_hourly_for_no_longer_than_a_day() {
    let w = World::new();
    let on = store();
    let id = contacts_shop(&w, Arc::clone(&on)).await.app_id();
    let device = w.device_clock(w.clock.now_ms());
    let mut shop = w.load_on_clock(&w.bob, on, id, Arc::clone(&device)).await;
    let to = share_with_contacts(&w, &mut shop, 4).await;
    device.advance_ms(9 * MINUTE_MS);
    let sent = messages(queue(&mut shop, &to, withdraw_all(&to)).await);
    undelivered(&mut shop, &sent[0]).await;
    let pass = |ms| {
        w.clock.advance_ms(ms);
        device.advance_ms(ms);
    };
    pass(23 * HOUR_MS);
    shop.receive(None).await.unwrap();
    let retry = reserved(&shop, &to[0]).await;
    assert_eq!(retry.counter, 3);
    undelivered(&mut shop, &retry.msg_id).await;
    let after_the_day = HOUR_MS + MINUTE_MS;
    for (wait, newest) in [
        (after_the_day, 3),
        (24 * HOUR_MS - after_the_day - 1, 3),
        (1, 4),
    ] {
        pass(wait);
        shop.receive(None).await.unwrap();
        assert_eq!(counter(&w, &shop, &to[0]).await, newest);
    }
}

/// A call goes by a listing made in the last minutes of a withdrawal's day of hourly tries, and
/// that withdrawal is one of its lists. The read of its counter shows that the day is over, so it
/// stays as it is, and goes again a day after the last try.
#[tokio::test]
async fn test_many_lists_withdrawal_is_judged_again_by_the_read_of_its_counter() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let to = share_with_contacts(&w, &mut shop, 5).await;
    let sent = messages(queue(&mut shop, &to[..1], withdraw_all(&to[..1])).await);
    undelivered(&mut shop, &sent[0]).await;
    let last_try = 23 * HOUR_MS - 5 * MINUTE_MS;
    w.clock.advance_ms(last_try);
    shop.receive(None).await.unwrap();
    let retry = reserved(&shop, &to[0]).await;
    assert_eq!(retry.counter, 3);
    undelivered(&mut shop, &retry.msg_id).await;

    w.clock.advance_ms(HOUR_MS + 3 * MINUTE_MS);
    let payers = payers(&w, 4);
    messages(queue(&mut shop, &payers, share_all(&payers)).await);
    w.clock.advance_ms(4 * MINUTE_MS);
    let from = w.router.log().len();
    let sent = messages(queue(&mut shop, &to, withdraw_all(&to)).await);
    assert_eq!(asked(&w, from, "records?collection"), 0);
    assert_eq!(sent[0], retry.msg_id);
    for (wait, newest) in [(23 * HOUR_MS - 7 * MINUTE_MS - 1, 3), (1, 4)] {
        w.clock.advance_ms(wait);
        shop.receive(None).await.unwrap();
        assert_eq!(counter(&w, &shop, &to[0]).await, newest);
    }
}

/// Behind a batch without an answer, only a list whose counter is known is kept: one a listing
/// shows, while that one serves.
#[tokio::test]
async fn test_many_lists_behind_an_unanswered_batch_go_by_no_listing_past_its_time() {
    for (pause, kept) in [(9 * MINUTE_MS, true), (LISTS_REFRESH_MS, false)] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let to = share_with_contacts(&w, &mut shop, 4).await;
        let path = "/ops".to_owned();
        let unanswered = Fault::Unanswered { path, after: 0 };
        w.bob.dispatch().fail_next(unanswered);
        let mut calls = share_all(&payers(&w, 8));
        calls.extend(withdraw_all(&to));
        let mut call = ListsCall::new(calls);
        let first = errors(shop.lists_turn(&mut call).await.unwrap());
        assert_eq!(first.len(), 8);
        w.clock.advance_ms(pause);
        let behind = errors(shop.lists_turn(&mut call).await.unwrap());
        assert_eq!(behind.len(), 4);
        for (_, error) in behind {
            assert_eq!(error.kept_batch().is_some(), kept, "after {pause} ms");
        }
    }
}

/// The listing's ten minutes end while the store looks up the second of four counters. That one is
/// read now too, as the later ones are.
#[tokio::test]
async fn test_many_lists_read_a_counter_whose_lookup_outlasts_the_listing() {
    let w = World::new();
    let aging = AgingStore::at_second_read(&w, b"p/paykit/lhi/");
    let mut shop = contacts_shop(&w, Arc::clone(&aging) as Arc<dyn StateStore>).await;
    let to = share_with_contacts(&w, &mut shop, 4).await;
    aging.armed.store(true, Ordering::SeqCst);
    let from = w.router.log().len();
    messages(queue(&mut shop, &to, withdraw_all(&to)).await);
    assert!(!aging.armed.load(Ordering::SeqCst));
    assert_eq!(asked(&w, from, "records?collection"), 0);
    assert_eq!(counters_read(&w, from), 3);
}

/// A restored shop shares its lists again in two calls, and the second goes by the listing the first
/// made nine minutes before. The backup misses what went again until then, so none goes again within
/// an hour of the end of that listing's ten minutes, by when the second call was made (Paykit spec
/// 8.4, "Answering a list request").
#[tokio::test]
async fn test_many_lists_shared_after_a_restore_go_again_an_hour_after_their_listing() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    buyer.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = contacts_shop(&w, store()).await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let mut to = payers(&w, 7);
    to.push(w.alice_id());
    messages(queue(&mut shop, &to, share_all(&to)).await);
    let backup = shop.backup().await.unwrap();
    drop(shop);
    let (env, config) = (w.env(&w.bob, store()), PaykitConfig::default());
    let restored = Paykit::restore(env, config, &backup, w.rail.clone(), w.timer());
    let mut shop = restored.await.unwrap();
    // Each receive gives way to a call, so once one list is taken back the buyer's still isn't.
    let at = |to| shop.app().record_key(&target(&shop, to, 1)).unwrap();
    let records: Vec<_> = to.iter().map(at).collect();
    let taken_back = |key: &[u8; 32]| w.record_writes(&w.bob, key) == 2;
    while !records.iter().any(taken_back) {
        receive_while_called(&mut shop).await;
    }
    assert!(!taken_back(&records[7]));

    let mut calls = share_all(&to);
    let second = calls.split_off(4);
    messages(queue(&mut shop, &to[..4], calls).await);
    w.clock.advance_ms(9 * MINUTE_MS);
    let from = w.router.log().len();
    messages(queue(&mut shop, &to[4..], second).await);
    assert_eq!(asked(&w, from, "records?collection"), 0);
    assert_eq!(counters_read(&w, from), 0);
    shop.flush().await.unwrap();
    for (wait, repeats) in [(HOUR_MS + MINUTE_MS - 1, 0), (1, 1)] {
        w.clock.advance_ms(wait);
        let publisher = shop.app_id();
        request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        let newest = published(&shop, &buyer).await.pop().unwrap();
        assert_eq!((newest.version, newest.repeats), (version(2), repeats));
    }
}

/// The user has a withdrawal of unknown delivery sent again, after the account moved to a service
/// whose clock is a second behind. It keeps the time of the first one and is dated no earlier.
#[tokio::test]
async fn test_many_lists_withdrawal_sent_again_is_dated_no_earlier_than_the_first() {
    let w = World::new();
    let _buyer = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w, store()).await;
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    let first = shop.publish_list_to(alice, offered("lno1first"));
    first.await.unwrap();
    unknown_list(&w, &mut shop, alice, async |shop| {
        shop.withdraw_list_from(alice).await.unwrap();
    })
    .await;
    let unknown = shop.withdraw_list_from(alice).await.unwrap_err();
    let _next = moved(&w, w.bob.dispatch(), 2);
    w.clock.set_ms(w.clock.now_ms() - 1_000);
    follow(&mut shop).await;
    let again = ListCall::SendAgain {
        shown: unknown_shown(unknown),
        confirmed: UserConfirmed::new(),
    };
    shop.queue_list(again).await.unwrap();
    let withdraw = ListCall::Withdraw { recipient: alice };
    shop.queue_list(withdraw).await.unwrap();
}

/// A listing counts for the generation it was made in: after the account moved, the first call
/// for lists that have a counter there takes a listing of its own.
#[tokio::test]
async fn test_many_lists_listing_counts_for_its_generation() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let payers = payers(&w, 4);
    messages(queue(&mut shop, &payers, share_all(&payers)).await);
    let _next = moved(&w, w.bob.dispatch(), 2);
    follow(&mut shop).await;
    for (n, to) in payers.iter().enumerate() {
        let list = share(*to, &format!("lno1moved{n}"));
        shop.queue_list(list).await.unwrap();
    }
    for (calls, listings) in [(share_all as fn(&_) -> _, 1), (change_all, 0)] {
        let from = w.router.log().len();
        messages(queue(&mut shop, &payers, calls(&payers)).await);
        assert_eq!(asked(&w, from, "records?collection"), listings);
        assert_eq!(counters_read(&w, from), 0);
    }
}

/// A write of another copy during the listing ends it early, so it decides nothing. The counters
/// of these eight lists are read one by one, and the listing goes on for the next eight.
#[tokio::test]
async fn test_many_lists_counter_moved_during_the_listing_is_read_on_its_own() {
    let w = World::new();
    let (mut shop, hook, payers) = hooked(&w, 16).await;
    hook.after_read("records?collection", overtake(&w, &shop, &payers[5]).await);
    let from = w.router.log().len();
    let answers = queue(&mut shop, &payers, change_all(&payers)).await;
    assert!(hook.fired());
    assert_eq!(asked(&w, from, "records?collection"), 2);
    assert_eq!(counters_read(&w, from), 8);
    assert_eq!(asked(&w, from, "/ops"), 2);
    each_reserved_once(&w, &shop, &payers, Some(5), answers).await;
}

/// A counter that can't be trusted, one written by no publisher or not readable, holds only its
/// own counterparty's list (Paykit spec 8.4.1).
#[tokio::test]
async fn test_many_lists_counter_that_does_not_verify_holds_only_its_own() {
    for conflicting in [true, false] {
        let w = World::new();
        let (mut shop, _, payers) = hooked(&w, 6).await;
        break_counter(&w, &mut shop, &payers[2], conflicting).await;
        // An app that never published to a counterparty, and whose counter is there all the same.
        let strange = nobody(&w, "strange");
        let at = target(&shop, &strange, 1);
        inject_raw_value(&w.bob, "shop", &mut shop, &at, b"{}").await;
        let mut to = payers.clone();
        to.push(strange);
        let mut calls = change_all(&payers);
        calls.push(share(strange, "lno1strange"));
        let refused = errors(queue(&mut shop, &to, calls).await);
        let places: Vec<_> = refused.iter().map(|(place, _)| *place).collect();
        assert_eq!(places, [2, 6], "conflicting {conflicting}");
        // As a call for that counterparty alone.
        for (place, error) in refused {
            let alone = if place == 2 {
                share(to[2], "lno1changed2")
            } else {
                share(strange, "lno1strange")
            };
            assert_eq!(shop.queue_list(alone).await.unwrap_err(), error);
        }
    }
}

/// One refused for what it asks keeps no other from being made: a blocked counterparty, the own
/// identity, an endpoint offered to another counterparty in the same call.
#[tokio::test]
async fn test_many_lists_one_refused_leaves_the_others() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let payers = payers(&w, 7);
    shop.block(&payers[1]).await.unwrap();
    let own = shop.identity();
    let mut to = payers.clone();
    to[3] = own;
    let mut calls = share_all(&to);
    calls[5] = share_once(to[5], "lno1offer0");
    let answers = queue(&mut shop, &to, calls).await;
    let refused = errors(answers);
    let places: Vec<_> = refused.iter().map(|(place, _)| *place).collect();
    assert_eq!(places, [1, 3, 5]);
    assert!(matches!(
        refused[0].1.refusal(),
        Some(Refusal::HeldForUser(
            HeldForUserReason::CounterpartyBlocked(_)
        ))
    ));
    assert!(matches!(refused[1].1.refusal(), Some(Refusal::Usage(_))));
    assert!(matches!(
        refused[2].1.refusal(),
        Some(Refusal::EndpointReused { .. })
    ));
    assert_eq!(queued(&shop).await.len(), 4);

    // An endpoint taken back earlier in the call can be offered again, as after a single call:
    // whether or not the call has compared another list before.
    let to = [payers[6], payers[0], payers[5]];
    let mut calls = vec![share(to[0], "lno1other")];
    calls.extend(withdraw_all(&to[1..2]));
    calls.push(share_once(to[2], "lno1offer0"));
    let refused = errors(queue(&mut shop, &to, calls).await);
    assert!(refused.is_empty(), "{refused:?}");
    let to = [payers[5], payers[0]];
    let mut calls = withdraw_all(&to[..1]);
    calls.push(share_once(to[1], "lno1offer0"));
    let refused = errors(queue(&mut shop, &to, calls).await);
    assert!(refused.is_empty(), "{refused:?}");
}

/// Two calls for one counterparty follow each other as two single calls do: a list and then its
/// withdrawal leave nothing to send, and a withdrawal and then a list send the list.
#[tokio::test]
async fn test_many_lists_twice_for_one_counterparty_follow_each_other() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let payers = payers(&w, 6);
    let (first, second) = (payers[0], payers[1]);
    let withdraw = |recipient| ListCall::Withdraw { recipient };
    let mut calls = share_all(&payers);
    calls.push(withdraw(first));
    calls.push(withdraw(second));
    calls.push(share(second, "lno1again"));
    let mut to = payers.clone();
    to.extend([first, second, second]);
    let mut answers = queue(&mut shop, &to, calls).await;
    let last = answers.pop().unwrap().answer.unwrap().unwrap();
    let queued = shop.app().queued_messages("paykit").await.unwrap();
    assert!(!queued.iter().any(|message| message.to == first));
    let to_second: Vec<_> = queued.iter().filter(|one| one.to == second).collect();
    assert_eq!(to_second.len(), 1);
    assert_eq!(to_second[0].msg_id, last);
}

/// Lists that didn't leave yet are taken back and nothing is sent for them, also one that the
/// same call queued after it had looked for others.
#[tokio::test]
async fn test_many_lists_withdrawn_before_they_left_are_taken_back() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let payers = payers(&w, 12);
    let (new, shared) = payers.split_last().unwrap();
    messages(queue(&mut shop, shared, share_all(shared)).await);
    assert_eq!(queued(&shop).await.len(), 11);

    // The first turn withdraws some and shares with the new one, a later one withdraws that.
    let mut to = vec![shared[0], *new];
    to.extend(&shared[1..]);
    to.push(*new);
    let mut calls = withdraw_all(&to);
    calls[1] = share(*new, "lno1new");
    for answer in queue(&mut shop, &to, calls).await {
        assert!(answer.answer.is_ok(), "{answer:?}");
    }
    assert!(queued(&shop).await.is_empty());
}

/// A batch without an answer is kept for its eight lists, and the later ones are kept behind it
/// with no request. Until it is decided no further version is signed for any of them, after a
/// restart either. Then the same calls find each list signed once.
#[tokio::test]
async fn test_many_lists_unanswered_wait_once_and_go_later() {
    for applied in [true, false] {
        let w = World::new();
        let base = store();
        let mut shop = contacts_shop(&w, Arc::clone(&base)).await;
        let payers = payers(&w, 20);
        messages(queue(&mut shop, &payers, share_all(&payers)).await);
        let path = "/ops".to_owned();
        w.bob.dispatch().fail_next(if applied {
            Fault::LoseAnswer { path }
        } else {
            Fault::Unanswered { path, after: 0 }
        });
        let from = w.router.log().len();
        let refused = errors(queue(&mut shop, &payers, change_all(&payers)).await);
        let kept = |(_, error): &(usize, PaykitError)| error.kept_batch().unwrap();
        let batches: Vec<_> = refused.iter().map(kept).collect();
        assert_eq!(batches.len(), 20, "applied {applied}");
        assert_eq!(batches[..8], [batches[0]; 8]);
        assert_eq!(BTreeSet::from_iter(batches).len(), 3);
        assert_eq!(asked(&w, from, "/ops"), 1, "applied {applied}");

        let id = shop.app_id();
        for restarted in [false, true] {
            if restarted {
                drop(shop);
                shop = load(&w, &w.bob, Arc::clone(&base), id).await;
            }
            let from = w.router.log().len();
            let refused = errors(queue(&mut shop, &payers, change_all(&payers)).await);
            assert_eq!(refused.len(), 20, "restarted {restarted}");
            assert_eq!(asked(&w, from, "/ops"), 0, "restarted {restarted}");
        }
        shop.send_kept().await.unwrap();
        send_kept(&mut shop).await;
        let answers = queue(&mut shop, &payers, change_all(&payers)).await;
        each_reserved_once(&w, &shop, &payers, None, answers).await;
    }
}

/// A kept batch is refused as a whole when another copy moved one of its eight counters before
/// it went. Each of its lists is then owed anew, and the same calls or a receive bring them all.
#[tokio::test]
async fn test_many_lists_in_a_kept_batch_refused_later_all_go_anew() {
    for by_receive in [true, false] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let payers = payers(&w, 8);
        messages(queue(&mut shop, &payers, share_all(&payers)).await);
        let moves = overtake(&w, &shop, &payers[5]).await;
        let path = "/ops".to_owned();
        w.bob
            .dispatch()
            .fail_next(Fault::Unanswered { path, after: 0 });
        let refused = errors(queue(&mut shop, &payers, change_all(&payers)).await);
        assert_eq!(refused.len(), 8);
        moves();
        shop.send_kept().await.unwrap();
        if by_receive {
            for _ in 0..4 {
                shop.receive(None).await.unwrap();
            }
            for (place, to) in payers.iter().enumerate() {
                let above = if place == 5 { 3 } else { 2 };
                assert_eq!(counter(&w, &shop, to).await, above, "list {place}");
            }
        }
        let answers = queue(&mut shop, &payers, change_all(&payers)).await;
        each_reserved_once(&w, &shop, &payers, Some(5), answers).await;
    }
}

/// A shop with a list for each of seven counterparties, still queued, and one that reached alice,
/// loaded again on a store that has `fault`. With it the eight, alice last, and the calls that
/// change the seven lists and take back hers.
async fn shop_to_fail(
    w: &World,
    base: &Arc<dyn StateStore>,
    fault: StoreFault,
) -> (Paykit, Arc<FaultStore>, Vec<[u8; 32]>, Vec<ListCall>) {
    let mut shop = shop_with_alice(w, Arc::clone(base)).await;
    let mut to = payers(w, 7);
    messages(queue(&mut shop, &to, share_all(&to)).await);
    let mut calls = change_all(&to);
    calls.extend(withdraw_all(&[w.alice_id()]));
    to.push(w.alice_id());
    let id = shop.app_id();
    drop(shop);
    let faulty = Arc::new(FaultStore::new(Arc::clone(base), fault));
    let fails = Arc::clone(&faulty) as Arc<dyn StateStore>;
    let shop = load(w, &w.bob, fails, id).await;
    (shop, faulty, to, calls)
}

/// Change seven lists and take back one that arrived with the shop's store stopping at `fault`,
/// go on from what was committed, and make the same calls again. Returns whether the fault was
/// hit.
async fn stop_and_queue_again(fault: StoreFault) -> bool {
    let w = World::new();
    let base = store();
    let (mut stopping, faulty, to, calls) = shop_to_fail(&w, &base, fault).await;
    let id = stopping.app_id();
    let mut call = ListsCall::new(calls.clone());
    let _ = stopping.lists_turn(&mut call).await;
    let hit = faulty.stopped();
    drop(stopping);

    let mut shop = load(&w, &w.bob, base, id).await;
    shop.send_kept().await.unwrap();
    let answers = queue(&mut shop, &to, calls).await;
    each_reserved_once(&w, &shop, &to, None, answers).await;
    hit
}

/// The app stops before or after each commit of a call for eight lists, also with the batch sent
/// and its answer not stored: each counterparty gets one new version.
#[tokio::test]
async fn test_many_lists_reserve_each_once_after_a_crash_at_every_commit() {
    let points = every_commit(stop_and_queue_again).await;
    assert!(
        points > 6,
        "the choices, what arrived, the batch, its answer and the withdrawal: {points}"
    );
}

/// A commit of a call for eight lists fails, each in turn, and the store then works again. The
/// choices are stored together, so none is without the others, and nothing is sent for them. Only
/// what is about the withdrawal alone fails alone. The same calls then make one version of each.
#[tokio::test]
async fn test_many_lists_failed_commit_fails_those_it_was_for() {
    let mut failed = Vec::new();
    for n in 1.. {
        let w = World::new();
        let base = store();
        let fault = StoreFault::FailBefore(n);
        let (mut shop, faulty, to, calls) = shop_to_fail(&w, &base, fault).await;
        let from = w.router.log().len();
        let answers = queue(&mut shop, &to, calls.clone()).await;
        if faulty.commits() < n {
            assert!(errors(answers).is_empty());
            break;
        }
        let places: Vec<_> = errors(answers).iter().map(|(place, _)| *place).collect();
        failed.push((places, asked(&w, from, "/ops")));
        shop.send_kept().await.unwrap();
        let answers = queue(&mut shop, &to, calls).await;
        each_reserved_once(&w, &shop, &to, None, answers).await;
    }
    let all: Vec<_> = (0..8).collect();
    assert_eq!(failed[0], (all, 0), "{failed:?}");
    assert!(failed.contains(&(vec![7], 1)), "{failed:?}");

    // A list that is as it was has nothing to store, and is answered.
    let w = World::new();
    let (mut shop, faulty, to, mut calls) = shop_to_fail(&w, &store(), StoreFault::None).await;
    calls[0] = share_all(&to).remove(0);
    faulty.fail_put_once(b"p/paykit/lrec/");
    let failed = errors(queue(&mut shop, &to, calls).await);
    let places: Vec<_> = failed.iter().map(|(place, _)| *place).collect();
    assert_eq!(places, (1..8).collect::<Vec<_>>());
}

/// The shop's Dispatch, whose answer to an operation batch never comes. The batch `arrives` all
/// the same, or doesn't.
struct NoAnswer {
    inner: Arc<dyn Transport>,
    arrives: bool,
    /// Whether an answer is to be lost, after those of `passes` batches.
    armed: AtomicBool,
    passes: AtomicUsize,
}

impl Transport for NoAnswer {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let armed = request.path_and_query.ends_with("/ops") && self.armed.load(Ordering::SeqCst);
        let passes = armed && self.passes.load(Ordering::SeqCst) > 0;
        if passes {
            self.passes.fetch_sub(1, Ordering::SeqCst);
        }
        let lost = armed && !passes && self.armed.swap(false, Ordering::SeqCst);
        Box::pin(async move {
            if lost && !self.arrives {
                return std::future::pending().await;
            }
            let answer = self.inner.send(request).await;
            if lost {
                return std::future::pending().await;
            }
            answer
        })
    }
}

/// Drop the next turn of `call` while its batch is on its way.
async fn drop_turn(shop: &mut Paykit, through: &NoAnswer, call: &mut ListsCall) {
    through.armed.store(true, Ordering::SeqCst);
    drop_turn_once(shop, call, || !through.armed.load(Ordering::SeqCst)).await;
}

/// Drop the next turn of `call` where it waits once `stuck` holds.
async fn drop_turn_once(shop: &mut Paykit, call: &mut ListsCall, stuck: impl Fn() -> bool) {
    let waits = async {
        while !stuck() {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        biased;
        made = shop.lists_turn(call) => panic!("{made:?}"),
        () = waits => {}
    }
}

/// A call for eight lists is dropped while its batch is on its way, which reached the Dispatch or
/// didn't. The app goes on, and the same calls make one version of each.
#[tokio::test]
async fn test_many_lists_dropped_with_the_batch_on_its_way_go_once() {
    for arrives in [true, false] {
        let w = World::new();
        let base = store();
        let (shop, _, to, calls) = shop_to_fail(&w, &base, StoreFault::None).await;
        let id = shop.app_id();
        drop(shop);
        let through = Arc::new(NoAnswer {
            inner: Arc::clone(&w.router) as Arc<dyn Transport>,
            arrives,
            armed: AtomicBool::new(false),
            passes: AtomicUsize::new(0),
        });
        let transport = Arc::clone(&through) as Arc<dyn Transport>;
        let mut shop = w.load_with_transport(&w.bob, base, id, transport).await;
        let mut call = ListsCall::new(calls.clone());
        drop_turn(&mut shop, &through, &mut call).await;
        shop.send_kept().await.unwrap();
        let answers = queue(&mut shop, &to, calls).await;
        each_reserved_once(&w, &shop, &to, None, answers).await;
    }
}

/// A turn dropped while a batch is on its way still tells what it had decided, each in its place:
/// a list sent again in a batch of its own before, and one refused. So does the call after a
/// refused batch, once the lists of that go alone.
#[tokio::test]
async fn test_many_lists_dropped_turn_tells_what_was_decided() {
    let w = World::new();
    let _buyer = w.wallet("wallet").await;
    let base = store();
    let mut shop = contacts_shop(&w, Arc::clone(&base)).await;
    let to = payers(&w, 5);
    let mut calls = share_all(&to);
    calls[2] = share_once(to[2], "lno1offer0");
    calls.insert(1, send_again_to_alice(&w, &mut shop).await);
    let id = shop.app_id();
    drop(shop);
    let through = Arc::new(NoAnswer {
        inner: Arc::clone(&w.router) as Arc<dyn Transport>,
        arrives: true,
        armed: AtomicBool::new(false),
        passes: AtomicUsize::new(0),
    });
    let transport = Arc::clone(&through) as Arc<dyn Transport>;
    let mut shop = w.load_with_transport(&w.bob, base, id, transport).await;
    let refused = |answer: &Option<ListAnswer>| {
        let error = answer.as_ref().and_then(|one| one.answer.as_ref().err());
        let refusal = error.and_then(PaykitError::refusal);
        matches!(refusal, Some(Refusal::EndpointReused { .. }))
    };

    let mut call = ListsCall::new(calls);
    assert!(call.decided().is_empty());
    through.passes.store(1, Ordering::SeqCst);
    drop_turn(&mut shop, &through, &mut call).await;
    let decided = call.decided();
    let again = reserved(&shop, &w.alice_id()).await.msg_id;
    let sent = decided[1].clone().unwrap();
    assert_eq!(
        (sent.recipient, sent.answer),
        (w.alice_id(), Ok(Some(again)))
    );
    assert!(refused(&decided[3]), "{decided:?}");
    let left: Vec<_> = decided.iter().map(Option::is_none).collect();
    assert_eq!(left, [true, false, true, false, true, true]);
    shop.send_kept().await.unwrap();

    let mut calls = change_all(&to);
    calls[2] = share_once(to[2], "lno1changed0");
    let moves = overtake(&w, &shop, &to[3]).await;
    moves();
    let mut call = ListsCall::new(calls);
    assert!(shop.lists_turn(&mut call).await.unwrap().is_empty());
    for gone in 0..2 {
        let decided = call.decided();
        assert!(refused(&decided[2 - gone]), "{decided:?}");
        assert_eq!(decided.iter().flatten().count(), 1);
        if gone == 0 {
            messages(shop.lists_turn(&mut call).await.unwrap());
        }
    }
    drop_turn(&mut shop, &through, &mut call).await;
    let decided = call.decided();
    assert!(refused(&decided[1]), "{decided:?}");
    assert_eq!(decided.iter().flatten().count(), 1);
}

/// The Dispatch refuses the app, and the turn is dropped while the app looks up whether the user
/// removed it: each list has the refusal as its answer already.
#[tokio::test]
async fn test_many_lists_dropped_turn_tells_what_the_dispatch_refused() {
    let w = World::new();
    let base = store();
    let shop = contacts_shop(&w, Arc::clone(&base)).await;
    let id = shop.app_id();
    drop(shop);
    let homeserver = SilentHomeserver::new(&w);
    let reads = Arc::clone(&homeserver) as Arc<dyn HomeserverReader>;
    let mut shop = w.load_with_homeserver(&w.bob, base, id, reads).await;
    let to = payers(&w, 5);
    messages(queue(&mut shop, &to, share_all(&to)).await);

    w.bob.dispatch().revoke(id).unwrap();
    homeserver.silence(Some(w.bob_id()));
    let mut call = ListsCall::new(change_all(&to));
    let looks_up = || homeserver.asked.load(Ordering::SeqCst) > 0;
    drop_turn_once(&mut shop, &mut call, looks_up).await;
    let decided = call.decided().into_iter().flatten();
    let refused = decided.filter(|one| one.answer.is_err());
    let refused: Vec<_> = refused.map(|one| one.recipient).collect();
    assert_eq!(refused, to);
}

/// While a write of an earlier call still gets no answer, a call for many tries that once more,
/// not once for each counterparty. None of its lists is kept, and the same calls again go.
#[tokio::test]
async fn test_many_lists_behind_an_earlier_write_wait_once() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let payers = payers(&w, 12);
    messages(queue(&mut shop, &payers, share_all(&payers)).await);
    for _ in 0..2 {
        let path = "/ops".to_owned();
        w.bob
            .dispatch()
            .fail_next(Fault::Unanswered { path, after: 0 });
    }
    let earlier = shop.keep_peer(&nobody(&w, "earlier")).await.unwrap_err();
    assert!(earlier.kept_batch().is_some());
    let from = w.router.log().len();
    let refused = errors(queue(&mut shop, &payers, change_all(&payers)).await);
    assert_eq!(asked(&w, from, "/ops"), 1);
    assert_eq!(refused.len(), 12);
    for (_, error) in &refused {
        assert_eq!(error.kept_batch(), None, "{error:?}");
    }

    messages(queue(&mut shop, &payers, change_all(&payers)).await);
}

/// While the own Dispatch can't be reached the call waits for it as often as a call for one
/// does. Every choice is stored, so a later receive brings each what it is owed.
#[tokio::test]
async fn test_many_lists_without_a_dispatch_wait_no_longer_than_one() {
    let mut made = Vec::new();
    for count in [1, 20] {
        let w = World::new();
        let (mut shop, _, payers) = hooked(&w, count).await;
        w.router.remove(BOB_ORIGIN);
        let from = w.router.log().len();
        let refused = errors(queue(&mut shop, &payers, change_all(&payers)).await);
        assert_eq!(refused.len(), count);
        made.push(w.router.log().len() - from);
        w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
        for _ in 0..4 {
            shop.receive(None).await.unwrap();
        }
        for to in &payers {
            assert_eq!(counter(&w, &shop, to).await, 2);
        }
    }
    assert!(made[1] <= made[0], "{made:?}");
}

/// Once a batch gets no answer the call asks the Dispatch nothing more, also not for the
/// counters no listing showed: the lists on those have that reason, and a later call brings them.
/// Whatever else waits for the wallet goes between two turns all the same. A store that can't
/// tell what became of the batch changes nothing of that.
#[tokio::test]
async fn test_many_lists_unanswered_ask_nothing_more_between_other_calls() {
    let w = World::new();
    let faulty = Arc::new(FaultStore::new(store(), StoreFault::None));
    let on = Arc::clone(&faulty) as Arc<dyn StateStore>;
    let (mut shop, hook, payers) = hooked_on(&w, on, 20).await;
    // A write of another copy ends the listing early, so the first eight are read one by one.
    hook.after_read("records?collection", overtake(&w, &shop, &payers[5]).await);
    let path = "/ops".to_owned();
    w.bob
        .dispatch()
        .fail_next(Fault::Unanswered { path, after: 0 });
    let mut call = ListsCall::new(change_all(&payers));
    let first = errors(shop.lists_turn(&mut call).await.unwrap());
    assert!(hook.fired());
    assert_eq!(first.len(), 8);
    assert!(first.iter().all(|(_, one)| one.kept_batch().is_some()));
    let batch = b64(&first[0].1.kept_batch().unwrap());
    let from = w.router.log().len();
    let mut turns = 0;
    while !call.is_done() {
        assert!(!shop.admits(&payers[0]).await.unwrap());
        faulty.fail_get(format!("opq/{batch}").as_bytes(), 0);
        for (_, error) in errors(shop.lists_turn(&mut call).await.unwrap()) {
            assert!(matches!(error, PaykitError::Client(_)), "{error:?}");
            assert_eq!(error.kept_batch(), None);
        }
        assert!(!faulty.withdraw_failing_get());
        turns += 1;
    }
    assert_eq!((turns, w.router.log().len()), (2, from));
    shop.send_kept().await.unwrap();
    let answers = queue(&mut shop, &payers, change_all(&payers)).await;
    each_reserved_once(&w, &shop, &payers, Some(5), answers).await;
}

/// The Dispatch refuses the listing of the counters, for now or for good: every list has that
/// answer after one request, and no counter is asked for on its own.
#[tokio::test]
async fn test_many_lists_refused_listing_ends_the_call_with_one_request() {
    for code in [ErrorCode::RateLimited, ErrorCode::PermissionMissing] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let payers = payers(&w, 20);
        w.bob.dispatch().fail_next(Fault::Error {
            path: "records?collection".into(),
            code,
            current: serde_json::Value::Null,
        });
        let from = w.router.log().len();
        let refused = errors(queue(&mut shop, &payers, share_all(&payers)).await);
        assert_eq!(asked(&w, from, "records?collection"), 1);
        assert_eq!(w.router.log().len(), from + 1, "{code:?}");
        assert_eq!(refused.len(), 20);
        for (_, error) in refused {
            let PaykitError::Client(error) = error else {
                panic!("{error:?}");
            };
            assert_eq!(error.code(), Some(code));
        }
        messages(queue(&mut shop, &payers, share_all(&payers)).await);
    }
}

/// The Dispatch goes away after it refused a batch: the first list that goes alone finds that
/// out, and no other waits for it again.
#[tokio::test]
async fn test_many_lists_that_go_alone_wait_for_no_dispatch_twice() {
    let w = World::new();
    let (mut shop, hook, payers) = hooked(&w, 8).await;
    hook.after_read("/directory", overtake(&w, &shop, &payers[5]).await);
    let mut call = ListsCall::new(change_all(&payers));
    assert!(shop.lists_turn(&mut call).await.unwrap().is_empty());
    assert!(hook.fired());
    w.router.remove(BOB_ORIGIN);
    assert_eq!(errors(shop.lists_turn(&mut call).await.unwrap()).len(), 1);
    let from = w.router.log().len();
    let mut refused = 1;
    while !call.is_done() {
        refused += errors(shop.lists_turn(&mut call).await.unwrap()).len();
    }
    assert_eq!((refused, w.router.log().len()), (8, from));
}

/// Other calls change what counterparties are to have whose batch was refused, before their lists
/// go alone. Each later choice stands, and its message is the answer only of one that asked for the
/// same: a host would take a list that arrived for the withdrawal it asked for.
#[tokio::test]
async fn test_many_lists_that_go_alone_replace_no_later_choice() {
    let w = World::new();
    let mut alice = w.wallet("wallet").await;
    alice.app_mut().invite(&w.bob_id()).await.unwrap();
    let (mut shop, hook, mut payers) = hooked(&w, 8).await;
    // Her list left the shop, so her withdrawal has a version of its own.
    payers[1] = w.alice_id();
    let hers = shop.queue_list(share(payers[1], "lno1first"));
    hers.await.unwrap();
    shop.flush().await.unwrap();
    hook.after_read("/directory", overtake(&w, &shop, &payers[5]).await);
    let mut calls = change_all(&payers);
    let withdraw = |n: usize| ListCall::Withdraw {
        recipient: payers[n],
    };
    calls[1] = withdraw(1);
    let same = calls[3].clone();
    let mut call = ListsCall::new(calls);
    assert!(shop.lists_turn(&mut call).await.unwrap().is_empty());
    assert!(hook.fired());
    let later = [
        share(payers[0], "lno1later0"),
        share(payers[1], "lno1later1"),
        withdraw(2),
        same,
    ];
    for later in later {
        shop.queue_list(later).await.unwrap();
    }
    for (n, payer) in payers[..4].iter().enumerate() {
        let from = w.router.log().len();
        let answer = shop.lists_turn(&mut call).await.unwrap().remove(0);
        assert_eq!(answer.recipient, *payer);
        if n == 3 {
            let msg_id = reserved(&shop, payer).await.msg_id;
            assert_eq!(answer.answer, Ok(Some(msg_id)));
        } else {
            let conflict = matches!(answer.answer, Err(PaykitError::Conflict(_)));
            assert!(conflict, "{n}: {answer:?}");
        }
        assert_eq!(w.router.log().len(), from);
        // The one withdrawn since had a list that never left, so it needed no other version.
        assert_eq!(counter(&w, &shop, payer).await, if n == 2 { 1 } else { 2 });
    }
}

/// Alice's list ended with its delivery unknown: the call that sends it again.
async fn send_again_to_alice(w: &World, shop: &mut Paykit) -> ListCall {
    let alice = w.alice_id();
    shop.app_mut().invite(&alice).await.unwrap();
    unknown_list(w, shop, alice, async |shop| {
        let first = shop.publish_list_to(alice, offered("lno1first"));
        first.await.unwrap();
    })
    .await;
    let again = shop.publish_list_to(alice, offered("lno1first")).await;
    ListCall::SendAgain {
        shown: unknown_shown(again.unwrap_err()),
        confirmed: UserConfirmed::new(),
    }
}

/// A list the user has sent again, and a withdrawal that never arrived and is due again, wait
/// with the others once a batch got no answer: neither asks anything, and a later receive sends
/// it.
#[tokio::test]
async fn test_many_lists_sent_again_ask_nothing_after_an_unanswered_batch() {
    for withdrawn in [false, true] {
        let w = World::new();
        let _buyer = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        let alice = w.alice_id();
        let again = if withdrawn {
            shop.app_mut().invite(&alice).await.unwrap();
            let first = shop.publish_list_to(alice, offered("lno1first"));
            first.await.unwrap();
            give_up_withdrawal(&mut shop, alice).await;
            shop.receive(None).await.unwrap();
            w.clock.advance_ms(HOUR_MS);
            ListCall::Withdraw { recipient: alice }
        } else {
            send_again_to_alice(&w, &mut shop).await
        };
        let mut calls = share_all(&payers(&w, 8));
        calls.push(again);
        let path = "/ops".to_owned();
        w.bob
            .dispatch()
            .fail_next(Fault::Unanswered { path, after: 0 });
        let mut call = ListsCall::new(calls);
        assert_eq!(errors(shop.lists_turn(&mut call).await.unwrap()).len(), 8);
        let from = w.router.log().len();
        assert_eq!(errors(shop.lists_turn(&mut call).await.unwrap()).len(), 1);
        assert_eq!((call.is_done(), w.router.log().len()), (true, from));
        let waiting = shop.lists_waiting_to_send_again().await.unwrap();
        assert_eq!(waiting.contains(&alice), !withdrawn);
        shop.send_kept().await.unwrap();
        shop.receive(None).await.unwrap();
        assert!(shop.lists_waiting_to_send_again().await.unwrap().is_empty());
        let above = if withdrawn { 3 } else { 2 };
        assert_eq!(counter(&w, &shop, &alice).await, above);
    }
}

/// Another copy of the shop publishes to a counterparty between two turns: the list the user has
/// sent again to it goes above that version, as in a call of its own. So does the withdrawal of a
/// list that never left this copy, which has nothing to send only by the counter as it is then:
/// without that one the withdrawal stays owed.
#[tokio::test]
async fn test_many_lists_go_above_a_version_made_between_two_turns() {
    for (withdrawn, unread) in [(false, false), (true, false), (true, true)] {
        let w = World::new();
        let _buyer = w.wallet("wallet").await;
        let mut shop = contacts_shop(&w, store()).await;
        let alice = w.alice_id();
        let withdrawal = ListCall::Withdraw { recipient: alice };
        let last = if withdrawn {
            let unsent = shop.queue_list(share(alice, "lno1first"));
            unsent.await.unwrap();
            withdrawal.clone()
        } else {
            send_again_to_alice(&w, &mut shop).await
        };
        let mut calls = share_all(&payers(&w, 8));
        calls.push(last);
        let mut call = ListsCall::new(calls);
        let from = w.router.log().len();
        assert_eq!(messages(shop.lists_turn(&mut call).await.unwrap()).len(), 8);
        assert_eq!(asked(&w, from, "records?collection"), 1);
        let moves = overtake(&w, &shop, &alice).await;
        moves();
        if unread {
            w.bob.dispatch().fail_next(Fault::Error {
                path: "/records/".into(),
                code: ErrorCode::RateLimited,
                current: serde_json::Value::Null,
            });
            assert_eq!(errors(shop.lists_turn(&mut call).await.unwrap()).len(), 1);
            assert!(call.is_done());
            call = ListsCall::new([withdrawal]);
        }
        messages(shop.lists_turn(&mut call).await.unwrap());
        assert!(call.is_done());
        assert_eq!(counter(&w, &shop, &alice).await, 3);
    }
}

/// Another of the user's apps blocks a counterparty between two turns. The turn after the deny
/// list is due reads it, once for the rest of the call, and refuses that one. Nothing is stored
/// for it, so no list goes after the unblock before the host asks again (Paykit spec 8.4,
/// "Blocked counterparties").
#[tokio::test]
async fn test_many_lists_refuse_one_blocked_between_two_turns() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let scopes = AppScopes::new().manage_contacts().build().unwrap();
    let mut other = w.join(&w.bob, "other", scopes).await;
    let to = payers(&w, 20);
    let mut call = ListsCall::new(share_all(&to));
    let first = shop.lists_turn(&mut call).await.unwrap();
    assert_eq!(messages(first).len(), 8);

    other.block(&to[9]).await.unwrap();
    w.clock.advance_ms(LISTS_REFRESH_MS);
    let from = w.router.log().len();
    let mut answers = Vec::new();
    while !call.is_done() {
        answers.extend(shop.lists_turn(&mut call).await.unwrap());
    }
    assert_eq!(asked(&w, from, "/allow"), 1);
    let refused = answers.remove(1);
    assert_eq!(refused.recipient, to[9]);
    assert!(matches!(
        refused.answer.unwrap_err().refusal(),
        Some(Refusal::HeldForUser(
            HeldForUserReason::CounterpartyBlocked(_)
        ))
    ));
    assert_eq!(messages(answers).len(), 11);

    other.unblock(&to[9]).await.unwrap();
    w.clock.advance_ms(LISTS_REFRESH_MS);
    shop.receive(None).await.unwrap();
    let at = shop.app().record_key(&target(&shop, &to[9], 1)).unwrap();
    assert!(w.bob.dispatch().record(&at).is_none());
}

/// The copy of the deny list gets due between two new lists of a turn. They share the one look of
/// the turn all the same: it isn't read again before the next turn.
#[tokio::test]
async fn test_many_lists_of_a_turn_share_one_look_at_the_deny_list() {
    let w = World::new();
    let aging = AgingStore::at_second_read(&w, b"p/paykit/lrec/");
    let mut shop = contacts_shop(&w, Arc::clone(&aging) as Arc<dyn StateStore>).await;
    shop.allow_list().await.unwrap();
    let mut call = ListsCall::new(share_all(&payers(&w, 24)));
    for looks in [0, 1, 1] {
        aging.armed.store(true, Ordering::SeqCst);
        let from = w.router.log().len();
        messages(shop.lists_turn(&mut call).await.unwrap());
        assert!(!aging.armed.load(Ordering::SeqCst));
        assert_eq!(asked(&w, from, "/allow"), looks);
    }
    assert!(call.is_done());
}

/// The store fails at any read of the time of the copy, while the turn's look finds no Dispatch
/// or after it: the look has one outcome, which every new list of the turn has as its answer.
#[tokio::test]
async fn test_many_lists_of_a_turn_share_what_failed_at_the_deny_list() {
    let mut kinds = Vec::new();
    for after in 0..4 {
        let w = World::new();
        let faulty = Arc::new(FaultStore::new(store(), StoreFault::None));
        let mut shop = contacts_shop(&w, Arc::clone(&faulty) as Arc<dyn StateStore>).await;
        w.clock.advance_ms(LISTS_REFRESH_MS);
        w.router.remove(BOB_ORIGIN);
        faulty.fail_get(b"p/paykit/lr", after);
        let mut call = ListsCall::new(share_all(&payers(&w, 8)));
        let refused = errors(shop.lists_turn(&mut call).await.unwrap());
        assert_eq!(refused.len(), 8);
        for (place, error) in &refused {
            assert_eq!(*error, refused[0].1, "failing read {after}, list {place}");
        }
        kinds.push(refused[0].1.refusal().is_some());
    }
    // The failure of the look itself, and with the store well the refusal it came to.
    assert_eq!((kinds.first(), kinds.last()), (Some(&false), Some(&true)));
}

/// The look finds no Dispatch, and the store then fails to drop the time of the copy, which so
/// stays known and due. The Dispatch is lost for the call all the same: no turn asks it again.
#[tokio::test]
async fn test_many_lists_wait_once_when_the_store_fails_after_the_deny_list() {
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut shop = contacts_shop(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    w.clock.advance_ms(LISTS_REFRESH_MS);
    w.router.remove(BOB_ORIGIN);
    lists.fail_forgetting_once();
    let from = w.router.log().len();
    let mut call = ListsCall::new(share_all(&payers(&w, 16)));
    while !call.is_done() {
        let refused = errors(shop.lists_turn(&mut call).await.unwrap());
        assert_eq!(refused.len(), 8);
        assert!(refused.iter().all(|(_, one)| *one == refused[0].1));
        assert_eq!(w.router.log().len(), from + 1);
    }
}

/// The Dispatch goes away between two turns, and the deny list is due. The call waits for it
/// once: every new list is refused without a copy to judge by, and the withdrawals beside them
/// ask nothing either.
#[tokio::test]
async fn test_many_lists_wait_once_for_a_deny_list_that_is_due() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let to = payers(&w, 20);
    let mut calls = share_all(&to);
    calls.splice(12..12, withdraw_all(&to[..4]));
    let mut call = ListsCall::new(calls);
    let first = shop.lists_turn(&mut call).await.unwrap();
    assert_eq!(messages(first).len(), 8);
    w.clock.advance_ms(LISTS_REFRESH_MS);
    w.router.remove(BOB_ORIGIN);
    let from = w.router.log().len();
    let mut refused = Vec::new();
    while !call.is_done() {
        refused.extend(errors(shop.lists_turn(&mut call).await.unwrap()));
        assert_eq!(w.router.log().len(), from + 1);
    }
    assert_eq!(refused.len(), 16);
    // The new lists of the turn that looked, and all others once the Dispatch is lost.
    for (place, (_, error)) in refused.iter().enumerate() {
        let not_now = matches!(error.refusal(), Some(Refusal::NotNow(_)));
        assert_eq!(not_now, place < 4, "{place}: {error:?}");
    }
}

/// The Dispatch is gone from the start, and the deny list gets due between two turns. The first
/// turn's wait is the only one: the second takes no new list on the old copy, and stores none.
#[tokio::test]
async fn test_many_lists_without_a_dispatch_take_none_once_the_deny_list_is_due() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    shop.receive(None).await.unwrap();
    let to = payers(&w, 16);
    let mut call = ListsCall::new(share_all(&to));
    w.router.remove(BOB_ORIGIN);
    let from = w.router.log().len();
    let first = errors(shop.lists_turn(&mut call).await.unwrap());
    w.clock.advance_ms(LISTS_REFRESH_MS);
    let second = errors(shop.lists_turn(&mut call).await.unwrap());
    assert_eq!((first.len(), second.len()), (8, 8));
    assert!(second.iter().all(|(_, error)| *error == first[0].1));
    assert_eq!(w.router.log().len(), from + 1);

    // The choices of the first turn are stored, and go with the next receives.
    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    for _ in 0..4 {
        shop.receive(None).await.unwrap();
    }
    for (place, to) in to.iter().enumerate() {
        let at = shop.app().record_key(&target(&shop, to, 1)).unwrap();
        let reserved = w.bob.dispatch().record(&at).is_some();
        assert_eq!(reserved, place < 8, "list {place}");
    }
}

/// A shop on `store` whose list reached alice, so taking it back needs a new version.
async fn shop_with_alice(w: &World, store: Arc<dyn StateStore>) -> Paykit {
    let mut alice = w.wallet("wallet").await;
    alice.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = contacts_shop(w, store).await;
    let first = shop.publish_list_to(w.alice_id(), offered("lno1alice"));
    first.await.unwrap();
    assert!(queued(&shop).await.is_empty());
    shop
}

/// The Dispatch goes away once the withdrawal is prepared, and the list changed after it finds
/// that out at the deny list. So the withdrawal isn't sent either: it goes with a later receive.
#[tokio::test]
async fn test_many_lists_prepared_before_the_dispatch_went_away_ask_it_nothing() {
    let w = World::new();
    let (mut shop, hook, payers) = hooked(&w, 1).await;
    let mut alice = w.wallet("wallet").await;
    alice.app_mut().invite(&w.bob_id()).await.unwrap();
    let alice = alice.identity();
    let first = shop.publish_list_to(alice, offered("lno1alice"));
    first.await.unwrap();
    w.clock.advance_ms(LISTS_REFRESH_MS);
    let router = Arc::clone(&w.router);
    hook.after_read("/records/", move || router.remove(BOB_ORIGIN));
    let mut calls = withdraw_all(&[alice]);
    calls.extend(change_all(&payers));
    let from = w.router.log().len();
    let refused = errors(shop.lists_turn(&mut ListsCall::new(calls)).await.unwrap());
    assert!(hook.fired());
    assert_eq!((asked(&w, from, "/allow"), asked(&w, from, "/ops")), (1, 0));
    let [(0, withdrawal), (1, change)] = &refused[..] else {
        panic!("{refused:?}");
    };
    assert!(
        matches!(withdrawal, PaykitError::Client(_)),
        "{withdrawal:?}"
    );
    assert!(
        matches!(change.refusal(), Some(Refusal::NotNow(_))),
        "{change:?}"
    );

    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    assert_eq!(counter(&w, &shop, &alice).await, 1);
    shop.receive(None).await.unwrap();
    assert_eq!(counter(&w, &shop, &alice).await, 2);
}

/// Alice asked for a list newer than her first, so sharing the second with her again sends it
/// once more. Without a Dispatch that waits no second time, before and after another list, and
/// whether the deny list is due or the counter is read first.
#[tokio::test]
async fn test_many_lists_with_one_to_send_again_wait_once() {
    let w = World::new();
    let mut shop = shop_with_alice(&w, store()).await;
    let to = payers(&w, 3);
    let again = || vec![share(w.alice_id(), "lno1second")];
    messages(queue(&mut shop, &[w.alice_id()], again()).await);
    shop.flush().await.unwrap();
    ask_shop(&w, &shop, Some(version(1)));
    shop.app_mut().receive(None).await.unwrap();
    // It reads the deny list, which is due after that receive.
    messages(queue(&mut shop, &to[..1], share_all(&to[..1])).await);
    w.router.remove(BOB_ORIGIN);
    for (new, after) in to[1..].iter().zip([0, LISTS_REFRESH_MS]) {
        w.clock.advance_ms(after);
        let before = [share_all(&[*new]), again()].concat();
        let behind = [again(), change_all(&to[..1])].concat();
        for calls in [before, behind] {
            let from = w.router.log().len();
            let refused = errors(shop.lists_turn(&mut ListsCall::new(calls)).await.unwrap());
            assert_eq!(refused.len(), 2);
            let part = if after == 0 { "/records/" } else { "/allow" };
            assert_eq!((w.router.log().len(), asked(&w, from, part)), (from + 1, 1));
        }
    }
    w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
    let from = w.router.log().len();
    messages(queue(&mut shop, &[w.alice_id()], again()).await);
    assert_eq!((asked(&w, from, "/ops"), asked(&w, from, "/inbox")), (0, 1));
}

/// The store can't tell how old the copy of the deny list is. Only a new list needs that, and
/// fails; the withdrawal in the same call is made.
#[tokio::test]
async fn test_many_lists_store_failure_at_the_deny_list_fails_only_the_new_list() {
    let w = World::new();
    let faulty = Arc::new(FaultStore::new(store(), StoreFault::None));
    let mut shop = shop_with_alice(&w, Arc::clone(&faulty) as Arc<dyn StateStore>).await;
    let new = payers(&w, 1);
    let mut calls = share_all(&new);
    calls.extend(withdraw_all(&[w.alice_id()]));
    faulty.fail_get(b"p/paykit/lr", 0);
    let mut answers = shop.lists_turn(&mut ListsCall::new(calls)).await.unwrap();
    assert!(!faulty.withdraw_failing_get());
    let withdrawn = answers.split_off(1);
    assert_eq!(errors(answers).len(), 1);
    assert_eq!(messages(withdrawn).len(), 1);
    messages(queue(&mut shop, &new, share_all(&new)).await);
}

/// The deny list is too large for the app's store, so no read of it can be kept. Each turn reads
/// it once and refuses its new lists; the withdrawal, which needs none, is made.
#[tokio::test]
async fn test_many_lists_withdraw_while_the_deny_list_is_too_large() {
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut shop = shop_with_alice(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    w.clock.advance_ms(LISTS_REFRESH_MS);
    lists.lists_too_large(true);
    let mut calls = share_all(&payers(&w, 9));
    calls.splice(4..4, withdraw_all(&[w.alice_id()]));
    let from = w.router.log().len();
    let mut call = ListsCall::new(calls);
    let mut answers = Vec::new();
    while !call.is_done() {
        answers.extend(shop.lists_turn(&mut call).await.unwrap());
    }
    assert_eq!(messages(vec![answers.remove(4)]).len(), 1);
    let refused = errors(answers);
    assert_eq!(refused.len(), 9);
    for (_, error) in refused {
        assert!(matches!(error.refusal(), Some(Refusal::NotNow(_))));
    }
    assert_eq!(asked(&w, from, "/allow"), 2);
}

/// The copy of the deny list is due again as soon as it was read, here since the store shows no
/// time for it. It is read once in a turn all the same, not for each new list.
#[tokio::test]
async fn test_many_lists_read_the_deny_list_once_a_turn() {
    let w = World::new();
    let lists = Arc::new(ListsStore::default());
    let mut shop = contacts_shop(&w, Arc::clone(&lists) as Arc<dyn StateStore>).await;
    lists.lists_restored(true);
    let mut call = ListsCall::new(share_all(&payers(&w, 10)));
    while !call.is_done() {
        let from = w.router.log().len();
        for (_, error) in errors(shop.lists_turn(&mut call).await.unwrap()) {
            assert!(matches!(error.refusal(), Some(Refusal::NotNow(_))));
        }
        assert_eq!(asked(&w, from, "/allow"), 1);
    }
}

/// The batch kept without an answer goes between two turns, so the Dispatch answers again: the
/// rest of the call reads its counters and is made.
#[tokio::test]
async fn test_many_lists_go_on_once_the_kept_batch_went() {
    let w = World::new();
    let (mut shop, hook, payers) = hooked(&w, 20).await;
    // No listing shows the counters: a write of another copy ends it early.
    hook.after_read("records?collection", overtake(&w, &shop, &payers[5]).await);
    let path = "/ops".to_owned();
    w.bob
        .dispatch()
        .fail_next(Fault::Unanswered { path, after: 0 });
    let mut call = ListsCall::new(change_all(&payers));
    assert_eq!(errors(shop.lists_turn(&mut call).await.unwrap()).len(), 8);
    assert!(hook.fired());
    shop.send_kept().await.unwrap();
    let mut rest = Vec::new();
    while !call.is_done() {
        rest.extend(messages(shop.lists_turn(&mut call).await.unwrap()));
    }
    // Before another call can make up for one that is missing.
    let waiting = queued(&shop).await;
    assert_eq!(rest.len(), 12);
    for (to, msg_id) in payers[8..].iter().zip(&rest) {
        assert_eq!(counter(&w, &shop, to).await, 2);
        assert_eq!(reserved(&shop, to).await.msg_id, *msg_id);
        assert!(waiting.contains(msg_id));
    }
    let answers = queue(&mut shop, &payers, change_all(&payers)).await;
    each_reserved_once(&w, &shop, &payers, Some(5), answers).await;
}

/// Eight lists are a turn, so whatever waits for the wallet goes after those under way. What it
/// changes counts for the turns that follow: an endpoint for one payment that it offered isn't
/// offered to anyone else, and one that it took back can be.
#[tokio::test]
async fn test_many_lists_let_other_calls_go_after_eight() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let to = payers(&w, 12);
    let mut calls = share_all(&to[..11]);
    calls[10] = share_once(to[10], "lno1offer0");
    let mut call = ListsCall::new(calls);
    let first = shop.lists_turn(&mut call).await.unwrap();
    let named: Vec<_> = first.iter().map(|answer| answer.recipient).collect();
    assert_eq!(named, to[..8]);
    assert_eq!(messages(first).len(), 8);
    for (place, to) in to.iter().enumerate() {
        let at = shop.app().record_key(&target(&shop, to, 1)).unwrap();
        assert_eq!(w.bob.dispatch().record(&at).is_some(), place < 8);
    }
    let between = shop.queue_list(share_once(to[11], "lno1offer9"));
    between.await.unwrap();
    shop.withdraw_list_from(to[0]).await.unwrap();
    let refused = errors(shop.lists_turn(&mut call).await.unwrap());
    assert!(call.is_done());
    let [(1, error)] = &refused[..] else {
        panic!("{refused:?}");
    };
    assert!(matches!(
        error.refusal(),
        Some(Refusal::EndpointReused { .. })
    ));
}
