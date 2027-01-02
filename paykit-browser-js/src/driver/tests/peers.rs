//! Calls for several contacts, of the SDK's own wallet.

use super::payments::Payer;
use super::removed_app::code;
use super::*;
use crate::input::pubky_id_text;
use crate::test_world::invite;
use paykit_sdk::KeptPeer;
use pubky_dispatch_client::testing::{Fault, Seeds, TestIdentity};

/// More contacts than one turn writes, and as many as the first one does.
const SEVERAL_TURNS: usize = 40;
const FIRST_TURN: usize = 32;

/// The IDs of `count` people.
fn people(count: usize) -> Vec<[u8; 32]> {
    let person = |n| TestIdentity::new(&Seeds::default(), &format!("person {n}")).public();
    (0..count).map(person).collect()
}

fn named(people: &[[u8; 32]]) -> Vec<String> {
    people.iter().map(pubky_id_text).collect()
}

/// The case of each contact's error, `None` for one that is done.
fn cases(outcomes: &[PeerOutcome]) -> Vec<Option<&'static str>> {
    let cases = outcomes.iter().map(|outcome| outcome.error.as_ref());
    cases.map(|error| error.map(WalletError::case)).collect()
}

fn kept(driver: &Driver, peer: [u8; 32]) -> impl Future<Output = KeptPeer> {
    let read =
        driver.read(move |wallet| Box::pin(async move { Ok(wallet.kept_peer(&peer).await?) }));
    async { read.await.unwrap() }
}

#[tokio::test]
async fn test_driver_contacts_have_an_outcome_each_in_their_order() {
    let p = Payer::new().await;
    let [one, two] = people(2)[..] else { panic!() };
    let mut given = named(&[two, one, two]);
    given.insert(1, "no Pubky ID".into());
    let outcomes = p.driver.keep_peers(given.clone()).await.unwrap();
    let peers: Vec<_> = outcomes.iter().map(|o| o.peer.clone()).collect();
    assert_eq!(peers, given);
    assert_eq!(cases(&outcomes), [None, Some("InvalidInput"), None, None]);
    assert!(matches!(
        outcomes[1].error,
        Some(WalletError::InvalidInput { field: "peers" })
    ));
    assert_eq!(kept(&p.driver, one).await, KeptPeer::Kept);

    // One that isn't there is removed as well.
    let removed = p.driver.remove_peers(named(&people(3))).await.unwrap();
    assert_eq!(cases(&removed), [None; 3]);
    for peer in [one, two] {
        assert_eq!(kept(&p.driver, peer).await, KeptPeer::NotKept);
    }
}

#[tokio::test]
async fn test_driver_call_for_no_contact_answers_none() {
    let p = Payer::new().await;
    assert_eq!(cases(&p.driver.keep_peers(Vec::new()).await.unwrap()), []);
    assert_eq!(cases(&p.driver.remove_peers(Vec::new()).await.unwrap()), []);
}

#[tokio::test]
async fn test_driver_contacts_are_queued_before_the_call_returns() {
    let p = Payer::new().await;
    let one = people(1)[0];
    let keep = p.driver.keep_peers(named(&[one]));
    // Nobody waits for the call yet.
    assert_eq!(kept(&p.driver, one).await, KeptPeer::Kept);
    assert_eq!(cases(&keep.await.unwrap()), [None]);
}

#[tokio::test]
async fn test_driver_other_calls_go_between_the_turns_for_contacts() {
    let p = Payer::new().await;
    let all = people(SEVERAL_TURNS);
    let last = all[SEVERAL_TURNS - 1];
    let keep = p.driver.keep_peers(named(&all));
    // These are queued behind the first turn, and run before the second.
    let between = (kept(&p.driver, all[0]), kept(&p.driver, last));
    let (outcomes, first, second) = tokio::join!(keep, between.0, between.1);
    assert_eq!(cases(&outcomes.unwrap()), vec![None; SEVERAL_TURNS]);
    assert_eq!((first, second), (KeptPeer::Kept, KeptPeer::NotKept));
    assert_eq!(kept(&p.driver, last).await, KeptPeer::Kept);
}

