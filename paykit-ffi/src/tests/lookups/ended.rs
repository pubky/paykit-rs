//! A host ends the wait of a proposal while the payer's servers are asked
//! ([`NativeWallet::stop_waiting_for_dispatch`]).

use super::*;
use crate::{tests::refusal::categorized, AllowanceRole, AllowanceTerms};

fn terms() -> AllowanceTerms {
    AllowanceTerms {
        asset: "btc".into(),
        per_payment_amount: None,
        period_limits: Vec::new(),
        lifetime_amount_limit: Some(Amount {
            asset: "btc".into(),
            value: "8.50".into(),
        }),
        active_from: None,
        expires_at: None,
        allowed_payment_endpoint_identifiers: None,
    }
}

/// A wallet that proposes, and a payer whose servers are silent.
struct Proposing {
    wallet: Arc<NativeWallet>,
    homes: Arc<Homes>,
    peer: [u8; 32],
    _payer: Paykit,
    _root: tempfile::TempDir,
}

async fn proposing(world: &World) -> TestResult<Proposing> {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        allowance: true,
        allowance_execute: true,
        manage_contacts: true,
        ..Default::default()
    };
    let opened = opened_with(world, root.path(), account, scopes);
    let (wallet, homes, host, _) = Box::pin(opened).await?;
    let (peer, _payer) = Box::pin(contact(world, &host, &wallet)).await?;
    soon(wallet.flush()).await?;
    homes.silence_with_dispatch(world, peer);
    Ok(Proposing {
        wallet,
        homes,
        peer,
        _payer,
        _root: root,
    })
}

/// The call ended before it wrote anything.
fn was_ended<T>(told: Result<T, WalletError>) -> TestResult {
    let (case, failure) = told
        .err()
        .and_then(categorized)
        .ok_or("the call wasn't ended")?;
    assert_eq!(
        (case, failure.code().as_str()),
        ("retry_later", "wait_ended")
    );
    Ok(())
}

/// The proposal ends at once with the code of one that only read, and nothing goes out. Made
/// again, it asks the payer's servers anew and is sent once they answer.
async fn ends_while_the_payer_is_asked(world: &World) -> TestResult {
    let p = Box::pin(proposing(world)).await?;
    let (wallet, homes, peer) = (p.wallet.clone(), p.homes.clone(), p.peer);
    let propose = || {
        let wallet = wallet.clone();
        let role = AllowanceRole::Allowee;
        tokio::spawn(async move { wallet.propose_allowance(peer.into(), role, terms()).await })
    };

    let ended = propose();
    homes.asked(1).await;
    wallet.stop_waiting_for_dispatch();
    was_ended(soon(ended).await?)?;
    assert!(soon(wallet.allowances()).await?.entries.is_empty());

    let again = propose();
    homes.asked(2).await;
    homes.gate.close();
    world.let_go();
    let sent = soon(again).await??;
    assert!(
        matches!(sent.delivery, MessageDelivery::Queued { .. }),
        "{:?}",
        sent.delivery
    );
    assert_eq!(soon(wallet.allowances()).await?.entries.len(), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_proposal_ended_while_the_payer_is_asked_leaves_nothing() {
    run(Backend::Scripted, ends_while_the_payer_is_asked);
    run(Backend::Service, ends_while_the_payer_is_asked);
}

/// The payer's servers answered, and the proposal waits for the wallet, which something else holds.
/// Ended there it answers while the wallet is still held, and isn't sent once its turn comes.
async fn ends_while_it_waits_for_its_next_turn(world: &World) -> TestResult {
    let p = Box::pin(proposing(world)).await?;
    let ended = tokio::spawn({
        let (wallet, peer) = (p.wallet.clone(), p.peer);
        let role = AllowanceRole::Allowee;
        async move { wallet.propose_allowance(peer.into(), role, terms()).await }
    });
    p.homes.asked(1).await;
    let held = p.wallet.lend(async |_| {
        p.homes.gate.close();
        world.let_go();
        while !p.wallet.call_waits() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        p.wallet.stop_waiting_for_dispatch();
        soon(ended).await
    });
    was_ended(soon(held).await??)?;

    // And so does one that waits for its first turn.
    let first = {
        let (wallet, peer) = (p.wallet.clone(), p.peer);
        let role = AllowanceRole::Allowee;
        async move { wallet.propose_allowance(peer.into(), role, terms()).await }
    };
    let held = p.wallet.lend(async |_| {
        let ended = tokio::spawn(first);
        while !p.wallet.call_waits() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        p.wallet.stop_waiting_for_dispatch();
        soon(ended).await
    });
    was_ended(soon(held).await??)?;
    assert!(soon(p.wallet.allowances()).await?.entries.is_empty());
    p.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_proposal_ended_before_its_next_turn_leaves_nothing() {
    run(Backend::Scripted, ends_while_it_waits_for_its_next_turn);
    run(Backend::Service, ends_while_it_waits_for_its_next_turn);
}

/// The host ends the proposal in a turn that then only finds that the payer's servers are to be
/// asked. They aren't, and no other turn begins.
async fn ends_in_a_turn_that_asks(world: &World) -> TestResult {
    let p = Box::pin(proposing(world)).await?;
    let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let turns = Arc::new(AtomicUsize::new(0));
    let ended = tokio::spawn({
        let (wallet, peer) = (p.wallet.clone(), p.peer);
        let (entered, go, turns) = (entered.clone(), go.clone(), turns.clone());
        let terms = paykit_lib::allowances::AllowanceTerms::try_from(terms())?;
        async move {
            let ending = wallet.endable_with_payee(
                |_| false,
                move |app| {
                    Box::pin(async move {
                        if turns.fetch_add(1, Ordering::SeqCst) == 0 {
                            entered.notify_one();
                            go.notified().await;
                        }
                        let role = paykit_sdk::AllowanceRole::Allowee;
                        Ok(app.propose_allowance(peer, role, terms).await?)
                    })
                },
            );
            ending.await
        }
    });
    soon(entered.notified()).await;
    p.wallet.stop_waiting_for_dispatch();
    go.notify_one();
    p.homes.gate.close();
    world.let_go();
    was_ended(soon(ended).await?)?;
    assert_eq!(turns.load(Ordering::SeqCst), 1);
    assert!(p.homes.asked.lock().unwrap().is_empty());
    assert!(soon(p.wallet.allowances()).await?.entries.is_empty());
    p.wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_proposal_ended_in_a_turn_that_asks_leaves_nothing() {
    run(Backend::Scripted, ends_in_a_turn_that_asks);
    run(Backend::Service, ends_in_a_turn_that_asks);
}
