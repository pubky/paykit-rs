//! A host ends the wait of a proposal or a payment while the other side's servers are asked
//! ([`NativeWallet::stop_waiting_for_dispatch`]).

use super::{payee::paying, *};
use crate::{
    tests::{ended_payments::LocalRead, refusal::categorized},
    AllowanceRole, AllowanceTerms, PaymentResult,
};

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

/// The payment was ended before it wrote anything.
async fn payment_was_ended(ended: JoinHandle<Result<PaymentResult, WalletError>>) -> TestResult {
    match soon(ended).await??.decision {
        PaymentDecision::Error { error } => was_ended::<()>(Err(error)),
        PaymentDecision::Outcome { .. } => Err("the payment wasn't ended".into()),
    }
}

/// A wallet with a request of a seller whose servers are silent, or answer.
struct Paying {
    wallet: Arc<NativeWallet>,
    homes: Arc<Homes>,
    account: Arc<Account>,
    seller: Paykit,
    request: RequestId,
    _root: tempfile::TempDir,
}

impl Paying {
    async fn open(world: &World, silent: bool) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let account = Arc::new(Account::open(root.path(), world.clock().clone()));
        let opened = Box::pin(opened(world, root.path(), account.clone())).await?;
        let (wallet, homes, host, _) = opened;
        let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
        let request = Box::pin(requested(&mut seller, &wallet, "first")).await?;
        soon(wallet.flush()).await?;
        if silent {
            homes.silence_with_dispatch(world, seller.identity());
        }
        Ok(Self {
            wallet,
            homes,
            account,
            seller,
            request,
            _root: root,
        })
    }

    /// The same payment made again goes through, and is the only one.
    async fn pays_once(self) -> TestResult {
        assert!(soon(self.wallet.payments()).await?.is_empty());
        assert_eq!(self.account.calls.load(Ordering::SeqCst), 0);
        soon(pay(self.wallet.clone(), self.request)).await;
        assert_eq!(self.account.count(), 1);
        self.wallet.shutdown().await?;
        Ok(())
    }
}

/// The host ends the payment in a turn that then only finds that the payee's servers are to be
/// asked: they aren't, no other turn begins, and nothing is paid.
async fn payment_ends_in_a_turn_that_asks(world: &World) -> TestResult {
    let p = Box::pin(Paying::open(world, true)).await?;
    let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let turns = Arc::new(AtomicUsize::new(0));
    let ended = tokio::spawn({
        let wallet = p.wallet.clone();
        let request: RequestRef = p.request.clone().try_into()?;
        let (entered, go, turns) = (entered.clone(), go.clone(), turns.clone());
        async move {
            let paying = wallet.pay_by_hand(None, move |app| {
                Box::pin(async move {
                    if turns.fetch_add(1, Ordering::SeqCst) == 0 {
                        entered.notify_one();
                        go.notified().await;
                    }
                    let options = paykit_sdk::PayOptions::default();
                    Ok(app.pay_request(&request, options).await.into())
                })
            });
            paying.await
        }
    });
    soon(entered.notified()).await;
    p.wallet.stop_waiting_for_dispatch();
    go.notify_one();
    p.homes.gate.close();
    world.let_go();
    payment_was_ended(ended).await?;
    assert_eq!(turns.load(Ordering::SeqCst), 1);
    p.pays_once().await
}

#[test]
fn test_lookups_payment_ended_in_a_turn_that_asks_pays_nothing() {
    run(Backend::Scripted, payment_ends_in_a_turn_that_asks);
    run(Backend::Service, payment_ends_in_a_turn_that_asks);
}

/// The payment waits for its turn in the wallet, its first one or the one after the payee's servers
/// answered, and something else holds that. Ended there it answers while the wallet is still held,
/// and doesn't pay once its turn comes.
async fn payment_ends_before_its_turn(world: &World, first: bool) -> TestResult {
    let p = Box::pin(Paying::open(world, !first)).await?;
    let mut ended = None;
    if !first {
        ended = Some(paying(&p.wallet, p.request.clone()));
        p.homes.asked(1).await;
    }
    let held = p.wallet.lend(async |_| {
        if first {
            ended = Some(paying(&p.wallet, p.request.clone()));
        }
        p.homes.gate.close();
        world.let_go();
        while !p.wallet.call_waits() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        p.wallet.stop_waiting_for_dispatch();
        payment_was_ended(ended.ok_or("no payment was made")?).await
    });
    soon(held).await??;
    p.pays_once().await
}

