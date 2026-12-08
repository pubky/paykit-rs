//! Contact management exports: allow list, kept contacts, reply grants, and block/unblock
//! (Dispatch spec 7; Paykit spec 8.1).

use super::{
    method::Account,
    storage::DeviceStore,
    wallet::{enrolled_wallet, host, run},
    TestResult,
};
use crate::{BackupDevice, ReplyOrigin, WalletError, WalletScopes};
use pubky_dispatch_harness::{Backend, World};
use std::sync::Arc;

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
    wallet.keep_peer(peer.into()).await?;
    assert!(wallet.admits(peer.into()).await?);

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

    // Removing the kept reason leaves the reply grant in place.
    wallet.remove_kept_peer(peer.into()).await?;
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
    wallet.block(other.into()).await?;
    assert!(!wallet.admits(other.into()).await?);
    let blocked_list = wallet.allow_list().await?;
    assert_eq!(blocked_list.deny, vec![other.to_vec()]);

    wallet.unblock(other.into()).await?;
    let unblocked_list = wallet.allow_list().await?;
    assert!(unblocked_list.deny.is_empty());
    assert!(wallet.admits(other.into()).await?);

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
    // Managing contacts fails with `NotSent` (`client_usage`) without `paykit_manage_contacts`.
    assert!(matches!(
        pay_only.keep_peer(peer.into()).await,
        Err(WalletError::NotSent { .. })
    ));
    assert!(matches!(
        pay_only.remove_kept_peer(peer.into()).await,
        Err(WalletError::NotSent { .. })
    ));
    assert!(matches!(
        pay_only.remove_reply(peer.into()).await,
        Err(WalletError::NotSent { .. })
    ));
    assert!(matches!(
        pay_only.block(peer.into()).await,
        Err(WalletError::NotSent { .. })
    ));
    pay_only.shutdown().await?;
    Ok(())
}

async fn contacts_restore_runs_first_read_before_write(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let peer = world.identity("restored-peer")?.public();
    let (_host, wallet, app_id, _signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account.clone(),
        WalletScopes {
            pay: true,
            manage_contacts: true,
            ..Default::default()
        },
        None,
    ))
    .await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;

    let restored_dir = tempfile::tempdir()?;
    let restored_host = host(world, restored_dir.path(), account);
    let _ = DeviceStore::open(restored_dir.path());
    let restored = restored_host
        .restore(app_id, backup, BackupDevice::InPossession)
        .await?;
    restored.keep_peer(peer.into()).await?;
    assert!(restored.admits(peer.into()).await?);
    restored.shutdown().await?;
    Ok(())
}

#[test]
fn test_contacts_require_manage_scope() {
    run(Backend::Scripted, contacts_require_manage_scope);
}

#[test]
fn test_contacts_restore_runs_first_read_before_write() {
    run(
        Backend::Scripted,
        contacts_restore_runs_first_read_before_write,
    );
}
