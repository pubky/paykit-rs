//! Self-enrollment approval for apps holding the user's Pubky identity key
//! (Paykit spec 3.1, 3.2; Dispatch spec 12.1).

use super::{
    method::Account,
    storage::DeviceStore,
    wallet::{host, run},
    TestResult,
};
use crate::{
    EndpointSupport, HomeserverError, WalletEnrollment, WalletError, WalletHomeserver, WalletHost,
    WalletScopes,
};
use pubky_dispatch_client::{
    app::{HomeserverReader, HomeserverWriter},
    store::MemoryStore,
};
use pubky_dispatch_core::{
    keys::AppKeys,
    records::{
        app_record_path, AppRequest, AppRequestBody, AuthRequest, IDENTITY_PATH, SIGNER_BACKUP_PATH,
    },
};
use pubky_dispatch_harness::{Backend, World};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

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

    // Retrying with a different dispatch origin is refused instead of silently using the
    // stored origin.
    let other_origin = "https://other-dispatch.payments.test";
    assert!(matches!(
        wallet_host
            .approve_own_enrollment(
                secret.into(),
                other_origin.into(),
                request.signed_request.clone(),
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                auth.secret.into(),
            )
            .await,
        Err(WalletError::EnrollmentConflict)
    ));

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
    // A wallet without `swap` has no swap reconciliation to end.
    assert!(matches!(
        wallet.end_swap_reconciliation().await,
        Err(WalletError::InvalidInput { field }) if field == "swap"
    ));
    assert!(matches!(
        wallet.finish_swap_reconciliation().await,
        Err(WalletError::InvalidInput { field }) if field == "swap"
    ));
    let peer = world.identity("friend")?.public();
    wallet.keep_peer(peer.into()).await?;
    assert!(wallet.admits(peer.into()).await?);
    wallet.shutdown().await?;
    Ok(())
}