#[tokio::test]
async fn test_driver_contacts_a_closed_wallet_did_not_get_to_have_its_error() {
    let p = Payer::new().await;
    let all = people(SEVERAL_TURNS);
    let keep = p.driver.keep_peers(named(&all));
    // It runs right behind the first turn.
    let shared = Arc::clone(&p.driver.shared);
    let close = p.driver.call(move |_| {
        shared.close();
        Box::pin(async { Ok(()) })
    });
    let (outcomes, closed) = tokio::join!(keep, close);
    closed.unwrap();
    let cases = cases(&outcomes.unwrap());
    let (done, left) = cases.split_at(FIRST_TURN);
    assert!(done.iter().all(Option::is_none), "{cases:?}");
    assert!(left.iter().all(|case| *case == Some("Closed")), "{cases:?}");
}

#[tokio::test]
async fn test_driver_contacts_are_removed_after_a_turn_that_only_reads_the_lists() {
    let p = Payer::new().await;
    let all = people(SEVERAL_TURNS);
    let added = p.driver.keep_peers(named(&all)).await.unwrap();
    assert_eq!(cases(&added), vec![None; SEVERAL_TURNS]);
    let remove = p.driver.remove_peers(named(&all));
    // It is queued behind the first turn, which answers for no contact yet.
    let (outcomes, between) = tokio::join!(remove, kept(&p.driver, all[0]));
    assert_eq!(between, KeptPeer::Kept);
    assert_eq!(cases(&outcomes.unwrap()), vec![None; SEVERAL_TURNS]);
    for peer in [all[0], all[SEVERAL_TURNS - 1]] {
        assert_eq!(kept(&p.driver, peer).await, KeptPeer::NotKept);
    }
}

#[tokio::test]
async fn test_driver_removal_closed_after_it_read_the_lists_fails_as_a_whole() {
    let p = Payer::new().await;
    let all = named(&people(SEVERAL_TURNS));
    p.driver.keep_peers(all.clone()).await.unwrap();
    let remove = p.driver.remove_peers(all);
    // It runs right behind the first turn.
    let shared = Arc::clone(&p.driver.shared);
    let close = p.driver.call(move |_| {
        shared.close();
        Box::pin(async { Ok(()) })
    });
    let (removed, closed) = tokio::join!(remove, close);
    closed.unwrap();
    assert_eq!(refused(removed), "Closed");
}

#[tokio::test]
async fn test_driver_call_for_contacts_fails_when_its_first_turn_does() {
    let p = Payer::new().await;
    p.world.remove(p.app);
    assert_eq!(code(invite(&p.driver).await), "app_removed");
    let people = named(&people(1));
    assert_eq!(
        code(p.driver.keep_peers(people.clone()).await),
        "app_removed"
    );
    p.driver.close().await.unwrap();
    assert_eq!(refused(p.driver.remove_peers(people).await), "Closed");
}

#[tokio::test]
async fn test_driver_contact_without_an_answer_may_have_been_added_only_if_it_is_kept() {
    let p = Payer::new().await;
    let all = named(&people(SEVERAL_TURNS));
    // A removal of many reads the lists first, and that writes nothing.
    p.world.own_dispatch().fail_next(Fault::LoseAnswer {
        path: "/allow".into(),
    });
    let removed = p.driver.remove_peers(all.clone()).await;
    assert_eq!(refused(removed), "NotSent");
    // The addition is kept to go again.
    p.world.lose_own_dispatch();
    let added = p.driver.keep_peers(all[..1].to_vec()).await.unwrap();
    assert_eq!(cases(&added), [Some("OutcomeUnknown")]);
    // None can be written while the first one waits.
    let others = p.driver.keep_peers(all[1..].to_vec()).await.unwrap();
    assert!(cases(&others).iter().all(|case| *case == Some("NotSent")));
}

#[tokio::test]
async fn test_driver_read_of_the_feed_ends_for_contacts_that_wait() {
    let p = Payer::new().await;
    let read = p.driver.shared.read_feed(|_, waiting| {
        Box::pin(async move {
            for _ in 0..1_000 {
                tokio::task::yield_now().await;
            }
            Ok(waiting.any())
        })
    });
    let keep = p.driver.keep_peers(named(&people(1)));
    let (gave_way, kept) = tokio::join!(read, keep);
    assert!(gave_way.unwrap());
    assert_eq!(cases(&kept.unwrap()), [None]);
}
