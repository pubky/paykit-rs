//! Many contacts added or removed in one call (Dispatch spec 7; Dispatch wire 6.4): in few
//! requests, with an answer for each, and with the rules of a call for one.

use crate::common::{asked as windows, store, World, BOB_ORIGIN};
use crate::publishing::contacts_shop;
use crate::sends::{asked, nobody};
use paykit_sdk::{Paykit, PaykitError, PeerAnswer, PeersCall};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::http::ErrorCode;

/// `count` contacts that have published no `identity.json`.
fn contacts(w: &World, count: usize) -> Vec<[u8; 32]> {
    (0..count)
        .map(|n| nobody(w, &format!("contact{n}")))
        .collect()
}

/// The places of the contacts an answer says nothing was done for. The answers are for
/// `contacts`, in their order.
fn refused(contacts: &[[u8; 32]], answers: &[PeerAnswer]) -> Vec<usize> {
    let named: Vec<_> = answers.iter().map(|answer| answer.peer).collect();
    assert_eq!(named, contacts);
    let places = answers.iter().enumerate();
    let refused = places.filter(|(_, answer)| answer.answer.is_err());
    refused.map(|(place, _)| place).collect()
}

/// The error code each refused answer carries.
fn codes(answers: &[PeerAnswer]) -> Vec<Option<ErrorCode>> {
    let errors = answers.iter().filter_map(|one| one.answer.as_ref().err());
    errors
        .map(|error| match error {
            PaykitError::Client(error) => error.code(),
            _ => None,
        })
        .collect()
}

/// The places of `contacts` the shop's Dispatch admits.
async fn admitted(shop: &Paykit, contacts: &[[u8; 32]]) -> Vec<usize> {
    let mut admitted = Vec::new();
    for (place, contact) in contacts.iter().enumerate() {
        if shop.app().admits(contact).await.unwrap() {
            admitted.push(place);
        }
    }
    admitted
}

/// Every turn of `call`, with nothing in between.
async fn all_turns(shop: &mut Paykit, mut call: PeersCall) -> Vec<PeerAnswer> {
    let mut answers = Vec::new();
    while !call.is_done() {
        answers.extend(shop.peers_turn(&mut call).await.unwrap());
    }
    answers
}

async fn keep(shop: &mut Paykit, contacts: &[[u8; 32]]) -> Vec<PeerAnswer> {
    all_turns(shop, PeersCall::keep(contacts)).await
}

async fn remove(shop: &mut Paykit, contacts: &[[u8; 32]]) -> Vec<PeerAnswer> {
    all_turns(shop, PeersCall::remove(contacts)).await
}

fn refuse_next(w: &World, code: ErrorCode) {
    w.bob.dispatch().fail_next(Fault::Error {
        path: "/ops".into(),
        code,
        current: serde_json::Value::Null,
    });
}

/// Send what the wallet keeps, as its host does after a call.
pub(crate) async fn send_kept(shop: &mut Paykit) {
    while shop.kept_to_send() {
        shop.send_kept().await.unwrap();
    }
}

fn all(count: usize) -> Vec<usize> {
    (0..count).collect()
}

/// A request holds eight contacts, and one named twice is written and answered once.
#[tokio::test]
async fn test_many_contacts_added_go_eight_in_a_request() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 24);
    let mut named = contacts.clone();
    named.insert(5, contacts[3]);
    let from = w.router.log().len();
    let added = keep(&mut shop, &named).await;
    assert_eq!(refused(&contacts, &added), [0; 0]);
    assert_eq!(asked(&w, from, "/ops"), 3);
    assert_eq!(w.router.log().len(), from + 3);
    assert_eq!(admitted(&shop, &contacts).await, all(24));
    // Nothing is asked for no contact at all.
    assert!(keep(&mut shop, &[]).await.is_empty());
    assert_eq!(w.router.log().len(), from + 3);
}