/// A wallet asking for `swap` joins with the swap protocol beside Paykit, holds the `swap`
/// scope, and loads again with that same set after a restart (`specs/swap/spec.md` Section
/// 2; Dispatch spec 12.4). Its backup restores with that set too.
async fn self_enrollment_with_swap_joins_and_reloads(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let id = world.identity("swapper")?;
    let secret = id.key().secret_bytes();
    let origin = "https://swapper.payments.test";
    world.add_dispatch(origin, &[&id]).await?;

    let wallet_host = host(world, root.path(), account);
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![43; 16];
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
                swap: true,
                ..Default::default()
            },
        )
        .await?;
    let approved = wallet_host
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            request.signed_request,
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
        )
        .await?;
    enrollment
        .accept_approval(reference.clone(), approved.identity, approved.claim)
        .await?;
    let wallet = wallet_host.complete_enrollment(reference).await?;
    let scopes = wallet
        .with_wallet(|app| Box::pin(async move { Ok(app.app().cert().scopes().to_vec()) }))
        .await?;
    assert!(scopes.iter().any(|scope| scope == "swap"));
    assert!(!scopes.iter().any(|scope| scope == "swap_provide"));
    wallet.receive().await?;
    let app_id = wallet.app_id().await?;
    wallet.shutdown().await?;

    // Reopened, it loads with Paykit and `swap`, the set it joined with.
    let wallet = wallet_host.load(app_id.clone()).await?;
    assert!(
        wallet
            .with_wallet(|app| Box::pin(async move { Ok(app.app().protocols().contains("swap")) }))
            .await?
    );
    wallet.receive().await?;
    // A swap commit and a status request still owed at the backup.
    let provider = world.identity("provider")?.public();
    let (commit, status, list) = wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                let queue = |kind: &str| {
                    pubky_dispatch_client::app::OutgoingMessage::new(
                        provider,
                        kind,
                        serde_json::Map::new(),
                    )
                };
                let commit = app.app_mut().queue(queue("swap.commit")).await?;
                let status = app.app_mut().queue(queue("swap.status_request")).await?;
                let list = app.app_mut().queue(queue("swap.list_request")).await?;
                Ok((commit, status, list))
            })
        })
        .await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;
    assert_eq!(
        paykit_sdk::PaykitBackup::from_bytes(&backup)?.protocol_names()?,
        ["paykit", "swap"]
    );

    // Its backup restores into a fresh store with the same set, and loads again there.
    let restored_dir = tempfile::tempdir()?;
    let restored_account = Arc::new(Account::open(restored_dir.path(), world.clock().clone()));
    let restored_host = host(world, restored_dir.path(), restored_account);
    let restored = restored_host.restore(app_id.clone(), backup).await?;
    let (scopes, swap_registered) = restored
        .with_wallet(|app| {
            Box::pin(async move {
                Ok((
                    app.app().cert().scopes().to_vec(),
                    app.app().protocols().contains("swap"),
                ))
            })
        })
        .await?;
    assert!(scopes.iter().any(|scope| scope == "swap"));
    assert!(swap_registered);
    restored.receive().await?;
    // Reconcile mode ends once Paykit and `swap` have both ended it (Dispatch spec 12.4).
    let mut remaining = 8;
    loop {
        match restored.reconcile().await {
            Ok(_) => break,
            // The restored records are still being listed: a wait.
            Err(WalletError::RetryLater { failure })
                if failure.code() == "records_unlisted" && remaining > 1 =>
            {
                remaining -= 1;
            }
            Err(error) => return Err(error.into()),
        }
    }
    assert!(restored.restore_state().await?.reconciling);
    restored.end_confirmed_reconciliation().await?;
    // Swap has restore steps of its own: the app stays in reconcile mode until they end.
    assert!(restored.restore_state().await?.reconciling);
    // The restore withdrew the commit before anything could send it; the requests wait
    // under the restore's hold.
    let mut requests = vec![status.clone(), list.clone()];
    requests.sort();
    let (held, queued) = swap_messages(&restored).await?;
    assert_eq!(held, requests);
    assert_eq!(queued, requests);
    assert!(!queued.contains(&commit));
    // A wallet that reconciles commits to no new swap (Section 9.3).
    let refused = restored
        .swap_commit("provider".into(), "{}".into(), "{}".into(), None)
        .await;
    assert!(
        matches!(&refused, Err(error) if format!("{error:?}").contains("client_not_now")),
        "{refused:?}"
    );
    // A load while the app reconciles withdraws only the commits the restore held: one
    // queued since, as after a feed gap or a provider loss with no restore, stays.
    let left = restored
        .with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .app_mut()
                    .queue(pubky_dispatch_client::app::OutgoingMessage::new(
                        provider,
                        "swap.commit",
                        serde_json::Map::new(),
                    ))
                    .await?)
            })
        })
        .await?;
    restored.shutdown().await?;
    let restored = restored_host.load(app_id.clone()).await?;
    let (held, queued) = swap_messages(&restored).await?;
    assert!(queued.contains(&left), "{queued:?}");
    assert_eq!(held, requests);
    restored.end_swap_reconciliation().await?;
    assert!(!restored.restore_state().await?.reconciling);
    // Section 9.3: the requests are released.
    let (held, queued) = swap_messages(&restored).await?;
    assert!(held.is_empty(), "{held:?}");
    let mut owed = vec![status.clone(), list.clone(), left.clone()];
    owed.sort();
    assert_eq!(queued, owed);
    // Outside reconcile mode it changes nothing: a commit queued now stays queued.
    let later = restored
        .with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .app_mut()
                    .queue(pubky_dispatch_client::app::OutgoingMessage::new(
                        provider,
                        "swap.commit",
                        serde_json::Map::new(),
                    ))
                    .await?)
            })
        })
        .await?;
    restored.end_swap_reconciliation().await?;
    let (_, queued) = swap_messages(&restored).await?;
    assert!(
        queued.contains(&later) && queued.contains(&status),
        "{queued:?}"
    );
    restored.shutdown().await?;
    let reloaded = restored_host.load(app_id).await?;
    reloaded.receive().await?;

    // A duty for the whole app is owed to `swap` too, and acknowledging it acknowledges it
    // for both protocols.
    Box::pin(world.set_account_missing(origin, &id, true)).await?;
    let report = Box::pin(reloaded.receive()).await?;
    let duty = report
        .events
        .iter()
        .find(|event| event.owners.iter().any(|owner| owner == "swap"))
        .ok_or("no duty owed to swap")?;
    assert!(duty.owners.iter().any(|owner| owner == "paykit"));
    assert!(reloaded
        .unacknowledged_events()
        .await?
        .iter()
        .any(|event| event.id == duty.id));
    reloaded
        .acknowledge_events(duty.id.clone().ok_or("no duty id")?)
        .await?;
    let left = reloaded
        .with_wallet(|app| {
            Box::pin(
                async move { Ok(app.app_mut().unacknowledged_events_for("swap").await?.len()) },
            )
        })
        .await?;
    assert_eq!(left, 0);
    reloaded.shutdown().await?;
    Ok(())
}

