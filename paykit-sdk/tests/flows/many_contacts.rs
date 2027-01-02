//! Many contacts added or removed in one call (Dispatch spec 7; Dispatch wire 6.4): in few
//! requests, with an answer for each, and with the rules of a call for one.

use crate::certificate::{list_for, renew_for};
use crate::common::{asked as windows, draft, store, World, BOB_ORIGIN};
use crate::publishing::contacts_shop;
use crate::sends::{asked, nobody};
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitError, PeerAnswer, PeersCall, RequestRef,
};
use pubky_dispatch_client::app::{AppError, RecoveryStep, Refusal as ClientRefusal};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::OpKind;

/// `count` contacts that have published no `identity.json`.
fn contacts(w: &World, count: usize) -> Vec<[u8; 32]> {
    (0..count)
        .map(|n| nobody(w, &format!("contact{n}")))
        .collect()
}

/// The places of the contacts an answer says nothing was done for. Each of `contacts` has one
/// answer.
fn refused(contacts: &[[u8; 32]], answers: &[PeerAnswer]) -> Vec<usize> {
    assert_eq!(answers.len(), contacts.len());
    let answer_of = |contact: &[u8; 32]| answers.iter().find(|one| one.peer == *contact).unwrap();
    let places = contacts.iter().enumerate();
    let refused = places.filter(|(_, contact)| answer_of(contact).answer.is_err());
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

/// Bob's signer renews the certificate of his `shop`, which takes it between two turns.
pub(crate) async fn renew_shop(w: &World, shop: &mut Paykit) {
    let me = shop.app_id();
    let old = shop.app().cert().clone();
    let scopes = AppScopes::new().request().manage_contacts().build();
    let renewed = renew_for(w, &w.bob, "shop", me, &scopes.unwrap(), 1_000);
    list_for(&w.bob, me, &old, &renewed);
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
    }
    assert_eq!(shop.app().cert().hash(), renewed.hash());
}

/// A call that keeps anything of the certificate its first turn had, and so fails or leaves
/// contacts unanswered once the app takes a renewal, is caught here.
#[tokio::test]
async fn test_many_contacts_go_on_after_a_certificate_renewal() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 40);
    let mut call = PeersCall::keep(&contacts);
    let mut added = shop.peers_turn(&mut call).await.unwrap();
    assert_eq!(added.len(), 32);
    renew_shop(&w, &mut shop).await;
    added.extend(all_turns(&mut shop, call).await);
    assert_eq!(refused(&contacts, &added), [0; 0]);
    assert_eq!(admitted(&shop, &contacts).await, all(40));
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

/// A batch whose answer is lost is kept for all its contacts, and those sent with it are decided
/// by their own answers. The later ones are kept behind it with no request, so the Dispatch is
/// waited for once. Every contact goes in once it answers, and is asked once.
#[tokio::test]
async fn test_many_contacts_unanswered_wait_once_and_go_later() {
    for applied in [true, false] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let contacts = contacts(&w, 40);
        let without_answer = [all(8), (32..40).collect()].concat();
        let path = "/ops".to_owned();
        w.bob.dispatch().fail_next(if applied {
            Fault::LoseAnswer { path }
        } else {
            Fault::Unanswered { path, after: 0 }
        });
        let from = w.router.log().len();
        let added = keep(&mut shop, &contacts).await;
        assert_eq!(
            refused(&contacts, &added),
            without_answer,
            "applied {applied}"
        );
        let errors = added.iter().filter_map(|one| one.answer.as_ref().err());
        let batches: Vec<_> = errors.map(|error| error.kept_batch().unwrap()).collect();
        let distinct: std::collections::BTreeSet<_> = batches.iter().collect();
        assert_eq!(distinct.len(), 2);
        assert_eq!(asked(&w, from, "/ops"), 4, "applied {applied}");
        // Only those the Dispatch answered for are asked so far.
        for (place, contact) in contacts.iter().enumerate() {
            let asks = u64::from(!without_answer.contains(&place));
            assert_eq!(w.homeserver.identity_reads(contact), asks, "{place}");
        }

        // The host sends what is kept, and the same call again adds nothing twice.
        send_kept(&mut shop).await;
        assert_eq!(admitted(&shop, &contacts).await, all(40));
        let added = keep(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &added), [0; 0], "applied {applied}");
        assert_eq!(admitted(&shop, &contacts).await, all(40));
        shop.flush().await.unwrap();
        for contact in &contacts {
            assert_eq!(windows(&shop, contact).await.len(), 0);
            assert_eq!(w.homeserver.identity_reads(contact), 1);
        }
    }
}