async fn payment_ends_before_its_first_turn(world: &World) -> TestResult {
    Box::pin(payment_ends_before_its_turn(world, true)).await
}

async fn payment_ends_before_its_next_turn(world: &World) -> TestResult {
    Box::pin(payment_ends_before_its_turn(world, false)).await
}

#[test]
fn test_lookups_payment_ended_before_its_turn_pays_nothing() {
    for journey in [Backend::Scripted, Backend::Service] {
        run(journey, payment_ends_before_its_first_turn);
        run(journey, payment_ends_before_its_next_turn);
    }
}

/// One stop ends every payment that waits for the payees' servers, with nothing paid.
async fn payments_between_turns_end_together(world: &World) -> TestResult {
    let mut p = Box::pin(Paying::open(world, false)).await?;
    let other = Box::pin(requested(&mut p.seller, &p.wallet, "second")).await?;
    soon(p.wallet.flush()).await?;
    p.homes.silence_with_dispatch(world, p.seller.identity());
    let ended = [
        paying(&p.wallet, p.request.clone()),
        paying(&p.wallet, other),
    ];
    p.homes.asked(1).await;
    // Both had their first turn before this call.
    assert!(soon(p.wallet.payments()).await?.is_empty());
    p.wallet.stop_waiting_for_dispatch();
    for ended in ended {
        payment_was_ended(ended).await?;
    }
    p.homes.gate.close();
    world.let_go();
    p.pays_once().await
}

#[test]
fn test_lookups_payments_that_wait_for_their_payee_end_together() {
    run(Backend::Scripted, payments_between_turns_end_together);
    run(Backend::Service, payments_between_turns_end_together);
}

/// A payment that waits for the payee's servers ends at once also while the wallet is held by a call
/// that only reads what it holds.
async fn payment_ends_beside_a_local_read(world: &World) -> TestResult {
    let p = Box::pin(Paying::open(world, true)).await?;
    let ended = paying(&p.wallet, p.request.clone());
    p.homes.asked(1).await;
    let read = LocalRead::hold(&p.wallet).await;
    // The payment may still be on its way out of its turn, so the host goes on calling, as it does.
    soon(async {
        while !ended.is_finished() {
            p.wallet.stop_waiting_for_dispatch();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    payment_was_ended(ended).await?;
    read.end().await?;
    p.homes.gate.close();
    world.let_go();
    p.pays_once().await
}

#[test]
fn test_lookups_payment_that_waits_for_its_payee_ends_beside_a_local_read() {
    run(Backend::Scripted, payment_ends_beside_a_local_read);
    run(Backend::Service, payment_ends_beside_a_local_read);
}

/// A payment by hand ends at once while the payee's servers are asked: nothing is paid. Made
/// again, it pays once they answer.
async fn ends_while_the_payee_is_asked(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account.clone())).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    let request = Box::pin(requested(&mut seller, &wallet, "first")).await?;
    soon(wallet.flush()).await?;
    homes.silence_with_dispatch(world, seller.identity());
    let ended = tokio::spawn({
        let (wallet, request) = (wallet.clone(), request.clone());
        async move { wallet.pay_request(request, PaymentOptions::default()).await }
    });
    homes.asked(1).await;
    wallet.stop_waiting_for_dispatch();
    payment_was_ended(ended).await?;
    assert!(soon(wallet.payments()).await?.is_empty());
    assert_eq!(account.count(), 0);

    // The look-up of the payee is still under way, and serves this one too.
    let again = tokio::spawn(pay(wallet.clone(), request));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!again.is_finished());
    homes.gate.close();
    world.let_go();
    soon(again).await?;
    assert_eq!(account.count(), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_payment_ended_while_the_payee_is_asked_pays_nothing() {
    run(Backend::Scripted, ends_while_the_payee_is_asked);
    run(Backend::Service, ends_while_the_payee_is_asked);
}