/// Homeserver wrapper that enforces authenticated reads on `/priv/` paths, matching the
/// `WalletHomeserver` contract for signer backup reads.
struct SessionCheckedHome {
    files: Arc<pubky_dispatch_client::testing::TestHomeserver>,
    allow_priv_reads: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl WalletHomeserver for SessionCheckedHome {
    async fn get(&self, id: Vec<u8>, path: String) -> Result<Option<Vec<u8>>, HomeserverError> {
        if path.starts_with("/priv/") && !self.allow_priv_reads.load(Ordering::SeqCst) {
            return Err(HomeserverError::Refused);
        }
        HomeserverReader::get(self.files.as_ref(), id.try_into().unwrap(), path)
            .await
            .map_err(|_| HomeserverError::Unavailable)
    }

    async fn put(&self, id: Vec<u8>, path: String, bytes: Vec<u8>) -> Result<(), HomeserverError> {
        HomeserverWriter::put(self.files.as_ref(), id.try_into().unwrap(), path, bytes)
            .await
            .map_err(|_| HomeserverError::Unavailable)
    }

    async fn delete(&self, id: Vec<u8>, path: String) -> Result<(), HomeserverError> {
        HomeserverWriter::delete(self.files.as_ref(), id.try_into().unwrap(), path)
            .await
            .map_err(|_| HomeserverError::Unavailable)
    }
}

fn session_checked_host(
    world: &World,
    root: &std::path::Path,
    account: Arc<Account>,
    allow_priv_reads: Arc<AtomicBool>,
) -> Arc<WalletHost> {
    let host = WalletHost::new(
        Arc::new(DeviceStore::open(root)),
        Arc::new(SessionCheckedHome {
            files: world.files().clone(),
            allow_priv_reads,
        }),
        account.clone(),
        Account::declaration(true),
        vec![EndpointSupport {
            identifier: "btc-lightning-bolt11".into(),
            fraction_digits: Some(8),
        }],
        None,
    )
    .unwrap();
    let mut host = Arc::into_inner(host).unwrap();
    host.rail = Arc::new(account.rail());
    let env = world.app_env(Arc::new(MemoryStore::new()));
    host.clock = env.clock;
    host.transport = env.transport;
    Arc::new(host)
}

async fn self_enrollment_rejects_bad_scopes_and_caps_before_enrolling(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let id = world.identity("precheck-id")?;
    let secret = id.key().secret_bytes();
    let origin = "https://precheck.payments.test";
    world.add_dispatch(origin, &[&id]).await?;
    let wallet_host = host(world, root.path(), account);

    // 1. Unknown scope must fail before creating the signer or enrolling the identity.
    let bad_scope_app = AppKeys::generate()?;
    let bad_scope_auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [1; 32],
        caps: format!("{}:rw", app_record_path(&bad_scope_app.app_id_bytes())),
        secret: [2; 32],
    };
    let bad_scope_req = AppRequest::sign(
        &bad_scope_app,
        AppRequestBody::new(&bad_scope_app, vec!["other_scope".into()], &bad_scope_auth),
    )?;
    assert!(matches!(
        wallet_host
            .approve_own_enrollment(
                secret.into(),
                origin.into(),
                serde_json::to_vec(bad_scope_req.signed())?,
                bad_scope_auth.client_id.clone(),
                bad_scope_auth.client_key.into(),
                bad_scope_auth.caps.clone(),
                bad_scope_auth.secret.into(),
            )
            .await,
        Err(WalletError::ApprovalRefused)
    ));

