//! Self-enrollment approval for apps holding the user's Pubky identity key
//! (Paykit spec 3.1, 3.2; Dispatch spec 12.1).

use super::{
    app_approval::by_link::Grants,
    method::Account,
    storage::{connect, DeviceStore},
    wallet::{host, run},
};
use crate::{
    self_enroll::{map_restore_error, map_signer_error},
    EndpointSupport, HomeserverError, LocalSigner, NativeWallet, ResumedAppApprovals,
    SelfEnrollmentApproval, SignerStore, WalletEnrollment, WalletError, WalletHomeserver,
    WalletHost, WalletScopes,
};
use pubky_dispatch_client::{
    app::{HistoryHomeserver, HomeserverReader, HomeserverWriter},
    error::ClientError,
    store::MemoryStore,
    testing::TestIdentity,
    transport::TransportError,
};
use pubky_dispatch_core::{
    enc::zbase32_encode,
    envelope::{seal_framed, Recipient},
    keys::AppKeys,
    labels,
    records::{
        app_record_path, AppRequest, AppRequestBody, AuthRequest, IdentityDoc, SignerBackup,
        IDENTITY_PATH, SIGNER_BACKUP_PATH,
    },
    sig::SignedDoc,
};
use pubky_dispatch_harness::{Backend, World};
use pubky_dispatch_signer::{
    KeyRecoveryStop, Protocols, RecordsFault, Refusal, Signer, SignerError, SignerStatus,
    UserConfirmed,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

mod account_loss;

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
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let info = enrollment
        .begin_enrollment(reference.clone(), scopes.clone())
        .await?;
    let auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [7; 32],
        caps: format!("{},{}", info.capabilities, super::FURTHER_PATHS),
        secret: [13; 32],
    };
    let request = enrollment
        .prepare_enrollment(
            reference.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
            scopes,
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
    let listed = format!("{:?}", &approved.claim[..4]);
    assert!(!debug.contains(listed.trim_end_matches(']')), "{debug}");

    // The origin is for a first set-up only: from then on the identity's own one counts.
    let other_origin = "https://other-dispatch.payments.test";
    let elsewhere = wallet_host
        .approve_own_enrollment(
            secret.into(),
            other_origin.into(),
            request.signed_request.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
        )
        .await?;
    assert_eq!(elsewhere.claim, approved.claim);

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
    wallet.receive_and_look_up().await?;
    // A wallet without `swap` has no swap reconciliation to finish.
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
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let info = enrollment
        .begin_enrollment(reference.clone(), scopes.clone())
        .await?;
    let auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [7; 32],
        caps: info.capabilities,
        secret: [13; 32],
    };
    let request = enrollment
        .prepare_enrollment(
            reference.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
            scopes,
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
    wallet.receive_and_look_up().await?;
    let app_id = wallet.app_id().await?;
    wallet.shutdown().await?;

    // Reopened, it loads with Paykit and `swap`, the set it joined with.
    let wallet = wallet_host.load(app_id.clone()).await?;
    assert!(
        wallet
            .with_wallet(|app| Box::pin(async move { Ok(app.app().protocols().contains("swap")) }))
            .await?
    );
    wallet.receive_and_look_up().await?;
    // A swap commit and a status request still owed at the backup.
    let provider = world.identity("provider")?.public();
    let commit = wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                let commit = pubky_dispatch_client::app::OutgoingMessage::new(
                    provider,
                    "swap.commit",
                    serde_json::Map::new(),
                );
                Ok(app.app_mut().queue(commit).await?)
            })
        })
        .await?;
    let provider_id = pubky_dispatch_core::enc::pubky_id(&provider);
    let quote_id = "0f8fad5b-d9cb-469f-a165-70867728950e";
    let status = wallet
        .swap_request_status(provider_id.clone(), quote_id.into())
        .await?
        .msg_id;
    let list = wallet
        .swap_request_list(provider_id, None, None, false)
        .await?
        .msg_id;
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
    restored.receive_and_look_up().await?;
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
    // Swap has restore steps of its own: the app stays in reconcile mode until each of
    // the two protocols has finished its part.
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
        matches!(&refused, Err(error) if format!("{error:?}").contains("dispatch_client_hold")),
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
    super::reconcile::finish_with_swap(&restored).await?;
    assert!(!restored.restore_state().await?.reconciling);
    // Section 9.3: the restore holds the requests no more; the commit queued since stays.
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
    super::reconcile::finish_with_swap(&restored).await?;
    let (_, queued) = swap_messages(&restored).await?;
    assert!(
        queued.contains(&later) && queued.contains(&status),
        "{queued:?}"
    );
    restored.shutdown().await?;
    let reloaded = restored_host.load(app_id).await?;
    reloaded.receive_and_look_up().await?;

    // A duty for the whole app is owed to `swap` too, and acknowledging it acknowledges it
    // for both protocols.
    Box::pin(world.set_account_missing(origin, &id, true)).await?;
    let report = Box::pin(reloaded.receive_and_look_up()).await?;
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
    async fn get(
        &self,
        id: Vec<u8>,
        path: String,
        limit_ms: u64,
    ) -> Result<Option<Vec<u8>>, HomeserverError> {
        if path.starts_with("/priv/") && !self.allow_priv_reads.load(Ordering::SeqCst) {
            return Err(HomeserverError::Refused);
        }
        HomeserverReader::get(
            self.files.as_ref(),
            id.try_into().unwrap(),
            path,
            Some(limit_ms),
        )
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

    async fn list(&self, id: Vec<u8>, folder: String) -> Result<Vec<String>, HomeserverError> {
        HistoryHomeserver::list(self.files.as_ref(), id.try_into().unwrap(), folder)
            .await
            .map_err(|_| HomeserverError::Unavailable)
    }

    async fn session_is_current(&self, id: Vec<u8>) -> Result<bool, HomeserverError> {
        HistoryHomeserver::is_current(self.files.as_ref(), id.try_into().unwrap())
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
            states_payer: false,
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
            "{}:rw,{IDENTITY_PATH}:rw",
            app_record_path(&bad_cap_app.app_id_bytes())
        ),
        secret: [4; 32],
    };
    // Signed by hand: `AppRequest::sign` refuses the path too.
    let bad_cap_body = AppRequestBody::new(
        &bad_cap_app,
        vec!["paykit_pay".into(), "paykit_contacts".into()],
        &bad_cap_auth,
    );
    let bad_cap_req = bad_cap_app.sign_doc(labels::sig::APP_REQUEST, &[], bad_cap_body.to_json()?);
    assert!(matches!(
        wallet_host
            .approve_own_enrollment(
                secret.into(),
                origin.into(),
                serde_json::to_vec(&bad_cap_req)?,
                bad_cap_auth.client_id.clone(),
                bad_cap_auth.client_key.into(),
                bad_cap_auth.caps.clone(),
                bad_cap_auth.secret.into(),
            )
            .await,
        Err(WalletError::ApprovalRefused)
    ));

    // Neither identity.json nor signer-backup.json was published.
    assert!(HomeserverReader::get(
        world.files().as_ref(),
        id.public(),
        IDENTITY_PATH.into(),
        None
    )
    .await?
    .is_none());
    assert!(HomeserverReader::get(
        world.files().as_ref(),
        id.public(),
        SIGNER_BACKUP_PATH.into(),
        None,
    )
    .await?
    .is_none());

    // A subsequent valid request enrolls cleanly as a fresh identity (no FirstAccountPresent).
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![51; 16];
    let info = enrollment
        .begin_enrollment(reference.clone(), super::paying())
        .await?;
    let auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [5; 32],
        caps: info.capabilities,
        secret: [6; 32],
    };
    let request = enrollment
        .prepare_enrollment(
            reference.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
            super::paying(),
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
    let info = enrollment
        .begin_enrollment(reference.clone(), super::paying())
        .await?;
    let auth = AuthRequest {
        client_id: "bitkit.example".into(),
        client_key: [8; 32],
        caps: info.capabilities,
        secret: [9; 32],
    };
    let request = enrollment
        .prepare_enrollment(
            reference.clone(),
            auth.client_id.clone(),
            auth.client_key.into(),
            auth.caps.clone(),
            auth.secret.into(),
            super::paying(),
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
    let info_a = enroll_a
        .begin_enrollment(ref_a.clone(), super::paying())
        .await?;
    let auth_a = AuthRequest {
        client_id: "bitkit-a.example".into(),
        client_key: [11; 32],
        caps: info_a.capabilities,
        secret: [12; 32],
    };
    let req_a = enroll_a
        .prepare_enrollment(
            ref_a.clone(),
            auth_a.client_id.clone(),
            auth_a.client_key.into(),
            auth_a.caps.clone(),
            auth_a.secret.into(),
            super::paying(),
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
    let info_b = enroll_b
        .begin_enrollment(ref_b.clone(), super::paying())
        .await?;
    let auth_b = AuthRequest {
        client_id: "bitkit-b.example".into(),
        client_key: [21; 32],
        caps: info_b.capabilities,
        secret: [22; 32],
    };
    let req_b = enroll_b
        .prepare_enrollment(
            ref_b.clone(),
            auth_b.client_id.clone(),
            auth_b.client_key.into(),
            auth_b.caps.clone(),
            auth_b.secret.into(),
            super::paying(),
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
        host_b
            .restore_own_signer(vec![1; 31], approved_a.signer_id.clone())
            .await,
        Err(WalletError::InvalidInput { field }) if field == "identity secret"
    ));
    for length in [0, 15, 17] {
        assert!(matches!(
            host_b
                .restore_own_signer(secret.into(), vec![1; length])
                .await,
            Err(WalletError::InvalidInput { field }) if field == "signer id"
        ));
    }

    // Restoring the signer recovers cleanly over `FirstAccountPresent`.
    let signer_b = host_b
        .restore_own_signer(secret.into(), approved_a.signer_id.clone())
        .await?
        .signer_id;
    assert_ne!(signer_b, approved_a.signer_id);

    // Whichever origin the host names, the identity's own one counts, and Device B's wallet is
    // installed there.
    let approved_b = host_b
        .approve_own_enrollment(
            secret.into(),
            other_origin.into(),
            req_b.signed_request,
            auth_b.client_id.clone(),
            auth_b.client_key.into(),
            auth_b.caps.clone(),
            auth_b.secret.into(),
        )
        .await?;
    assert_eq!(approved_b.signer_id, signer_b);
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
    host_c.restore_own_signer(secret.into(), signer_b).await?;
    let enroll_c = WalletEnrollment::new(Arc::new(DeviceStore::open(dir_c.path())));
    let ref_c = vec![73; 16];
    let info_c = enroll_c
        .begin_enrollment(ref_c.clone(), super::paying())
        .await?;
    let auth_c = AuthRequest {
        client_id: "bitkit-c.example".into(),
        client_key: [31; 32],
        caps: info_c.capabilities,
        secret: [32; 32],
    };
    let req_c = enroll_c
        .prepare_enrollment(
            ref_c.clone(),
            auth_c.client_id.clone(),
            auth_c.client_key.into(),
            auth_c.caps.clone(),
            auth_c.secret.into(),
            super::paying(),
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
    Ok(())
}

/// One installation of a wallet that holds the identity key, on a device store of its own.
struct Installation<'a> {
    world: &'a World,
    id: &'a TestIdentity,
    root: tempfile::TempDir,
    host: Arc<WalletHost>,
    enrollment: Arc<WalletEnrollment>,
}

/// An enrollment request an installation prepared, with the auth request it binds.
struct Asked {
    reference: Vec<u8>,
    auth: AuthRequest,
    signed: Vec<u8>,
}

/// The Dispatch of the identities [`Installation`]s hold.
const ORIGIN: &str = "https://installations.payments.test";

impl<'a> Installation<'a> {
    fn new(world: &'a World, id: &'a TestIdentity) -> TestResult<Self> {
        Ok(Self::on(world, id, tempfile::tempdir()?))
    }

    fn on(world: &'a World, id: &'a TestIdentity, root: tempfile::TempDir) -> Self {
        let account = Arc::new(Account::open(root.path(), world.clock().clone()));
        Self {
            host: host(world, root.path(), account),
            enrollment: WalletEnrollment::new(Arc::new(DeviceStore::open(root.path()))),
            world,
            id,
            root,
        }
    }

    /// The installation as a device backup taken now puts it back.
    fn device_backup(&self) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let copy = root.path().join("wallet.sqlite");
        connect(&self.root.path().join("wallet.sqlite"))
            .execute("VACUUM INTO ?1", [copy.to_str().ok_or("path")?])?;
        Ok(Self::on(self.world, self.id, root))
    }

    async fn ask(&self, number: u8) -> TestResult<Asked> {
        let reference = vec![number; 16];
        let scopes = WalletScopes {
            pay: true,
            manage_contacts: true,
            ..Default::default()
        };
        let info = self
            .enrollment
            .begin_enrollment(reference.clone(), scopes.clone())
            .await?;
        let auth = AuthRequest {
            client_id: "wallet.example".into(),
            client_key: [number; 32],
            caps: info.capabilities,
            secret: [number; 32],
        };
        let request = self
            .enrollment
            .prepare_enrollment(
                reference.clone(),
                auth.client_id.clone(),
                auth.client_key.into(),
                auth.caps.clone(),
                auth.secret.into(),
                scopes,
            )
            .await?;
        Ok(Asked {
            reference,
            auth,
            signed: request.signed_request,
        })
    }

    async fn approve(&self, asked: &Asked) -> Result<SelfEnrollmentApproval, WalletError> {
        self.host
            .approve_own_enrollment(
                self.id.key().secret_bytes().into(),
                ORIGIN.into(),
                asked.signed.clone(),
                asked.auth.client_id.clone(),
                asked.auth.client_key.into(),
                asked.auth.caps.clone(),
                asked.auth.secret.into(),
            )
            .await
    }

    /// Approve a new app that never joins, and return its App ID.
    async fn approve_unjoined(&self, number: u8) -> TestResult<[u8; 16]> {
        let before = at_dispatch(self.world, self.id).await?;
        self.approve(&self.ask(number).await?).await?;
        let after = at_dispatch(self.world, self.id).await?;
        let new = after
            .body()
            .apps
            .iter()
            .find(|app| before.listed_cert(&app.app_id).is_none());
        Ok(new.ok_or("the approval listed no new app")?.app_id)
    }

    /// Approve `asked` and install the wallet it asked for.
    async fn join(&self, asked: Asked) -> TestResult<Arc<NativeWallet>> {
        let approved = self.approve(&asked).await?;
        self.enrollment
            .accept_approval(asked.reference.clone(), approved.identity, approved.claim)
            .await?;
        Ok(self.host.complete_enrollment(asked.reference).await?)
    }

    /// The restore's whole answer.
    async fn restored(&self, signer_id: &[u8]) -> Result<LocalSigner, WalletError> {
        self.host
            .restore_own_signer(self.id.key().secret_bytes().into(), signer_id.to_vec())
            .await
    }

    async fn restore(&self, signer_id: &[u8]) -> Result<Vec<u8>, WalletError> {
        Ok(self.restored(signer_id).await?.signer_id)
    }

    async fn take_over(&self) -> Result<Vec<u8>, WalletError> {
        let restored = self
            .host
            .take_over_signing(self.id.key().secret_bytes().into())
            .await?;
        Ok(restored.signer_id)
    }

    /// What the wallet calls at each start.
    async fn at_start(&self) -> Result<ResumedAppApprovals, WalletError> {
        let secret = self.id.key().secret_bytes().into();
        self.host.resume_app_approvals(secret, Grants::new()).await
    }

    /// Make the records this device's signer holds unreadable.
    fn damage(&self) -> TestResult {
        let changed = connect(&self.root.path().join("wallet.sqlite"))
            .execute("UPDATE wallet SET v = x'00' WHERE ns LIKE 'signer/%'", [])?;
        assert!(changed > 0);
        Ok(())
    }

    /// Set a member every version of the signer's stored state holds.
    fn set_state(&self, member: &str, value: &str) -> TestResult {
        let changed = connect(&self.root.path().join("wallet.sqlite")).execute(
            "UPDATE wallet SET v = CAST(json_set(CAST(v AS TEXT), ?1, json(?2)) AS BLOB)
             WHERE ns LIKE 'signer/%' AND k = CAST('state' AS BLOB)",
            [member, value],
        )?;
        assert_eq!(changed, 1);
        Ok(())
    }

    /// Every record this device's signer holds, by its key.
    fn signer_records(&self) -> TestResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let db = connect(&self.root.path().join("wallet.sqlite"));
        let mut rows =
            db.prepare("SELECT k, v FROM wallet WHERE ns LIKE 'signer/%' ORDER BY ns, k")?;
        let records = rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(records.collect::<Result<_, _>>()?)
    }

    /// Damage this device's signer records, and stop the restore at its delivery.
    async fn stop_a_restore(&self, saved: &[u8]) -> TestResult {
        self.damage()?;
        self.world.unreachable("PUT", "/identity");
        let stopped = self.restore(saved).await;
        assert!(
            stopped.is_err() && self.world.faults_left() == 0,
            "{stopped:?}"
        );
        Ok(())
    }

    /// Run `work` with this installation's signer, opened on its records.
    async fn with_signer<T>(
        &self,
        work: impl AsyncFnOnce(&mut Signer) -> TestResult<T>,
    ) -> TestResult<T> {
        let store = SignerStore::new(Arc::new(DeviceStore::open(self.root.path())));
        let mut env = self.world.signer_env(self.id, store.clone())?;
        env.protocols = Protocols::new(vec![Arc::new(paykit_lib::signer::PaykitProtocol)])?;
        let mut signer = Signer::open(env, self.world.keyring(self.id)?).await?;
        let done = work(&mut signer).await;
        signer.close().await?;
        store.finish_leases().await?;
        done
    }
}

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;

