//! Leaving the identity when the user signs out (Dispatch spec 12.3).

use super::{
    method::Account,
    removed_app::told,
    statement::{receive_until_unknown, reopen_faulty},
    storage::DeviceStore,
    wallet::{enrolled_wallet, run},
};
use crate::{
    runtime, LeaveOutcome, NativeWallet, WalletConfig, WalletError, WalletScopes, WalletStore,
};
use pubky_dispatch_client::store::Fault;
use pubky_dispatch_core::records::app_record_path;
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::{AppStanding, Signer};
use std::{
    error::Error,
    future::Future,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const LEAVE: &str = "/leave";
const FEED: &str = "/feed";
const WHOLE_LIMIT_MS: u64 = 5_000;

/// A selling wallet that publishes its record leaves: the record goes, the signer finds the
/// departure and unlists the app, and the store no longer opens as a wallet.
async fn leave_unlists_the_app(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        request: true,
        ..Default::default()
    };
    let config = WalletConfig {
        publishes_record: Some(true),
        ..Default::default()
    };
    let wallet = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account,
        scopes,
        Some(config),
    ));
    let (host, wallet, app, mut signer) = wallet.await?;
    let identity: [u8; 32] = wallet.identity().await?.try_into().unwrap();
    let app_id: [u8; 16] = app.clone().try_into().unwrap();
    wallet
        .set_public_endpoint("btc-lightning-bolt11".into(), "lnbc1sale".into())
        .await?;
    let record = || world.files().file(identity, &app_record_path(&app_id));
    assert!(record().is_some());

    // A repeat gets the same answer.
    for _ in 0..2 {
        let left = wallet.clone().leave_dispatch(WHOLE_LIMIT_MS).await?;
        assert_eq!(left, LeaveOutcome::Left);
    }
    assert!(record().is_none());
    // The leave closed the wallet and released its store: another handle opens it at once.
    assert_closed(wallet.payments()).await;
    assert!(left_for_good(host.load(app).await));

    signer.run_due().await?;
    assert_eq!(standing(&signer, app_id), Some(AppStanding::Removed));
    Ok(())
}

/// The Dispatch can't be reached: the host lets go of the wallet and deletes its store all the
/// same. The app stays listed until the user removes it at the identity's signer.
async fn leave_unreached_ends_with_the_users_removal(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (host, wallet, app, mut signer) = wallet.await?;
    let app_id: [u8; 16] = app.try_into().unwrap();
    world.unreachable("POST", LEAVE);
    let answer = wallet.clone().leave_dispatch(WHOLE_LIMIT_MS).await?;
    assert_eq!(answer, LeaveOutcome::Pending);
    drop((wallet, host));
    root.close()?;

    signer.run_due().await?;
    assert_eq!(standing(&signer, app_id), Some(AppStanding::Listed));
    let confirmed = pubky_dispatch_signer::UserConfirmed::shown_and_confirmed();
    signer.revoke(app_id, None, confirmed).await?;
    assert_eq!(standing(&signer, app_id), Some(AppStanding::Removed));
    Ok(())
}

/// What this copy knows of the other one that took over when the user signs out.
#[derive(Clone, Copy, PartialEq)]
enum Takeover {
    Known,
    /// The store took the pause and didn't say so: only the store holds it.
    Stored,
    /// The leave finds it out.
    Unknown,
}

