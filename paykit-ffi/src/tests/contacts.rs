//! Contact management exports: allow list, kept contacts, reply grants, and block/unblock
//! (Dispatch spec 7; Paykit spec 8.1).

use super::{
    first_setup,
    lookups::{as_time_passes, held_back},
    method::Account,
    refusal::categorized,
    storage::DeviceStore,
    wallet::{enrolled_payer, enrolled_wallet, host, run},
    TestResult,
};
use crate::{
    contacts::why_not, KeptPeer, NativeWallet, PeerAnswer, ReplyOrigin, WalletError, WalletHost,
    WalletScopes,
};
use paykit_sdk::AppScopes;
use pubky_dispatch_client::app::AppError;
use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, Request, Response, Transport, TransportError,
};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::{CertChange, UserConfirmed};
use std::sync::{Arc, Mutex};

async fn manage_contacts_roundtrip(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_host, wallet, _app_id, _signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account,
        WalletScopes {
            pay: true,
            manage_contacts: true,
            ..Default::default()
        },
        None,
    ))
    .await?;

    let peer = world.identity("contact-peer")?.public();
    let other = world.identity("blocked-peer")?.public();

    // Invalid identity lengths are refused before touching the wallet worker.
    for bad in [vec![], vec![1; 31], vec![1; 33]] {
        assert!(matches!(
            wallet.admits(bad.clone()).await,
            Err(WalletError::InvalidInput { field }) if field == "peer identity"
        ));
        assert!(matches!(
            wallet.kept_peer(bad.clone()).await,
            Err(WalletError::InvalidInput { field }) if field == "peer identity"
        ));
        assert!(matches!(
            wallet.keep_peer(bad.clone()).await,
            Err(WalletError::InvalidInput { field }) if field == "peer identity"
        ));
        assert!(matches!(
            wallet.remove_kept_peer(bad.clone()).await,
            Err(WalletError::InvalidInput { field }) if field == "peer identity"
        ));
        assert!(matches!(
            wallet.remove_reply(bad.clone()).await,
            Err(WalletError::InvalidInput { field }) if field == "peer identity"
        ));
        assert!(matches!(
            wallet.block(bad.clone()).await,
            Err(WalletError::InvalidInput { field }) if field == "peer identity"
        ));
        assert!(matches!(
            wallet.unblock(bad).await,
            Err(WalletError::InvalidInput { field }) if field == "peer identity"
        ));
    }

    // Initially empty allow list and neither peer admitted.
    let initial = wallet.allow_list().await?;
    assert!(initial.peers.is_empty());
    assert!(initial.deny.is_empty());
    assert!(!wallet.admits(peer.into()).await?);

    // `allow_connect` grants reply admission; `keep_peer` adds the explicit kept reason.
    wallet.allow_connect(peer.into()).await?;
    assert_ne!(wallet.kept_peer(peer.into()).await?, KeptPeer::Kept);
    wallet.keep_peer(peer.into()).await?;
    assert!(wallet.admits(peer.into()).await?);
    assert_eq!(wallet.kept_peer(peer.into()).await?, KeptPeer::Kept);

    let list = wallet.allow_list().await?;
    assert_eq!(list.peers.len(), 1);
    let entry = &list.peers[0];
    assert_eq!(entry.pubky, peer.to_vec());
    assert!(entry.kept);
    let reply = entry.reply.as_ref().ok_or("expected reply grant")?;
    assert_eq!(
        reply.origin,
        ReplyOrigin::App {
            app_id: wallet.app_id().await?,
        }
    );

    // Removing the kept reason leaves the reply grant in place: admitted, but no contact any more.
    wallet.remove_kept_peer(peer.into()).await?;
    assert_eq!(wallet.kept_peer(peer.into()).await?, KeptPeer::NotKept);
    let after_unkeep = wallet.allow_list().await?;
    assert_eq!(after_unkeep.peers.len(), 1);
    assert!(!after_unkeep.peers[0].kept);
    assert!(after_unkeep.peers[0].reply.is_some());
    assert!(wallet.admits(peer.into()).await?);

    // Removing the reply grant removes the peer from the allow list entirely.
    wallet.remove_reply(peer.into()).await?;
    let after_remove = wallet.allow_list().await?;
    assert!(after_remove.peers.is_empty());
    assert!(!wallet.admits(peer.into()).await?);

    // `block` adds the peer to the deny list and overrides admission; `unblock` removes it
    // via Paykit's block-floor path.
    wallet.keep_peer(other.into()).await?;
    assert!(wallet.admits(other.into()).await?);
    assert!(wallet.blocked_counterparties().await?.is_empty());
    wallet.block(other.into()).await?;
    assert_eq!(wallet.blocked_counterparties().await?, vec![other.to_vec()]);
    assert!(!wallet.admits(other.into()).await?);
    assert_eq!(wallet.kept_peer(other.into()).await?, KeptPeer::Blocked);
    let blocked_list = wallet.allow_list().await?;
    assert_eq!(blocked_list.deny, vec![other.to_vec()]);

    wallet.unblock(other.into()).await?;
    assert!(wallet.blocked_counterparties().await?.is_empty());
    let unblocked_list = wallet.allow_list().await?;
    assert!(unblocked_list.deny.is_empty());
    assert!(wallet.admits(other.into()).await?);
    assert_eq!(wallet.kept_peer(other.into()).await?, KeptPeer::Kept);

    Ok(())
}