/// Two wallets are away while the signer beside the first one renews both twice, and their
/// certificates run out. The signer renews neither again by itself (Dispatch spec 3.1), but the
/// first wallet is back with the call it makes at its start, and goes on. The other one is still
/// away.
async fn renews_its_own_certificate_once_back(world: &World) -> TestResult {
    let id = world.identity("away")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let (own, other) = (
        Installation::new(world, &id)?,
        Installation::new(world, &id)?,
    );
    let wallet = own.join(own.ask(1).await?).await?;
    let asked = other.ask(2).await?;
    let approved = own.approve(&asked).await?;
    let reference = asked.reference;
    other
        .enrollment
        .accept_approval(reference.clone(), approved.identity, approved.claim)
        .await?;
    let away = other.host.complete_enrollment(reference).await?;
    for joined in [&wallet, &away] {
        while joined.receive().await?.more {}
    }

    // A certificate lasts a year, and is renewed once less than half of it is left.
    for days in [190, 190, 380] {
        world.advance_ms(days * DAY_MS);
        let failed = own.at_start().await?.periodic_work_error;
        assert!(failed.is_none(), "{failed:?}");
    }
    // Another start before the wallet took the renewal makes no other one.
    let renewed = at_dispatch(world, &id).await?;
    own.at_start().await?;
    assert_eq!(at_dispatch(world, &id).await?.hash(), renewed.hash());
    while wallet.receive().await?.more {}
    let lapsed = away.receive().await.err();
    assert!(
        matches!(&lapsed, Some(WalletError::Recovery { failure })
            if failure.code() == "dispatch_cert_expired"),
        "{lapsed:?}"
    );
    // Once it did, the next start closes the renewal (Dispatch spec 3.2), and the one after that
    // changes nothing.
    own.at_start().await?;
    let closed = at_dispatch(world, &id).await?;
    assert_eq!(closed.version(), renewed.version() + 1);
    assert_eq!(closed.body().apps, renewed.body().apps);
    own.at_start().await?;
    assert_eq!(at_dispatch(world, &id).await?.hash(), closed.hash());
    Ok(())
}