/// Another copy of the wallet took over on another device. Signing out here, whatever this
/// copy knows of it, ends on this device alone: the app stays listed and published, and the
/// other copy goes on (Dispatch spec 3.6, 12.3).
async fn leave_spares_the_copy_that_took_over(world: &World, takeover: Takeover) -> TestResult {
    let (root, other) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        request: true,
        ..Default::default()
    };
    let config = WalletConfig {
        publishes_record: Some(true),
        ..Default::default()
    };
    let wallet = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account,
        scopes,
        Some(config.clone()),
    ));
    let (host, wallet, app, mut signer) = wallet.await?;
    let identity: [u8; 32] = wallet.identity().await?.try_into().unwrap();
    let app_id: [u8; 16] = app.clone().try_into().unwrap();
    wallet
        .set_public_endpoint("btc-lightning-bolt11".into(), "lnbc1sale".into())
        .await?;
    wallet.receive_and_look_up().await?;
    let backup = wallet.backup().await?;
    let account = Arc::new(Account::open(other.path(), world.clock().clone()));
    let copy = super::wallet::configured_host(world, other.path(), account, Some(config))
        .restore(app.clone(), backup)
        .await?;
    while copy.receive_and_look_up().await?.more {}
    let wallet = match takeover {
        Takeover::Known => {
            assert!(wallet.receive_and_look_up().await?.stopped);
            wallet
        }
        Takeover::Stored => {
            let (wallet, store) = reopen_faulty(&host, wallet, Fault::None).await?;
            store.apply_put_once_as_unknown(b"pause");
            drop(store);
            receive_until_unknown(&wallet).await?;
            wallet
        }
        Takeover::Unknown => wallet,
    };
    // What the open value holds: `NativeWallet::paused` would read the store again.
    let held = wallet.lend(async |app| app.paused().is_some()).await?;
    assert_eq!(held, takeover == Takeover::Known);

    // A repeat gets the same answer.
    for _ in 0..2 {
        let answer = wallet.clone().leave_dispatch(WHOLE_LIMIT_MS).await?;
        assert_eq!(answer, LeaveOutcome::TakenOver);
    }
    wallet.shutdown().await?;
    assert!(left_for_good(host.load(app).await));

    signer.run_due().await?;
    let apps = signer.apps()?;
    let standing = apps.iter().find(|app| app.app_id == app_id);
    assert_eq!(standing.map(|app| app.standing), Some(AppStanding::Listed));
    let record = world.files().file(identity, &app_record_path(&app_id));
    assert!(record.is_some());
    assert!(!copy.receive_and_look_up().await?.stopped);
    assert_eq!(copy.paused().await?, None);
    copy.shutdown().await?;
    Ok(())
}

/// The Dispatch takes no leave under an expired certificate: the sign-out ends on this device,
/// and the app stays listed until the user removes it.
async fn leave_ends_with_an_expired_certificate(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (host, wallet, app, _signer) = wallet.await?;
    let expires_at = wallet
        .lend(async |app| app.app().cert().expires_at())
        .await?;
    world.advance_ms(expires_at.saturating_sub(world.now_ms()) + 1_000);
    let answer = wallet.clone().leave_dispatch(WHOLE_LIMIT_MS).await?;
    assert_eq!(answer, LeaveOutcome::Pending);
    wallet.shutdown().await?;
    assert!(left_for_good(host.load(app).await));
    Ok(())
}

/// A wallet restored on another device signs out before its first receive: it took nothing
/// over, so the wallet the backup came from goes on, and stays listed.
async fn leave_of_a_restored_wallet_spares_the_one_in_use(world: &World) -> TestResult {
    let (root, other) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (_host, wallet, app, mut signer) = wallet.await?;
    let app_id: [u8; 16] = app.clone().try_into().unwrap();
    wallet.receive().await?;
    let backup = wallet.backup().await?;
    let account = Arc::new(Account::open(other.path(), world.clock().clone()));
    let copy = super::wallet::host(world, other.path(), account)
        .restore(app, backup)
        .await?;
    let answer = copy.clone().leave_dispatch(WHOLE_LIMIT_MS).await?;
    assert_eq!(answer, LeaveOutcome::Pending);
    signer.run_due().await?;
    assert_eq!(standing(&signer, app_id), Some(AppStanding::Listed));
    assert!(!wallet.receive().await?.stopped);
    assert_eq!(wallet.paused().await?, None);
    Ok(())
}

fn left_for_good(opened: Result<Arc<NativeWallet>, WalletError>) -> bool {
    matches!(opened, Err(WalletError::Recovery { failure }) if failure.code == "left")
}

fn standing(signer: &Signer, app_id: [u8; 16]) -> Option<AppStanding> {
    let apps = signer.apps().unwrap();
    let app = apps.iter().find(|app| app.app_id == app_id);
    app.map(|app| app.standing)
}