    // 2. Disallowed capability path must fail before creating the signer or enrolling.
    let bad_cap_app = AppKeys::generate()?;
    let bad_cap_auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [3; 32],
        caps: format!(
            "{}:rw,/pub/not-allowed:rw",
            app_record_path(&bad_cap_app.app_id_bytes())
        ),
        secret: [4; 32],
    };
    let bad_cap_req = AppRequest::sign(
        &bad_cap_app,
        AppRequestBody::new(
            &bad_cap_app,
            vec!["paykit_pay".into(), "paykit_contacts".into()],
            &bad_cap_auth,
        ),
    )?;
    assert!(matches!(
        wallet_host
            .approve_own_enrollment(
                secret.into(),
                origin.into(),
                serde_json::to_vec(bad_cap_req.signed())?,
                bad_cap_auth.client_id.clone(),
                bad_cap_auth.client_key.into(),
                bad_cap_auth.caps.clone(),
                bad_cap_auth.secret.into(),
            )
            .await,
        Err(WalletError::ApprovalRefused)
    ));

    // Neither identity.json nor signer-backup.json was published.
    assert!(
        HomeserverReader::get(world.files().as_ref(), id.public(), IDENTITY_PATH.into())
            .await?
            .is_none()
    );
    assert!(HomeserverReader::get(
        world.files().as_ref(),
        id.public(),
        SIGNER_BACKUP_PATH.into()
    )
    .await?
    .is_none());

    // A subsequent valid request enrolls cleanly as a fresh identity (no FirstAccountPresent).
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![51; 16];
    let info = enrollment.begin_enrollment(reference.clone()).await?;
    let auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [5; 32],
        caps: format!("{}:rw", info.app_record_path),
        secret: [6; 32],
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
                ..Default::default()
            },
        )
        .await?;
    let approved = wallet_host
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            request.signed_request,
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
        )
        .await?;
    enrollment
        .accept_approval(reference.clone(), approved.identity, approved.claim)
        .await?;
    let wallet = wallet_host.complete_enrollment(reference).await?;
    wallet.shutdown().await?;
    Ok(())
}

async fn self_enrollment_requires_authenticated_priv_reads(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let id = world.identity("priv-read-id")?;
    let secret = id.key().secret_bytes();
    let origin = "https://priv-read.payments.test";
    world.add_dispatch(origin, &[&id]).await?;

    let allow_priv_reads = Arc::new(AtomicBool::new(false));
    let wallet_host = session_checked_host(world, root.path(), account, allow_priv_reads.clone());
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![61; 16];
    let info = enrollment.begin_enrollment(reference.clone()).await?;
    let auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [8; 32],
        caps: format!("{}:rw", info.app_record_path),
        secret: [9; 32],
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
                ..Default::default()
            },
        )
        .await?;

    // Without authenticated `/priv/` reads, refusing the signer backup read fails the call
    // with a Homeserver refusal instead of silently proceeding.
    let err = wallet_host
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            request.signed_request.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, WalletError::RetryLater { failure } if failure.code() == "homeserver"),
        "expected homeserver error on /priv read refusal, got {err:?}"
    );

    // Enabling authenticated `/priv/` reads allows resume and approval to succeed.
    allow_priv_reads.store(true, Ordering::SeqCst);
    let approved = wallet_host
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            request.signed_request,
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
        )
        .await?;
    enrollment
        .accept_approval(reference.clone(), approved.identity, approved.claim)
        .await?;
    let wallet = wallet_host.complete_enrollment(reference).await?;
    wallet.shutdown().await?;
    Ok(())
}

