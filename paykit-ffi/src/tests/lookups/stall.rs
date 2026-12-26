//! Requests made while the wallet's own Dispatch doesn't answer: each is saved at once, and all
//! go by themselves once it answers (Dispatch spec 8.2, 11).

use super::*;

const REQUEST: &str = "paykit.payment_request";

/// Three requests in one stall, to different contacts of whom one is silent too. The first is
/// tried before it answers, the others only saved, though the wallet tries the saved ones
/// meanwhile. Once the Dispatch answers, the two who can be reached get theirs, once each, with
/// no call of the host, and the silent one is still asked.
async fn requests_in_a_stall_go_by_themselves(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, silent) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    let (other, mut other_payer) = Box::pin(contact_named(world, &host, &wallet, "other")).await?;
    let tries = tries_to_any(world, &[peer, other]);

    world.unreachable("POST", "/ops");
    let first = soon(ask(&wallet, peer, "first")).await??;
    world.hold_back("POST", "/ops");
    let second = soon(ask(&wallet, silent, "second")).await??;
    // The wallet tries the saved ones now, and gets no answer. A call doesn't wait for that.
    soon(async {
        while world.held_back_now() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    let third = soon(ask(&wallet, other, "third")).await??;
    for sent in [&first, &second, &third] {
        let delivery = &sent.delivery;
        assert!(
            matches!(delivery, MessageDelivery::Kept { .. }),
            "{delivery:?}"
        );
        let told = soon(wallet.message_delivery(sent.msg_id.clone())).await?;
        assert_eq!(told.as_ref(), Some(delivery));
    }
    homes.asked(0).await;

    world.let_go();
    received(&mut payer, REQUEST, 1).await?;
    received(&mut other_payer, REQUEST, 1).await?;
    homes.asked(1).await;
    for sent in [first, third] {
        let told = soon(wallet.message_delivery_after_try(sent.msg_id)).await?;
        assert!(
            matches!(told, Some(MessageDelivery::Accepted { .. })),
            "{told:?}"
        );
    }
    homes.gate.close();
    soon(wallet.flush()).await?;
    assert_eq!(tries.load(Ordering::SeqCst), 2, "one try for each");
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_requests_in_a_stall_go_by_themselves() {
    run(Backend::Scripted, requests_in_a_stall_go_by_themselves);
    run(Backend::Service, requests_in_a_stall_go_by_themselves);
}

/// Saved requests whose resend fails are left to the next receive: the wallet doesn't try them
/// over and over by itself.
async fn failed_resend_waits_for_a_receive(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, _, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    for _ in 0..2 {
        world.unreachable("POST", "/ops");
    }
    let mut sent = Vec::new();
    for reference in ["first", "second"] {
        sent.push(soon(ask(&wallet, peer, reference)).await??.msg_id);
    }
    // The wallet has nothing left to do once it has stood still for a while: had it tried
    // again, that one would have been answered.
    let quiet = async {
        let mut before = world.requests_sent();
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let now = world.requests_sent();
            if now == before {
                return;
            }
            before = now;
        }
    };
    soon(quiet).await;
    for msg_id in &sent {
        let told = soon(wallet.message_delivery(msg_id.clone())).await?;
        assert!(
            matches!(told, Some(MessageDelivery::Kept { .. })),
            "{told:?}"
        );
    }
    // It first asks whether the Dispatch answers again, with a wait for the feed.
    as_time_passes(world, wallet.receive()).await?;
    soon(wallet.flush()).await?;
    received(&mut payer, REQUEST, 2).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_failed_resend_of_saved_requests_waits_for_a_receive() {
    run(Backend::Scripted, failed_resend_waits_for_a_receive);
}
