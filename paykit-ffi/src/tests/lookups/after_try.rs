//! What became of a message just sent: the call that sends it answers before its try, and
//! `message_delivery_after_try` once that try has ended (Dispatch spec 11).

use super::*;
use crate::tests::QUEUED;
use pubky_dispatch_client::app::UNDELIVERABLE_QUICK_MS;

pub(super) const REQUEST: &str = "paykit.payment_request";

/// Assert that `call` waits, also once the wallet's worker has taken it.
pub(super) async fn waits<F: Future + Unpin>(wallet: &NativeWallet, call: &mut F) -> TestResult {
    assert!(!ended(call).await);
    // It had its turn once the next call has answered.
    soon(wallet.payments()).await?;
    assert!(!ended(call).await);
    Ok(())
}

pub(super) fn is_accepted(told: &Option<MessageDelivery>) -> bool {
    matches!(told, Some(MessageDelivery::Accepted { .. }))
}

/// A request to a contact whose Homeserver is silent answers with its batch accepted, while its
/// try is still open. Whoever asks for the outcome waits for that try alone, and the request
/// goes once.
async fn request_answers_before_its_try(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    homes.silence(world, peer);
    let tries = tries_to(world, peer);
    let sent = soon(ask(&wallet, peer, "first")).await??;
    assert_eq!(sent.delivery, QUEUED);
    assert!(sent.request.is_some());
    homes.asked(1).await;
    assert_eq!(wallet.payee_activity().await?.entries.len(), 1);

    let mut told = Box::pin(wallet.message_delivery_after_try(sent.msg_id.clone()));
    waits(&wallet, &mut told).await?;
    assert_eq!(tries.load(Ordering::SeqCst), 0);
    homes.gate.add_permits(1);
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    // Accepted already, it answers at once.
    let again = soon(wallet.message_delivery_after_try(sent.msg_id)).await?;
    assert_eq!(again, told);
    received(&mut payer, REQUEST, 1).await?;
    soon(wallet.flush()).await?;
    assert_eq!(tries.load(Ordering::SeqCst), 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_request_answers_before_its_try() {
    run(Backend::Scripted, request_answers_before_its_try);
    run(Backend::Service, request_answers_before_its_try);
}

/// Who asks for the outcome before the wallet has begun the try waits for it all the same.
async fn try_not_begun_is_waited_for(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    homes.silence(world, peer);
    let request: paykit_sdk::RequestDraft = draft("first").try_into()?;
    let lent = wallet.lend(async |app| -> TestResult<_> {
        let sent = Box::pin(app.send_request(peer, request)).await?;
        assert!(app.messages_to_send().contains(&sent.msg_id));
        // The worker takes this call before the first turn of the try.
        let asking = wallet.clone();
        let mut told =
            Box::pin(async move { asking.message_delivery_after_try(sent.msg_id).await });
        assert!(!ended(&mut told).await);
        assert!(homes.asked.lock().unwrap().is_empty());
        Ok(told)
    });
    let mut told = lent.await??;
    waits(&wallet, &mut told).await?;
    homes.asked(1).await;
    assert!(!ended(&mut told).await);
    homes.gate.add_permits(1);
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    received(&mut payer, REQUEST, 1).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_delivery_after_try_waits_for_a_try_not_begun() {
    run(Backend::Scripted, try_not_begun_is_waited_for);
}

/// A flush and a second request take the first one along while its try is open. Nobody is left
/// waiting, and each request goes once.
async fn other_sends_leave_nobody_waiting(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    homes.silence(world, peer);
    let tries = tries_to(world, peer);
    let first = soon(ask(&wallet, peer, "first")).await??.msg_id;
    homes.asked(1).await;
    let mut early = Box::pin(wallet.message_delivery_after_try(first.clone()));
    waits(&wallet, &mut early).await?;
    let mut flushing = Box::pin(wallet.flush());
    waits(&wallet, &mut flushing).await?;
    let second = soon(ask(&wallet, peer, "second")).await??.msg_id;
    let mut late = Box::pin(wallet.message_delivery_after_try(first));
    waits(&wallet, &mut late).await?;
    let mut other = Box::pin(wallet.message_delivery_after_try(second));
    waits(&wallet, &mut other).await?;

    homes.gate.add_permits(1);
    for told in [early, late, other] {
        let told = soon(told).await?;
        assert!(is_accepted(&told), "{told:?}");
    }
    soon(flushing).await?;
    homes.asked(1).await;
    received(&mut payer, REQUEST, 2).await?;
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_delivery_after_try_ends_beside_a_flush_and_another_send() {
    run(Backend::Scripted, other_sends_leave_nobody_waiting);
    run(Backend::Service, other_sends_leave_nobody_waiting);
}

/// Assert that a contact who hasn't added the wallet refused the message, once.
#[track_caller]
fn assert_not_admitted(told: &Option<MessageDelivery>) {
    assert!(
        matches!(
            told,
            Some(MessageDelivery::WaitingForAdmission { tries: 1, .. })
        ),
        "{told:?}"
    );
}

/// With no try due the call answers at once, also while the wallet waits for a silent contact:
/// for a request the passes leave out, since the contact hasn't added the wallet, for one whose
/// batch is still kept, and for an ID the wallet doesn't know.
async fn no_try_is_waited_for_in_vain(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, silent) = Box::pin(opened(world, root.path(), account)).await?;
    let scopes = AppScopes::new().pay();
    let peer = joined(world, &host, "peer", scopes, Default::default());
    let (peer, _) = Box::pin(peer).await?;
    let resting = soon(ask(&wallet, peer.public(), "resting")).await??.msg_id;
    let told = soon(wallet.message_delivery_after_try(resting.clone())).await?;
    assert_not_admitted(&told);
    // From now on the flushes leave it out.
    world.advance_ms(UNDELIVERABLE_QUICK_MS);
    soon(wallet.flush()).await?;
    let told = soon(wallet.message_delivery_after_try(resting.clone())).await?;
    assert_not_admitted(&told);

    soon(wallet.publish_list_to(silent.into(), list("lno1away"))).await?;
    let flushing = flush(&wallet);
    homes.asked(1).await;
    let told = soon(wallet.message_delivery_after_try(resting)).await?;
    assert_not_admitted(&told);
    let unknown = "00000000-0000-4000-8000-000000000000".to_owned();
    assert_eq!(
        soon(wallet.message_delivery_after_try(unknown)).await?,
        None
    );
    world.unreachable("POST", "/ops");
    let kept = soon(ask(&wallet, silent, "kept")).await??;
    assert!(matches!(kept.delivery, MessageDelivery::Kept { .. }));
    let told = soon(wallet.message_delivery_after_try(kept.msg_id)).await?;
    assert_eq!(told, Some(kept.delivery));
    assert!(!flushing.is_finished());
    homes.gate.close();
    soon(flushing).await??;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_delivery_after_try_answers_at_once_with_no_try_due() {
    run(Backend::Scripted, no_try_is_waited_for_in_vain);
    run(Backend::Service, no_try_is_waited_for_in_vain);
}

/// A wallet that shuts down, or leaves, ends the wait. After a shutdown the request is still
/// queued, and goes once with the first flush after the wallet is opened again.
async fn wait_ends_with_the_wallet(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let app_id = wallet.app_id().await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    homes.silence(world, peer);
    let tries = tries_to(world, peer);
    let msg_id = soon(ask(&wallet, peer, "first")).await??.msg_id;
    homes.asked(1).await;
    let mut told = Box::pin(wallet.message_delivery_after_try(msg_id.clone()));
    waits(&wallet, &mut told).await?;
    soon(wallet.shutdown()).await?;
    let ended = soon(told).await;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    let ended = soon(wallet.message_delivery_after_try(msg_id.clone())).await;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    homes.left().await;

    let wallet = host.load(app_id).await?;
    // Nothing is due before the first flush.
    let told = soon(wallet.message_delivery_after_try(msg_id.clone())).await?;
    assert_eq!(told, Some(QUEUED));
    let flushing = flush(&wallet);
    homes.asked(2).await;
    let mut told = Box::pin(wallet.message_delivery_after_try(msg_id));
    waits(&wallet, &mut told).await?;
    homes.gate.add_permits(1);
    let told = soon(told).await?;
    assert!(is_accepted(&told), "{told:?}");
    soon(flushing).await??;
    received(&mut payer, REQUEST, 1).await?;
    assert_eq!(tries.load(Ordering::SeqCst), 1);

    world.advance_ms(DOC_CACHE_MS);
    let msg_id = soon(ask(&wallet, peer, "second")).await??.msg_id;
    homes.asked(3).await;
    let mut told = Box::pin(wallet.message_delivery_after_try(msg_id));
    waits(&wallet, &mut told).await?;
    soon(wallet.clone().leave_dispatch(1_000)).await?;
    let ended = soon(told).await;
    assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    homes.left().await;
    Ok(())
}

#[test]
fn test_lookups_delivery_after_try_ends_with_the_wallet() {
    run(Backend::Scripted, wait_ends_with_the_wallet);
    run(Backend::Service, wait_ends_with_the_wallet);
}

/// A request whose caller stops waiting, for its try or for the call that sends it, goes all the
/// same. One whose try ended as the host panicked is told as queued: the next one goes at once,
/// and it with the next flush.
async fn requests_go_without_their_caller(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (wallet, homes, host, _) = Box::pin(opened(world, root.path(), account)).await?;
    let (peer, mut payer) = Box::pin(contact(world, &host, &wallet)).await?;
    homes.silence(world, peer);
    let sent = soon(ask(&wallet, peer, "first")).await??;
    homes.asked(1).await;
    let mut told = Box::pin(wallet.message_delivery_after_try(sent.msg_id));
    waits(&wallet, &mut told).await?;
    drop(told);
    homes.gate.add_permits(1);
    received(&mut payer, REQUEST, 1).await?;

    world.advance_ms(DOC_CACHE_MS);
    homes.panics.store(true, Ordering::SeqCst);
    let panicked = soon(ask(&wallet, peer, "second")).await??.msg_id;
    let told = soon(wallet.message_delivery_after_try(panicked.clone())).await?;
    assert_eq!(told, Some(QUEUED));
    // It was begun, and again if the wallet took a call after the panic and before the try's end.
    assert!(homes.asked.lock().unwrap().len() > 1);
    homes.panics.store(false, Ordering::SeqCst);
    homes.gate.close();
    let sent = soon(ask(&wallet, peer, "third")).await??;
    soon(delivered(&wallet, sent.msg_id)).await?;
    received(&mut payer, REQUEST, 1).await?;
    assert_eq!(tries(&wallet, panicked).await?, 0);
    soon(wallet.flush()).await?;
    received(&mut payer, REQUEST, 1).await?;

    // The call that sends it goes on too: its request is found by its Payment Reference.
    let mut left = Box::pin(wallet.send_request(peer.to_vec(), draft("fourth")));
    assert!(!ended(&mut left).await);
    drop(left);
    let requests = soon(wallet.payee_activity()).await?.entries;
    let found = |entry: &&crate::PayeeRequest| entry.payment_reference.as_deref() == Some("fourth");
    assert_eq!(requests.iter().filter(found).count(), 1);
    soon(wallet.flush()).await?;
    received(&mut payer, REQUEST, 1).await?;
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_lookups_request_goes_without_its_caller() {
    run(Backend::Scripted, requests_go_without_their_caller);
}