/// The wallet refuses `call` as closed. A wallet that isn't closed could hold it forever.
async fn assert_closed<T>(call: impl Future<Output = Result<T, WalletError>>) {
    let answer = tokio::time::timeout(Duration::from_secs(30), Box::pin(call)).await;
    let answer = answer.expect("the wallet still holds the call");
    assert!(matches!(answer, Err(WalletError::Closed)));
}

/// Wait until nothing in the process holds the wallet's store, so nothing can write to it. The
/// thread that released it may take a moment to let go of it.
async fn unused(store: &Weak<dyn WalletStore>) {
    let freed = async {
        while store.strong_count() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(30), freed).await;
    assert!(waited.is_ok(), "the wallet's store is still in use");
}

/// The Dispatch doesn't answer the leave: the user waits no longer than the limit, and never
/// longer than a few seconds, whatever the host asks for. The leave stops there. The host
/// deletes the store, and nothing comes back into it once the network does.
async fn leave_stops_at_its_limit(world: &World, asked: u64, limit: Duration) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (host, wallet, app, mut signer) = wallet.await?;
    let store = Arc::downgrade(&host.store);
    world.hold_back("POST", LEAVE);
    let leaving = async {
        let started = Instant::now();
        let answer = wallet.clone().leave_dispatch(asked).await;
        (answer, started.elapsed())
    };
    // The user waits for the leave's own request, which is held back meanwhile.
    let held_back = async {
        while world.held_back_now() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let held_back = tokio::time::timeout(Duration::from_secs(30), held_back);
    let ((answer, waited), held_back) = tokio::join!(leaving, held_back);
    assert!(held_back.is_ok(), "the leave sent no request");
    assert_eq!(answer?, LeaveOutcome::Pending);
    let expected = limit / 2..limit + Duration::from_secs(2);
    assert!(expected.contains(&waited), "{waited:?}");
    assert_closed(wallet.payments()).await;

    // The Dispatch still answers nothing, and the store is free already.
    drop((wallet, host));
    unused(&store).await;
    let path = root.path().to_owned();
    root.close()?;
    std::fs::create_dir(&path)?;
    world.let_go();
    signer.run_due().await?;
    assert_eq!(std::fs::read_dir(&path)?.count(), 0);
    std::fs::remove_dir(&path)?;
    let app_id = app.try_into().unwrap();
    assert_eq!(standing(&signer, app_id), Some(AppStanding::Listed));
    Ok(())
}

/// A read the wallet is busy with outlasts the leave's limit: the read stops too, and the leave
/// never starts.
async fn leave_stops_a_busy_wallet(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (host, wallet, app, mut signer) = wallet.await?;
    let store = Arc::downgrade(&host.store);
    world.hold_back("GET", FEED);
    let leaving = async {
        while world.held_back_now() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        wallet.clone().leave_dispatch(100).await
    };
    let ((), answer) = tokio::join!(assert_closed(wallet.receive_and_look_up()), leaving);
    assert_eq!(answer?, LeaveOutcome::Pending);
    drop((wallet, host));
    unused(&store).await;
    world.let_go();
    signer.run_due().await?;
    let app_id = app.try_into().unwrap();
    assert_eq!(standing(&signer, app_id), Some(AppStanding::Listed));
    Ok(())
}

/// The wallet's feed loop is waiting when the user signs out: the leave ends the wait too, also
/// while the Dispatch doesn't answer the leave.
async fn leave_ends_a_feed_wait(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (_host, wallet, _app, _signer) = wallet.await?;
    wallet.receive_and_look_up().await?;
    world.hold_back("POST", LEAVE);
    let leaving = async {
        while world.held_reads() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        wallet.clone().leave_dispatch(1_000).await
    };
    let ((), answer) = tokio::join!(assert_closed(wallet.feed_wait(25)), leaving);
    assert_eq!(answer?, LeaveOutcome::Pending);
    Ok(())
}

