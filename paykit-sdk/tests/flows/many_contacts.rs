//! Many contacts added or removed in one call (Dispatch spec 7; Dispatch wire 6.4): in few
//! requests, with an answer for each, and with the rules of a call for one.

use crate::common::{asked as windows, store, World, BOB_ORIGIN};
use crate::publishing::contacts_shop;
use crate::sends::{asked, nobody};
use paykit_sdk::{AppScopes, Paykit, PaykitError, PeerAnswer, PeersCall};
use pubky_dispatch_client::app::{AppError, RecoveryStep, Refusal as ClientRefusal};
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

/// No contact is left on the lists of the shop's Dispatch.
async fn none_there(shop: &mut Paykit) {
    let lists = shop.app_mut().allow_list().await.unwrap();
    assert!(lists.peers.is_empty(), "{:?}", lists.peers);
}

/// How often the lists were read and written since `from`.
fn read_and_written(w: &World, from: usize) -> (usize, usize) {
    (asked(w, from, "/allow"), asked(w, from, "/ops"))
}

/// Two batches refused for good: each contact is then added on its own, and only the one
/// refused again isn't.
#[tokio::test]
async fn test_many_contacts_one_refused_fails_alone() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 8);
    refuse_next(&w, ErrorCode::QuotaExceeded);
    refuse_next(&w, ErrorCode::QuotaExceeded);
    let added = keep(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &added), [0]);
    assert_eq!(codes(&added), [Some(ErrorCode::QuotaExceeded)]);
    assert_eq!(admitted(&shop, &contacts).await, all(8)[1..]);

    let removed = remove(&mut shop, &contacts[..4]).await;
    assert_eq!(refused(&contacts[..4], &removed), [0; 0]);
    refuse_next(&w, ErrorCode::QuotaExceeded);
    refuse_next(&w, ErrorCode::QuotaExceeded);
    let removed = remove(&mut shop, &contacts[4..]).await;
    assert_eq!(refused(&contacts[4..], &removed), [0]);
    assert_eq!(admitted(&shop, &contacts).await, [4]);

    // One contact that is refused isn't written a second time.
    let from = w.router.log().len();
    refuse_next(&w, ErrorCode::QuotaExceeded);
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
        none_there(&mut shop).await;
    }
    assert_eq!(made[0], made[1]);
}

/// A removal reads the lists once and takes what is there, eight entries to a request: both reasons
/// of a contact together, and nothing for one that isn't there. A blocked contact stays blocked.
#[tokio::test]
async fn test_many_contacts_removed_lose_both_reasons() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 24);
    let added = keep(&mut shop, &contacts[..13]).await;
    assert_eq!(refused(&contacts[..13], &added), [0; 0]);
    for contact in &contacts[7..14] {
        shop.app_mut().invite(contact).await.unwrap();
    }
    shop.block(&contacts[0]).await.unwrap();
    let from = w.router.log().len();
    let mut removing = PeersCall::remove(&contacts);
    // Seven have one entry each. The eighth has two, for which this request has no room.
    let removed = shop.peers_turn(&mut removing).await.unwrap();
    assert_eq!(refused(&contacts[..7], &removed), [0; 0]);
    assert_eq!(read_and_written(&w, from), (1, 1));
    let eighth = shop.app().allow_reasons(&contacts[7]).await.unwrap();
    assert_eq!(eighth.len(), 2);
    let removed = all_turns(&mut shop, removing).await;
    assert_eq!(refused(&contacts[7..], &removed), [0; 0]);
    assert_eq!(read_and_written(&w, from), (1, 3));
    assert_eq!(w.router.log().len(), from + 4);
    assert_eq!(admitted(&shop, &contacts).await, [0; 0]);
    none_there(&mut shop).await;
    let lists = shop.app_mut().allow_list().await.unwrap();
    assert_eq!(lists.deny, [contacts[0]]);

    // With none of them there, nothing is written. A few go without a read of the lists.
    let from = w.router.log().len();
    let removed = remove(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &removed), [0; 0]);
    assert_eq!(read_and_written(&w, from), (1, 0));
    let removed = remove(&mut shop, &contacts[..4]).await;
    assert_eq!(refused(&contacts[..4], &removed), [0; 0]);
    assert_eq!(read_and_written(&w, from), (1, 1));
}

