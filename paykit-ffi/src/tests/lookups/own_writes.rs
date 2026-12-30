//! What a receive writes for a message ends no wait of the host for the feed (Dispatch wire
//! 7.4.4, "Passing own writes").

use super::*;
use crate::OneTimeRequestStatus;

/// Longer than a cursor move is put off, so that a wait also ends when one falls due.
const SECONDS: u32 = 3;

/// The host's loop of waits and receives until a wait is quiet: its receives, and its requests.
async fn until_quiet(world: &World, wallet: &NativeWallet) -> TestResult<(usize, usize)> {
    let before = world.requests_sent();
    let mut receives = 0;
    while receives < 20 {
        let waiting = wallet.feed_wait(SECONDS);
        let wake = if world.backend() == Backend::Scripted {
            as_time_passes(world, waiting).await?
        } else {
            // The service holds a wait in real time. The clock follows, by which the wallet
            // sends a cursor move.
            let wake = soon(waiting).await?;
            if !matches!(wake, FeedWake::Ready) {
                world.advance_ms(u64::from(SECONDS) * 1_000);
            }
            wake
        };
        if matches!(wake, FeedWake::Quiet) {
            return Ok((receives, world.requests_sent() - before));
        }
        receives += 1;
        while soon(wallet.receive()).await?.more {
            receives += 1;
        }
    }
    Err("no wait is quiet".into())
}

/// A request costs a wait, one receive with its batch, and the next wait, which the wallet's own
/// record of the request doesn't end. The shop's cancellation does, while that wait is held.
async fn one_receive_for_a_request(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, _, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let mut seller = Box::pin(shop(world, &host, &wallet)).await?;
    Box::pin(requested(&mut seller, &wallet, "before")).await?;
    until_quiet(world, &wallet).await?;

    let buyer = crate::fixed(wallet.identity().await?, "identity")?;
    let sent = Box::pin(seller.send_request(buyer, draft("order").try_into()?)).await?;
    let counted = until_quiet(world, &wallet).await?;
    assert_eq!(counted, (1, 4), "{:?}: receives, requests", world.backend());

    let hash = sent.request.map(|request| request.request_hash);
    let sales = Box::pin(seller.payee_activity()).await?;
    let sale = sales.iter().find(|sale| sale.request_hash == hash);
    let record = sale.ok_or("the shop has no record of the request")?.record;
    let waiting = tokio::spawn({
        let wallet = wallet.clone();
        async move { wallet.feed_wait(25).await }
    });
    soon(async {
        while world.held_reads() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    Box::pin(seller.cancel_sent_request(&record, None)).await?;
    assert!(matches!(soon(waiting).await??, FeedWake::Ready));
    while soon(wallet.receive()).await?.more {}
    let requests = wallet.requests().await?.entries;
    let order = requests.iter().find(|r| r.payment_reference == "order");
    let status = &order.ok_or("the request isn't listed")?.status;
    assert!(matches!(status, OneTimeRequestStatus::Cancelled));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_feed_wait_receives_once_for_a_request_and_ends_for_its_cancellation() {
    run(Backend::Scripted, one_receive_for_a_request);
    run(Backend::Service, one_receive_for_a_request);
}