/// Two batches refused for good: each contact is then added on its own, and only the one
/// refused again isn't.
#[tokio::test]
async fn test_many_contacts_one_refused_fails_alone() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 8);
    refuse_next(&w, ErrorCode::PermissionMissing);
    refuse_next(&w, ErrorCode::PermissionMissing);
    let added = keep(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &added), [0]);
    assert_eq!(codes(&added), [Some(ErrorCode::PermissionMissing)]);
    assert_eq!(admitted(&shop, &contacts).await, all(8)[1..]);

    let removed = remove(&mut shop, &contacts[..4]).await;
    assert_eq!(refused(&contacts[..4], &removed), [0; 0]);
    refuse_next(&w, ErrorCode::PermissionMissing);
    refuse_next(&w, ErrorCode::PermissionMissing);
    let removed = remove(&mut shop, &contacts[4..]).await;
    assert_eq!(refused(&contacts[4..], &removed), [0]);
    assert_eq!(admitted(&shop, &contacts).await, [4]);

    // One contact that is refused isn't written a second time.
    let from = w.router.log().len();
    refuse_next(&w, ErrorCode::PermissionMissing);
    shop.keep_peer(&contacts[0]).await.unwrap_err();
    assert_eq!(asked(&w, from, "/ops"), 1);
}

/// A batch whose answer is lost is kept for all its contacts. The later ones are kept behind it
/// with no request, so the Dispatch is waited for once. Every contact goes in once it answers,
/// and is asked once.
#[tokio::test]
async fn test_many_contacts_unanswered_wait_once_and_go_later() {
    for applied in [true, false] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let contacts = contacts(&w, 20);
        let path = "/ops".to_owned();
        w.bob.dispatch().fail_next(if applied {
            Fault::LoseAnswer { path }
        } else {
            Fault::Unanswered { path, after: 0 }
        });
        let from = w.router.log().len();
        let added = keep(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &added), all(20), "applied {applied}");
        let kept = |answer: &PeerAnswer| {
            let error = answer.answer.as_ref().unwrap_err();
            error.kept_batch().unwrap()
        };
        let batches: Vec<_> = added.iter().map(kept).collect();
        let distinct: std::collections::BTreeSet<_> = batches.iter().collect();
        assert_eq!(distinct.len(), 3);
        assert_eq!(asked(&w, from, "/ops"), 1, "applied {applied}");
        for contact in &contacts {
            assert!(windows(&shop, contact).await.is_empty());
        }

        // The host sends what is kept, and the same call again adds nothing twice.
        send_kept(&mut shop).await;
        assert_eq!(admitted(&shop, &contacts).await, all(20));
        let added = keep(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &added), [0; 0], "applied {applied}");
        assert_eq!(admitted(&shop, &contacts).await, all(20));
        shop.flush().await.unwrap();
        for contact in &contacts {
            assert_eq!(windows(&shop, contact).await.len(), 0);
            assert_eq!(w.homeserver.identity_reads(contact), 1);
        }
    }
}

/// While the own Dispatch can't be reached, a call for many waits as long as one for a single
/// contact.
#[tokio::test]
async fn test_many_contacts_without_a_dispatch_wait_once() {
    let mut made = Vec::new();
    for count in [1, 20] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let contacts = contacts(&w, count);
        w.router.remove(BOB_ORIGIN);
        let from = w.router.log().len();
        let added = keep(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &added), all(count));
        let removed = remove(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &removed), all(count));
        made.push(w.router.log().len() - from);
        // Nothing of a removal that didn't go is kept, for a single one as for many: the
        // additions made before it go once the Dispatch answers, and the next call removes them.
        let kept = |one: &PeerAnswer| one.answer.as_ref().is_err_and(|e| e.kept_batch().is_some());
        assert!(added.iter().all(kept));
        assert!(!removed.iter().any(kept));
        w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
        Box::pin(shop.receive(None)).await.unwrap();
        assert_eq!(admitted(&shop, &contacts).await, all(count));
        let removed = remove(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &removed), [0; 0]);
        let lists = shop.app_mut().allow_list().await.unwrap();
        assert!(lists.peers.is_empty(), "{:?}", lists.peers);
    }
    assert_eq!(made[0], made[1]);
}

