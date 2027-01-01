use crate::*;
use pubky_dispatch_core::{records::AuthRequest, sig::SignedDoc};
use pubky_dispatch_harness::{Backend, World};
use std::{error::Error, sync::Arc};

mod allowances;
mod app_approval;
mod approval;
mod bindings_script;
mod caller_stack;
mod contacts;
mod ended_payments;
mod executor;
mod extensions;
mod first_setup;
mod history;
mod host_calls;
mod late_answer;
mod leave;
mod lists;
#[cfg(feature = "local-dispatch")]
mod local_dispatch;
mod lookups;
mod method;
mod opaque;
mod payee;
mod payer;
mod periods;
mod public;
mod push;
mod reconcile;
mod refusal;
mod reject;
mod removed_app;
mod request_lists;
mod self_enroll;
mod slow_pay;
use crate::fixture_signer as signer;
mod statement;
mod storage;
mod swap;
mod swap_claim;
mod swap_payment;
mod swap_quotes;
mod turns;
mod wallet;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Let `wallet` finish the sends of its calls, for the other side to read them.
async fn finish_sends(wallet: &NativeWallet) -> Result<(), WalletError> {
    wallet.flush().await?;
    Ok(())
}

/// A message its sender's batch queued, before its first try.
const QUEUED: MessageDelivery = MessageDelivery::Queued {
    tries: 0,
    last_error: None,
};

/// Wait until the message `msg_id` was tried, and see that its recipient took it.
async fn delivered(wallet: &NativeWallet, msg_id: String) -> TestResult {
    match wallet.message_delivery_after_try(msg_id).await? {
        Some(MessageDelivery::Accepted { .. }) => Ok(()),
        told => Err(format!("not delivered: {told:?}").into()),
    }
}

/// Further paths a wallet asks for beside its own record: files and folders it edits, and one
/// file it only reads (Dispatch wire 3.9 step 3).
const FURTHER_PATHS: &str = "/pub/pubky.app/profile.json:rw,/pub/pubky.app/blobs/:rw,\
    /pub/pubky.app/files/:rw,/pub/social/v1/profile.json:rw,/pub/social/v1/files/:rw,\
    /priv/social/v1/_migrated.json:r,/pub/paykit/:rw";

/// The scopes of a wallet that only pays.
fn paying() -> WalletScopes {
    WalletScopes {
        pay: true,
        ..Default::default()
    }
}

async fn approval(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let open = || WalletEnrollment::new(Arc::new(storage::DeviceStore::open(root.path())));
    let mut buyer = signer::serving(world, "buyer").await?;
    let mut other = signer::serving(world, "other").await?;
    let buyer_identity = world.identity("buyer")?.public();
    let other_identity = world.identity("other")?.public();
    let host = open();
    let reference = vec![1; 16];
    let first = host.begin_enrollment(reference.clone(), paying()).await?;
    let mut auth = AuthRequest {
        client_id: "wallet.example".into(),
        client_key: [8; 32],
        caps: first.capabilities.clone(),
        secret: [9; 32],
    };
    let prepare = async |host: &WalletEnrollment, reference: Vec<u8>, auth: &AuthRequest| {
        host.prepare_enrollment(
            reference,
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
            paying(),
        )
        .await
    };
    let mut invalid = auth.clone();
    for caps in [
        // Without the app's own record.
        "/pub/another-app.json:rw".to_owned(),
        // A path named twice, and one that covers the Dispatch's own folder.
        format!("{},{}", auth.caps, auth.caps),
        format!("{},/pub/:rw", auth.caps),
        // Without the folder of a scope it asks for, and with that folder read only (Paykit
        // spec 3.4).
        auth.caps.replace(",/priv/paykit/v1/payer/:rw", ""),
        auth.caps.replace("/payer/:rw", "/payer/:r"),
    ] {
        assert_ne!(caps, auth.caps);
        invalid.caps = caps;
        assert!(matches!(
            prepare(&host, reference.clone(), &invalid).await,
            Err(WalletError::InvalidInput { field }) if field == "capabilities"
        ));
    }
    let backup =
        pubky_dispatch_core::records::app_backup_path(&first.app_id.clone().try_into().unwrap());
    auth.caps = format!("{backup}:rw,{},{FURTHER_PATHS}", auth.caps);
    let original = prepare(&host, reference.clone(), &auth).await?;
    let mut reordered = auth.clone();
    reordered.caps = format!("{},{backup}:rw,{FURTHER_PATHS}", first.capabilities);
    assert!(matches!(
        prepare(&host, reference.clone(), &reordered).await,
        Err(WalletError::EnrollmentConflict)
    ));
    drop(host);
    let host = open();
    let recovered = prepare(&host, reference.clone(), &auth).await?;
    assert_eq!(first.app_id, recovered.app_id);
    assert_eq!(original.signed_request, recovered.signed_request);
    let document: SignedDoc = serde_json::from_slice(&original.signed_request)?;
    let restored = buyer.review(&document, &auth)?;
    let accepted = buyer.approve(restored).await?;
    assert_eq!(accepted.caps, auth.caps);
    let other_ref = vec![2; 16];
    let other_info = host.begin_enrollment(other_ref.clone(), paying()).await?;
    let mut other_auth = auth.clone();
    other_auth.caps = other_info.capabilities;
    let wrong = prepare(&host, other_ref, &other_auth).await?;
    let separate_doc = serde_json::from_slice(&wrong.signed_request)?;
    let separate = other.review(&separate_doc, &other_auth)?;
    let separate = other.approve(separate).await?;
    assert!(matches!(
        host.accept_approval(reference.clone(), other_identity.into(), separate.claim)
            .await,
        Err(WalletError::ApprovalRefused)
    ));
    other.claim_delivered(&separate.request).await?;
    host.accept_approval(
        reference.clone(),
        buyer_identity.into(),
        accepted.claim.clone(),
    )
    .await?;
    buyer.claim_delivered(&accepted.request).await?;
    let alternate = other.review(&document, &auth)?;
    let alternate = other.approve(alternate).await?;

    let failed = root.path().join("hold-release");
    std::fs::write(&failed, [])?;
    open()
        .accept_approval(
            reference.clone(),
            buyer_identity.into(),
            accepted.claim.clone(),
        )
        .await?;
    assert!(matches!(
        open().begin_enrollment(reference.clone(), paying()).await,
        Err(WalletError::Storage {
            failure: StorageError::InUse
        })
    ));
    std::fs::remove_file(failed)?;
    let reopened = open();
    assert!(matches!(
        reopened
            .accept_approval(reference.clone(), other_identity.into(), alternate.claim)
            .await,
        Err(WalletError::EnrollmentConflict)
    ));
    reopened
        .accept_approval(reference, buyer_identity.into(), accepted.claim)
        .await?;
    Ok(())
}

