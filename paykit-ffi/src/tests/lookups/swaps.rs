//! Flushes that send swap requests to one provider at the same time, and the end of a call that
//! asks a provider's servers.

use super::*;
use crate::runtime::in_callback;
use crate::tests::{
    host_calls::first_poll,
    swap::{provider_desk, NoListing, QID, QID2, QID3},
    swap_quotes::reverse,
};
use pubky_dispatch_harness::parties::Asking;
use swap_protocol::{SwapProtocol, PROTOCOL};

/// Three status requests of `wallet` to `provider`, whose Homeserver is silent: the first two
/// queued before a flush, which waits for that Homeserver with the first of them, and the third
/// after. Then two more flushes begin, and once each had its turn the Homeserver answers. Only
/// the first request was let go by then. Returns the requests, all flushes having ended.
async fn sent_by_three_flushes(
    world: &World,
    wallet: &Arc<NativeWallet>,
    homes: &Homes,
    provider: [u8; 32],
) -> TestResult<Vec<String>> {
    let provider = pubky_id(&provider);
    let queue = async |quote: &str| {
        // Each is queued later than the one before, so that they go in this order.
        world.advance_ms(1_000);
        let sent = wallet.swap_request_status(provider.clone(), quote.into());
        soon(sent).await.map(|sent| sent.msg_id)
    };
    let mut requests = vec![queue(QID).await?, queue(QID2).await?];
    let first = flush(wallet);
    homes.asked(1).await;
    requests.push(queue(QID3).await?);

    // Each look asks for the flush's turn, before the one of the call after it.
    let mut second = Box::pin(wallet.flush());
    assert!(!ended(&mut second).await);
    let mut third = Box::pin(wallet.flush());
    assert!(!ended(&mut third).await);
    for _ in 0..20 {
        let queued = wallet
            .lend(async |app| app.app().queued_messages(PROTOCOL).await)
            .await??;
        assert_eq!(queued.iter().filter(|queued| !queued.held).count(), 1);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(!first.is_finished());
    homes.gate.close();
    soon(first).await??;
    soon(second).await?;
    soon(third).await?;
    Ok(requests)
}

/// Flushes at once send a provider its requests one after the other and each once, those queued
/// after the first flush began included.
async fn requests_go_in_turn(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, ..) = Box::pin(opened(world, root.path(), account)).await?;
    let owner = crate::fixed(wallet.identity().await?, "identity")?;
    let _desk = provider_desk(world, owner, Arc::new(SwapProtocol::new())).await?;
    let provider = world.identity("provider")?.public();
    homes.silence(world, provider);
    let sent = Arc::new(AtomicUsize::new(0));
    let counted = sent.clone();
    world.distort(move |request, _| {
        if request.url().contains("/inbox") {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });
    let requests = Box::pin(sent_by_three_flushes(world, &wallet, &homes, provider)).await?;
    for request in requests {
        let delivery = wallet.message_delivery(request).await?;
        assert!(
            matches!(delivery, Some(MessageDelivery::Accepted { .. })),
            "{delivery:?}"
        );
    }
    assert_eq!(sent.load(Ordering::SeqCst), 3);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_swap_requests_of_flushes_at_once_go_in_turn() {
    run(Backend::Scripted, requests_go_in_turn);
    run(Backend::Service, requests_go_in_turn);
}

/// How often `request`, which wasn't delivered, was tried.
async fn tries(wallet: &NativeWallet, request: String) -> TestResult<u64> {
    match wallet.message_delivery(request).await? {
        Some(
            MessageDelivery::Queued { tries, .. }
            | MessageDelivery::WaitingForAdmission { tries, .. },
        ) => Ok(tries),
        delivery => Err(format!("not queued: {delivery:?}").into()),
    }
}

/// A provider that refuses the requests gets one for the first flush, and one for the two that
/// came while it was under way: the first of those not tried yet.
async fn refused_requests_are_tried_once(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, ..) = Box::pin(opened(world, root.path(), account)).await?;
    serving(world, "provider").await?;
    let provider = world.identity("provider")?.public();
    homes.silence(world, provider);
    let requests = Box::pin(sent_by_three_flushes(world, &wallet, &homes, provider)).await?;
    let mut tried = Vec::new();
    for request in requests {
        tried.push(tries(&wallet, request).await?);
    }
    assert_eq!(tried, [1, 1, 0]);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_refused_swap_requests_are_tried_once_by_flushes_at_once() {
    run(Backend::Scripted, refused_requests_are_tried_once);
}

/// A flush that comes while the only request is on its way tries it again after a provider that
/// didn't take it.
async fn a_request_on_its_way_waits_for_the_next(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, ..) = Box::pin(opened(world, root.path(), account)).await?;
    serving(world, "provider").await?;
    let provider = world.identity("provider")?.public();
    homes.silence(world, provider);
    let request = wallet.swap_request_status(pubky_id(&provider), QID.into());
    let request = soon(request).await?.msg_id;

    let first = flush(&wallet);
    homes.asked(1).await;
    let mut second = Box::pin(wallet.flush());
    assert!(!ended(&mut second).await);
    // The turn after the second flush's.
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!first.is_finished());
    homes.gate.close();
    soon(first).await??;
    soon(second).await?;
    assert_eq!(tries(&wallet, request).await?, 2);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_flush_tries_the_swap_request_on_its_way_again() {
    run(Backend::Scripted, a_request_on_its_way_waits_for_the_next);
}

/// Flushes that come between two turns of a pass share the one pass after it, as those before
/// its second turn do: a request the provider doesn't take is tried once by each of the two.
async fn flushes_during_a_pass_share_the_next(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, ..) = Box::pin(opened(world, root.path(), account)).await?;
    let owner = crate::fixed(wallet.identity().await?, "identity")?;
    let desk = provider_desk(world, owner, Arc::new(NoListing(SwapProtocol::new())));
    let _desk = Box::pin(desk).await?;
    let provider = world.identity("provider")?.public();
    homes.silence(world, provider);
    let to = pubky_id(&provider);
    for quote in [QID, QID2, QID3] {
        world.advance_ms(1_000);
        soon(wallet.swap_request_status(to.clone(), quote.into())).await?;
    }
    world.advance_ms(1_000);
    let listing = soon(wallet.swap_request_list(to, None, None, false)).await?;

    // The first request waits for the provider's Homeserver, the second on its way.
    let first = flush(&wallet);
    homes.asked(1).await;
    let mut before = Box::pin(wallet.flush());
    assert!(!ended(&mut before).await);
    assert!(soon(wallet.payments()).await?.is_empty());
    world.hold_back_after(("POST", "/inbox"), "POST", "/inbox");
    homes.gate.close();
    held_back(world, 1).await;
    let mut between = Box::pin(wallet.flush());
    assert!(!ended(&mut between).await);
    let mut also = Box::pin(wallet.flush());
    assert!(!ended(&mut also).await);
    assert!(soon(wallet.payments()).await?.is_empty());
    assert!(!first.is_finished());
    world.let_go();
    soon(first).await??;
    soon(before).await?;
    soon(between).await?;
    soon(also).await?;

    let queued = wallet
        .lend(async |app| app.app().queued_messages(PROTOCOL).await)
        .await??;
    let left: Vec<_> = queued.into_iter().map(|queued| queued.msg_id).collect();
    assert_eq!(left, [listing.msg_id.as_str()]);
    let delivery = wallet.message_delivery(listing.msg_id).await?;
    assert!(
        matches!(
            delivery,
            Some(
                MessageDelivery::Queued { tries: 2, .. }
                    | MessageDelivery::WaitingForAdmission { tries: 2, .. }
            )
        ),
        "{delivery:?}"
    );
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_flushes_during_a_pass_of_swap_requests_share_the_next() {
    run(Backend::Scripted, flushes_during_a_pass_share_the_next);
}

/// A shutdown ends a call that waits for the Homeserver of a swap provider, and the read with
/// it. After it the call asks nobody.
async fn shutdown_ends<T: Send + 'static>(
    world: &World,
    ask: impl Fn(Arc<NativeWallet>, String) -> JoinHandle<Result<T, WalletError>>,
) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, _, silent) = Box::pin(opened(world, root.path(), account)).await?;
    let asking = ask(wallet.clone(), pubky_id(&silent));
    homes.asked(1).await;
    assert!(!asking.is_finished());
    soon(wallet.shutdown()).await?;
    assert!(matches!(soon(asking).await?, Err(WalletError::Closed)));
    homes.left().await;

    let again = ask(wallet, pubky_id(&silent));
    assert!(matches!(soon(again).await?, Err(WalletError::Closed)));
    homes.asked(1).await;
    Ok(())
}