/// A shutdown made while the wallet leaves returns once the leave has released the store.
async fn leave_beside_a_shutdown(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (_host, wallet, _app, _signer) = wallet.await?;
    world.hold_back("POST", LEAVE);
    let closing = async {
        // On a busy machine the limit can pass before the leave is sent: nothing is held back
        // then, and the shutdown comes after the leave.
        while world.held_back_now() == 0 && wallet.left.borrow().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let closed = wallet.shutdown().await;
        (closed, *wallet.left.borrow())
    };
    let (answer, (closed, left)) = tokio::join!(wallet.clone().leave_dispatch(200), closing);
    closed?;
    assert_eq!(left, Some(LeaveOutcome::Pending));
    assert_eq!(answer?, LeaveOutcome::Pending);
    wallet.shutdown().await?;
    Ok(())
}

/// A call of the host's own store holds up the release past the leave's limit: `Pending` comes
/// while the store is still in use, and a shutdown then returns only once it isn't.
async fn leave_answers_before_a_slow_release(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (_host, wallet, app, _signer) = wallet.await?;
    let slow = root.path().join("slow-release");
    std::fs::write(&slow, [])?;
    let namespace = pubky_dispatch_client::store::client_namespace(&app.try_into().unwrap());
    let next = DeviceStore::open(root.path());
    let answer = wallet.clone().leave_dispatch(500).await?;
    assert_eq!(answer, LeaveOutcome::Pending);
    assert!(!next.acquire(namespace.clone(), vec![7; 32])?);

    let mut closing = std::pin::pin!(wallet.shutdown());
    let early = tokio::time::timeout(Duration::from_millis(100), closing.as_mut()).await;
    assert!(early.is_err(), "the shutdown returned before the release");
    std::fs::remove_file(&slow)?;
    closing.await?;
    assert!(next.acquire(namespace, vec![7; 32])?);
    Ok(())
}

/// The user signs out at the moment a wait on the feed is over: the wait says that the wallet is
/// closed, not that a read is due.
async fn leave_goes_before_a_wait_that_is_over(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (_host, wallet, _app, _signer) = wallet.await?;
    wallet
        .leave_by
        .send_replace(Some(Instant::now() + Duration::from_secs(600)));
    for _ in 0..32 {
        assert_closed(wallet.feed_wait(1)).await;
    }
    Ok(())
}

/// The store can't confirm its release at the sign-out: the host deletes it all the same, so
/// the process keeps no hold of it for a retry.
async fn leave_gives_up_a_failed_release(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (host, wallet, _app, _signer) = wallet.await?;
    let store = Arc::downgrade(&host.store);
    std::fs::write(root.path().join("hold-release"), [])?;
    let answer = wallet.clone().leave_dispatch(WHOLE_LIMIT_MS).await?;
    assert_eq!(answer, LeaveOutcome::Left);
    drop((wallet, host));
    unused(&store).await;
    Ok(())
}

/// The user signs out of a wallet that says its app was removed. The leave isn't refused as
/// removed: it answers as for any wallet, closes it and releases its store.
async fn leave_in_a_removed_app(world: &World, reached: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let wallet = Box::pin(enrolled_wallet(world, root.path(), account, scopes, None));
    let (host, wallet, app, mut signer) = wallet.await?;
    let store = Arc::downgrade(&host.store);
    wallet.receive_and_look_up().await?;
    let confirmed = pubky_dispatch_signer::UserConfirmed::shown_and_confirmed();
    let app_id: [u8; 16] = app.clone().try_into().unwrap();
    signer.revoke(app_id, None, confirmed).await?;
    let peer = world.identity("blocked-peer")?.public();
    let removed = wallet.block(peer.into()).await;
    told(removed, "needs_user", "app_removed");
    told(wallet.feed_wait(1).await, "needs_user", "app_removed");

    if !reached {
        world.unreachable("POST", LEAVE);
    }
    let answer = wallet.clone().leave_dispatch(WHOLE_LIMIT_MS).await?;
    let expected = if reached {
        LeaveOutcome::Left
    } else {
        LeaveOutcome::Pending
    };
    assert_eq!(answer, expected);
    assert_closed(wallet.feed_wait(1)).await;
    assert_closed(wallet.payments()).await;
    if reached {
        assert!(left_for_good(host.load(app).await));
    }
    drop((wallet, host));
    unused(&store).await;
    Ok(())
}

#[test]
fn test_leave_signs_out_of_a_removed_app() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world: &World| {
            leave_in_a_removed_app(world, true).await
        });
    }
}