async fn self_enrollment_restores_existing_account_from_fresh_store(world: &World) -> TestResult {
    let id = world.identity("multi-device")?;
    let secret = id.key().secret_bytes();
    let origin = "https://multi-device.payments.test";
    let other_origin = "https://wrong-dispatch.payments.test";
    world.add_dispatch(origin, &[&id]).await?;

    // Device A enrolls first, creating the Dispatch account and signer backup.
    let dir_a = tempfile::tempdir()?;
    let account_a = Arc::new(Account::open(dir_a.path(), world.clock().clone()));
    let host_a = host(world, dir_a.path(), account_a);
    let enroll_a = WalletEnrollment::new(Arc::new(DeviceStore::open(dir_a.path())));
    let ref_a = vec![71; 16];
    let info_a = enroll_a.begin_enrollment(ref_a.clone()).await?;
    let auth_a = AuthRequest {
        client_id: "bitkit-a.example".into(),
        client_key: [11; 32],
        caps: format!("{}:rw", info_a.app_record_path),
        secret: [12; 32],
    };
    let req_a = enroll_a
        .prepare_enrollment(
            ref_a.clone(),
            auth_a.client_id.clone(),
            auth_a.client_key.into(),
            auth_a.caps.clone(),
            auth_a.secret.into(),
            WalletScopes {
                pay: true,
                ..Default::default()
            },
        )
        .await?;
    let approved_a = host_a
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            req_a.signed_request,
            auth_a.client_id.clone(),
            auth_a.client_key.into(),
            auth_a.caps.clone(),
            auth_a.secret.into(),
        )
        .await?;
    enroll_a
        .accept_approval(ref_a.clone(), approved_a.identity, approved_a.claim)
        .await?;
    let wallet_a = host_a.complete_enrollment(ref_a).await?;
    wallet_a.shutdown().await?;

    // Device B (fresh store, same identity) tries `approve_own_enrollment` first: gets
    // `SignerRestoreRequired` rather than getting pinned in `EnrollmentConflict`.
    let dir_b = tempfile::tempdir()?;
    let account_b = Arc::new(Account::open(dir_b.path(), world.clock().clone()));
    let host_b = host(world, dir_b.path(), account_b);
    let enroll_b = WalletEnrollment::new(Arc::new(DeviceStore::open(dir_b.path())));
    let ref_b = vec![72; 16];
    let info_b = enroll_b.begin_enrollment(ref_b.clone()).await?;
    let auth_b = AuthRequest {
        client_id: "bitkit-b.example".into(),
        client_key: [21; 32],
        caps: format!("{}:rw", info_b.app_record_path),
        secret: [22; 32],
    };
    let req_b = enroll_b
        .prepare_enrollment(
            ref_b.clone(),
            auth_b.client_id.clone(),
            auth_b.client_key.into(),
            auth_b.caps.clone(),
            auth_b.secret.into(),
            WalletScopes {
                pay: true,
                ..Default::default()
            },
        )
        .await?;
    assert!(matches!(
        host_b
            .approve_own_enrollment(
                secret.into(),
                origin.into(),
                req_b.signed_request.clone(),
                auth_b.client_id.clone(),
                auth_b.client_key.into(),
                auth_b.caps.clone(),
                auth_b.secret.into(),
            )
            .await,
        Err(WalletError::SignerRestoreRequired)
    ));

    // Invalid secret is rejected before touching the store.
    assert!(matches!(
        host_b.restore_own_signer(vec![1; 31]).await,
        Err(WalletError::InvalidInput { field }) if field == "identity secret"
    ));

    // After user confirmation, restoring the signer recovers cleanly over `FirstAccountPresent`.
    host_b.restore_own_signer(secret.into()).await?;

    // Passing a mismatched origin after restore is still refused.
    assert!(matches!(
        host_b
            .approve_own_enrollment(
                secret.into(),
                other_origin.into(),
                req_b.signed_request.clone(),
                auth_b.client_id.clone(),
                auth_b.client_key.into(),
                auth_b.caps.clone(),
                auth_b.secret.into(),
            )
            .await,
        Err(WalletError::EnrollmentConflict)
    ));

    // Retrying with the identity's origin succeeds and installs Device B's wallet.
    let approved_b = host_b
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            req_b.signed_request,
            auth_b.client_id.clone(),
            auth_b.client_key.into(),
            auth_b.caps.clone(),
            auth_b.secret.into(),
        )
        .await?;
    enroll_b
        .accept_approval(ref_b.clone(), approved_b.identity, approved_b.claim)
        .await?;
    let wallet_b = host_b.complete_enrollment(ref_b).await?;
    assert_eq!(wallet_b.identity().await?, id.public().to_vec());
    wallet_b.shutdown().await?;

    // Device C (another fresh store) restores proactively before approving (`restore_new`).
    let dir_c = tempfile::tempdir()?;
    let account_c = Arc::new(Account::open(dir_c.path(), world.clock().clone()));
    let host_c = host(world, dir_c.path(), account_c);
    host_c.restore_own_signer(secret.into()).await?;
    let enroll_c = WalletEnrollment::new(Arc::new(DeviceStore::open(dir_c.path())));
    let ref_c = vec![73; 16];
    let info_c = enroll_c.begin_enrollment(ref_c.clone()).await?;
    let auth_c = AuthRequest {
        client_id: "bitkit-c.example".into(),
        client_key: [31; 32],
        caps: format!("{}:rw", info_c.app_record_path),
        secret: [32; 32],
    };
    let req_c = enroll_c
        .prepare_enrollment(
            ref_c.clone(),
            auth_c.client_id.clone(),
            auth_c.client_key.into(),
            auth_c.caps.clone(),
            auth_c.secret.into(),
            WalletScopes {
                pay: true,
                ..Default::default()
            },
        )
        .await?;
    let approved_c = host_c
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            req_c.signed_request,
            auth_c.client_id.clone(),
            auth_c.client_key.into(),
            auth_c.caps.clone(),
            auth_c.secret.into(),
        )
        .await?;
    enroll_c
        .accept_approval(ref_c.clone(), approved_c.identity, approved_c.claim)
        .await?;
    let wallet_c = host_c.complete_enrollment(ref_c).await?;
    wallet_c.shutdown().await?;

    // Device A (now superseded by Device C) gets `SignerRestoreRequired`, restores in place,
    // and can approve a new enrollment again.
    let ref_a2 = vec![74; 16];
    let info_a2 = enroll_a.begin_enrollment(ref_a2.clone()).await?;
    let auth_a2 = AuthRequest {
        client_id: "bitkit-a2.example".into(),
        client_key: [41; 32],
        caps: format!("{}:rw", info_a2.app_record_path),
        secret: [42; 32],
    };
    let req_a2 = enroll_a
        .prepare_enrollment(
            ref_a2.clone(),
            auth_a2.client_id.clone(),
            auth_a2.client_key.into(),
            auth_a2.caps.clone(),
            auth_a2.secret.into(),
            WalletScopes {
                pay: true,
                ..Default::default()
            },
        )
        .await?;
    assert!(matches!(
        host_a
            .approve_own_enrollment(
                secret.into(),
                origin.into(),
                req_a2.signed_request.clone(),
                auth_a2.client_id.clone(),
                auth_a2.client_key.into(),
                auth_a2.caps.clone(),
                auth_a2.secret.into(),
            )
            .await,
        Err(WalletError::SignerRestoreRequired)
    ));
    host_a.restore_own_signer(secret.into()).await?;
    let approved_a2 = host_a
        .approve_own_enrollment(
            secret.into(),
            origin.into(),
            req_a2.signed_request,
            auth_a2.client_id.clone(),
            auth_a2.client_key.into(),
            auth_a2.caps.clone(),
            auth_a2.secret.into(),
        )
        .await?;
    assert_eq!(approved_a2.identity, id.public().to_vec());
    Ok(())
}