/// While the own Dispatch can't be reached, a call for many waits as long as one for a single
/// contact: only the batches of its first turn try, at the same time.
#[tokio::test]
async fn test_many_contacts_without_a_dispatch_wait_once() {
    for (count, tries) in [(1, 1), (40, 4)] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let contacts = contacts(&w, count);
        w.router.remove(BOB_ORIGIN);
        let from = w.router.log().len();
        let mut adding = PeersCall::keep(&contacts);
        let mut added = shop.peers_turn(&mut adding).await.unwrap();
        assert_eq!(w.router.log().len() - from, tries);
        added.extend(all_turns(&mut shop, adding).await);
        assert_eq!(refused(&contacts, &added), all(count));
        assert_eq!(w.router.log().len() - from, tries);
        // The removal tries the first of the additions kept, which goes before it.
        let removed = remove(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &removed), all(count));
        assert_eq!(w.router.log().len() - from, tries + 1);
        // Nothing of a removal that didn't go is kept, for a single one as for many: the
        // additions made before it go once the Dispatch answers, and the next call removes them.
        let kept = |one: &PeerAnswer| one.answer.as_ref().is_err_and(|e| e.kept_batch().is_some());
        assert!(added.iter().all(kept));
        assert!(!removed.iter().any(kept));
        w.router.add_dispatch(BOB_ORIGIN, w.bob.dispatch());
        // A read sends the first few of them, and the host the rest.
        Box::pin(shop.receive(None)).await.unwrap();
        assert_eq!(admitted(&shop, &contacts).await, all(count.min(32)));
        send_kept(&mut shop).await;
        assert_eq!(admitted(&shop, &contacts).await, all(count));
        let removed = remove(&mut shop, &contacts).await;
        assert_eq!(refused(&contacts, &removed), [0; 0]);
        none_there(&mut shop).await;
    }
}

/// A removal reads the lists once and takes what is there, eight entries to a request: both reasons
/// of a contact together, and nothing for one that isn't there. A blocked contact stays blocked.
#[tokio::test]
async fn test_many_contacts_removed_lose_both_reasons() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 24);
    let added = keep(&mut shop, &contacts[..12]).await;
    assert_eq!(refused(&contacts[..12], &added), [0; 0]);
    for contact in &contacts[7..11] {
        shop.app_mut().invite(contact).await.unwrap();
    }
    shop.block(&contacts[0]).await.unwrap();
    let from = w.router.log().len();
    let removed = remove(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &removed), [0; 0]);
    // Seven have one entry each. The eighth has two, for which that request has no room, so the
    // sixteen entries take three.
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

    // Two are there, and their removal gets no answer: only they wait for it.
    keep(&mut shop, &contacts[1..3]).await;
    w.bob.dispatch().fail_next(Fault::LoseAnswer {
        path: "/ops".into(),
    });
    let removed = remove(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &removed), [1, 2]);
    send_kept(&mut shop).await;
    none_there(&mut shop).await;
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
    let contacts = contacts(&w, 48);
    keep(&mut shop, &contacts[..40]).await;
    let from = w.router.log().len();
    let mut removing = PeersCall::remove(&contacts);
    // The read is a turn of its own.
    assert!(shop.peers_turn(&mut removing).await.unwrap().is_empty());
    assert_eq!(read_and_written(&w, from), (1, 0));
    shop.app_mut().invite(&contacts[2]).await.unwrap();
    let removed = shop.peers_turn(&mut removing).await.unwrap();
    assert_eq!(refused(&contacts[..31], &removed), [0; 0]);
    shop.app_mut().invite(&contacts[33]).await.unwrap();
    shop.app_mut().invite(&contacts[44]).await.unwrap();
    shop.keep_peer(&contacts[45]).await.unwrap();
    let removed = all_turns(&mut shop, removing).await;
    assert_eq!(refused(&contacts[31..], &removed), [0; 0]);
    assert_eq!(asked(&w, from, "/allow"), 1);
    none_there(&mut shop).await;

    keep(&mut shop, &contacts).await;
    let from = w.router.log().len();
    refuse_next(&w, ErrorCode::QuotaExceeded);
    let mut removed = remove(&mut shop, &contacts).await;
    // The contacts of the refused request have their answers after those sent with it.
    assert_eq!(removed[0].peer, contacts[8]);
    removed.sort_by_key(|one| contacts.iter().position(|contact| *contact == one.peer));
    assert_eq!(refused(&contacts, &removed), [0; 0]);
    // The refused request and three others, its eight contacts one by one, and the rest.
    assert_eq!(read_and_written(&w, from), (2, 4 + 8 + 2));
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
        let contacts = contacts(&w, 72);
        let mut adding = PeersCall::keep(&contacts);
        shop.peers_turn(&mut adding).await.unwrap();
        refuse_next(&w, code);
        let from = w.router.log().len();
        let added = shop.peers_turn(&mut adding).await.unwrap();
        assert!(adding.is_done(), "{code:?}");
        // The three requests sent with the refused one have their own answers.
        let told = [all(8), (32..40).collect()].concat();
        assert_eq!(refused(&contacts[32..], &added), told, "{code:?}");
        assert_eq!(codes(&added), [Some(code); 16]);
        assert_eq!(asked(&w, from, "/ops"), 4, "{code:?}");
        let there = [all(32), (40..64).collect()].concat();
        assert_eq!(admitted(&shop, &contacts).await, there, "{code:?}");
    }
}