#[test]
fn test_resume_app_approvals_renews_the_wallet_that_is_back() {
    run(Backend::Scripted, renews_its_own_certificate_once_back);
    run(Backend::Service, renews_its_own_certificate_once_back);
}

/// The version of `identity.json` the Dispatch holds, as any reader gets it.
async fn at_dispatch(world: &World, id: &TestIdentity) -> TestResult<IdentityDoc> {
    held_at(world, ORIGIN, id).await
}

/// The version of `identity.json` the Dispatch at `origin` holds.
async fn held_at(world: &World, origin: &str, id: &TestIdentity) -> TestResult<IdentityDoc> {
    let path = format!("/v1/{}/identity", zbase32_encode(&id.public()));
    let answer = world.request("GET", origin, &path).await?;
    let body: serde_json::Value = serde_json::from_slice(&answer.body)?;
    let signed: SignedDoc = serde_json::from_value(body["identity"].clone())?;
    Ok(IdentityDoc::verify(&signed, &id.public())?)
}

/// `identity.json` and the signer backup on the Homeserver.
async fn published(world: &World, id: &TestIdentity) -> TestResult<[Option<Vec<u8>>; 2]> {
    let read = |path: &str| {
        HomeserverReader::get(world.files().as_ref(), id.public(), path.to_owned(), None)
    };
    Ok([read(IDENTITY_PATH).await?, read(SIGNER_BACKUP_PATH).await?])
}

/// Put `file` at `path` on the identity's Homeserver.
async fn publish(world: &World, id: &TestIdentity, path: &str, file: &[u8]) -> TestResult {
    let files = world.files();
    HomeserverWriter::put(files.as_ref(), id.public(), path.to_owned(), file.to_vec()).await?;
    Ok(())
}

/// `backup` as a later version of the signer writes it (Dispatch wire 3.13).
fn later_backup(id: &TestIdentity, backup: &[u8]) -> TestResult<Vec<u8>> {
    let key = id.key();
    let records = serde_json::from_slice::<SignerBackup>(backup)?.open(key)?;
    let mut records: serde_json::Value = serde_json::from_slice(&records.to_backup_json()?)?;
    records["v"] = 2.into();
    let recipient = Recipient::new(key.backup_public());
    let sealed = seal_framed(&id.public(), &recipient, &serde_json::to_vec(&records)?)?;
    let sig = key.sign(
        labels::sig::SIGNER_BACKUP,
        &[&id.public(), &1u32.to_be_bytes(), &sealed],
    );
    let later = SignerBackup::from_parts(vec![sealed], sig);
    Ok(serde_json::to_vec(&later)?)
}