#[test]
fn test_contacts_allow_list_manage_and_block_unblock() {
    run(Backend::Scripted, manage_contacts_roundtrip);
}

async fn contacts_require_manage_scope(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    // Pay-only wallet (holds `paykit_contacts` / `lists.read`, NOT `paykit_manage_contacts`).
    let (_host, pay_only, _app_id, _signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account,
        WalletScopes {
            pay: true,
            ..Default::default()
        },
        None,
    ))
    .await?;
    let peer = world.identity("scoped-peer")?.public();
    // Reading the allow list succeeds with `paykit_contacts`.
    assert!(pay_only.allow_list().await?.peers.is_empty());
    // Without `paykit_manage_contacts` every change asks for the scope (Paykit spec 3.1).
    for refused in [
        pay_only.keep_peer(peer.into()).await,
        pay_only.remove_kept_peer(peer.into()).await,
        pay_only.remove_reply(peer.into()).await,
        // Also with an entry that is refused by itself.
        pay_only
            .keep_peers(vec![vec![7; 31], peer.into()])
            .await
            .map(drop),
        pay_only.remove_peers(vec![peer.into()]).await.map(drop),
        pay_only.block(peer.into()).await,
        pay_only.unblock(peer.into()).await,
    ] {
        let (category, failure) = refused.err().and_then(categorized).ok_or("not refused")?;
        assert_eq!(
            (category, failure.code().as_str()),
            ("needs_user", "scope_missing")
        );
    }
    pay_only.shutdown().await?;
    Ok(())
}