/// One batch is refused for what it holds, and the next one because no write goes any more. The
/// contacts of the first don't go one by one then: each has the refusal of its own batch, and those
/// in no batch have the one that ends the call.
#[tokio::test]
async fn test_many_contacts_each_have_the_refusal_of_their_own_batch() {
    let (full, ends) = (ErrorCode::QuotaExceeded, ErrorCode::PermissionMissing);
    for count in [16, 40] {
        let w = World::new();
        let mut shop = contacts_shop(&w, store()).await;
        let contacts = contacts(&w, count);
        refuse_next(&w, full);
        refuse_next(&w, ends);
        let mut adding = PeersCall::keep(&contacts);
        let mut added = shop.peers_turn(&mut adding).await.unwrap();
        assert!(adding.is_done(), "{count}");
        added.sort_by_key(|one| contacts.iter().position(|contact| *contact == one.peer));
        let told: Vec<_> = (0..count)
            .filter(|place| !(16..32).contains(place))
            .collect();
        assert_eq!(refused(&contacts, &added), told, "{count}");
        let mut expected = vec![Some(ends); told.len()];
        expected[..8].fill(Some(full));
        assert_eq!(codes(&added), expected, "{count}");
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
        let contacts = contacts(&w, 60);
        keep(&mut wallet, &contacts[..44]).await;
        let mut adding = PeersCall::keep(&contacts[44..]);
        let mut removing = PeersCall::remove(&contacts[..44]);
        for removed in [0, 32] {
            let answers = wallet.peers_turn(&mut removing).await.unwrap();
            assert_eq!(answers.len(), removed);
        }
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

/// A turn is over once its four requests are, so whatever waits for the wallet goes then. What a
/// turn learned holds for the next ones: a Dispatch that doesn't answer is waited for once in the
/// whole call, whatever goes between its turns.
#[tokio::test]
async fn test_many_contacts_let_other_calls_go_between_two_turns() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 40);
    let from = w.router.log().len();
    let mut adding = PeersCall::keep(&contacts);
    let added = shop.peers_turn(&mut adding).await.unwrap();
    assert_eq!(refused(&contacts[..32], &added), [0; 0]);
    assert_eq!(asked(&w, from, "/ops"), 4);
    assert_eq!(admitted(&shop, &contacts).await, all(32));

    // The Dispatch refuses the last batch: its contacts go one by one, four in a turn.
    refuse_next(&w, ErrorCode::QuotaExceeded);
    assert!(shop.peers_turn(&mut adding).await.unwrap().is_empty());
    assert_eq!(asked(&w, from, "/ops"), 5);
    for contacts in contacts[32..].chunks(4) {
        let added = shop.peers_turn(&mut adding).await.unwrap();
        assert_eq!(refused(contacts, &added), [0; 0]);
    }
    assert_eq!(asked(&w, from, "/ops"), 13);
    assert!(adding.is_done());

    // A removal reads the lists in a turn, and writes in the next ones.
    let from = w.router.log().len();
    let mut removing = PeersCall::remove(&contacts);
    assert!(shop.peers_turn(&mut removing).await.unwrap().is_empty());
    assert_eq!(read_and_written(&w, from), (1, 0));

    // The first removal gets no answer, and those sent with it do. The read of another call goes
    // after them, and the rest of the removals are kept, with no request of their own.
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    let removed = shop.peers_turn(&mut removing).await.unwrap();
    assert_eq!(refused(&contacts[..32], &removed), all(8));
    assert!(shop.kept_peer(&contacts[0]).await.is_ok());
    // What the lists show can't be relied on behind a kept batch: both reasons go then.
    let removed = shop.peers_turn(&mut removing).await.unwrap();
    assert_eq!(refused(&contacts[32..], &removed), all(8));
    let batches = removed.iter().map(|one| {
        let error = one.answer.as_ref().unwrap_err();
        error.kept_batch().unwrap()
    });
    let batches: std::collections::BTreeSet<_> = batches.collect();
    assert_eq!(batches.len(), 2);
    assert!(removing.is_done());
    assert_eq!(read_and_written(&w, from), (1, 4));
    send_kept(&mut shop).await;
    assert_eq!(admitted(&shop, &contacts).await, [0; 0]);
}

