//! Leaving the identity when the user signs out (Dispatch spec 12.3).

use super::{
    method::Account,
    wallet::{enrolled_wallet, run},
};
use crate::{runtime, LeaveOutcome, NativeWallet, WalletConfig, WalletError, WalletScopes};
use pubky_dispatch_core::records::app_record_path;
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::AppStanding;
use std::{
    error::Error,
    sync::Arc,
    time::{Duration, Instant},
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const LEAVE: &str = "/leave";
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

    // A repeat changes nothing.
    for _ in 0..2 {
        let left = wallet.clone().leave_dispatch(WHOLE_LIMIT_MS).await?;
        assert_eq!(left, LeaveOutcome::Left);
    }
    assert!(record().is_none());
    wallet.shutdown().await?;
    assert!(matches!(
        wallet.leave_dispatch(WHOLE_LIMIT_MS).await,
        Err(WalletError::Closed)
    ));
    assert!(left_for_good(host.load(app).await));

    signer.run_due().await?;
    let apps = signer.apps()?;
    let standing = apps.iter().find(|app| app.app_id == app_id);
    assert_eq!(standing.map(|app| app.standing), Some(AppStanding::Removed));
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
    let standing = |signer: &pubky_dispatch_signer::Signer| {
        let apps = signer.apps().unwrap();
        let app = apps.iter().find(|app| app.app_id == app_id);
        app.map(|app| app.standing)
    };
    assert_eq!(standing(&signer), Some(AppStanding::Listed));
    let confirmed = pubky_dispatch_signer::UserConfirmed::shown_and_confirmed();
    signer.revoke(app_id, None, confirmed).await?;
    assert_eq!(standing(&signer), Some(AppStanding::Removed));
    Ok(())
}

fn left_for_good(opened: Result<Arc<NativeWallet>, WalletError>) -> bool {
    matches!(opened, Err(WalletError::Recovery { failure }) if failure.code == "left")
}

/// The user waits no longer than the limit, and never longer than a few seconds, whatever the
/// host asks for. The leave runs on, and closing the wallet waits for it.
async fn leave_waits_no_longer_than_its_limit(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let wallet = Box::pin(super::wallet::enrolled_payer(world, root.path(), account));
    let (host, wallet, app, _signer) = wallet.await?;
    world.hold_back("POST", LEAVE);
    for (asked, waits) in [
        (100, Duration::from_millis(100)),
        (u64::MAX, runtime::LEAVE_LIMIT),
    ] {
        let started = Instant::now();
        let answer = wallet.clone().leave_dispatch(asked).await?;
        assert_eq!(answer, LeaveOutcome::Pending);
        let waited = started.elapsed();
        let late = waits + Duration::from_secs(2);
        assert!((waits..late).contains(&waited), "{waited:?}");
    }
    assert_eq!(world.held_back_now(), 1);
    world.let_go();
    wallet.shutdown().await?;
    assert!(left_for_good(host.load(app).await));
    Ok(())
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
fn test_leave_waits_no_longer_than_its_limit_and_runs_on() {
    run(Backend::Scripted, leave_waits_no_longer_than_its_limit);
}