/// The stack the binding journeys run on: the size they had at v0.2, kept as their stack
/// budget. They guard the SDK's own frames on their paths, the payee's cancellation and a
/// period's payment among them, with the Pubky Dispatch client's send path part of the stack
/// they measure: a journey that overflows here means a frame on its path grew; find it
/// rather than raise this. The wallet's own runtime threads are larger
/// ([`crate::runtime::THREAD_STACK_BYTES`]).
pub(super) const JOURNEY_STACK_BYTES: usize = 1_835_008;

fn run(backend: Backend) {
    let thread = std::thread::Builder::new()
        .stack_size(JOURNEY_STACK_BYTES)
        .spawn(move || {
            // The other side's app, opened here. The wallets run on their own threads.
            paykit_sdk::send_before_return();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async {
                if let Some(world) = World::start(backend).unwrap() {
                    let result = Box::pin(approval(&world)).await;
                    world.close().await.unwrap();
                    result.unwrap();
                }
            });
        })
        .unwrap();
    thread.join().unwrap();
}

#[test]
fn test_enrollment_keeps_the_selected_approval_across_reopen_on_scripted() {
    run(Backend::Scripted);
}
#[test]
fn test_enrollment_keeps_the_selected_approval_across_reopen_on_postgresql() {
    run(Backend::Service);
}

#[tokio::test]
async fn test_enrollment_recovers_an_acquisition_applied_without_its_reply() -> TestResult {
    let root = tempfile::tempdir()?;
    let open = || WalletEnrollment::new(Arc::new(storage::DeviceStore::open(root.path())));
    let reference = vec![37; 16];
    let original = open().begin_enrollment(reference.clone(), paying()).await?;
    let lost = root.path().join("acquired-without-answer");
    let withheld = root.path().join("hold-release");
    std::fs::write(&lost, [])?;
    std::fs::write(&withheld, [])?;
    assert!(matches!(
        open().begin_enrollment(reference.clone(), paying()).await,
        Err(WalletError::Storage {
            failure: StorageError::Unknown
        })
    ));
    std::fs::remove_file(&lost)?;
    assert!(matches!(
        open().begin_enrollment(reference.clone(), paying()).await,
        Err(WalletError::Storage {
            failure: StorageError::InUse
        })
    ));
    std::fs::remove_file(&withheld)?;
    assert_eq!(
        open().begin_enrollment(reference, paying()).await?.app_id,
        original.app_id
    );
    Ok(())
}

#[test]
fn test_last_store_release_after_the_opening_runtime_stops() -> TestResult {
    let root = tempfile::tempdir()?;
    let host: Arc<dyn WalletStore> = Arc::new(storage::DeviceStore::open(root.path()));
    let namespace = String::from("runtime-shutdown");
    let open = || crate::WalletStoreSession::open(host.clone(), namespace.clone());
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let store = runtime.block_on(open())?;
    drop(runtime);
    drop(store);

    let replacement = tokio::runtime::Builder::new_current_thread().build()?;
    replacement.block_on(async {
        let store = open().await?;
        let owner = store.ownership.clone();
        drop(store);
        owner.finish().await
    })?;
    Ok(())
}