/// The shop sends the wallet a request to pay.
async fn requested(shop: &mut Paykit, wallet: &mut Paykit, w: &World) -> RequestRef {
    let request = shop.send_request(w.alice_id(), draft("1", w.clock.now_ms()));
    let request = request.await.unwrap().request.unwrap();
    wallet.receive(None).await.unwrap();
    request
}

/// A wallet whose call for 32 contacts met `fault` for each of its four requests, and the request to
/// pay it had from a shop before.
async fn interrupted(fault: fn() -> Fault) -> (World, Paykit, Paykit, RequestRef, Vec<[u8; 32]>) {
    let w = World::new();
    let mut wallet = crate::blocked_return::contacts_wallet(&w, store()).await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&w.alice_id()).await.unwrap();
    let request = requested(&mut shop, &mut wallet, &w).await;
    let contacts = contacts(&w, 32);
    for _ in 0..4 {
        w.alice.dispatch().fail_next(fault());
    }
    let added = keep(&mut wallet, &contacts).await;
    assert_eq!(refused(&contacts, &added), all(32));
    (w, shop, wallet, request, contacts)
}

fn lost() -> Fault {
    let path = "/ops".into();
    Fault::LoseAnswer { path }
}

async fn pay(wallet: &mut Paykit, request: &RequestRef) -> paykit_sdk::Result<PayOutcome> {
    let paid = wallet.pay_request(request, PayOptions::default()).await;
    paid.outcome
}

/// A payment made right after a call that got no answers, or had no connection, is paid at the first
/// try: the four batches of that call go before its own writes, each once.
#[tokio::test]
async fn test_many_contacts_interrupted_let_the_next_payment_through() {
    let unreachable = || Fault::Unreachable {
        path: "/ops".into(),
        after: 0,
    };
    for fault in [lost, unreachable] {
        let (w, mut shop, mut wallet, request, contacts) = interrupted(fault).await;
        let from = w.router.log().len();
        let paid = pay(&mut wallet, &request).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        let written = asked(&w, from, "/ops");
        assert!(!wallet.app().keeps_batches().await.unwrap());
        assert_eq!(admitted(&wallet, &contacts).await, all(32));
        let applied = w.alice.dispatch().applied();
        let added = applied.iter().map(|op| match op.body().kind {
            OpKind::AllowPut { pubky, .. } => Some(pubky),
            _ => None,
        });
        let added: Vec<_> = added.collect();
        let first = added.iter().position(|one| *one == Some(contacts[0]));
        let added = added[first.unwrap()..].iter().map_while(|one| *one);
        assert_eq!(added.collect::<Vec<_>>(), contacts);

        // The next payment has only its own.
        let request = requested(&mut shop, &mut wallet, &w).await;
        let from = w.router.log().len();
        let paid = pay(&mut wallet, &request).await;
        assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
        assert_eq!(written, 4 + asked(&w, from, "/ops"));
    }
}