/// A removal whose read of the lists fails removes nothing and has decided nothing, whatever the
/// app knew before. The same call then goes on.
#[tokio::test]
async fn test_many_contacts_removal_whose_lists_cant_be_read_writes_nothing() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 12);
    keep(&mut shop, &contacts).await;
    let mut removing = PeersCall::remove(&contacts);
    let path = || "/allow".to_owned();
    for fault in [
        Fault::Unanswered {
            path: path(),
            after: 0,
        },
        Fault::Error {
            path: path(),
            code: ErrorCode::Unavailable,
            current: serde_json::Value::Null,
        },
    ] {
        w.bob.dispatch().fail_next(fault);
        let from = w.router.log().len();
        shop.peers_turn(&mut removing).await.unwrap_err();
        assert_eq!(read_and_written(&w, from), (1, 0));
        assert_eq!(admitted(&shop, &contacts).await, all(12));
    }
    let removed = all_turns(&mut shop, removing).await;
    assert_eq!(refused(&contacts, &removed), [0; 0]);
    none_there(&mut shop).await;
}

/// What other calls do between two turns of a removal: a contact they add, for either reason, is
/// removed as well, without another read of the lists. Only a refused request has them read again.
#[tokio::test]
async fn test_many_contacts_added_during_a_removal_are_removed() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 24);
    keep(&mut shop, &contacts[..16]).await;
    let from = w.router.log().len();
    let mut removing = PeersCall::remove(&contacts);
    shop.peers_turn(&mut removing).await.unwrap();
    shop.app_mut().invite(&contacts[9]).await.unwrap();
    shop.app_mut().invite(&contacts[20]).await.unwrap();
    shop.keep_peer(&contacts[21]).await.unwrap();
    let removed = all_turns(&mut shop, removing).await;
    assert_eq!(refused(&contacts[8..], &removed), [0; 0]);
    assert_eq!(asked(&w, from, "/allow"), 1);
    none_there(&mut shop).await;

    keep(&mut shop, &contacts).await;
    let from = w.router.log().len();
    refuse_next(&w, ErrorCode::QuotaExceeded);
    let removed = remove(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &removed), [0; 0]);
    // The refused request, its eight contacts one by one, and the others.
    assert_eq!(read_and_written(&w, from), (2, 1 + 8 + 2));
    none_there(&mut shop).await;
}

/// A removal after an addition that got no answer: the addition is kept, and the removal goes
/// after it, although neither this app nor the lists know the contacts as added.
#[tokio::test]
async fn test_many_contacts_removed_after_an_unanswered_addition_stay_removed() {
    for count in [4, 14] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let contacts = contacts(&w, count);
        let unanswered = &contacts[..count.min(8)];
        w.bob.dispatch().fail_next(Fault::Unanswered {
            path: "/ops".into(),
            after: 0,
        });
        let added = keep(&mut shop, unanswered).await;
        assert_eq!(refused(unanswered, &added), all(unanswered.len()));
        assert_eq!(admitted(&shop, &contacts).await, [0; 0]);
        let removed = remove(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &removed), [0; 0], "{count}");
        shop.receive(None).await.unwrap();
        none_there(&mut shop).await;
    }
}

/// While a provider loss still owes the new Dispatch the lists, a read of them doesn't show the
/// contacts it will hold (Dispatch spec 12.6): both reasons of each are removed.
#[tokio::test]
async fn test_many_contacts_removed_before_a_loss_brought_the_lists_stay_removed() {
    use crate::provider_loss::{declare_loss, recovery_step};
    let w = World::new();
    let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
    let mut wallet = w.join(&w.alice, "wallet", scopes).await;
    let contacts = contacts(&w, 12);
    keep(&mut wallet, &contacts).await;
    let next = declare_loss(&w);
    // The first upload is of the app's records, the next one of the lists.
    next.fail_next(Fault::Unreachable {
        path: "/recovery/upload".into(),
        after: 1,
    });
    wallet.app_mut().refresh_identity().await.unwrap();
    let _ = wallet.receive(None).await;
    assert_eq!(recovery_step(&wallet).await, RecoveryStep::Lists);
    let from = w.router.log().len();
    let removed = remove(&mut wallet, &contacts).await;
    assert_eq!(refused(&contacts, &removed), [0; 0]);
    assert_eq!(read_and_written(&w, from), (0, 3));
    for _ in 0..4 {
        wallet.receive(None).await.unwrap();
    }
    assert!(recovery_step(&wallet).await > RecoveryStep::Lists);
    none_there(&mut wallet).await;
}

