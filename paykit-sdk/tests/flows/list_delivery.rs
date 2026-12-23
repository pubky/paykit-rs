//! A receive queues the Private Payment Lists that are due and a flush sends them, so a
//! receive waits for no counterparty that can't be reached (Paykit spec 8.4, Publishing;
//! Dispatch spec 11).

use crate::common::{draft, over_hold, request_from, store, FinishRestore, World, HOUR_MS};
use crate::publishing::{contacts_shop, offered, send_list_request, version, HALF_LIFETIME_MS};
use paykit_sdk::{AppScopes, PayOptions, PayOutcome, Paykit, PaykitConfig, Rail};
use pubky_dispatch_client::app::Delivery;
use pubky_dispatch_client::clock::Clock;
use std::sync::Arc;

/// How long one read of an `identity.json` that isn't there takes.
const LOOKUP_MS: u64 = 3_600;

/// `count` contacts that have published no `identity.json`, each with a list queued to it.
async fn unreachable(w: &World, shop: &mut Paykit, count: usize) -> Vec<[u8; 32]> {
    let mut contacts = Vec::new();
    for n in 0..count {
        let name = format!("unreachable{n}");
        let to = w
            .signer(&name, &format!("https://{name}.example"))
            .identity()
            .public();
        // The last one's lookups also take their time.
        w.homeserver.slow_reads(to, Arc::clone(&w.clock), LOOKUP_MS);
        shop.publish_list_to(to, offered("lno1offer"))
            .await
            .unwrap();
        contacts.push(to);
    }
    contacts
}

/// A contact with a wallet that admits the shop.
async fn reachable(w: &World, shop: &mut Paykit) -> Paykit {
    let signer = w.signer("reachable", "https://reachable.example");
    let scopes = AppScopes::new().pay().build().unwrap();
    let mut wallet = w.join(&signer, "wallet", scopes).await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    shop.app_mut().invite(&wallet.identity()).await.unwrap();
    wallet
}

fn reads(w: &World, contacts: &[[u8; 32]]) -> Vec<u64> {
    contacts
        .iter()
        .map(|to| w.homeserver.identity_reads(to))
        .collect()
}

/// The contacts whose `identity.json` was read since `before`, each with how often.
fn read_since(w: &World, contacts: &[[u8; 32]], before: &[u64]) -> Vec<(usize, u64)> {
    reads(w, contacts)
        .into_iter()
        .zip(before)
        .map(|(now, before)| now - before)
        .enumerate()
        .filter(|(_, reads)| *reads > 0)
        .collect()
}

/// How many lists `to`'s inbox accepted.
async fn accepted(shop: &Paykit, to: &[u8; 32]) -> usize {
    let sent = shop.app().sent_to(to, 0, u64::MAX).await.unwrap();
    let list = paykit_lib::Kind::PrivatePaymentList.as_str();
    sent.iter().filter(|sent| sent.kind == list).count()
}

#[tokio::test]
async fn test_list_delivery_receive_waits_for_no_contact_that_cannot_be_reached() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = unreachable(&w, &mut shop, 12).await;
    let before = reads(&w, &contacts);
    assert!(before.iter().all(|reads| *reads > 0), "a host's call tries");
    // The lists are queued, then their renewals are due as well.
    for elapsed in [0, HOUR_MS, HALF_LIFETIME_MS] {
        w.clock.advance_ms(elapsed);
        let began = w.clock.now_ms();
        shop.receive(None).await.unwrap();
        assert_eq!(w.clock.now_ms(), began, "the receive waited for a contact");
        assert_eq!(reads(&w, &contacts), before);
    }
    // Each renewal was recorded and queued beside the list it replaces.
    let queued = shop.app().queued_messages("paykit").await.unwrap();
    for to in &contacts {
        assert_eq!(queued.iter().filter(|queued| queued.to == *to).count(), 2);
    }
    // A replaced list is never tried, so a pass is no longer for it: twelve tries, one for
    // each contact.
    for left in [true, true, false] {
        assert_eq!(shop.flush().await.unwrap(), left);
    }
    let once: Vec<_> = (0..contacts.len()).map(|n| (n, 1)).collect();
    assert_eq!(read_since(&w, &contacts, &before), once);
}

#[tokio::test]
async fn test_list_delivery_flush_sends_what_a_receive_queued() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let mut wallet = reachable(&w, &mut shop).await;
    let to = wallet.identity();
    shop.publish_list_to(to, offered("lno1offer"))
        .await
        .unwrap();
    assert_eq!(accepted(&shop, &to).await, 1, "a host's call sends");
    let _ = unreachable(&w, &mut shop, 3).await;
    // A renewal, then the answer to a list request.
    w.clock.advance_ms(HALF_LIFETIME_MS + 1);
    shop.receive(None).await.unwrap();
    assert_eq!(accepted(&shop, &to).await, 1);
    while shop.flush().await.unwrap() {}
    assert_eq!(accepted(&shop, &to).await, 2);
    let publisher = shop.app_id();
    send_list_request(&mut wallet, &shop, publisher, Some(version(2))).await;
    shop.receive(None).await.unwrap();
    assert_eq!(accepted(&shop, &to).await, 2);
    while shop.flush().await.unwrap() {}
    assert_eq!(accepted(&shop, &to).await, 3);
    // The next receive sees the acceptance, and owes nothing more.
    shop.receive(None).await.unwrap();
    while shop.flush().await.unwrap() {}
    assert_eq!(accepted(&shop, &to).await, 3);
}