/// While the Dispatch still doesn't answer, the payment waits for one answer, not for four: it ends
/// at the first batch without one, with nothing of its own saved or sent.
#[tokio::test]
async fn test_many_contacts_interrupted_hold_a_payment_up_for_one_wait() {
    let (w, _shop, mut wallet, request, contacts) = interrupted(lost).await;
    w.alice.dispatch().fail_next(Fault::LoseAnswerAfter {
        path: "/ops".into(),
        after: 1,
    });
    let from = w.router.log().len();
    let error = pay(&mut wallet, &request).await.unwrap_err();
    assert!(
        matches!(error, PaykitError::Client(AppError::Ahead { .. })),
        "{error:?}"
    );
    assert_eq!(asked(&w, from, "/ops"), 2);
    // Nothing was paid with it, so that try ends, and the next one goes through.
    assert!(wallet.resume_payments().await.unwrap().is_empty());
    let paid = pay(&mut wallet, &request).await;
    assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{paid:?}");
    assert_eq!(admitted(&wallet, &contacts).await, all(32));
}

/// Packing a removal across absent entries answers the absent ones immediately and, if the
/// packed batch is refused by the Dispatch, retries only the present contacts one by one without
/// double-answering or dropping any contact.
#[tokio::test]
async fn test_many_contacts_remove_mixed_absent_and_refused_batch_retry() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let present = contacts(&w, 8);
    keep(&mut shop, &present).await;
    assert_eq!(admitted(&shop, &present).await, all(8));

    let mut mixed = Vec::with_capacity(32);
    for (i, contact) in present.iter().enumerate() {
        mixed.push(*contact);
        for j in 0..3u8 {
            let mut absent = [0xC0u8.wrapping_add(j); 32];
            absent[0] = u8::try_from(i).unwrap();
            mixed.push(absent);
        }
    }

    let from = w.router.log().len();
    let mut removing = PeersCall::remove(&mixed);
    // Turn 1 reads the allow lists.
    assert!(shop.peers_turn(&mut removing).await.unwrap().is_empty());
    assert_eq!(read_and_written(&w, from), (1, 0));

    // Turn 2 answers all 24 absent contacts locally and sends one packed batch of 8 present
    // contacts; the Dispatch refuses it so those 8 retry one by one in subsequent turns.
    refuse_next(&w, ErrorCode::QuotaExceeded);
    let mut seen = Vec::new();
    let turn2 = shop.peers_turn(&mut removing).await.unwrap();
    assert_eq!(turn2.len(), 24);
    assert!(turn2.iter().all(|one| one.answer.is_ok()));
    seen.extend(turn2);
    assert_eq!(asked(&w, from, "/ops"), 1);

    // After a refused batch `listed` resets, so the next turn refreshes allow lists before
    // retrying the 8 present contacts one by one, four per turn.
    for expected_len in [0, 4, 4] {
        let answers = shop.peers_turn(&mut removing).await.unwrap();
        assert_eq!(answers.len(), expected_len);
        assert!(answers.iter().all(|one| one.answer.is_ok()));
        seen.extend(answers);
    }
    assert!(removing.is_done());
    assert_eq!(asked(&w, from, "/ops"), 9);
    assert_eq!(admitted(&shop, &present).await, [0; 0]);

    let answered: std::collections::BTreeSet<_> = seen.iter().map(|one| one.peer).collect();
    let requested: std::collections::BTreeSet<_> = mixed.iter().copied().collect();
    assert_eq!(seen.len(), mixed.len());
    assert_eq!(answered, requested);
}