/// What the Dispatch refuses the caller for, whatever a request holds, is asked once for the whole
/// call: no contact goes on its own then.
#[tokio::test]
async fn test_many_contacts_refused_caller_is_asked_once() {
    for code in [
        ErrorCode::PermissionMissing,
        ErrorCode::NotAdmitted,
        ErrorCode::BadSignature,
    ] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let contacts = contacts(&w, 20);
        let mut adding = PeersCall::keep(&contacts);
        shop.peers_turn(&mut adding).await.unwrap();
        refuse_next(&w, code);
        let from = w.router.log().len();
        let added = shop.peers_turn(&mut adding).await.unwrap();
        assert!(adding.is_done(), "{code:?}");
        assert_eq!(refused(&contacts[8..], &added), all(12), "{code:?}");
        assert_eq!(codes(&added), [Some(code); 12]);
        assert_eq!(asked(&w, from, "/ops"), 1, "{code:?}");
        assert_eq!(admitted(&shop, &contacts).await, all(8), "{code:?}");
    }
}

/// A wallet that stops or pauses between two turns decides all the contacts left in the next one,
/// and asks the Dispatch nothing for them.
#[tokio::test]
async fn test_many_contacts_of_a_stopped_or_paused_wallet_are_decided_at_once() {
    for paused in [false, true] {
        let w = World::new();
        let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
        let mut wallet = w.join(&w.alice, "wallet", scopes).await;
        let contacts = contacts(&w, 36);
        keep(&mut wallet, &contacts[..20]).await;
        let mut adding = PeersCall::keep(&contacts[20..]);
        let mut removing = PeersCall::remove(&contacts[..20]);
        wallet.peers_turn(&mut removing).await.unwrap();
        let expected = if paused {
            // The same wallet, restored on another device from a backup.
            let backup = wallet.backup().await.unwrap();
            assert!(wallet.app_mut().rotate().await.unwrap());
            let mut other = crate::finish_reconcile::restore_on(&w, &backup, store()).await;
            other.receive(None).await.unwrap();
            assert!(wallet.receive(None).await.unwrap().report.stopped);
            ClientRefusal::Paused
        } else {
            let app = wallet.app_mut();
            app.raise_rollback("paykit", "test rollback").await.unwrap();
            ClientRefusal::Stopped
        };
        let from = w.router.log().len();
        for (call, left) in [(&mut adding, 16), (&mut removing, 12)] {
            let answers = wallet.peers_turn(call).await.unwrap();
            assert_eq!(answers.len(), left, "{expected:?}");
            assert!(call.is_done());
            for one in answers {
                let Err(PaykitError::Client(AppError::Refused(refusal))) = one.answer else {
                    panic!("{:?}", one.answer);
                };
                assert_eq!(refusal, expected);
            }
        }
        assert_eq!(w.router.log().len(), from, "{expected:?}");
    }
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
    refuse_next(&w, ErrorCode::QuotaExceeded);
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
    let mut turns = Vec::new();
    while !removing.is_done() {
        let removed = shop.peers_turn(&mut removing).await.unwrap();
        assert!(removed.iter().all(|one| one.answer.is_err()));
        assert!(shop.kept_peer(&contacts[0]).await.is_ok());
        turns.push(removed.len());
    }
    // What the lists show can't be relied on behind a kept batch: both reasons go then.
    assert_eq!(turns, [8, 4, 4, 4]);
    assert_eq!(read_and_written(&w, from), (1, 1));
    send_kept(&mut shop).await;
    assert_eq!(admitted(&shop, &contacts).await, [0; 0]);
}
