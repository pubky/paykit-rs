//! Self-enrollment approval for apps holding the user's Pubky identity key
//! (Paykit spec 3.1, 3.2; Dispatch spec 12.1).

use super::{
    method::Account,
    storage::DeviceStore,
    wallet::{host, run},
    TestResult,
};
use crate::{WalletEnrollment, WalletError, WalletScopes};
use pubky_dispatch_core::records::AuthRequest;
use pubky_dispatch_harness::{Backend, World};
use std::sync::Arc;

async fn self_enrollment_roundtrip(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let id = world.identity("self-enrolled")?;
    let secret = id.key().secret_bytes();
    let origin = "https://self-enrolled.payments.test";
    world.add_dispatch(origin, &[&id]).await?;

    let wallet_host = host(world, root.path(), account);
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![42; 16];
    let info = enrollment.begin_enrollment(reference.clone()).await?;
    let auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [7; 32],
        caps: format!("{}:rw", info.app_record_path),
        secret: [13; 32],
    };
    let request = enrollment
        .prepare_enrollment(
            reference.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
            WalletScopes {
                pay: true,
                manage_contacts: true,
                ..Default::default()
            },
        )
        .await?;

    // Validation checks before hitting the signer.
    assert!(matches!(
        wallet_host
            .approve_own_enrollment(
                vec![1; 31],
                origin.into(),
                request.signed_request.clone(),
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                auth.secret.into(),
            )
            .await,
        Err(WalletError::InvalidInput { field }) if field == "identity secret"
    ));
    assert!(matches!(
        wallet_host
            .approve_own_enrollment(
                secret.into(),
                "http://not-https.example".into(),
                request.signed_request.clone(),
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                auth.secret.into(),
            )
            .await,
        Err(WalletError::InvalidInput { field }) if field == "dispatch origin"
    ));
    assert!(matches!(
        wallet_host
            .approve_own_enrollment(
                secret.into(),
                origin.into(),
                b"not-json".to_vec(),
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                auth.secret.into(),
            )
            .await,
        Err(WalletError::InvalidInput { field }) if field == "signed request"
    ));
    assert!(matches!(
        wallet_host
            .approve_own_enrollment(
                secret.into(),
                origin.into(),
                request.signed_request.clone(),
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                vec![99; 32],
            )
            .await,
        Err(WalletError::ApprovalRefused)
    ));

    // Approve the app's own enrollment with Paykit's protocols registered.
    let approved = wallet_host
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            request.signed_request.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
        )
        .await?;
    assert_eq!(approved.identity, id.public().to_vec());
    assert_eq!(approved.caps, auth.caps);
    assert!(!approved.claim.is_empty());
    // Debug must never expose claim bytes.
    let debug = format!("{approved:?}");
    assert!(debug.contains("claim_bytes"));
    assert!(!debug.contains(&format!("{:?}", &approved.claim[..4])));

    // Retrying with the exact same request returns the original approval claim idempotently
    // and confirms the signer store lease was cleanly released after the first call.
    let retried = wallet_host
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            request.signed_request.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
        )
        .await?;
    assert_eq!(retried.identity, approved.identity);
    assert_eq!(retried.claim, approved.claim);
    assert_eq!(retried.caps, approved.caps);

    // Feed the returned identity and claim directly into `accept_approval` and
    // `complete_enrollment`, then verify the enrolled wallet receives and manages contacts.
    enrollment
        .accept_approval(reference.clone(), approved.identity, approved.claim)
        .await?;
    let wallet = wallet_host.complete_enrollment(reference).await?;
    assert_eq!(wallet.identity().await?, id.public().to_vec());
    assert_eq!(wallet.app_id().await?, info.app_id);
    wallet.receive().await?;
    let peer = world.identity("friend")?.public();
    wallet.keep_peer(peer.into()).await?;
    assert!(wallet.admits(peer.into()).await?);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_self_enrollment_approves_and_joins_wallet() {
    run(Backend::Scripted, self_enrollment_roundtrip);
}