/// If a wallet stops or pauses between Turn 1 (allow-list read) and Turn 2, both all-absent and
/// mixed turns preserve the existing contract: absent entries inspected in the turn answer `Ok`,
/// pre-write checks fail the remaining (and any present) contacts without network requests, and
/// the call finishes immediately.
#[tokio::test]
async fn test_many_contacts_remove_halted_wallet_matches_all_absent_and_mixed() {
    for paused in [false, true] {
        for mixed in [false, true] {
            let w = World::new();
            let scopes = AppScopes::new().pay().manage_contacts().build().unwrap();
            let mut wallet = w.join(&w.alice, "wallet", scopes).await;
            let all_peers = contacts(&w, 40);
            let mut expected_ok = std::collections::BTreeSet::new();
            let mut expected_err = std::collections::BTreeSet::new();
            if mixed {
                // Keep 8 contacts interleaved inside the first 32 and all 8 after index 32.
                let mut kept = Vec::new();
                for (i, peer) in all_peers[..32].iter().enumerate() {
                    if i % 4 == 0 {
                        kept.push(*peer);
                        expected_err.insert(*peer);
                    } else {
                        expected_ok.insert(*peer);
                    }
                }
                for peer in &all_peers[32..] {
                    kept.push(*peer);
                    expected_err.insert(*peer);
                }
                keep(&mut wallet, &kept).await;
            } else {
                expected_ok.extend(all_peers[..32].iter().copied());
                expected_err.extend(all_peers[32..].iter().copied());
            }

            let mut removing = PeersCall::remove(&all_peers);
            // Turn 1 reads the allow lists.
            assert!(wallet.peers_turn(&mut removing).await.unwrap().is_empty());

            let expected = if paused {
                let backup = wallet.backup().await.unwrap();
                assert!(wallet.app_mut().rotate().await.unwrap());
                let mut other = crate::finish_reconcile::restore_on(&w, &backup, store()).await;
                other.receive(None).await.unwrap();
                assert!(wallet.receive(None).await.unwrap().report.stopped);
                ClientRefusal::Paused
            } else {
                wallet
                    .app_mut()
                    .raise_rollback("paykit", "test rollback")
                    .await
                    .unwrap();
                ClientRefusal::Stopped
            };

            let from = w.router.log().len();
            let answers = wallet.peers_turn(&mut removing).await.unwrap();
            assert_eq!(answers.len(), all_peers.len(), "{expected:?} mixed={mixed}");
            assert!(removing.is_done(), "{expected:?} mixed={mixed}");
            let mut got_ok = std::collections::BTreeSet::new();
            let mut got_err = std::collections::BTreeSet::new();
            for one in answers {
                match one.answer {
                    Ok(()) => {
                        assert!(got_ok.insert(one.peer));
                    }
                    Err(PaykitError::Client(AppError::Refused(refusal))) => {
                        assert_eq!(refusal, expected);
                        assert!(got_err.insert(one.peer));
                    }
                    other => panic!("unexpected answer: {other:?}"),
                }
            }
            assert_eq!(got_ok, expected_ok, "{expected:?} mixed={mixed}");
            assert_eq!(got_err, expected_err, "{expected:?} mixed={mixed}");
            assert_eq!(w.router.log().len(), from, "{expected:?} mixed={mixed}");
        }
    }
}