#[tokio::test]
async fn test_list_delivery_flush_loop_tries_each_message_once_and_ends() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = unreachable(&w, &mut shop, 9).await;
    let wallet = reachable(&w, &mut shop).await;
    let to = wallet.identity();
    // Its list is the last in the queue: it hasn't published its `identity.json` yet when the
    // host shares the list.
    let path = pubky_dispatch_core::records::IDENTITY_PATH;
    let document = w.homeserver.file(to, path).unwrap();
    w.homeserver.remove(to, path);
    w.clock.advance_ms(HOUR_MS);
    shop.publish_list_to(to, offered("lno1offer"))
        .await
        .unwrap();
    assert_eq!(accepted(&shop, &to).await, 0);
    w.homeserver.put(to, path, document);

    let before = reads(&w, &contacts);
    let mut left = Vec::new();
    loop {
        left.push(shop.flush().await.unwrap());
        assert!(left.len() < 10, "the loop doesn't end");
        if left.last() == Some(&false) {
            break;
        }
    }
    // Ten messages, at most four a call.
    assert_eq!(left, [true, true, false]);
    let once: Vec<u64> = before.iter().map(|reads| reads + 1).collect();
    assert_eq!(reads(&w, &contacts), once);
    assert_eq!(accepted(&shop, &to).await, 1);
    // The others stay queued for a later flush.
    for queued in shop.app().queued_messages("paykit").await.unwrap() {
        assert!(contacts.contains(&queued.to));
        assert!(matches!(
            shop.app().delivery(&queued.msg_id).await.unwrap(),
            Some(Delivery::Queued { tries: 2, .. })
        ));
    }
}

#[tokio::test]
async fn test_list_delivery_receiving_and_paying_read_no_other_contact() {
    let w = World::new();
    let storage = store();
    let scopes = AppScopes::new().pay().request().build().unwrap();
    let mut wallet = w
        .join_with(
            &w.alice,
            "wallet",
            scopes,
            PaykitConfig::default(),
            Arc::clone(&storage),
        )
        .await;
    wallet.app_mut().invite(&w.bob_id()).await.unwrap();
    let mut shop = w.shop().await;
    let contacts = unreachable(&w, &mut wallet, 50).await;
    let before = reads(&w, &contacts);
    let read = |step: &str| {
        let read = read_since(&w, &contacts, &before);
        assert!(
            read.iter().all(|(_, reads)| *reads == 1),
            "{step}: {read:?}"
        );
        read.len()
    };
    let nobody_read = |step: &str| assert_eq!(read(step), 0, "{step}");

    let mut requests = Vec::new();
    for value in ["1", "2", "3"] {
        let draft = draft(value, w.clock.now_ms());
        requests.push(request_from(&mut shop, w.alice_id(), draft).await);
    }
    wallet.receive(None).await.unwrap();
    nobody_read("a receive");
    assert_eq!(wallet.requests().await.unwrap().entries.len(), 3);
    nobody_read("the list of requests");
    wallet
        .request_destination_preview(&requests[0], PayOptions::default())
        .await
        .unwrap();
    nobody_read("the preview of a payment");
    let paid = wallet.pay_request(&requests[0], PayOptions::default());
    assert!(matches!(paid.await.outcome, Ok(PayOutcome::Paid { .. })));
    nobody_read("a payment");
    wallet.receive(None).await.unwrap();
    nobody_read("the receive after a payment");

    // The first payment after the wallet is opened again.
    let backup = wallet.backup().await.unwrap();
    let app_id = wallet.app_id();
    drop(wallet);
    let rail = || Arc::clone(&w.rail) as Arc<dyn Rail>;
    let env = w.env(&w.alice, storage);
    let mut wallet = Paykit::load(env, PaykitConfig::default(), app_id, rail(), w.timer())
        .await
        .unwrap();
    let paid = wallet.pay_request(&requests[1], PayOptions::default());
    assert!(matches!(paid.await.outcome, Ok(PayOutcome::Paid { .. })));
    nobody_read("the first payment after opening");
    drop(wallet);

    // After a restore the first payment makes the read that is owed first, which queues a
    // withdrawal for every contact.
    let env = w.env(&w.alice, store());
    let mut wallet = Paykit::restore(env, PaykitConfig::default(), &backup, rail(), w.timer())
        .await
        .unwrap();
    let polls = w.router.log().len();
    let _ = wallet
        .pay_request(&requests[2], PayOptions::default())
        .await;
    assert!(w.router.log().len() > polls, "the first read was made");
    nobody_read("the first payment after a restore");
    // The end of a restore resumes the payments, which flushes twice, at most four messages
    // each time, however many contacts there are.
    wallet.finish_restore().await.unwrap();
    let tried = read("the end of a restore");
    assert!(tried <= 8, "the end of a restore read {tried}");
    let options = over_hold(&wallet, &requests[2]).await;
    let paid = wallet.pay_request(&requests[2], options).await.outcome;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(read("the payment after a restore"), tried);
    wallet.receive(None).await.unwrap();
    assert_eq!(read("the receive after a restore"), tried);
    let queued = wallet.app().queued_messages("paykit").await.unwrap();
    for to in &contacts {
        assert!(queued.iter().any(|queued| queued.to == *to));
    }

    // The flushes read the others, at most four a call and each once.
    let mut more = true;
    while more {
        let before = read("the flushes");
        more = wallet.flush().await.unwrap();
        assert!(read("a flush") <= before + 4);
    }
    assert_eq!(read("all flushes"), contacts.len());
}