#[test]
fn test_self_enrollment_approves_and_joins_wallet() {
    run(Backend::Scripted, self_enrollment_roundtrip);
}

#[test]
fn test_self_enrollment_rejects_bad_scopes_and_caps_before_creating_account() {
    run(
        Backend::Scripted,
        self_enrollment_rejects_bad_scopes_and_caps_before_enrolling,
    );
}

#[test]
fn test_self_enrollment_requires_authenticated_priv_reads() {
    run(
        Backend::Scripted,
        self_enrollment_requires_authenticated_priv_reads,
    );
}

#[test]
fn test_self_enrollment_restores_existing_account_from_fresh_store() {
    run(
        Backend::Scripted,
        self_enrollment_restores_existing_account_from_fresh_store,
    );
}

#[test]
fn test_self_enrollment_with_swap_joins_and_reloads() {
    run(
        Backend::Scripted,
        self_enrollment_with_swap_joins_and_reloads,
    );
}

/// The swap messages a restore holds, and those the app still owes a delivery.
async fn swap_messages(
    wallet: &crate::NativeWallet,
) -> Result<(Vec<String>, Vec<String>), WalletError> {
    wallet
        .with_wallet(|app| {
            Box::pin(async move {
                let held = app.app().restore_held_messages("swap").await?;
                let queued = app.app().queued_messages("swap").await?;
                Ok((held, queued.into_iter().map(|q| q.msg_id).collect()))
            })
        })
        .await
}