/// When an unanswered `/ops` request interrupts a packed mixed removal turn, the absent entries
/// inspected in that turn answer `Ok`, the packed present batch is kept with a `kept_batch`
/// error, the remaining present contacts are kept behind it without extra `/ops` requests, and
/// flushing kept batches removes every present contact.
#[tokio::test]
async fn test_many_contacts_remove_mixed_absent_and_unanswered_turn() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let present = contacts(&w, 16);
    keep(&mut shop, &present).await;
    assert_eq!(admitted(&shop, &present).await, all(16));

    let mut list = Vec::with_capacity(40);
    for (i, contact) in present[..8].iter().enumerate() {
        list.push(*contact);
        for j in 0..3u8 {
            let mut absent = [0xE0u8.wrapping_add(j); 32];
            absent[0] = u8::try_from(i).unwrap();
            list.push(absent);
        }
    }
    list.extend_from_slice(&present[8..]);

    let from = w.router.log().len();
    let mut removing = PeersCall::remove(&list);
    assert!(shop.peers_turn(&mut removing).await.unwrap().is_empty());
    assert_eq!(read_and_written(&w, from), (1, 0));

    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    let turn2 = shop.peers_turn(&mut removing).await.unwrap();
    assert_eq!(turn2.len(), 32);
    assert_eq!(turn2.iter().filter(|one| one.answer.is_ok()).count(), 24);
    let kept_turn2: Vec<_> = turn2
        .iter()
        .filter_map(|one| one.answer.as_ref().err().map(|e| (one.peer, e)))
        .collect();
    assert_eq!(kept_turn2.len(), 8);
    assert!(kept_turn2
        .iter()
        .all(|(_, error)| error.kept_batch().is_some()));

    let turn3 = shop.peers_turn(&mut removing).await.unwrap();
    assert_eq!(turn3.len(), 8);
    assert!(turn3
        .iter()
        .all(|one| one.answer.as_ref().unwrap_err().kept_batch().is_some()));
    assert!(removing.is_done());
    assert_eq!(read_and_written(&w, from), (1, 1));

    send_kept(&mut shop).await;
    assert_eq!(admitted(&shop, &present).await, [0; 0]);
}

/// When a two-reason contact overflows an almost-full removal batch immediately after absent
/// entries, `placed` stops right before that contact so it starts the next group cleanly and
/// every contact receives exactly one answer.
#[tokio::test]
async fn test_many_contacts_remove_two_reason_overflow_after_absent_entries() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let present = contacts(&w, 9);
    keep(&mut shop, &present).await;
    // Give `present[7]` both Kept and Reply reasons (2 ops -> 7 + 2 = 9 > MAX_BATCH_ENTRIES).
    shop.app_mut().invite(&present[7]).await.unwrap();
    assert_eq!(admitted(&shop, &present).await, all(9));

    let mut mixed = Vec::new();
    mixed.extend_from_slice(&present[..7]);
    for i in 0..3u8 {
        let mut absent = [0xD0u8; 32];
        absent[0] = i;
        mixed.push(absent);
    }
    mixed.push(present[7]);
    mixed.push(present[8]);

    let from = w.router.log().len();
    let answers = all_turns(&mut shop, PeersCall::remove(&mixed)).await;
    // Allow-list read + 2 write batches: 7 ops (`present[0..7]`) and 3 ops (`present[7..9]`).
    assert_eq!(read_and_written(&w, from), (1, 2));
    assert_eq!(admitted(&shop, &present).await, [0; 0]);

    let answered: std::collections::BTreeSet<_> = answers.iter().map(|one| one.peer).collect();
    let requested: std::collections::BTreeSet<_> = mixed.iter().copied().collect();
    assert_eq!(answers.len(), mixed.len());
    assert_eq!(answered, requested);
    assert!(answers.iter().all(|one| one.answer.is_ok()));
}

/// Adding more than eight contacts never records the ninth contact in the first batch's
/// newly-added list, so a contact whose own batch is unanswered is not asked until its batch is
/// applied.
#[tokio::test]
async fn test_many_contacts_keep_does_not_ask_contact_outside_batch() {
    let w = World::new();
    let mut shop = contacts_shop(&w, store()).await;
    let contacts = contacts(&w, 12);

    // Batch 1 (contacts[..8]) succeeds; Batch 2 (contacts[8..12]) goes unanswered and is kept.
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 1,
    });
    let added = keep(&mut shop, &contacts).await;
    assert_eq!(refused(&contacts, &added), [8, 9, 10, 11]);
    assert_eq!(admitted(&shop, &contacts).await, all(8));
    for (place, contact) in contacts.iter().enumerate() {
        let asks = u64::from(place < 8);
        assert_eq!(w.homeserver.identity_reads(contact), asks, "{place}");
    }

    // Once the kept batch is applied and flushed, contacts[8..12] are admitted and every contact
    // has been asked once.
    shop.send_kept().await.unwrap();
    assert_eq!(admitted(&shop, &contacts).await, all(12));
    shop.flush().await.unwrap();
    for (place, contact) in contacts.iter().enumerate() {
        assert_eq!(w.homeserver.identity_reads(contact), 1, "{place}");
    }
}