/// An installation another one took over from answers `NotSigner`, an automatic restore
/// included: it signs, delivers and publishes nothing, and its app goes on working. The
/// user's take-over brings the role back in place, also when an automatic call finishes it,
/// and on an installation that doesn't know yet that it lost the role (Dispatch spec 4.3,
/// 12.8).
async fn self_enrollment_superseded_installation(world: &World) -> TestResult {
    let id = world.identity("superseded")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    let wallet = first.join(first.ask(1).await?).await?;
    let app_id = wallet.app_id().await?;
    wallet.shutdown().await?;
    let saved = at_dispatch(world, &id).await?.body().signer;
    let second = Installation::new(world, &id)?;
    let taken = second.take_over().await?;
    second.join(second.ask(2).await?).await?.shutdown().await?;

    let held = at_dispatch(world, &id).await?;
    assert_eq!(held.body().signer.to_vec(), taken);
    let files = published(world, &id).await?;
    let asked = first.ask(3).await?;
    let request: SignedDoc = serde_json::from_slice(&asked.signed)?;
    let request = AppRequest::verify(&request)?.hash();
    let refused = first.device_backup()?.restore(&saved).await;
    assert!(
        matches!(refused, Err(WalletError::NotSigner)),
        "{refused:?}"
    );
    // The first call reads that another installation signs, the next one knows it.
    for _ in 0..2 {
        let refused = first.approve(&asked).await;
        assert!(
            matches!(refused, Err(WalletError::NotSigner)),
            "{refused:?}"
        );
        let refused = first.restore(&saved).await;
        assert!(
            matches!(refused, Err(WalletError::NotSigner)),
            "{refused:?}"
        );
        first
            .with_signer(async |signer| {
                assert!(matches!(signer.status(), SignerStatus::ManagedBy { .. }));
                assert!(!signer.holds_claim(&request)?);
                Ok(())
            })
            .await?;
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
        assert!(published(world, &id).await? == files);
    }
    let wallet = first.host.load(app_id).await?;
    wallet.receive_and_look_up().await?;
    let peer = world.identity("friend")?.public();
    wallet.keep_peer(peer.into()).await?;
    assert!(wallet.admits(peer.into()).await?);
    wallet.shutdown().await?;

    let unaware = second.device_backup()?;
    world.unreachable("PUT", "/identity");
    let stopped = first.take_over().await;
    assert!(stopped.is_err() && world.faults_left() == 0, "{stopped:?}");
    assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
    let back = first.restore(&saved).await?;
    assert!(back != saved && back != taken);
    first.join(asked).await?.shutdown().await?;
    let refused = second.approve(&second.ask(4).await?).await;
    assert!(
        matches!(refused, Err(WalletError::NotSigner)),
        "{refused:?}"
    );
    assert_eq!(at_dispatch(world, &id).await?.body().signer.to_vec(), back);
    let last = unaware.take_over().await?;
    assert!(last != taken && last != back);
    let named = at_dispatch(world, &id).await?.body().signer;
    assert_eq!(named.to_vec(), last);
    Ok(())
}

/// A wallet restored on an empty store with the signer ID it had leaves the role with the
/// installation that took over meanwhile, also while the Homeserver still shows the older
/// `identity.json`. The user's take-over then works without that installation: a new app
/// enrolls while the other's is still listed, and the signer can remove that one (Dispatch
/// spec 4.3, 12.2, 12.8).
async fn self_enrollment_empty_store_after_a_take_over(world: &World) -> TestResult {
    let id = world.identity("reclaimed")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    first.join(first.ask(1).await?).await?.shutdown().await?;
    let saved = at_dispatch(world, &id).await?.body().signer;
    let [older, _] = published(world, &id).await?;
    let older = older.ok_or("no identity.json")?;
    drop(first);
    let other = Installation::new(world, &id)?;
    other.take_over().await?;
    let wallet = other.join(other.ask(2).await?).await?;
    let other_app: [u8; 16] = wallet.app_id().await?.try_into().unwrap();
    wallet.shutdown().await?;

    let fresh = Installation::new(world, &id)?;
    let asked = fresh.ask(3).await?;
    let held = at_dispatch(world, &id).await?;
    for older_copy in [false, true] {
        if older_copy {
            publish(world, &id, IDENTITY_PATH, &older).await?;
        }
        let files = published(world, &id).await?;
        // The empty store the first time, then the one the refused approval left its first
        // step on.
        let refused = fresh.restore(&saved).await;
        assert!(
            matches!(refused, Err(WalletError::NotSigner)),
            "{refused:?}, older copy {older_copy}"
        );
        let refused = fresh.approve(&asked).await;
        assert!(
            matches!(refused, Err(WalletError::SignerRestoreRequired)),
            "{refused:?}"
        );
        let empty = Installation::new(world, &id)?;
        let refused = empty.restore(&saved).await;
        assert!(
            matches!(refused, Err(WalletError::NotSigner)),
            "{refused:?}, older copy {older_copy}"
        );
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
        assert!(published(world, &id).await? == files);
    }
    // The installation that took over signs, delivers and approves as before.
    other.join(other.ask(4).await?).await?.shutdown().await?;
    drop(other);

    fresh.take_over().await?;
    let wallet = fresh.join(asked).await?;
    wallet.receive_and_look_up().await?;
    let peer = world.identity("friend")?.public();
    wallet.keep_peer(peer.into()).await?;
    assert!(wallet.admits(peer.into()).await?);
    let listed = at_dispatch(world, &id).await?;
    assert!(listed.listed_cert(&other_app).is_some());

    fresh
        .with_signer(async |signer| {
            signer
                .revoke(other_app, None, UserConfirmed::shown_and_confirmed())
                .await?;
            Ok(())
        })
        .await?;
    let left = at_dispatch(world, &id).await?;
    assert!(left.listed_cert(&other_app).is_none());
    assert!(left
        .body()
        .removed
        .iter()
        .any(|app| app.app_id == other_app));
    wallet.receive_and_look_up().await?;
    assert!(wallet.admits(peer.into()).await?);
    wallet.shutdown().await?;
    Ok(())
}

/// A restore that stopped at its delivery is finished by another `restore_own_signer` with
/// the ID saved before, and by `approve_own_enrollment` alone, with the one version naming
/// the new installation. The previous installation signs until the Dispatch takes that
/// version. From then on both IDs restore in place (Dispatch spec 12.8).
async fn self_enrollment_stopped_restore(world: &World) -> TestResult {
    let ids = [
        (world.identity("unsent-restored")?, false, false),
        (world.identity("unsent-approved")?, false, true),
        (world.identity("unanswered-restored")?, true, false),
        (world.identity("unanswered-approved")?, true, true),
    ];
    let all: Vec<_> = ids.iter().map(|(id, ..)| id).collect();
    world.add_dispatch(ORIGIN, &all).await?;
    for (id, taken, by_approval) in &ids {
        let first = Installation::new(world, id)?;
        first.join(first.ask(1).await?).await?.shutdown().await?;
        let before = at_dispatch(world, id).await?;
        let saved = before.body().signer;
        let files = published(world, id).await?;

        let second = Installation::new(world, id)?;
        let asked = second.ask(2).await?;
        if *taken {
            world.lose_answer("PUT", "/identity");
        } else {
            world.unreachable("PUT", "/identity");
        }
        let stopped = second.restore(&saved).await;
        assert!(
            stopped.is_err() && world.faults_left() == 0,
            "{stopped:?}, taken {taken}"
        );
        // The signer holds its new ID already, which the finished restore keeps.
        let new_id = second
            .with_signer(async |signer| Ok(signer.install_id()))
            .await?;
        assert_ne!(new_id, saved);
        let held = at_dispatch(world, id).await?;
        assert_eq!(held.version(), before.version() + u64::from(*taken));
        assert_eq!(held.body().signer != saved, *taken);
        assert!(published(world, id).await? == files);

        if !by_approval {
            let restored = second.restore(&saved).await?;
            let named = at_dispatch(world, id).await?;
            assert_eq!(named.version(), before.version() + 1);
            assert_eq!(named.body().signer.to_vec(), restored);
        }
        let approved = second.approve(&asked).await?;
        // The restore's version, then the one listing the approved app.
        let after = at_dispatch(world, id).await?;
        assert_eq!(after.version(), before.version() + 2);
        assert_eq!(after.body().signer.to_vec(), approved.signer_id);
        assert_eq!(after.body().signer, new_id);
        if *taken {
            assert_eq!(after.body().signer, held.body().signer);
        }
        for signer_id in [saved.to_vec(), approved.signer_id.clone()] {
            assert_eq!(second.restore(&signer_id).await?, approved.signer_id);
        }
    }
    Ok(())
}