#[test]
fn test_lookups_of_swap_offers_end_with_a_shutdown() {
    run(Backend::Scripted, async |world: &World| {
        let offers =
            |wallet: Arc<NativeWallet>, provider| tokio::spawn(wallet.swap_offers(provider));
        shutdown_ends(world, offers).await
    });
}

#[test]
fn test_lookups_of_a_swap_quote_end_with_a_shutdown() {
    run(Backend::Scripted, async |world: &World| {
        let quote = |wallet: Arc<NativeWallet>, provider| {
            tokio::spawn(wallet.swap_quote(provider, reverse()))
        };
        shutdown_ends(world, quote).await
    });
}

/// A caller that polls its call once and then stands still, without letting go of it, as in an
/// app the system paused. A shutdown still ends the call's work: it reads the record of the
/// provider's first app, and asks for the second one's no more.
async fn shutdown_ends_a_call_nobody_polls<T, F>(
    world: &World,
    ask: impl Fn(Arc<NativeWallet>, String) -> F,
) -> TestResult
where
    F: Future<Output = Result<T, WalletError>>,
{
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, ..) = Box::pin(opened(world, root.path(), account)).await?;
    let provider = world.identity("provider")?;
    let mut signer = serving(world, "provider").await?;
    for app in ["desk", "counter"] {
        let asking = Asking::for_scope(world.app_keys(&provider, app)?, "swap_provide")?;
        let reviewed = signer.review(asking.request.signed(), &asking.auth)?;
        Box::pin(signer.approve(reviewed)).await?;
    }
    homes.silence(world, provider.public());

    let provider = pubky_id(&provider.public());
    let mut call = Box::pin(ask(wallet.clone(), provider.clone()));
    assert!(first_poll(call.as_mut()).is_pending());
    homes.asked(1).await;
    homes.gate.add_permits(1);
    homes.asked(2).await;
    let handles = Arc::strong_count(&wallet);
    soon(wallet.shutdown()).await?;
    homes.gate.close();
    // The work holds a handle of its own to its end.
    soon(async {
        while Arc::strong_count(&wallet) == handles {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    homes.asked(2).await;
    assert!(matches!(soon(call).await, Err(WalletError::Closed)));
    // Inside a synchronous host callback it is refused as such, also once the wallet is closed.
    let reentrant = in_callback(|| first_poll(ask(wallet.clone(), provider)));
    assert!(matches!(
        reentrant,
        Poll::Ready(Err(WalletError::Reentrant))
    ));
    Ok(())
}

#[test]
fn test_lookups_of_swap_offers_nobody_polls_end_with_a_shutdown() {
    run(Backend::Scripted, async |world: &World| {
        let offers = |wallet: Arc<NativeWallet>, provider| wallet.swap_offers(provider);
        shutdown_ends_a_call_nobody_polls(world, offers).await
    });
}

#[test]
fn test_lookups_of_a_swap_quote_nobody_polls_end_with_a_shutdown() {
    run(Backend::Scripted, async |world: &World| {
        let quote = |wallet: Arc<NativeWallet>, provider| wallet.swap_quote(provider, reverse());
        shutdown_ends_a_call_nobody_polls(world, quote).await
    });
}