/// One call adds or removes many contacts, and answers for each entry in the order given, also
/// for one named twice and for one that names no identity. A call that waits for the wallet
/// meanwhile goes between two of its turns, and the rest is done all the same.
async fn many_contacts_in_one_call(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (_host, wallet, _app_id, _signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    wallet.receive().await?;
    let mut peers: Vec<Vec<u8>> = Vec::new();
    for n in 0..40 {
        peers.push(world.identity(&format!("many-{n}"))?.public().into());
    }
    peers.push(peers[4].clone());
    peers.insert(3, vec![7; 31]);
    let check = |answers: Vec<PeerAnswer>| {
        let named: Vec<_> = answers.iter().map(|answer| answer.peer.clone()).collect();
        assert_eq!(named, peers);
        for (place, answer) in answers.into_iter().enumerate() {
            match answer.error {
                None => assert_ne!(place, 3),
                Some(WalletError::InvalidInput { field }) => {
                    assert_eq!((place, field.as_str()), (3, "peer identity"));
                }
                Some(error) => panic!("entry {place}: {error:?}"),
            }
        }
    };
    // The wallet is held until all three are queued, so the calls for many begin with one that
    // waits behind them.
    let (held, added, admitted) = tokio::join!(
        wallet.lend(async |_| ()),
        wallet.keep_peers(peers.clone()),
        wallet.admits(peers[39].clone()),
    );
    held?;
    check(added?);
    assert!(!admitted?);
    let valid: Vec<_> = peers.iter().filter(|peer| peer.len() == 32).collect();
    for peer in valid.iter().copied().cloned() {
        assert!(wallet.admits(peer).await?);
    }
    let (held, removed, admitted) = tokio::join!(
        wallet.lend(async |_| ()),
        wallet.remove_peers(peers.clone()),
        wallet.admits(peers[39].clone()),
    );
    held?;
    check(removed?);
    assert!(admitted?);
    for peer in valid.into_iter().cloned() {
        assert!(!wallet.admits(peer).await?);
    }
    assert!(wallet.keep_peers(Vec::new()).await?.is_empty());
    wallet.shutdown().await?;
    Ok(())
}

/// Between two turns of a call for many contacts everything else that waits for the wallet has
/// its turn, a `receive` too. What the user does about a contact then stands, although the call
/// names that contact a second time further on.
async fn others_go_between_two_turns(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (host, wallet, app_id, _signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    wallet.receive().await?;
    let mut peers: Vec<Vec<u8>> = Vec::new();
    for n in 0..40 {
        peers.push(world.identity(&format!("between-{n}"))?.public().into());
    }
    // The wallet waits while its value is lent, so what is noted then is in the wallet's own order,
    // not in the one in which this thread sees the answers.
    let ended = Mutex::new(Vec::new());
    let (held, added, read, noted) = tokio::join!(
        wallet.lend(async |_| ()),
        async {
            let added = wallet.keep_peers(peers.clone()).await;
            ended.lock().unwrap().push("added");
            added
        },
        wallet.receive(),
        wallet.lend(async |_| ended.lock().unwrap().push("others")),
    );
    held?;
    read?;
    noted?;
    assert!(added?.iter().all(|one| one.error.is_none()));
    assert_eq!(*ended.lock().unwrap(), ["others", "added"]);

    let removed = wallet.remove_peers(peers.clone()).await?;
    assert!(removed.iter().all(|one| one.error.is_none()));
    let mut twice = peers.clone();
    twice.push(peers[0].clone());
    let (held, added, removed) = tokio::join!(
        wallet.lend(async |_| ()),
        wallet.keep_peers(twice),
        wallet.remove_kept_peer(peers[0].clone()),
    );
    held?;
    removed?;
    assert!(added?.iter().all(|one| one.error.is_none()));
    for (place, peer) in peers.iter().enumerate() {
        assert_eq!(wallet.admits(peer.clone()).await?, place != 0);
    }

    // Also while the Dispatch can't be reached, and most of the call asks it nothing.
    wallet.shutdown().await?;
    let (host, fault) = host_with_fault(host);
    let wallet = host.load(app_id).await?;
    fault.fail_on(Some("/ops"));
    ended.lock().unwrap().clear();
    let (held, added, kept, noted) = tokio::join!(
        wallet.lend(async |_| ()),
        async {
            let added = wallet.keep_peers(peers.clone()).await;
            ended.lock().unwrap().push("added");
            added
        },
        wallet.kept_peer(peers[0].clone()),
        wallet.lend(async |_| ended.lock().unwrap().push("others")),
    );
    held?;
    kept?;
    noted?;
    assert!(added?.iter().all(|one| one.error.is_some()));
    assert_eq!(*ended.lock().unwrap(), ["others", "added"]);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_contacts_many_let_others_go_between_two_turns() {
    run(Backend::Scripted, others_go_between_two_turns);
}

/// The host stops waiting for a call for many contacts, as a cancelled Kotlin coroutine does,
/// while its first requests are under way: the call ends after those, although nothing else asks
/// for the wallet.
async fn given_up_in_the_first_turn(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (_host, wallet, _app_id, _signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    wallet.receive().await?;
    let mut peers: Vec<Vec<u8>> = Vec::new();
    for n in 0..40 {
        peers.push(world.identity(&format!("given-up-{n}"))?.public().into());
    }
    world.hold_back_next("POST", "/ops");
    tokio::select! {
        added = wallet.keep_peers(peers.clone()) => panic!("{added:?}"),
        () = held_back(world, 1) => {}
    }
    world.let_go();
    // No other call may end it here, so nothing asks the wallet for a moment.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    for (place, peer) in peers.iter().enumerate() {
        assert_eq!(
            wallet.admits(peer.clone()).await?,
            place < 32,
            "contact {place}"
        );
    }

    // One given up before its turn came does nothing. The wallet is held until it is given up.
    let (given_up, until) = tokio::sync::oneshot::channel();
    let (held, ()) = tokio::join!(wallet.lend(async |_| until.await), async {
        tokio::select! {
            biased;
            removed = wallet.remove_peers(peers.clone()) => panic!("{removed:?}"),
            () = std::future::ready(()) => {}
        }
        given_up.send(()).unwrap();
    });
    held??;
    assert!(wallet.admits(peers[0].clone()).await?);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_contacts_many_given_up_end_after_the_turn_under_way() {
    run(Backend::Scripted, given_up_in_the_first_turn);
}

#[test]
fn test_contacts_many_in_one_call_on_scripted() {
    run(Backend::Scripted, many_contacts_in_one_call);
}

#[test]
fn test_contacts_many_in_one_call_on_service() {
    run(Backend::Service, many_contacts_in_one_call);
}

/// The wallet is closed while a call for many contacts is under way: what its first turn did
/// keeps its answers and stays done, and each contact it didn't get to has the error. Only a
/// call that no turn began for fails as a whole.
async fn closed_between_two_turns(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (host, wallet, app_id, _signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account,
        scopes.clone(),
        None,
    ))
    .await?;
    wallet.receive().await?;
    let mut peers: Vec<Vec<u8>> = Vec::new();
    for n in 0..40 {
        peers.push(world.identity(&format!("closed-{n}"))?.public().into());
    }
    peers.insert(3, vec![7; 31]);
    // Which of the valid ones were done. Every other has the error.
    let done = |answers: Vec<PeerAnswer>| {
        let named: Vec<_> = answers.iter().map(|answer| answer.peer.clone()).collect();
        assert_eq!(named, peers);
        let mut errors: Vec<_> = answers.into_iter().map(|answer| answer.error).collect();
        let bad = errors.remove(3);
        assert!(matches!(bad, Some(WalletError::InvalidInput { .. })));
        let mut done = Vec::new();
        for (place, error) in errors.into_iter().enumerate() {
            match error {
                None => done.push(place),
                Some(error) => assert!(matches!(error, WalletError::Closed), "{error:?}"),
            }
        }
        done
    };
    let (held, added, closed) = tokio::join!(
        wallet.lend(async |_| ()),
        wallet.keep_peers(peers.clone()),
        wallet.shutdown(),
    );
    held?;
    closed?;
    assert_eq!(done(added?), Vec::from_iter(0..32));
    let refused = wallet.keep_peers(peers.clone()).await;
    assert!(matches!(refused, Err(WalletError::Closed)));

    let wallet = host.load(app_id.clone()).await?;
    let admitted = async |wallet: &NativeWallet| {
        let mut admitted = Vec::new();
        for (place, peer) in peers.iter().filter(|peer| peer.len() == 32).enumerate() {
            if wallet.admits(peer.clone()).await? {
                admitted.push(place);
            }
        }
        Ok::<_, WalletError>(admitted)
    };
    assert_eq!(admitted(&wallet).await?, Vec::from_iter(0..32));
    let all = done(wallet.keep_peers(peers.clone()).await?);
    assert_eq!(all, Vec::from_iter(0..40));
    let (held, removed, closed) = tokio::join!(
        wallet.lend(async |_| ()),
        wallet.remove_peers(peers.clone()),
        wallet.shutdown(),
    );
    held?;
    closed?;
    // The first turn of a removal only reads the lists, so nothing was done. The entry that names
    // no identity keeps its answer all the same.
    assert!(removed.is_ok(), "the call failed as a whole: {removed:?}");
    assert!(done(removed?).is_empty());
    let wallet = host.load(app_id).await?;
    assert_eq!(admitted(&wallet).await?, Vec::from_iter(0..40));
    wallet.shutdown().await?;

    // The contacts of a batch the Dispatch refuses go on their own in later turns. Those added
    // beside it keep their answers all the same.
    let refusing = first_setup::Wallet::with_scopes(world, scopes).await?;
    let wallet = refusing.joins().await?;
    wallet.receive().await?;
    refusing.refuse("/ops", ErrorCode::QuotaExceeded, serde_json::Value::Null);
    let (held, added, closed) = tokio::join!(
        wallet.lend(async |_| ()),
        wallet.keep_peers(peers.clone()),
        wallet.shutdown(),
    );
    held?;
    closed?;
    assert_eq!(done(added?), Vec::from_iter(8..32));
    let wallet = refusing.host.load(wallet.app_id().await?).await?;
    assert_eq!(admitted(&wallet).await?, Vec::from_iter(8..32));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_contacts_many_closed_between_two_turns_keep_what_was_done() {
    run(Backend::Scripted, closed_between_two_turns);
}

/// The user signs out while the first turn of a call for many contacts waits for the answer to its
/// batch: the entry that names no identity keeps its answer, and each of the others has the error.
async fn left_while_contacts_wait(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (_host, wallet, _, _signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    wallet.receive().await?;
    let peer = |name: &str| world.identity(name).map(|peer| peer.public().to_vec());
    let peers = vec![peer("left-0")?, vec![7; 31], peer("left-1")?];
    world.hold_back("POST", "/ops");
    let leaving = async {
        held_back(world, 1).await;
        wallet.clone().leave_dispatch(100).await
    };
    let (added, left) = tokio::join!(wallet.keep_peers(peers), leaving);
    left?;
    assert!(added.is_ok(), "the call failed as a whole: {added:?}");
    let errors: Vec<_> = added?.into_iter().map(|answer| answer.error).collect();
    assert!(
        matches!(
            errors[..],
            [
                Some(WalletError::Closed),
                Some(WalletError::InvalidInput { .. }),
                Some(WalletError::Closed),
            ]
        ),
        "{errors:?}"
    );
    Ok(())
}

#[test]
fn test_contacts_many_left_in_the_middle_keep_an_invalid_input() {
    run(Backend::Scripted, left_while_contacts_wait);
}

/// The answer for a contact leaves open whether it was written only where a batch is kept for it.
#[test]
fn test_contacts_answer_without_a_kept_batch_says_nothing_was_written() {
    let unanswered = || AppError::Transport(TransportError::Timeout);
    let kept = AppError::Kept {
        batch_id: [1; 16],
        error: Box::new(unanswered()),
    };
    for (error, expected) in [(unanswered(), "not_sent"), (kept, "outcome_unknown")] {
        let (category, failure) = categorized(why_not(error.into())).unwrap();
        assert_eq!(category, expected);
        assert_eq!(failure.kept_batch.is_some(), expected == "outcome_unknown");
    }
}

/// The read of the lists that a removal begins with gets no answer: the call fails with an error
/// that says nothing was done, and the same call made again removes the contacts.
async fn removal_whose_lists_get_no_answer(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (host, wallet, app_id, _signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    wallet.shutdown().await?;
    let (host, fault) = host_with_fault(host);
    let wallet = host.load(app_id).await?;
    wallet.receive().await?;
    let mut peers: Vec<Vec<u8>> = Vec::new();
    for n in 0..6 {
        peers.push(world.identity(&format!("unread-{n}"))?.public().into());
    }
    let added = wallet.keep_peers(peers.clone()).await?;
    assert!(added.iter().all(|one| one.error.is_none()));
    fault.leave_unanswered(Some("/allow"));
    let refused = wallet.remove_peers(peers.clone()).await.unwrap_err();
    let WalletError::NotSent { failure } = &refused else {
        panic!("{refused:?}");
    };
    assert_eq!(failure.code, "transport_no_answer");
    assert_eq!(failure.kept_batch, None);
    for peer in &peers {
        assert!(wallet.admits(peer.clone()).await?);
    }
    fault.leave_unanswered(None);
    let removed = wallet.remove_peers(peers.clone()).await?;
    assert!(removed.iter().all(|one| one.error.is_none()));
    for peer in &peers {
        assert!(!wallet.admits(peer.clone()).await?);
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_contacts_removal_whose_lists_get_no_answer_did_nothing() {
    run(Backend::Scripted, removal_whose_lists_get_no_answer);
}

/// Adding a contact has the wallet look the contact up, to ask it for what was refused before
/// (Paykit spec 9). One that can't be found is added all the same, and looked up once.
async fn adding_a_contact_asks_it_once(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (_host, wallet, _app_id, _signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    // Before the wallet knows its deny list it asks nobody.
    let early = world.identity("early-peer")?.public();
    wallet.keep_peer(early.into()).await?;
    assert!(wallet.admits(early.into()).await?);
    wallet.receive().await?;
    let peer = world.identity("away-peer")?.public();
    wallet.keep_peer(peer.into()).await?;
    assert!(wallet.admits(peer.into()).await?);
    // No flush waits for it.
    for mut task in wallet.senders.under_way() {
        while task.changed().await.is_ok() {}
    }
    for _ in 0..2 {
        wallet.flush().await?;
        assert_eq!(world.files().identity_reads(&peer), 1);
        assert_eq!(world.files().identity_reads(&early), 0);
    }
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_contacts_adding_one_asks_it_once() {
    run(Backend::Scripted, adding_a_contact_asks_it_once);
}

/// A wallet is restored from a backup with two contacts, one of which the user removed after it.
/// Until its first `receive` it can't tell of either; from then on it knows which one is kept.
async fn contacts_of_a_backup_count_from_the_first_receive(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let kept = world.identity("kept-peer")?.public();
    let removed = world.identity("removed-peer")?.public();
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let enrolled = enrolled_wallet(world, root.path(), account.clone(), scopes, None);
    let (_host, wallet, app_id, _signer) = Box::pin(enrolled).await?;
    wallet.keep_peer(kept.into()).await?;
    wallet.keep_peer(removed.into()).await?;
    let backup = wallet.backup().await?;
    wallet.remove_kept_peer(removed.into()).await?;
    wallet.shutdown().await?;

    let restored_dir = tempfile::tempdir()?;
    let restored_host = host(world, restored_dir.path(), account);
    let _ = DeviceStore::open(restored_dir.path());
    let restored = restored_host.restore(app_id, backup).await?;
    for peer in [kept, removed] {
        assert_eq!(restored.kept_peer(peer.into()).await?, KeptPeer::Unknown);
    }
    restored.receive().await?;
    assert_eq!(restored.kept_peer(kept.into()).await?, KeptPeer::Kept);
    assert_eq!(restored.kept_peer(removed.into()).await?, KeptPeer::NotKept);
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_contacts_of_a_backup_count_from_the_first_receive() {
    run(
        Backend::Scripted,
        contacts_of_a_backup_count_from_the_first_receive,
    );
    run(
        Backend::Service,
        contacts_of_a_backup_count_from_the_first_receive,
    );
}

/// A wallet restored from a backup whose certificate its signer renewed since, with or without
/// `paykit_manage_contacts` (`granted`): the first read takes the renewal, and the contact
/// calls go by it (Paykit spec 3.1).
async fn contacts_restore_goes_by_the_renewed_scopes(world: &World, granted: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let peer = world.identity("restored-peer")?.public();
    let (_host, wallet, app_id, mut signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account.clone(),
        WalletScopes {
            pay: true,
            manage_contacts: !granted,
            ..Default::default()
        },
        None,
    ))
    .await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    let scopes = AppScopes::new().pay();
    let scopes = if granted {
        scopes.manage_contacts()
    } else {
        scopes
    };
    let change = CertChange {
        scopes: Some(scopes.build()?.scopes),
        ..Default::default()
    };
    world.advance_ms(1_000);
    Box::pin(signer.renew(crate::fixed(app_id.clone(), "app id")?, change)).await?;

    let restored_dir = tempfile::tempdir()?;
    let restored_host = host(world, restored_dir.path(), account);
    let _ = DeviceStore::open(restored_dir.path());
    let restored = restored_host.restore(app_id, backup).await?;
    if granted {
        restored.keep_peer(peer.into()).await?;
        assert!(restored.admits(peer.into()).await?);
    }
    for changed in [
        restored.keep_peer(peer.into()).await,
        restored.remove_kept_peer(peer.into()).await,
        restored.remove_reply(peer.into()).await,
    ] {
        if granted {
            changed?;
            continue;
        }
        let (category, failure) = changed.err().and_then(categorized).ok_or("not refused")?;
        assert_eq!(
            (category, failure.code().as_str()),
            ("needs_user", "scope_missing")
        );
    }
    restored.shutdown().await?;
    Ok(())
}

/// A wallet without `paykit_manage_contacts`, restored after its signer removed it: each call
/// that changes contacts makes the first read and tells the removal (Dispatch spec 12.2),
/// not the missing scope.
async fn contacts_restore_of_a_removed_wallet(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let peer = world.identity("restored-peer")?.public();
    let (_host, wallet, app_id, mut signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    let id = crate::fixed(app_id.clone(), "app id")?;
    Box::pin(signer.revoke(id, None, UserConfirmed::shown_and_confirmed())).await?;

    for call in 0..4 {
        let restored_dir = tempfile::tempdir()?;
        let restored_host = host(world, restored_dir.path(), account.clone());
        let _ = DeviceStore::open(restored_dir.path());
        let restored = restored_host
            .restore(app_id.clone(), backup.clone())
            .await?;
        let refused = match call {
            0 => restored.keep_peer(peer.into()).await,
            1 => restored.remove_kept_peer(peer.into()).await,
            2 => restored.remove_reply(peer.into()).await,
            _ => restored.block(peer.into()).await,
        };
        let (category, failure) = refused.err().and_then(categorized).ok_or("not refused")?;
        assert_eq!(
            (category, failure.code().as_str()),
            ("needs_user", "app_removed"),
            "call {call}"
        );
        restored.shutdown().await?;
    }
    Ok(())
}

/// Transport wrapper that fails requests matching a configured path suffix with a
/// pre-submission connection error (`TransportError::Connect`).
pub(super) struct FailingTransport {
    inner: Arc<dyn Transport>,
    fail_rule: Mutex<Option<(&'static str, Option<&'static str>)>>,
    /// The end of the path of the reads that get no answer.
    unanswered_read: Mutex<Option<&'static str>>,
}

impl FailingTransport {
    fn over(inner: Arc<dyn Transport>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fail_rule: Mutex::new(None),
            unanswered_read: Mutex::new(None),
        })
    }

    pub(super) fn fail_on(&self, suffix: Option<&'static str>) {
        *self.fail_rule.lock().unwrap() = suffix.map(|s| (s, None));
    }

    fn fail_on_body(&self, suffix: &'static str, body_contains: &'static str) {
        *self.fail_rule.lock().unwrap() = Some((suffix, Some(body_contains)));
    }

    fn leave_unanswered(&self, read: Option<&'static str>) {
        *self.unanswered_read.lock().unwrap() = read;
    }

    fn unanswered(&self, request: &Request) -> bool {
        let read = self.unanswered_read.lock().unwrap();
        request.method == "GET" && read.is_some_and(|end| request.path_and_query.ends_with(end))
    }

    fn should_fail(&self, request: &Request) -> bool {
        let guard = self.fail_rule.lock().unwrap();
        guard.is_some_and(|(suffix, needle)| {
            request.method == "POST"
                && request.path_and_query.ends_with(suffix)
                && needle.is_none_or(|n| {
                    std::str::from_utf8(&request.body).is_ok_and(|body| body.contains(n))
                })
        })
    }
}

impl Transport for FailingTransport {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if self.unanswered(&request) {
            return Box::pin(async { Err(TransportError::Timeout) });
        }
        if self.should_fail(&request) {
            return Box::pin(async { Err(TransportError::Connect("injected offline".into())) });
        }
        self.inner.send(request)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        if self.should_fail(&request) {
            return Box::pin(async { Err(TransportError::Connect("injected offline".into())) });
        }
        self.inner.send_before(request, first)
    }
}

pub(super) fn host_with_fault(host: Arc<WalletHost>) -> (Arc<WalletHost>, Arc<FailingTransport>) {
    let mut host = Arc::into_inner(host).expect("unique host handle");
    let fault = FailingTransport::over(host.transport.clone());
    host.transport = fault.clone();
    (Arc::new(host), fault)
}

async fn pending_local_block_reflected_in_reads(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet_host, wallet, app_id, _signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account,
        WalletScopes {
            pay: true,
            manage_contacts: true,
            ..Default::default()
        },
        None,
    ))
    .await?;
    let peer = world.identity("queued-block-peer")?.public();
    wallet.keep_peer(peer.into()).await?;
    assert!(wallet.admits(peer.into()).await?);
    wallet.shutdown().await?;

    // Reopen through a transport that fails `POST /ops` before submission so `block()`
    // retains the deny batch locally and returns `Ok(())`.
    let (fault_host, fault) = host_with_fault(wallet_host);
    let wallet = fault_host.load(app_id).await?;
    assert!(wallet.admits(peer.into()).await?);

    fault.fail_on(Some("/ops"));
    wallet.block(peer.into()).await?;

    // Paykit's effective block state must immediately reflect the pending local block in
    // `admits()`, `kept_peer()` and `allow_list().deny`.
    assert!(!wallet.admits(peer.into()).await?);
    assert_eq!(wallet.kept_peer(peer.into()).await?, KeptPeer::Blocked);
    let list = wallet.allow_list().await?;
    assert!(
        list.deny.contains(&peer.to_vec()),
        "expected pending local block in allow_list().deny, got {:?}",
        list.deny
    );

    // Once connectivity returns, `receive()` settles the retained batch and the peer stays
    // blocked.
    fault.fail_on(None);
    wallet.receive_and_look_up().await?;
    assert!(!wallet.admits(peer.into()).await?);
    assert!(wallet.allow_list().await?.deny.contains(&peer.to_vec()));
    // The Dispatch's own list, which Paykit's kept block doesn't cover, holds it now.
    let denied = wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                let raw = app.app_mut().allow_list().await?;
                Ok(raw.deny.contains(&peer))
            })
        })
        .await?;
    assert!(denied, "the block reaches the Dispatch");
    wallet.shutdown().await?;
    Ok(())
}

async fn provider_loss_lists_step_includes_owed_denies(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet_host, wallet, app_id, mut signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account,
        WalletScopes {
            pay: true,
            manage_contacts: true,
            ..Default::default()
        },
        None,
    ))
    .await?;
    let blocked = world.identity("loss-blocked-peer")?.public();
    wallet.keep_peer(blocked.into()).await?;
    wallet.block(blocked.into()).await?;
    assert!(!wallet.admits(blocked.into()).await?);
    assert!(wallet.allow_list().await?.deny.contains(&blocked.to_vec()));
    wallet.shutdown().await?;

    // Declare provider loss to a new Dispatch service that does not hold the deny entries yet.
    let owner = world.identity("buyer")?;
    Box::pin(world.set_account_missing("https://buyer.payments.test", &owner, true)).await?;
    let successor = "https://new-contacts-buyer.payments.test";
    world.add_dispatch(successor, &[&owner]).await?;
    Box::pin(signer.declare_provider_loss(
        successor,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;

    // Reopen through a transport that blocks the list upload (`POST /recovery/upload`
    // carrying `"deny"`) so the wallet finishes earlier steps, parks in `RecoveryStep::Lists`,
    // and keeps `blocked` in `recovery_deny_entries`.
    let (fault_host, fault) = host_with_fault(wallet_host);
    fault.fail_on_body("/recovery/upload", "\"deny\"");
    let wallet = fault_host.load(app_id).await?;
    for _ in 0..8 {
        // After the upload that fails it asks for an answer first, with a wait for the feed.
        let _ = as_time_passes(world, Box::pin(wallet.receive_and_look_up())).await;
    }

    // Confirm we are parked in `RecoveryStep::Lists` with `blocked` still owed and absent
    // from the raw Dispatch `GET /allow` response, while Paykit's `allow_list()` and
    // `admits()` both reflect the block.
    let (step, owed_has_blocked, raw_has_blocked) = wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                let step = app.app().recovery_info().await?.map(|info| info.step);
                let owed = app.app().recovery_deny_entries().await?;
                let raw = app.app_mut().allow_list().await?;
                Ok((
                    step,
                    owed.iter().any(|entry| entry.pubky == blocked),
                    raw.deny.contains(&blocked),
                ))
            })
        })
        .await?;
    assert_eq!(step, Some(pubky_dispatch_client::app::RecoveryStep::Lists));
    assert!(
        owed_has_blocked,
        "expected blocked peer in recovery_deny_entries"
    );
    assert!(
        !raw_has_blocked,
        "new service should not hold the owed deny entry before upload"
    );

    assert!(!wallet.admits(blocked.into()).await?);
    let list = wallet.allow_list().await?;
    assert!(
        list.deny.contains(&blocked.to_vec()),
        "expected owed deny entry in allow_list().deny during provider-loss Lists step"
    );
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_contacts_require_manage_scope() {
    run(Backend::Scripted, contacts_require_manage_scope);
}

#[test]
fn test_contacts_restore_changes_need_the_scope_of_the_renewed_certificate() {
    run(Backend::Scripted, async |world: &World| {
        contacts_restore_goes_by_the_renewed_scopes(world, false).await
    });
}

#[test]
fn test_contacts_restore_changes_go_once_the_first_read_takes_the_scope() {
    run(Backend::Scripted, async |world: &World| {
        contacts_restore_goes_by_the_renewed_scopes(world, true).await
    });
}

#[test]
fn test_contacts_restore_of_a_removed_wallet_tells_the_removal() {
    run(Backend::Scripted, contacts_restore_of_a_removed_wallet);
}

#[test]
fn test_contacts_pending_local_block_reflected_in_admits_and_allow_list() {
    run(Backend::Scripted, pending_local_block_reflected_in_reads);
}

#[test]
fn test_contacts_provider_loss_lists_step_includes_owed_denies() {
    run(
        Backend::Scripted,
        provider_loss_lists_step_includes_owed_denies,
    );
}