/// A restore that stopped before its delivery, with another installation taking over
/// meanwhile, answers `NotSigner`, from another restore and from an approval, and leaves the
/// role there. The user's take-over works in one call, also with the restore still pending
/// (Dispatch spec 4.3, 12.8).
async fn self_enrollment_restore_loses_the_role(world: &World) -> TestResult {
    let ids = [
        world.identity("outrun-restored")?,
        world.identity("outrun-approved")?,
        world.identity("outrun-taken")?,
    ];
    world
        .add_dispatch(ORIGIN, &ids.iter().collect::<Vec<_>>())
        .await?;
    for (case, id) in ids.iter().enumerate() {
        let first = Installation::new(world, id)?;
        first.join(first.ask(1).await?).await?.shutdown().await?;
        let saved = at_dispatch(world, id).await?.body().signer;
        let second = Installation::new(world, id)?;
        let asked = second.ask(2).await?;
        world.unreachable("PUT", "/identity");
        assert!(second.restore(&saved).await.is_err() && world.faults_left() == 0);
        let other = Installation::new(world, id)?;
        other.take_over().await?;

        let held = at_dispatch(world, id).await?;
        if case < 2 {
            let restore = async || second.restore(&saved).await.map(drop);
            let approve = async || second.approve(&asked).await.map(drop);
            let answers = if case == 0 {
                [restore().await, approve().await, restore().await]
            } else {
                [approve().await, restore().await, approve().await]
            };
            for refused in answers {
                assert!(
                    matches!(refused, Err(WalletError::NotSigner)),
                    "{refused:?}, case {case}"
                );
            }
            assert_eq!(at_dispatch(world, id).await?.hash(), held.hash());
        }
        let taken = second.take_over().await?;
        assert_eq!(at_dispatch(world, id).await?.body().signer.to_vec(), taken);
        second.join(asked).await?.shutdown().await?;
    }
    Ok(())
}

/// A restore whose version the Dispatch took, with the backup and `identity.json` refused by
/// the Homeserver, is finished by the same call again, with no other version: the wallet's
/// restore on an empty store, and the user's take-over in place (Dispatch spec 4.3, 12.8).
async fn self_enrollment_restore_without_its_backup(world: &World) -> TestResult {
    let ids = [
        (world.identity("unwritten-restored")?, false),
        (world.identity("unwritten-taken")?, true),
    ];
    let all: Vec<_> = ids.iter().map(|(id, _)| id).collect();
    world.add_dispatch(ORIGIN, &all).await?;
    for (id, by_user) in &ids {
        let first = Installation::new(world, id)?;
        first.join(first.ask(1).await?).await?.shutdown().await?;
        let saved = at_dispatch(world, id).await?.body().signer;
        let second = Installation::new(world, id)?;
        let returning = if *by_user {
            second.take_over().await?;
            &first
        } else {
            &second
        };
        let restore = async || {
            if *by_user {
                returning.take_over().await
            } else {
                returning.restore(&saved).await
            }
        };
        let before = at_dispatch(world, id).await?;
        let files = published(world, id).await?;
        world.files().fail_writes(2, false);
        let stopped = restore().await;
        assert!(
            matches!(&stopped, Err(WalletError::RetryLater { failure })
                if failure.code() == "homeserver"),
            "{stopped:?}, by the user {by_user}"
        );
        let held = at_dispatch(world, id).await?;
        assert_eq!(held.version(), before.version() + 1);
        assert_ne!(held.body().signer, before.body().signer);
        assert!(published(world, id).await? == files);

        assert_eq!(restore().await?, held.body().signer);
        assert_eq!(at_dispatch(world, id).await?.hash(), held.hash());
        let written = published(world, id).await?;
        assert!(written[0] != files[0] && written[1] != files[1]);
        let asked = returning.ask(3).await?;
        returning.join(asked).await?.shutdown().await?;
    }
    Ok(())
}

/// Two copies of one installation don't take signing from each other in turns. The copy put
/// back behind, here with a delivery still pending that the Dispatch refuses, is restored by one
/// call, which gives it a new signer ID. From then on the installation it was copied from, and
/// another copy that is behind, answer `NotSigner` and change nothing, until the user takes over
/// there, which ends the first one's role the same way. Each finds its present ID at its next
/// start (Dispatch spec 12.8).
async fn self_enrollment_copies_take_no_turns(world: &World) -> TestResult {
    let id = world.identity("put-back-pending")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    first.join(first.ask(1).await?).await?.shutdown().await?;
    let unaware = first.device_backup()?;
    let asked = first.ask(2).await?;
    world.unreachable("PUT", "/identity");
    assert!(first.approve(&asked).await.is_err() && world.faults_left() == 0);
    let pending = first.device_backup()?;
    first.join(asked).await?.shutdown().await?;
    first.join(first.ask(3).await?).await?.shutdown().await?;
    let mut saved = at_dispatch(world, &id).await?.body().signer.to_vec();

    for (signing, others) in [
        (&pending, [&first, &unaware]),
        (&unaware, [&pending, &first]),
    ] {
        let before = at_dispatch(world, &id).await?;
        let by_user = std::ptr::eq(signing, &unaware);
        let restored = if by_user {
            signing.take_over().await?
        } else {
            signing.restore(&saved).await?
        };
        let named = at_dispatch(world, &id).await?;
        assert_eq!(named.version(), before.version() + 1);
        assert_eq!(named.body().signer.to_vec(), restored);
        assert_ne!(restored, saved);
        let files = published(world, &id).await?;
        for other in others {
            for _ in 0..2 {
                let answers = [
                    other.restore(&saved).await.map(drop),
                    other.at_start().await.map(drop),
                ];
                for refused in answers {
                    assert!(
                        matches!(refused, Err(WalletError::NotSigner)),
                        "{refused:?}, by the user {by_user}"
                    );
                }
            }
        }
        assert_eq!(at_dispatch(world, &id).await?.hash(), named.hash());
        assert!(published(world, &id).await? == files);
        assert_eq!(signing.at_start().await?.signer_id, restored);
        saved = restored;
    }
    Ok(())
}

/// Records of a first set-up that no longer read, with nothing at the service or on the
/// Homeserver yet, never keep the holder of the identity key out: the wallet's own enrollment
/// sets the identity up anew (Dispatch spec 12.8).
async fn self_enrollment_damaged_first_setup(world: &World) -> TestResult {
    let id = world.identity("damaged-first")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    let asked = first.ask(1).await?;
    world.unreachable("POST", "/enroll");
    assert!(first.approve(&asked).await.is_err() && world.faults_left() == 0);
    first.damage()?;
    let approved = first.approve(&asked).await?;
    let named = at_dispatch(world, &id).await?.body().signer;
    assert_eq!(named.to_vec(), approved.signer_id);
    first.join(asked).await?.shutdown().await?;
    Ok(())
}

/// What a later call can pass is never final: a first enrollment the service hasn't answered,
/// which only an approval goes on with, and an answer no key signs in the service's place, to
/// either read of the account. A first version that wasn't delivered is this installation's
/// own, so the restore delivers it (Dispatch spec 12.8).
async fn self_enrollment_restore_retries(world: &World) -> TestResult {
    let id = world.identity("retried")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let assert_retry = |answer: Result<Vec<u8>, WalletError>, case: &[&str]| {
        assert!(
            matches!(&answer, Err(WalletError::RetryLater { failure })
                if failure.code() == "dispatch_unavailable"),
            "{answer:?}, {case:?}"
        );
    };
    let first = Installation::new(world, &id)?;
    let asked = first.ask(1).await?;
    world.unreachable("POST", "/enroll");
    assert!(first.approve(&asked).await.is_err() && world.faults_left() == 0);
    assert_retry(first.restore(&[1; 16]).await, &["restore"]);
    assert_retry(first.take_over().await, &["take-over"]);
    world.unreachable("PUT", "/identity");
    assert!(first.approve(&asked).await.is_err() && world.faults_left() == 0);
    let own = first.restore(&[1; 16]).await?;
    let saved = at_dispatch(world, &id).await?.body().signer;
    assert_eq!(own, saved);
    first.join(asked).await?.shutdown().await?;

    let fresh = Installation::new(world, &id)?;
    let refuse = async |paths: &[&str]| {
        for path in paths {
            world.refuse("GET", path, 503, "unavailable");
        }
        assert_retry(fresh.restore(&saved).await, paths);
        assert_eq!(world.faults_left(), 0);
    };
    // With the signer's backup, then with the key alone.
    refuse(&["/apps"]).await;
    let backup = SIGNER_BACKUP_PATH.to_owned();
    HomeserverWriter::delete(world.files().as_ref(), id.public(), backup).await?;
    for path in ["/account", "/apps"] {
        refuse(&[path]).await;
    }
    fresh.restore(&saved).await?;
    Ok(())
}