#[test]
fn test_leave_unreached_signs_out_of_a_removed_app() {
    run(Backend::Scripted, async |world: &World| {
        leave_in_a_removed_app(world, false).await
    });
}

#[test]
fn test_leave_unlists_the_app_on_scripted() {
    run(Backend::Scripted, leave_unlists_the_app);
}

#[test]
fn test_leave_unlists_the_app_on_postgresql() {
    run(Backend::Service, leave_unlists_the_app);
}

#[test]
fn test_leave_unreached_leaves_the_app_listed_until_the_user_removes_it() {
    run(
        Backend::Scripted,
        leave_unreached_ends_with_the_users_removal,
    );
}

#[test]
fn test_leave_of_a_paused_wallet_spares_the_copy_that_took_over() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world: &World| {
            leave_spares_the_copy_that_took_over(world, Takeover::Known).await
        });
    }
}

#[test]
fn test_leave_after_a_pause_with_an_unknown_commit_spares_the_copy_that_took_over() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world: &World| {
            leave_spares_the_copy_that_took_over(world, Takeover::Stored).await
        });
    }
}

#[test]
fn test_leave_that_finds_a_copy_took_over_spares_it() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, async |world: &World| {
            leave_spares_the_copy_that_took_over(world, Takeover::Unknown).await
        });
    }
}

#[test]
fn test_leave_with_an_expired_certificate_ends_on_this_device() {
    run(Backend::Scripted, leave_ends_with_an_expired_certificate);
    run(Backend::Service, leave_ends_with_an_expired_certificate);
}

#[test]
fn test_leave_of_a_restored_wallet_before_its_first_receive_spares_the_one_in_use() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, leave_of_a_restored_wallet_spares_the_one_in_use);
    }
}

#[test]
fn test_leave_stops_at_the_limit_asked_for() {
    run(Backend::Scripted, async |world: &World| {
        leave_stops_at_its_limit(world, 1_000, Duration::from_secs(1)).await
    });
}

#[test]
fn test_leave_stops_after_five_seconds_whatever_was_asked_for() {
    run(Backend::Scripted, async |world: &World| {
        leave_stops_at_its_limit(world, u64::MAX, runtime::LEAVE_LIMIT).await
    });
}

#[test]
fn test_leave_stops_a_busy_wallet_at_the_limit() {
    run(Backend::Scripted, leave_stops_a_busy_wallet);
}

#[test]
fn test_leave_ends_a_feed_wait() {
    run(Backend::Scripted, leave_ends_a_feed_wait);
}

#[test]
fn test_leave_releases_the_store_before_a_shutdown_beside_it_returns() {
    run(Backend::Scripted, leave_beside_a_shutdown);
}

#[test]
fn test_leave_pending_before_the_release_is_waited_for_by_a_shutdown() {
    run(Backend::Scripted, leave_answers_before_a_slow_release);
}

#[test]
fn test_leave_goes_before_a_feed_wait_that_is_over() {
    run(Backend::Scripted, leave_goes_before_a_wait_that_is_over);
}

#[test]
fn test_leave_gives_up_a_failed_release() {
    run(Backend::Scripted, leave_gives_up_a_failed_release);
}

/// A command sent at the moment the wallet's queue closes is refused like any later one: its caller
/// holds the other end of the queue, so nothing else would ever end its wait.
#[test]
fn test_shutdown_refuses_a_command_sent_at_that_moment() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let ready = std::sync::Barrier::new(2);
    let (hand, queues) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for queue in queues {
                ready.wait();
                runtime.block_on(crate::wallet::refuse_waiting(queue));
                ready.wait();
            }
        });
        for round in 0..20_000 {
            let (commands, queue) = tokio::sync::mpsc::unbounded_channel();
            hand.send(queue).unwrap();
            let (command, mut answered) = tokio::sync::oneshot::channel::<()>();
            ready.wait();
            let _ = commands.send(command);
            ready.wait();
            let closed = Err(tokio::sync::oneshot::error::TryRecvError::Closed);
            assert_eq!(answered.try_recv(), closed, "round {round}");
        }
        drop(hand);
    });
}