/// A removal takes both reasons, four contacts to a request, also of one that isn't there. A
/// blocked contact stays blocked.
#[tokio::test]
async fn test_many_contacts_removed_lose_both_reasons() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 10);
    let added = keep(&mut shop, &contacts[..8]).await;
    assert_eq!(refused(&contacts[..8], &added), [0; 0]);
    for contact in &contacts[4..9] {
        shop.app_mut().invite(contact).await.unwrap();
    }
    shop.block(&contacts[0]).await.unwrap();
    let from = w.router.log().len();
    let removed = remove(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &removed), [0; 0]);
    assert_eq!(asked(&w, from, "/ops"), 3);
    assert_eq!(w.router.log().len(), from + 3);
    assert_eq!(admitted(&shop, &contacts).await, [0; 0]);
    let lists = shop.app_mut().allow_list().await.unwrap();
    assert!(lists.peers.is_empty(), "{:?}", lists.peers);
    assert_eq!(lists.deny, [contacts[0]]);
}

/// A removal after an addition that got no answer: the addition is kept, and the removal goes
/// after it, although this app doesn't know the contacts as added.
#[tokio::test]
async fn test_many_contacts_removed_after_an_unanswered_addition_stay_removed() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 4);
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    let added = keep(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &added), all(4));
    assert_eq!(admitted(&shop, &contacts).await, [0; 0]);
    let removed = remove(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &removed), [0; 0]);
    shop.receive(None).await.unwrap();
    let lists = shop.app_mut().allow_list().await.unwrap();
    assert!(lists.peers.is_empty(), "{:?}", lists.peers);
}

/// Each turn is one request, so whatever waits for the wallet goes after the request under way.
/// What a turn learned holds for the next ones: a Dispatch that doesn't answer is waited for
/// once in the whole call, whatever goes between its turns.
#[tokio::test]
async fn test_many_contacts_let_other_calls_go_between_two_requests() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 20);
    let from = w.router.log().len();
    let mut adding = PeersCall::keep(&contacts);
    let added = shop.peers_turn(&mut adding).await.unwrap();
    assert_eq!(refused(&contacts[..8], &added), [0; 0]);
    assert_eq!(asked(&w, from, "/ops"), 1);
    assert_eq!(admitted(&shop, &contacts).await, all(8));

    // The Dispatch refuses the second batch: its contacts go one by one, each in its own turn.
    refuse_next(&w, ErrorCode::PermissionMissing);
    assert!(shop.peers_turn(&mut adding).await.unwrap().is_empty());
    assert_eq!(asked(&w, from, "/ops"), 2);
    for contact in &contacts[8..16] {
        let added = shop.peers_turn(&mut adding).await.unwrap();
        assert_eq!(refused(&[*contact], &added), [0; 0]);
    }
    let added = shop.peers_turn(&mut adding).await.unwrap();
    assert_eq!(refused(&contacts[16..], &added), [0; 0]);
    assert_eq!(asked(&w, from, "/ops"), 11);
    assert!(adding.is_done());

    // The first removal gets no answer. The read of another call goes after it, and the rest of
    // the removals are kept behind it, with no request of their own.
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    let from = w.router.log().len();
    let mut removing = PeersCall::remove(&contacts);
    let mut turns = 0;
    while !removing.is_done() {
        let removed = shop.peers_turn(&mut removing).await.unwrap();
        assert_eq!(removed.len(), 4);
        assert!(removed.iter().all(|one| one.answer.is_err()));
        assert!(shop.kept_peer(&contacts[0]).await.is_ok());
        turns += 1;
    }
    assert_eq!((turns, asked(&w, from, "/ops")), (5, 1));
    send_kept(&mut shop).await;
    assert_eq!(admitted(&shop, &contacts).await, [0; 0]);
}