/// An installation without signer records, and one put back behind a version it signed
/// itself, answer `SignerRestoreRequired`, which the restore with the saved signer ID settles,
/// under a new one each time. Without signer records, any other ID answers `NotSigner` and
/// changes nothing (Dispatch spec 12.8).
async fn self_enrollment_missing_or_old_records(world: &World) -> TestResult {
    let id = world.identity("put-back")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    first.join(first.ask(1).await?).await?.shutdown().await?;
    let put_back = first.device_backup()?;
    first.join(first.ask(2).await?).await?.shutdown().await?;
    let held = at_dispatch(world, &id).await?;
    let files = published(world, &id).await?;
    let mut saved = held.body().signer.to_vec();
    let refused = Installation::new(world, &id)?.restore(&[1; 16]).await;
    assert!(
        matches!(refused, Err(WalletError::NotSigner)),
        "{refused:?}"
    );
    assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
    assert!(published(world, &id).await? == files);

    for installation in [put_back, Installation::new(world, &id)?] {
        let asked = installation.ask(3).await?;
        for _ in 0..2 {
            let refused = installation.approve(&asked).await;
            assert!(
                matches!(refused, Err(WalletError::SignerRestoreRequired)),
                "{refused:?}"
            );
        }
        let restored = installation.restore(&saved).await?;
        assert_ne!(restored, saved);
        saved = restored;
        installation.join(asked).await?.shutdown().await?;
    }
    Ok(())
}

/// A wallet whose signer backup is gone restores with the identity key alone. An app that
/// joined stays connected, since the service still shows its certificate. Where nothing holds
/// one any more, here an approved app's that never joined, the answer names the app, once: it
/// has to connect again (Dispatch spec 12.8).
async fn self_enrollment_restore_with_the_key_alone(world: &World) -> TestResult {
    let id = world.identity("no-backup")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    let wallet = first.join(first.ask(1).await?).await?;
    let joined: [u8; 16] = wallet.app_id().await?.try_into().unwrap();
    wallet.shutdown().await?;
    // An app that doesn't publish its record: beside the signer and its backup, only the
    // service holds its certificate.
    assert!(world
        .files()
        .file(id.public(), &app_record_path(&joined))
        .is_none());
    let unjoined = first.approve_unjoined(2).await?;
    let saved = at_dispatch(world, &id).await?.body().signer;
    let backup = SIGNER_BACKUP_PATH.to_owned();
    HomeserverWriter::delete(world.files().as_ref(), id.public(), backup).await?;

    let fresh = Installation::new(world, &id)?;
    let restored = fresh.restored(&saved).await?;
    assert_ne!(restored.signer_id, saved);
    assert_eq!(restored.cut_off, [unjoined]);
    assert!(!restored.records_replaced);
    let listed = at_dispatch(world, &id).await?;
    assert!(listed.listed_cert(&joined).is_some());
    assert!(listed.listed_cert(&unjoined).is_none());
    let again = fresh.restored(&saved).await?;
    assert_eq!(again.signer_id, restored.signer_id);
    assert!(again.cut_off.is_empty());
    fresh.join(fresh.ask(3).await?).await?.shutdown().await?;

    // The same where this device's own records are damaged too, and it can't note yet that the
    // answer said so: the answer still names the app, which no later one does.
    let unjoined = fresh.approve_unjoined(4).await?;
    fresh.damage()?;
    let backup = SIGNER_BACKUP_PATH.to_owned();
    HomeserverWriter::delete(world.files().as_ref(), id.public(), backup).await?;
    DeviceStore::keep_signer_alert(fresh.root.path(), "RecordsReplaced", true);
    let told = fresh.restored(&again.signer_id).await?;
    assert!(told.records_replaced);
    assert_eq!(told.cut_off, [unjoined]);
    DeviceStore::keep_signer_alert(fresh.root.path(), "RecordsReplaced", false);
    let later = fresh.restored(&told.signer_id).await?;
    assert!(later.records_replaced && later.cut_off.is_empty());
    assert!(at_dispatch(world, &id)
        .await?
        .listed_cert(&joined)
        .is_some());
    fresh.join(fresh.ask(5).await?).await?.shutdown().await?;
    Ok(())
}

/// Signer records that no longer read ask for the restore, which the wallet makes by itself
/// with the ID it saved. While the service can't be read, another installation signs or the ID
/// is another one, nothing changes. The restore replaces the records, says so once, and the
/// wallet's app goes on (Dispatch spec 12.8).
async fn self_enrollment_damaged_records(world: &World) -> TestResult {
    let id = world.identity("damaged")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    let wallet = first.join(first.ask(1).await?).await?;
    let app_id = wallet.app_id().await?;
    wallet.shutdown().await?;
    let saved = at_dispatch(world, &id).await?.body().signer;
    first.damage()?;
    let held = at_dispatch(world, &id).await?;
    let files = published(world, &id).await?;
    let asked = first.ask(2).await?;
    let secret = || id.key().secret_bytes().into();
    let answers = [
        first.approve(&asked).await.map(drop),
        first.host.apps(secret()).await.map(drop),
    ];
    for refused in answers {
        assert!(
            matches!(refused, Err(WalletError::SignerRestoreRequired)),
            "{refused:?}"
        );
    }
    let refused = first.restore(&[1; 16]).await;
    assert!(
        matches!(refused, Err(WalletError::NotSigner)),
        "{refused:?}"
    );
    world.refuse("GET", "/apps", 503, "unavailable");
    let refused = first.restore(&saved).await;
    assert!(
        matches!(&refused, Err(WalletError::RetryLater { .. })) && world.faults_left() == 0,
        "{refused:?}"
    );
    assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
    assert!(published(world, &id).await? == files);

    // The device can't note yet that this answer says so: the same call says it again, also
    // once the call at a start went on with the signer.
    DeviceStore::keep_signer_alert(first.root.path(), "RecordsReplaced", true);
    let restored = first.restored(&saved).await?;
    assert!(restored.records_replaced && restored.cut_off.is_empty());
    assert_ne!(restored.signer_id, saved);
    DeviceStore::keep_signer_alert(first.root.path(), "RecordsReplaced", false);
    first.at_start().await?;
    for replaced in [true, false] {
        let again = first.restored(&saved).await?;
        assert_eq!(again.signer_id, restored.signer_id);
        assert_eq!(again.records_replaced, replaced);
    }
    let wallet = first.host.load(app_id).await?;
    wallet.receive_and_look_up().await?;
    wallet.shutdown().await?;
    first.join(asked).await?.shutdown().await?;

    // An approval finishes a restore that stopped, and no later restore says what that one did.
    first.stop_a_restore(&restored.signer_id).await?;
    first.join(first.ask(3).await?).await?.shutdown().await?;
    let later = first.restored(&restored.signer_id).await?;
    assert!(!later.records_replaced);

    // An approval that fails after it finished the restore leaves that to the restore made again.
    let asked = first.ask(4).await?;
    first.stop_a_restore(&later.signer_id).await?;
    world.unreachable_after("PUT", "/identity", 1);
    let failed = first.approve(&asked).await.map(drop);
    assert!(failed.is_err() && world.faults_left() == 0, "{failed:?}");
    let told = first.restored(&later.signer_id).await?;
    assert!(told.records_replaced);
    let later = first.restored(&told.signer_id).await?;
    assert!(!later.records_replaced);
    first.join(asked).await?.shutdown().await?;

    let other = Installation::new(world, &id)?;
    let taken = other.take_over().await?;
    first.damage()?;
    let refused = first.restore(&later.signer_id).await;
    assert!(
        matches!(refused, Err(WalletError::NotSigner)),
        "{refused:?}"
    );
    let named = at_dispatch(world, &id).await?.body().signer;
    assert_eq!(named.to_vec(), taken);
    Ok(())
}

/// Records of another identity on this device ask for the restore, which replaces them
/// (Dispatch spec 12.8).
async fn self_enrollment_records_of_another(world: &World) -> TestResult {
    let id = world.identity("other-records")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    first.join(first.ask(1).await?).await?.shutdown().await?;
    let saved = at_dispatch(world, &id).await?.body().signer;
    let other = serde_json::to_string(&world.identity("friend")?.public())?;
    first.set_state("$.identity", &other)?;
    let asked = first.ask(2).await?;
    let refused = first.approve(&asked).await;
    assert!(
        matches!(refused, Err(WalletError::SignerRestoreRequired)),
        "{refused:?}"
    );
    let restored = first.restored(&saved).await?;
    assert!(restored.records_replaced && restored.cut_off.is_empty());
    assert_ne!(restored.signer_id, saved);
    first.join(asked).await?.shutdown().await?;
    Ok(())
}

/// With no signed copy left to go on from, neither the enrollment nor the restore writes over
/// another identity's records on this device, whether or not the first set-up had finished. The
/// wallet goes on with the same calls on another, empty store (Dispatch spec 12.8).
async fn self_enrollment_records_of_another_with_no_copy(world: &World) -> TestResult {
    let ids = [
        (world.identity("other-records-alone")?, true),
        (world.identity("other-first-records")?, false),
    ];
    let all: Vec<_> = ids.iter().map(|(id, _)| id).collect();
    world.add_dispatch(ORIGIN, &all).await?;
    let other = serde_json::to_string(&world.identity("friend")?.public())?;
    for (id, finished) in &ids {
        let first = Installation::new(world, id)?;
        let asked = first.ask(1).await?;
        let mut saved = [1; 16];
        if *finished {
            first.join(asked).await?.shutdown().await?;
            saved = at_dispatch(world, id).await?.body().signer;
            for path in [IDENTITY_PATH, SIGNER_BACKUP_PATH] {
                let files = world.files();
                HomeserverWriter::delete(files.as_ref(), id.public(), path.to_owned()).await?;
            }
        } else {
            world.unreachable("POST", "/enroll");
            let failed = first.approve(&asked).await.map(drop);
            assert!(failed.is_err() && world.faults_left() == 0, "{failed:?}");
        }
        first.set_state("$.identity", &other)?;
        let records = first.signer_records()?;
        let asked = first.ask(2).await?;
        for _ in 0..2 {
            let refused = first.approve(&asked).await;
            assert!(
                matches!(refused, Err(WalletError::SignerRestoreRequired)),
                "{refused:?}, finished {finished}"
            );
            let refused = first.restore(&saved).await;
            let stopped = match &refused {
                Err(WalletError::Recovery { failure }) => *finished && failure.code() == "stopped",
                Err(WalletError::RetryLater { failure }) => {
                    !finished && failure.code() == "dispatch_unavailable"
                }
                _ => false,
            };
            assert!(stopped, "{refused:?}, finished {finished}");
        }
        assert!(first.signer_records()? == records);

        let fresh = Installation::new(world, id)?;
        let asked = fresh.ask(3).await?;
        if *finished {
            let refused = fresh.approve(&asked).await;
            assert!(
                matches!(refused, Err(WalletError::SignerRestoreRequired)),
                "{refused:?}"
            );
            fresh.restore(&saved).await?;
        }
        fresh.join(asked).await?.shutdown().await?;
    }
    Ok(())
}

/// Where neither this device's records nor the signer's files on the Homeserver read, no signed
/// copy says which service to restore from: the enrollment and the restore stop, and write over
/// neither file. Once the files are removed, both go on (Dispatch spec 12.8).
async fn self_enrollment_nothing_readable(world: &World) -> TestResult {
    let ids = [
        (world.identity("unread-document")?, false),
        (world.identity("unread-backup")?, true),
    ];
    let all: Vec<_> = ids.iter().map(|(id, _)| id).collect();
    world.add_dispatch(ORIGIN, &all).await?;
    for (id, backup) in &ids {
        let first = Installation::new(world, id)?;
        first.join(first.ask(1).await?).await?.shutdown().await?;
        let held = at_dispatch(world, id).await?;
        let saved = held.body().signer;
        first.damage()?;
        let remove = async |path: &str| {
            let files = world.files();
            HomeserverWriter::delete(files.as_ref(), id.public(), path.to_owned()).await
        };
        publish(world, id, IDENTITY_PATH, b"{}").await?;
        if *backup {
            publish(world, id, SIGNER_BACKUP_PATH, b"{}").await?;
        } else {
            remove(SIGNER_BACKUP_PATH).await?;
        }
        let files = published(world, id).await?;
        let asked = first.ask(2).await?;
        let answers = [
            first.approve(&asked).await.map(drop),
            first.restore(&saved).await.map(drop),
        ];
        for refused in answers {
            assert!(
                matches!(&refused, Err(WalletError::Recovery { failure })
                    if failure.code() == "stopped"),
                "{refused:?}, backup {backup}"
            );
        }
        assert_eq!(at_dispatch(world, id).await?.hash(), held.hash());
        assert!(published(world, id).await? == files);

        remove(IDENTITY_PATH).await?;
        remove(SIGNER_BACKUP_PATH).await?;
        let refused = first.approve(&asked).await;
        assert!(
            matches!(refused, Err(WalletError::SignerRestoreRequired)),
            "{refused:?}, backup {backup}"
        );
        first.restore(&saved).await?;
        first.join(asked).await?.shutdown().await?;
    }
    Ok(())
}

/// What a newer version of the signer wrote, its backup on the Homeserver or this device's
/// records, answers `UpdateRequired` from every call that would build on it, and nothing
/// changes (Dispatch spec 12.8).
async fn self_enrollment_newer_signer(world: &World) -> TestResult {
    let id = world.identity("newer")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let first = Installation::new(world, &id)?;
    let wallet = first.join(first.ask(1).await?).await?;
    let app_id = wallet.app_id().await?;
    wallet.shutdown().await?;
    let held = at_dispatch(world, &id).await?;
    let saved = held.body().signer;
    let asked = first.ask(2).await?;
    let secret = || id.key().secret_bytes().into();
    let unchanged = async |files: &[Option<Vec<u8>>; 2], answers: Vec<Result<(), WalletError>>| {
        for (call, refused) in answers.into_iter().enumerate() {
            assert!(
                matches!(refused, Err(WalletError::UpdateRequired)),
                "{refused:?}, call {call}"
            );
        }
        assert_eq!(at_dispatch(world, &id).await?.hash(), held.hash());
        assert!(published(world, &id).await? == *files);
        TestResult::Ok(())
    };

    let files = published(world, &id).await?;
    let backup = files[1].as_deref().ok_or("no signer backup")?;
    publish(world, &id, SIGNER_BACKUP_PATH, &later_backup(&id, backup)?).await?;
    let later = published(world, &id).await?;
    let fresh = Installation::new(world, &id)?;
    let answers = vec![
        fresh.restore(&saved).await.map(drop),
        fresh.take_over().await.map(drop),
        first.approve(&asked).await.map(drop),
    ];
    unchanged(&later, answers).await?;

    publish(world, &id, SIGNER_BACKUP_PATH, backup).await?;
    first.set_state("$.v", "2")?;
    let records = first.signer_records()?;
    let answers = vec![
        first.restore(&saved).await.map(drop),
        first.take_over().await.map(drop),
        first.approve(&asked).await.map(drop),
        first.host.apps(secret()).await.map(drop),
        first.host.revoke_app(secret(), app_id).await.map(drop),
        first.at_start().await.map(drop),
    ];
    unchanged(&files, answers).await?;
    assert!(first.signer_records()? == records);
    Ok(())
}

/// What a newer signer wrote is told apart from records a restore repairs, and from a restore
/// that failed.
#[test]
fn test_self_enrollment_tells_an_update_from_a_restore() {
    let refused = |refusal: Refusal| SignerError::Refused(refusal);
    for newer in [
        SignerError::Records(RecordsFault::InvalidHeader),
        refused(Refusal::WrittenByLaterVersion),
    ] {
        assert!(matches!(
            map_signer_error(newer),
            WalletError::UpdateRequired
        ));
    }
    for damaged in [RecordsFault::OtherIdentity, RecordsFault::Incomplete] {
        assert!(matches!(
            map_signer_error(SignerError::Records(damaged)),
            WalletError::SignerRestoreRequired
        ));
    }
    for unread in [Refusal::UnreadableBackup, Refusal::HomeserverCopyUnreadable] {
        assert!(matches!(
            map_signer_error(refused(unread)),
            WalletError::Recovery { failure } if failure.code() == "stopped"
        ));
    }
    let stop = |stop| map_signer_error(refused(Refusal::KeyRecovery(stop)));
    let behind = KeyRecoveryStop::ServiceBehind {
        dispatch_version: 1,
        seen_version: 2,
    };
    for lasting in [KeyRecoveryStop::NoCopy, behind] {
        assert!(matches!(
            stop(lasting),
            WalletError::Recovery { failure } if failure.code() == "stopped"
        ));
    }
    for passing in [
        KeyRecoveryStop::NotServing,
        KeyRecoveryStop::DispatchCopy,
        KeyRecoveryStop::SurveyChanged,
    ] {
        assert!(matches!(
            stop(passing),
            WalletError::RetryLater { failure } if failure.code() == "dispatch_unavailable"
        ));
    }
}

/// An answer no one can check is one to try again, whether its signature doesn't verify or its
/// signed headers don't read: the same restore finishes what a request before it changed.
#[test]
fn test_self_enrollment_restore_tries_an_unverified_answer_again() {
    let unread = TransportError::UnreadableSignedHeader { status: 503 };
    for unverified in [
        ClientError::BadServiceSignature { status: 503 },
        unread.into(),
    ] {
        assert!(matches!(
            map_restore_error(SignerError::Dispatch(unverified)),
            WalletError::RetryLater { failure } if failure.code() == "dispatch_unavailable"
        ));
    }
}

#[test]
fn test_self_enrollment_restores_with_the_key_alone_on_scripted() {
    run(
        Backend::Scripted,
        self_enrollment_restore_with_the_key_alone,
    );
}

#[test]
fn test_self_enrollment_restores_with_the_key_alone_on_postgresql() {
    run(Backend::Service, self_enrollment_restore_with_the_key_alone);
}

#[test]
fn test_self_enrollment_restores_over_damaged_records_on_scripted() {
    run(Backend::Scripted, self_enrollment_damaged_records);
}

#[test]
fn test_self_enrollment_restores_over_damaged_records_on_postgresql() {
    run(Backend::Service, self_enrollment_damaged_records);
}

#[test]
fn test_self_enrollment_restores_over_records_of_another_identity() {
    run(Backend::Scripted, self_enrollment_records_of_another);
}

#[test]
fn test_self_enrollment_goes_on_from_records_of_another_identity_on_an_empty_store() {
    run(
        Backend::Scripted,
        self_enrollment_records_of_another_with_no_copy,
    );
}

#[test]
fn test_self_enrollment_stops_where_no_copy_reads_until_the_files_are_removed() {
    run(Backend::Scripted, self_enrollment_nothing_readable);
}

#[test]
fn test_self_enrollment_asks_for_an_update_where_a_newer_signer_wrote() {
    run(Backend::Scripted, self_enrollment_newer_signer);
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
fn test_self_enrollment_superseded_installation_is_not_signer_on_scripted() {
    run(Backend::Scripted, self_enrollment_superseded_installation);
}

#[test]
fn test_self_enrollment_superseded_installation_is_not_signer_on_postgresql() {
    run(Backend::Service, self_enrollment_superseded_installation);
}

#[test]
fn test_self_enrollment_empty_store_leaves_the_role_until_the_user_takes_over_on_scripted() {
    run(
        Backend::Scripted,
        self_enrollment_empty_store_after_a_take_over,
    );
}

#[test]
fn test_self_enrollment_empty_store_leaves_the_role_until_the_user_takes_over_on_postgresql() {
    run(
        Backend::Service,
        self_enrollment_empty_store_after_a_take_over,
    );
}

#[test]
fn test_self_enrollment_finishes_a_stopped_restore_on_scripted() {
    run(Backend::Scripted, self_enrollment_stopped_restore);
}

#[test]
fn test_self_enrollment_finishes_a_stopped_restore_on_postgresql() {
    run(Backend::Service, self_enrollment_stopped_restore);
}

#[test]
fn test_self_enrollment_restore_that_lost_the_role_is_not_signer_on_scripted() {
    run(Backend::Scripted, self_enrollment_restore_loses_the_role);
}

#[test]
fn test_self_enrollment_restore_that_lost_the_role_is_not_signer_on_postgresql() {
    run(Backend::Service, self_enrollment_restore_loses_the_role);
}

#[test]
fn test_self_enrollment_finishes_a_restore_without_its_backup_on_scripted() {
    run(
        Backend::Scripted,
        self_enrollment_restore_without_its_backup,
    );
}

#[test]
fn test_self_enrollment_finishes_a_restore_without_its_backup_on_postgresql() {
    run(Backend::Service, self_enrollment_restore_without_its_backup);
}

#[test]
fn test_self_enrollment_sets_up_anew_over_a_damaged_first_setup_on_scripted() {
    run(Backend::Scripted, self_enrollment_damaged_first_setup);
}

#[test]
fn test_self_enrollment_sets_up_anew_over_a_damaged_first_setup_on_postgresql() {
    run(Backend::Service, self_enrollment_damaged_first_setup);
}

#[test]
fn test_self_enrollment_copies_of_one_installation_take_no_turns() {
    run(Backend::Scripted, self_enrollment_copies_take_no_turns);
}

#[test]
fn test_self_enrollment_restore_reports_what_can_pass_as_a_retry() {
    run(Backend::Scripted, self_enrollment_restore_retries);
}

#[test]
fn test_self_enrollment_missing_or_old_records_require_a_restore() {
    run(Backend::Scripted, self_enrollment_missing_or_old_records);
}

#[test]
fn test_self_enrollment_with_swap_joins_and_reloads() {
    run(
        Backend::Scripted,
        self_enrollment_with_swap_joins_and_reloads,
    );
}

async fn self_enrollment_failed_release(world: &World) -> TestResult {
    let id = world.identity("release")?;
    world.add_dispatch(ORIGIN, &[&id]).await?;
    let own = Installation::new(world, &id)?;
    let setup = own.ask(1).await?;
    own.approve(&setup).await?;

    let second = own.ask(2).await?;
    let hold = own.root.path().join("hold-release");

    // A committed approval stays answered even when trailing lease release fails.
    std::fs::write(&hold, [])?;
    let approved = own.approve(&second).await?;
    assert_eq!(approved.identity, id.public().to_vec());
    std::fs::remove_file(&hold)?;

    // Once the store recovers, the next call retries the pending release and succeeds.
    let retried = own.approve(&second).await?;
    assert_eq!(retried.claim, approved.claim);

    // A failed approval reports that its records are still held when release fails.
    let third = own.ask(3).await?;
    world.unreachable("PUT", "/identity");
    std::fs::write(&hold, [])?;
    let failed = own.approve(&third).await;
    assert!(
        matches!(
            failed,
            Err(WalletError::Storage {
                failure: crate::StorageError::Unavailable
            })
        ),
        "{failed:?}"
    );
    std::fs::remove_file(&hold)?;

    // After the store recovers again, a subsequent call retries the release cleanly.
    let after = own.approve(&second).await?;
    assert_eq!(after.claim, approved.claim);
    Ok(())
}

#[test]
fn test_self_enrollment_failed_release_keeps_approval_and_surfaces_on_error() {
    run(Backend::Scripted, self_enrollment_failed_release);
}

/// The swap messages a restore holds, and those the app still owes a delivery.
async fn swap_messages(
    wallet: &crate::NativeWallet,
) -> Result<(Vec<String>, Vec<String>), WalletError> {
    wallet
        .with_wallet(|app| {
            Box::pin(async move {
                let queued = app.app().queued_messages("swap").await?;
                let mut held = Vec::new();
                for queued in &queued {
                    if crate::swap_requests::from_restore(app, queued).await? {
                        held.push(queued.msg_id.clone());
                    }
                }
                held.sort();
                Ok((held, queued.into_iter().map(|q| q.msg_id).collect()))
            })
        })
        .await
}
