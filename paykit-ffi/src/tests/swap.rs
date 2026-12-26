//! Swap messages and records through the bindings (`specs/swap/spec.md` Sections 6 and 9).

use super::{
    method::Account,
    periods::receive,
    public::sign_again,
    reconcile::{finish, finish_with_swap},
    signer,
    storage::DeviceStore,
    wallet::{enrolled_wallet, host, load_app, run},
    TestResult,
};
use std::error::Error;

/// A result whose error is any error.
pub(super) type Res<T> = Result<T, Box<dyn Error>>;
use crate::{
    swap_requests::{providers, Pass},
    AccountEvent, NativeWallet, ReconciliationFinish, SwapHeldKind, SwapRole, SwapWrite,
    WalletEnrollment, WalletError, WalletEventData, WalletHost, WalletScopes,
};
use paykit_sdk::Paykit;
use pubky_dispatch_client::app::{
    App, AppConfig, AppError, ClaimOp, LocalWrite, MissedEntries, OpBatch, Outcome, Protocol,
    ReceiveContext, ReceivedMessage, RecordTarget, Refusal, ReplyGrantOnRelease, ResendNeeded,
    SharedRecord, StoreFailure, DOC_CACHE_MS,
};
use pubky_dispatch_client::store::{Fault, FaultStore, MemoryStore, StoreHandle};
use pubky_dispatch_client::testing::Seeds;
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use pubky_dispatch_core::admission::PeerReason;
use pubky_dispatch_core::claims::{Basis, ClaimStatus, RECONCILIATION_MS};
use pubky_dispatch_core::enc::{b64, hash, pubky_id, unb64};
use pubky_dispatch_core::http::header;
use pubky_dispatch_core::message::{Message, Sender};
use pubky_dispatch_core::ops::OpKind;
use pubky_dispatch_core::records::{AppCert, AuthRequest};
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use swap_protocol::client::{self, Received, Role};
use swap_protocol::collection;
use swap_protocol::frame::FrameDoc;
use swap_protocol::kinds::uuid_bytes;
use swap_protocol::record::{KeptMessage, SwapRecord};
use swap_protocol::{SwapProtocol, PROTOCOL};

pub(super) const QID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
pub(super) const PAYMENT_HASH: &str =
    "8ad1e5f1d0b8f5a39a4e1f0a6b7e4f1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f70";
pub(super) const KEY: &str = "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";

/// A wallet of `name` enrolled with Paykit, and with `swap` when `swap` is set.
pub(super) async fn wallet(
    world: &World,
    name: &str,
    swap: bool,
) -> Res<(Arc<NativeWallet>, [u8; 32])> {
    let scopes = WalletScopes {
        pay: true,
        swap,
        ..Default::default()
    };
    wallet_with(world, name, scopes, true).await
}

/// An app of `name` enrolled with `scopes`; `first` adds the identity's Dispatch, which a
/// second app of the identity shares.
pub(super) async fn wallet_with(
    world: &World,
    name: &str,
    scopes: WalletScopes,
    first: bool,
) -> Res<(Arc<NativeWallet>, [u8; 32])> {
    let limits = first.then(pubky_dispatch::limits::Limits::default);
    wallet_on(world, name, scopes, limits).await
}

/// An app of `name` enrolled with `scopes`; with `limits` it adds the identity's Dispatch,
/// running with them, which a second app of the identity shares.
async fn wallet_on(
    world: &World,
    name: &str,
    scopes: WalletScopes,
    limits: Option<pubky_dispatch::limits::Limits>,
) -> Res<(Arc<NativeWallet>, [u8; 32])> {
    let first = limits.is_some();
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let id = world.identity(name)?;
    let secret = id.key().secret_bytes();
    let origin = format!("https://{name}.payments.test");
    if let Some(limits) = limits {
        world.add_dispatch_with(&origin, &[&id], limits).await?;
    }
    let wallet_host = host(world, root.path(), account);
    // A second app of the identity restores the identity's signer on its device first.
    if !first {
        wallet_host.take_over_signing(secret.into()).await?;
    }
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![44; 16];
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
            origin,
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
    receive(&wallet).await?;
    // The store lives as long as the test's world.
    std::mem::forget(root);
    Ok((wallet, id.public()))
}

fn quote_body(qid: &str, valid_until_s: u64) -> Value {
    json!({"quote_id": qid, "dir": "reverse", "from": "btc-lightning-bolt11",
        "to": "btc-regtest-p2wpkh", "amount_sat": "20000", "service_fee_sat": "150",
        "onchain_fee_sat": "558", "total_sat": "20708", "fee_rate_sat_vb": 2,
        "htlc_timeout_blocks": 144, "required_confirmations": 1, "fund_within_secs": 600,
        "lock_profiles": ["p2wsh"], "valid_until": valid_until_s})
}

pub(super) fn commit_body() -> String {
    commit_for(QID)
}

fn commit_for(qid: &str) -> String {
    json!({"quote_id": qid, "lock_profile": "p2wsh", "payment_hash": PAYMENT_HASH,
        "owner_ref": "bitkit-swap-v4:test", "claim_pubkey": KEY})
    .to_string()
}

/// The swap's record before its commit, holding a quote frame from `provider` to `owner`.
pub(super) async fn record(
    wallet: &NativeWallet,
    provider: [u8; 32],
    owner: [u8; 32],
    now_ms: u64,
) -> Res<String> {
    record_for(wallet, provider, owner, now_ms, QID).await
}

async fn record_for(
    wallet: &NativeWallet,
    provider: [u8; 32],
    owner: [u8; 32],
    now_ms: u64,
    qid: &str,
) -> Res<String> {
    let quote = quote_body(qid, now_ms / 1000 + 300);
    record_with(wallet, provider, owner, now_ms, quote).await
}

/// The record of the swap `quote` offers, before its commit.
pub(super) async fn record_with(
    wallet: &NativeWallet,
    provider: [u8; 32],
    owner: [u8; 32],
    now_ms: u64,
    quote: Value,
) -> Res<String> {
    let json = Message::new(
        "swap.quote",
        Sender {
            identity: provider,
            app_id: [5; 16],
        },
        owner,
        now_ms,
        vec![[1; 32]],
        quote.as_object().cloned().ok_or("quote")?,
    )?
    .to_json()?;
    // The frame's certificate and signature are the host's to check before it commits; any
    // certificate serves here.
    let cert = wallet
        .with_wallet(|app| Box::pin(async move { Ok(app.app().cert().signed().clone()) }))
        .await?;
    let frame = FrameDoc {
        v: 1,
        kind: "swap.frame".into(),
        message: b64(&json),
        sig: b64(&[0; 64]),
        cert,
        invite: None,
    };
    Ok(
        json!({"v": 1, "provider": pubky_id(&provider), "dir": quote["dir"],
        "quote_id": quote["quote_id"], "quote": b64(&serde_json::to_vec(&frame)?), "quote_checked_at": "2026-12-18T12:00:00.000Z",
        "owner_ref": "bitkit-swap-v4:test"})
        .to_string(),
    )
}

pub(super) fn hash_of(hex: &str) -> Res<[u8; 32]> {
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2).ok_or("hash")?, 16)?;
    }
    Ok(out)
}

/// Whether the user must see `error`, a refusal with `code` that no repeat clears.
pub(super) fn needs_user(error: &WalletError, code: &str) -> bool {
    matches!(error, WalletError::NeedsUser { failure } if failure.code() == code)
}

/// The value swap's local store holds at `key`.
pub(super) async fn local(wallet: &NativeWallet, key: Vec<u8>) -> Res<Option<Vec<u8>>> {
    Ok(wallet
        .with_wallet(move |app| {
            Box::pin(async move { Ok(app.app().protocol_get(PROTOCOL, &key).await?) })
        })
        .await?)
}

async fn commit_and_record(world: &World) -> TestResult {
    let (wallet, owner) = wallet(world, "swapper", true).await?;
    let provider = world.identity("provider")?.public();
    let now_ms = world.now_ms();
    let record = record(&wallet, provider, owner, now_ms).await?;

    // A record that doesn't fit the commit is refused before anything is written.
    let other = record.replace("bitkit-swap-v4:test", "bitkit-swap-v4:other");
    assert!(matches!(
        wallet
            .swap_commit(pubky_id(&provider), commit_body(), other, None)
            .await,
        Err(WalletError::InvalidInput { .. })
    ));
    assert!(wallet.swap_records().await?.records.is_empty());
    // Nor is a quote the wallet wouldn't take committed to: one signed further ahead than the
    // clock tolerance, however soon it ends, one that has ended or lasts more than 300 seconds,
    // and one out of its bounds.
    let (now_s, ahead_s) = (now_ms / 1000, now_ms / 1000 + 360);
    for (created_s, valid_until_s, fund_within_s) in [
        (ahead_s, ahead_s + 300, 600),
        (ahead_s, ahead_s + 60, 600),
        (now_s - 60, now_s, 600),
        (now_s, now_s + 301, 600),
        (now_s, now_s + 300, 144 * 600 + 1),
    ] {
        let mut quote = quote_body(QID, valid_until_s);
        quote["fund_within_secs"] = json!(fund_within_s);
        let other = record_with(&wallet, provider, owner, created_s * 1000, quote).await?;
        let committed = wallet.swap_commit(pubky_id(&provider), commit_body(), other, None);
        let refused = committed.await;
        assert!(
            matches!(refused, Err(WalletError::InvalidInput { .. })),
            "{refused:?}"
        );
    }
    assert!(wallet.swap_records().await?.records.is_empty());
    // A record before its commit holds nothing that follows it, and when its quote was checked.
    for (member, value) in [
        ("funding_started", json!(true)),
        ("disputed", json!(true)),
        ("final_at", json!("2026-12-18T12:00:00.000Z")),
        ("quote_checked_at", Value::Null),
        ("v", json!(2)),
    ] {
        let mut bad: Value = serde_json::from_str(&record)?;
        bad[member] = value;
        let refused = wallet
            .swap_commit(pubky_id(&provider), commit_body(), bad.to_string(), None)
            .await;
        assert!(
            matches!(refused, Err(WalletError::InvalidInput { .. })),
            "{member}: {refused:?}"
        );
    }
    // A malformed invite code is the caller's error.
    assert!(matches!(
        wallet
            .swap_commit(
                pubky_id(&provider),
                commit_body(),
                record.clone(),
                Some("x".into())
            )
            .await,
        Err(WalletError::InvalidInput { .. })
    ));
    // A quote frame that still carries its invite code is never kept.
    let mut with_invite: Value = serde_json::from_str(&record)?;
    let quote = with_invite["quote"].as_str().ok_or("quote")?;
    let mut frame: Value = serde_json::from_slice(&unb64(quote)?)?;
    frame["invite"] = json!("bearer");
    with_invite["quote"] = json!(b64(&serde_json::to_vec(&frame)?));
    assert!(matches!(
        wallet
            .swap_commit(
                pubky_id(&provider),
                commit_body(),
                with_invite.to_string(),
                None
            )
            .await,
        Err(WalletError::InvalidInput { .. })
    ));

    // The record holds the commit before it is sent, and the commit is held as queued.
    let sent = wallet
        .swap_commit(pubky_id(&provider), commit_body(), record.clone(), None)
        .await?;
    let listed = wallet.swap_records().await?;
    assert!(listed.complete);
    let records = listed.records;
    assert_eq!(records.len(), 1);
    let stored: SwapRecord = serde_json::from_str(&records[0].json)?;
    let kept = stored.commit.clone().ok_or("no commit kept")?;
    assert_eq!(kept.accepted_at, None);
    let queued = wallet
        .with_wallet(|app| Box::pin(async move { Ok(app.app().queued_messages("swap").await?) }))
        .await?;
    assert!(queued
        .iter()
        .any(|q| q.msg_id == sent.msg_id && q.kind == "swap.commit"));
    let held = wallet.swap_held().await?;
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].hash, sent.hash);
    assert_eq!(held[0].kind, SwapHeldKind::Commit);
    assert_eq!(held[0].provider, pubky_id(&provider));
    assert!(held[0].answers.is_empty() && !held[0].other_app);

    // One commit per quote.
    let again = wallet
        .swap_commit(pubky_id(&provider), commit_body(), record, None)
        .await;
    assert!(
        matches!(&again, Err(WalletError::Permanent { failure }) if failure.code() == "swap_quote_used"),
        "{again:?}"
    );

    // A kept answer is listed in its slot until taken.
    let hash = hash_of(&sent.hash)?;
    let answer = Received {
        kind: "swap.contract".into(),
        sender: b64(&provider),
        kept: KeptMessage {
            accepted_at: Some("2026-12-18T12:00:01.000Z".into()),
            ..kept
        },
        generation: 1,
        seq: 7,
        accepted_at_ms: now_ms + 1000,
    };
    let slot = vec![pubky_dispatch_client::app::LocalWrite::Put {
        key: client::answer_key(&hash, Role::Contract),
        value: serde_json::to_vec(&answer)?,
    }];
    wallet
        .with_wallet(move |app| {
            Box::pin(async move { Ok(app.app_mut().protocol_commit("swap", &slot).await?) })
        })
        .await?;
    let held = wallet.swap_held().await?;
    assert_eq!(held[0].answers.len(), 1);
    assert_eq!(held[0].answers[0].role, SwapRole::Contract);
    assert_eq!(held[0].answers[0].accepted_at_ms, now_ms + 1000);
    wallet
        .swap_take(sent.hash.clone(), SwapRole::Contract)
        .await?;
    assert!(wallet.swap_held().await?[0].answers.is_empty());
    // The latest status and the refusal are emptied only by a release.
    for role in [SwapRole::Status, SwapRole::Refusal] {
        assert!(matches!(
            wallet.swap_take(sent.hash.clone(), role).await,
            Err(WalletError::InvalidInput { .. })
        ));
    }

    // A request is held as it is queued, and a release forgets it.
    let status = wallet
        .swap_request_status(pubky_id(&provider), QID.into())
        .await?;
    let held = wallet.swap_held().await?;
    assert!(held
        .iter()
        .any(|h| h.hash == status.hash && h.kind == SwapHeldKind::StatusRequest));
    let sent = format!("sent/{}", status.hash).into_bytes();
    assert!(local(&wallet, sent.clone()).await?.is_some());
    wallet.swap_release(status.hash.clone()).await?;
    assert!(!wallet
        .swap_held()
        .await?
        .iter()
        .any(|h| h.hash == status.hash));
    // A release forgets the request as kept too.
    assert!(local(&wallet, sent).await?.is_none());
    let list = wallet
        .swap_request_list(pubky_id(&provider), None, Some(10), false)
        .await?;
    assert!(wallet
        .swap_held()
        .await?
        .iter()
        .any(|h| h.hash == list.hash && h.kind == SwapHeldKind::ListRequest));
    Ok(())
}

async fn record_writes_merge(world: &World) -> TestResult {
    let (wallet, owner) = wallet(world, "merger", true).await?;
    let provider = world.identity("provider")?.public();
    let now_ms = world.now_ms();
    let record = record(&wallet, provider, owner, now_ms).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_body(), record, None)
        .await?;
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?
        .json;

    // A write built on another swap's record is the caller's error.
    let mut other_swap: Value = serde_json::from_str(&read)?;
    other_swap["quote_id"] = json!("7c9e6679-7425-40de-944b-e07fc1f90ae7");
    assert!(matches!(
        wallet
            .swap_write_record(Some(other_swap.to_string()), read.clone())
            .await,
        Err(WalletError::InvalidInput { .. })
    ));

    // A status written on the version read.
    let mut status: Value = serde_json::from_str(&read)?;
    status["state"] = json!("in_transit");
    status["detail"] = json!("lockup_pending");
    status["state_at"] = json!("2026-12-18T12:00:05.000Z");
    let written = wallet
        .swap_write_record(Some(read.clone()), status.to_string())
        .await?;
    assert!(matches!(written, SwapWrite::Written { .. }));

    // A write built on the older version keeps the newer status and adds its own change.
    let mut funding: Value = serde_json::from_str(&read)?;
    funded(&mut funding);
    let SwapWrite::Written { json } = wallet
        .swap_write_record(Some(read.clone()), funding.to_string())
        .await?
    else {
        return Err("the merged write wasn't written".into());
    };
    let merged: SwapRecord = serde_json::from_str(&json)?;
    assert!(merged.funding_started);
    assert_eq!(merged.state_at.as_deref(), Some("2026-12-18T12:00:05.000Z"));

    // A write that changes a member set once is a conflict, and writes nothing.
    let mut changed: Value = serde_json::from_str(&json)?;
    changed["swap_id"] = json!("7c9e6679-7425-40de-944b-e07fc1f90ae7");
    let current: Value = changed.clone();
    let mut other = current.clone();
    other["swap_id"] = json!("7c9e6679-7425-40de-944b-e07fc1f90ae8");
    assert!(matches!(
        wallet
            .swap_write_record(Some(json.clone()), changed.to_string())
            .await?,
        SwapWrite::Written { .. }
    ));
    assert_eq!(
        wallet
            .swap_write_record(Some(json), other.to_string())
            .await?,
        SwapWrite::Conflict {
            member: "swap_id".into()
        }
    );

    // Built on the current version, the same change is a conflict too, and a cleared flag
    // or set-once member stays set (Section 6, Several devices).
    let current = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?;
    assert!(!current.doubtful && !current.flagged && !current.not_taken && !current.divergent);
    let mut other: Value = serde_json::from_str(&current.json)?;
    other["swap_id"] = json!("7c9e6679-7425-40de-944b-e07fc1f90ae8");
    assert_eq!(
        wallet
            .swap_write_record(Some(current.json.clone()), other.to_string())
            .await?,
        SwapWrite::Conflict {
            member: "swap_id".into()
        }
    );
    let mut cleared: Value = serde_json::from_str(&current.json)?;
    cleared["funding_started"] = json!(false);
    cleared["swap_id"] = Value::Null;
    let SwapWrite::Written { json } = wallet
        .swap_write_record(Some(current.json), cleared.to_string())
        .await?
    else {
        return Err("the write clearing a flag wasn't written".into());
    };
    let kept: SwapRecord = serde_json::from_str(&json)?;
    assert!(kept.funding_started && kept.swap_id.is_some());
    Ok(())
}

async fn refusals(world: &World) -> TestResult {
    // A wallet that doesn't run `swap` refuses every swap call.
    let (plain, _) = wallet(world, "plain", false).await?;
    assert!(matches!(
        plain.swap_held().await,
        Err(WalletError::InvalidInput { .. })
    ));
    let provider = world.identity("provider")?.public();
    assert!(matches!(
        plain
            .swap_request_status(pubky_id(&provider), QID.into())
            .await,
        Err(WalletError::InvalidInput { .. })
    ));
    // A request the provider would drop is never queued.
    let (wallet, asker) = wallet(world, "asker", true).await?;
    assert!(matches!(
        wallet
            .swap_request_status(pubky_id(&provider), "not-a-uuid".into())
            .await,
        Err(WalletError::InvalidInput { .. })
    ));
    assert!(matches!(
        wallet
            .swap_request_list(pubky_id(&provider), None, Some(0), false)
            .await,
        Err(WalletError::InvalidInput { .. })
    ));
    // No swap message goes to the wallet's own identity.
    assert!(matches!(
        wallet
            .swap_request_status(pubky_id(&asker), QID.into())
            .await,
        Err(WalletError::InvalidInput { .. })
    ));
    assert!(wallet.swap_held().await?.is_empty());

    // A record that doesn't parse is never read as absent, written over or committed to.
    let natural = collection::natural_key(&provider, &uuid_bytes(QID).ok_or("qid")?);
    let target = RecordTarget::new(collection::collection(), &natural);
    wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                app.app_mut()
                    .put_record(&target, br#"{"v":1}"#, Vec::new())
                    .await?;
                Ok(())
            })
        })
        .await?;
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await;
    assert!(
        matches!(&read, Err(e) if needs_user(e, "swap_record_unreadable")),
        "{read:?}"
    );
    let record = record(&wallet, provider, asker, world.now_ms()).await?;
    let write = wallet.swap_write_record(None, record.clone()).await;
    assert!(
        matches!(&write, Err(e) if needs_user(e, "swap_record_unreadable")),
        "{write:?}"
    );
    let commit = wallet
        .swap_commit(pubky_id(&provider), commit_body(), record, None)
        .await;
    // Only one commit goes to a quote, and such a record may be of one.
    assert!(
        matches!(&commit, Err(WalletError::Permanent { failure }) if failure.code == "swap_quote_used"),
        "{commit:?}"
    );
    Ok(())
}

pub(super) const QID2: &str = "6ba7b810-9dad-41d1-80b4-00c04fd430c8";

/// Whether the wallet's Dispatch holds a reply grant for `peer`.
async fn reply_granted(wallet: &NativeWallet, peer: [u8; 32]) -> Res<bool> {
    Ok(wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                let list = app.app_mut().allow_list().await?;
                Ok(list
                    .peers
                    .iter()
                    .any(|entry| entry.pubky == peer && entry.reply.is_some()))
            })
        })
        .await?)
}

/// Another own app prunes the wallet's reply grant for `provider`.
async fn prune(wallet: &NativeWallet, provider: [u8; 32]) -> Result<(), WalletError> {
    wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                app.app_mut()
                    .submit_batch(OpBatch::new().op(OpKind::AllowDelete {
                        pubky: provider,
                        reason: PeerReason::Reply,
                    }))
                    .await?;
                Ok(())
            })
        })
        .await
}

async fn reply_grant_every_commit(world: &World) -> TestResult {
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (wallet, owner) = wallet_with(world, "granter", scopes, true).await?;
    // Its Dispatch refuses the wallet, so each try is counted.
    signer::serving(world, "provider").await?;
    let provider = world.identity("provider")?.public();
    let first = record_for(&wallet, provider, owner, world.now_ms(), QID).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_for(QID), first, None)
        .await?;
    assert!(reply_granted(&wallet, provider).await?);

    // Another own app prunes the grant; the next commit writes it again (Section 4.4).
    prune(&wallet, provider).await?;
    assert!(!reply_granted(&wallet, provider).await?);
    let second = record_for(&wallet, provider, owner, world.now_ms(), QID2).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_for(QID2), second, None)
        .await?;
    assert!(reply_granted(&wallet, provider).await?);

    // A request queues while the Dispatch can't take a write, and waits until a flush has
    // written the grant again.
    prune(&wallet, provider).await?;
    let sent = wallet
        .swap_request_status(pubky_id(&provider), QID.into())
        .await?;
    assert!(wallet
        .swap_held()
        .await?
        .iter()
        .any(|held| held.hash == sent.hash));
    world.unreachable("POST", "/ops");
    wallet.flush().await?;
    assert!(waits(&wallet, &sent.msg_id).await?);
    wallet.flush().await?;
    assert!(!waits(&wallet, &sent.msg_id).await?);
    assert!(reply_granted(&wallet, provider).await?);
    // Not delivered yet, it is checked at every flush: a grant pruned meanwhile is written
    // again, and none goes to a provider blocked meanwhile, nor does the request.
    prune(&wallet, provider).await?;
    wallet.flush().await?;
    let before = tries(&wallet, &sent.msg_id).await?;
    assert_eq!(before, 2);
    assert!(reply_granted(&wallet, provider).await?);
    wallet.block(provider.into()).await?;
    prune(&wallet, provider).await?;
    // Nor does anything else that works the outbox send it.
    wallet.resume_payments().await?;
    wallet.flush().await?;
    assert_eq!(tries(&wallet, &sent.msg_id).await?, before);
    assert!(!reply_granted(&wallet, provider).await?);
    wallet.unblock(provider.into()).await?;
    wallet.swap_release(sent.hash).await?;

    // One whose hold a stop left out is held again, so its grant still goes first.
    prune(&wallet, provider).await?;
    let sent = wallet
        .swap_request_list(pubky_id(&provider), None, None, false)
        .await?;
    let msg_id = sent.msg_id.clone();
    wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                Ok(app
                    .app_mut()
                    .release_message(PROTOCOL, &msg_id, ReplyGrantOnRelease::Withheld)
                    .await?)
            })
        })
        .await?;
    wallet.flush().await?;
    assert!(reply_granted(&wallet, provider).await?);
    wallet.swap_release(sent.hash).await?;
    // Several flushes that can't write the grant leave the request waiting. One released by the
    // host meanwhile is never sent.
    prune(&wallet, provider).await?;
    let sent = wallet
        .swap_request_list(pubky_id(&provider), None, None, false)
        .await?;
    for _ in 0..2 {
        world.unreachable("POST", "/ops");
    }
    for _ in 0..2 {
        wallet.flush().await?;
        assert!(waits(&wallet, &sent.msg_id).await?);
    }
    wallet.swap_release(sent.hash).await?;
    assert!(!swap_queue(&wallet).await?.1.contains(&sent.msg_id));
    wallet.flush().await?;
    // A provider blocked after a request was queued gets no grant, and the request waits. No
    // commit or request is made to it.
    prune(&wallet, provider).await?;
    let sent = wallet
        .swap_request_list(pubky_id(&provider), None, None, false)
        .await?;
    wallet.block(provider.into()).await?;
    wallet.flush().await?;
    assert!(waits(&wallet, &sent.msg_id).await?);
    assert!(!reply_granted(&wallet, provider).await?);
    let refused = wallet
        .swap_request_status(pubky_id(&provider), QID.into())
        .await;
    assert!(refused_blocked(&refused), "{refused:?}");
    let third = record_for(&wallet, provider, owner, world.now_ms(), QID3).await?;
    let refused = wallet
        .swap_commit(pubky_id(&provider), commit_for(QID3), third, None)
        .await;
    assert!(refused_blocked(&refused), "{refused:?}");
    Ok(())
}

pub(super) const QID3: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";

fn refused_blocked<T>(result: &Result<T, WalletError>) -> bool {
    matches!(result, Err(WalletError::NeedsUser { failure }) if failure.code() == "counterparty_blocked")
}

/// Give each provider its turn as a flush does, with the wallet held.
async fn send_requests(app: &mut Paykit) -> Result<(), WalletError> {
    for provider in providers(app).await? {
        let mut pass = Pass::new(provider);
        while pass.send_next(app).await?.is_some() {
            app.send_now().await?;
        }
        pass.end()?;
    }
    Ok(())
}

/// How often the queued message `msg_id` was sent, none delivered.
async fn tries(wallet: &NativeWallet, msg_id: &str) -> Res<u64> {
    use crate::MessageDelivery::{CertificateNotCurrent, Queued, WaitingForAdmission};
    match wallet.message_delivery(msg_id.to_owned()).await? {
        Some(
            Queued { tries, .. }
            | WaitingForAdmission { tries, .. }
            | CertificateNotCurrent { tries, .. },
        ) => Ok(tries),
        other => Err(format!("not queued: {other:?}").into()),
    }
}

/// Whether the queued message `msg_id` still waits for its first flush to let it go.
async fn waits(wallet: &NativeWallet, msg_id: &str) -> Res<bool> {
    Ok(tries(wallet, msg_id).await? == 0)
}

async fn concurrent_writes_retry(world: &World) -> TestResult {
    let scopes = || WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (one, owner) = wallet_with(world, "twin", scopes(), true).await?;
    let (other, _) = wallet_with(world, "twin", scopes(), false).await?;
    let provider = world.identity("provider")?.public();
    let record = record(&one, provider, owner, world.now_ms()).await?;
    one.swap_commit(pubky_id(&provider), commit_body(), record, None)
        .await?;
    let read = one
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?
        .json;
    other
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("the other app reads no record")?;

    // Both apps write on the same version; the second one's write conflicts and goes again.
    let mut funding: Value = serde_json::from_str(&read)?;
    funded(&mut funding);
    let mut status: Value = serde_json::from_str(&read)?;
    status["state"] = json!("in_transit");
    status["detail"] = json!("lockup_pending");
    status["state_at"] = json!("2026-12-18T12:00:05.000Z");
    world.hold_back("POST", "/ops");
    let release = async {
        while world.held_back_now() < 2 {
            tokio::task::yield_now().await;
        }
        world.let_go();
    };
    let (first, second, ()) = tokio::join!(
        one.swap_write_record(Some(read.clone()), funding.to_string()),
        other.swap_write_record(Some(read), status.to_string()),
        release
    );
    assert!(matches!(first?, SwapWrite::Written { .. }));
    assert!(matches!(second?, SwapWrite::Written { .. }));
    let stored: SwapRecord = serde_json::from_str(
        &one.swap_read_record(pubky_id(&provider), QID.into())
            .await?
            .ok_or("no record")?
            .json,
    )?;
    assert!(stored.funding_started);
    assert_eq!(stored.state_at.as_deref(), Some("2026-12-18T12:00:05.000Z"));
    Ok(())
}

/// A wallet whose provider was lost after its commit, reloaded at the successor with its
/// records not uploaded yet; `before` changes the record before the loss.
pub(super) async fn lost_wallet(world: &World, before: Option<fn(&mut Value)>) -> Res<Lost> {
    let (lost, _) = lost_after_asking(world, before, false).await?;
    Ok(lost)
}

/// The wallet, its provider, its host and its App ID.
pub(super) type Lost = (Arc<NativeWallet>, [u8; 32], Arc<WalletHost>, Vec<u8>);

/// As [`lost_wallet`], with a status request waiting for its reply grant at the loss when
/// `asked`, whose message ID it returns.
async fn lost_after_asking(
    world: &World,
    before: Option<fn(&mut Value)>,
    asked: bool,
) -> Res<(Lost, Option<String>)> {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (wallet_host, wallet, app_id, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    let owner = world.identity("buyer")?;
    let provider = world.identity("provider")?.public();
    let record = record(&wallet, provider, owner.public(), world.now_ms()).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_body(), record, None)
        .await?;
    if let Some(change) = before {
        let read = wallet
            .swap_read_record(pubky_id(&provider), QID.into())
            .await?
            .ok_or("no record")?
            .json;
        let mut mine: Value = serde_json::from_str(&read)?;
        change(&mut mine);
        let SwapWrite::Written { .. } = wallet
            .swap_write_record(Some(read), mine.to_string())
            .await?
        else {
            return Err("the write before the loss wasn't written".into());
        };
    }
    let mut request = None;
    if asked {
        let sent = wallet
            .swap_request_status(pubky_id(&provider), QID.into())
            .await?;
        request = Some(sent.msg_id);
    }
    wallet.shutdown().await?;
    lose_provider(world, &mut signer).await?;
    std::mem::forget(root);
    let wallet = wallet_host.load(app_id.clone()).await?;
    Ok(((wallet, provider, wallet_host, app_id), request))
}

/// The buyer's Dispatch is lost, and `signer` names a successor.
pub(super) async fn lose_provider(
    world: &World,
    signer: &mut pubky_dispatch_signer::Signer,
) -> TestResult {
    let owner = world.identity("buyer")?;
    Box::pin(world.set_account_missing("https://buyer.payments.test", &owner, true)).await?;
    let successor = "https://swap-successor.payments.test";
    world.add_dispatch(successor, &[&owner]).await?;
    Box::pin(signer.declare_provider_loss(
        successor,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    Ok(())
}

/// Runs the wallet's receive loop until its records are uploaded.
pub(super) async fn upload(wallet: &NativeWallet) {
    for _ in 0..8 {
        let _ = Box::pin(wallet.receive_and_look_up()).await;
    }
}

/// Writes `change` over the record read now.
async fn write_change(
    wallet: &NativeWallet,
    provider: [u8; 32],
    change: fn(&mut Value),
) -> Result<SwapRecord, Box<dyn std::error::Error>> {
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?;
    assert!(read.upload_current);
    let mut mine: Value = serde_json::from_str(&read.json)?;
    change(&mut mine);
    let SwapWrite::Written { json } = wallet
        .swap_write_record(Some(read.json), mine.to_string())
        .await?
    else {
        return Err("the write wasn't written".into());
    };
    Ok(serde_json::from_str(&json)?)
}

fn in_transit(record: &mut Value) {
    record["state"] = json!("in_transit");
    record["detail"] = json!("lockup_pending");
    record["state_at"] = json!("2026-12-18T12:00:05.000Z");
    record["final_at"] = json!("2026-12-18T12:00:06.000Z");
}

async fn write_over_upload(world: &World) -> TestResult {
    let (wallet, provider, ..) = lost_wallet(world, Some(contract)).await?;
    upload(&wallet).await;
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no uploaded record")?;
    assert!(!serde_json::from_str::<SwapRecord>(&read.json)?.uploaded);

    // The first write over the upload marks it (Section 6, `uploaded`), and keeps the
    // rest of the change.
    let written = write_change(&wallet, provider, in_transit).await?;
    assert!(written.uploaded);
    assert!(written.final_at.is_some());
    let live = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?;
    assert!(!live.upload_current);
    Ok(())
}

async fn write_before_upload(world: &World) -> TestResult {
    // The new Dispatch holds nothing yet: the read gives the wallet's own copy as an
    // upload, and a write over it is marked as one.
    let (wallet, provider, ..) = lost_wallet(world, Some(contract)).await?;
    // Until the wallet moves to the new Dispatch, the lost one is unreachable: the read
    // asks to retry later.
    assert!(matches!(
        wallet
            .swap_read_record(pubky_id(&provider), QID.into())
            .await,
        Err(WalletError::RetryLater { .. })
    ));
    // Its upload fails once: the wallet reads at the new Dispatch with its own copy.
    world.unreachable("POST", "/recovery/upload");
    let _ = Box::pin(wallet.receive_and_look_up()).await;
    let written = write_change(&wallet, provider, in_transit).await?;
    assert!(written.uploaded);
    Ok(())
}

/// A contract recorded before the loss; any kept message serves, the bindings don't verify it.
pub(super) fn contract(record: &mut Value) {
    record["contract"] = record["commit"].clone();
    record["recovered"] = json!(false);
}

fn timed_out(record: &mut Value) {
    contract(record);
    record["unfunded"] = json!(true);
    record["timed_out"] = json!(true);
    record["final_at"] = json!("2026-12-18T12:00:04.000Z");
}

async fn timeout_over_upload(world: &World) -> TestResult {
    // A timeout pair from before the loss is final no longer once uploaded: the swap may
    // have been funded after all.
    let (wallet, provider, ..) = lost_wallet(world, Some(timed_out)).await?;
    upload(&wallet).await;
    let written = write_change(&wallet, provider, |record| {
        record["state_at"] = json!("2026-12-18T12:00:05.000Z");
    })
    .await?;
    assert!(written.uploaded && written.unfunded && written.timed_out);
    assert!(written.final_at.is_none());
    Ok(())
}

/// Another app of the identity `signer` keeps, enrolled for `swap`.
pub(super) async fn laptop_of(
    world: &World,
    signer: &mut pubky_dispatch_signer::Signer,
) -> Res<Arc<NativeWallet>> {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![44; 16];
    let info = enrollment
        .begin_enrollment(reference.clone(), scopes.clone())
        .await?;
    let auth = AuthRequest {
        client_id: "laptop.example".into(),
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
    let review = signer.review(&serde_json::from_slice(&request.signed_request)?, &auth)?;
    let approved = Box::pin(signer.approve(review)).await?;
    let owner = world.identity("buyer")?.public();
    enrollment
        .accept_approval(reference.clone(), owner.into(), approved.claim.clone())
        .await?;
    let laptop = Box::pin(host(world, root.path(), account).complete_enrollment(reference)).await?;
    signer.claim_delivered(&approved.request).await?;
    laptop.receive_and_look_up().await?;
    std::mem::forget(root);
    Ok(laptop)
}

/// Puts the record `wallet` reads now with `change`, past the swap rules.
pub(super) async fn put_past_rules(
    wallet: &NativeWallet,
    provider: [u8; 32],
    change: impl FnOnce(&mut Value),
) -> TestResult {
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?;
    let mut record: Value = serde_json::from_str(&read.json)?;
    change(&mut record);
    let value = serde_json::to_vec(&record)?;
    let natural = collection::natural_key(&provider, &uuid_bytes(QID).ok_or("qid")?);
    let target = RecordTarget::new(collection::collection(), &natural);
    wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                app.app_mut()
                    .put_record(&target, &value, Vec::new())
                    .await?;
                Ok(())
            })
        })
        .await?;
    Ok(())
}

/// After a provider loss the laptop writes over its older copy, and the wallet's newer one,
/// which shows a funding, comes in as a conflicting upload. The laptop's next write would
/// remove it: it marks the record disputed whatever `end` its own copy shows, a compacted one
/// alone excepted.
async fn conflicting_copies(world: &World, end: End) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (_, wallet, _, mut signer) =
        Box::pin(enrolled_wallet(world, root.path(), account, scopes, None)).await?;
    let owner = world.identity("buyer")?;
    let provider = world.identity("provider")?.public();
    let laptop = Box::pin(laptop_of(world, &mut signer)).await?;
    wallet.receive_and_look_up().await?;
    let record = record(&wallet, provider, owner.public(), world.now_ms()).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_body(), record, None)
        .await?;
    put_past_rules(&wallet, provider, |record| {
        match end {
            End::None | End::Crossed { .. } => contract(record),
            End::Unfunded => {
                contract(record);
                record["unfunded"] = json!(true);
            }
            End::Timeout | End::TimedOut => {
                timed_out(record);
                record["uploaded"] = json!(matches!(end, End::TimedOut));
                record["final_at"] = json!("2026-12-18T11:00:00.000Z");
            }
            End::Compacted => {
                contract(record);
                compacted(record);
            }
            // Any kept message serves: the write goes by the refusal being there.
            End::Refused => {
                record["refusal"] = json!({"message": record["commit"], "request": null});
            }
        }
    })
    .await?;
    laptop.receive_and_look_up().await?;
    let read = || laptop.swap_read_record(pubky_id(&provider), QID.into());
    assert!(!read().await?.ok_or("no record")?.divergent);
    put_past_rules(&wallet, provider, |record| {
        contract(record);
        record["refusal"] = Value::Null;
        for member in ["unfunded", "timed_out", "uploaded"] {
            record[member] = json!(false);
        }
        record["final_at"] = Value::Null;
        record["funding_started"] = json!(true);
    })
    .await?;

    Box::pin(world.set_account_missing("https://buyer.payments.test", &owner, true)).await?;
    let successor = "https://swap-successor.payments.test";
    world.add_dispatch(successor, &[&owner]).await?;
    Box::pin(signer.declare_provider_loss(
        successor,
        pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
    ))
    .await?;
    world.advance_ms(11 * 60_000);
    upload(&laptop).await;
    // Unmarked, as a live write that no rule saw may stand.
    put_past_rules(&laptop, provider, |record| {
        record["detail"] = json!("lockup_pending");
    })
    .await?;
    upload(&wallet).await;
    upload(&laptop).await;
    let conflicted = read().await?.ok_or("no record")?;
    assert!(conflicted.divergent && !conflicted.upload_current);
    let held: SwapRecord = serde_json::from_str(&conflicted.json)?;
    assert!(!held.funding_started);
    assert_eq!(held.uploaded, matches!(end, End::TimedOut));
    assert_eq!(
        held.unfunded,
        matches!(end, End::Unfunded | End::Timeout | End::TimedOut)
    );
    assert_eq!(held.holds_refusal(), matches!(end, End::Refused));

    // Any write settles them. The user's mark isn't taken along: another copy may name an
    // attempt. With no contract, the record takes nothing but that and its recovery.
    let mut mine: Value = serde_json::from_str(&conflicted.json)?;
    if !matches!(end, End::Refused) {
        mine["observed"]["claim_txid"] = json!("cd".repeat(32));
    }
    mine["paykit"] = json!({"attempt_id": null});
    mine["disputed"] = json!(false);
    let write = |read: &str, mine: &Value| {
        laptop.swap_write_record(Some(read.to_owned()), mine.to_string())
    };
    let written = if let End::Crossed { marked } = end {
        world.hold_back_next("POST", "/ops");
        let meanwhile = async {
            while world.held_back_now() < 1 {
                tokio::task::yield_now().await;
            }
            let put = put_past_rules(&wallet, provider, |record| {
                record["detail"] = json!("lockup_pending");
                record["uploaded"] = json!(false);
                record["funding_started"] = json!(false);
                if marked {
                    record["disputed"] = json!(true);
                    record["uploaded"] = json!(true);
                    record["final_at"] = json!("2026-12-18T11:00:00.000Z");
                    record["paykit"] = json!({"attempt_id": null});
                }
            })
            .await;
            world.let_go();
            put
        };
        let (written, put) = tokio::join!(write(&conflicted.json, &mine), meanwhile);
        put?;
        written
    } else {
        write(&conflicted.json, &mine).await
    };
    assert!(
        matches!(written, Ok(SwapWrite::Written { .. })),
        "{written:?}"
    );
    let settled = read().await?.ok_or("no record")?;
    assert!(!settled.divergent);
    let after: Value = serde_json::from_str(&settled.json)?;
    if matches!(end, End::Compacted) {
        // Final whatever the other copy showed: it only gains the txid, no mark.
        let mut kept: Value = serde_json::from_str(&conflicted.json)?;
        kept["observed"]["claim_txid"] = mine["observed"]["claim_txid"].clone();
        assert_eq!(after, kept);
        return Ok(());
    }
    assert_eq!(after["disputed"], json!(true));
    assert_eq!(after["uploaded"], json!(true));
    assert_eq!(after["final_at"], Value::Null);
    assert_eq!(after["paykit"], Value::Null);
    assert_eq!(
        after["observed"]["claim_txid"],
        mine["observed"]["claim_txid"]
    );

    // A write built on an older read doesn't bring the user's mark.
    let written = write(&conflicted.json, &mine).await;
    assert!(
        matches!(written, Ok(SwapWrite::Written { .. })),
        "{written:?}"
    );
    let settled = read().await?.ok_or("no record")?;
    let after: Value = serde_json::from_str(&settled.json)?;
    assert_eq!(after["paykit"], Value::Null);

    // The host can't clear the mark, and the user marks the record as it is now.
    let mut marked = after.clone();
    marked["disputed"] = json!(false);
    marked["paykit"] = json!({"attempt_id": null});
    let written = write(&settled.json, &marked).await?;
    let SwapWrite::Written { json: marked } = written else {
        return Err(format!("{written:?}").into());
    };
    let again: Value = serde_json::from_str(&marked)?;
    assert_eq!(again["disputed"], json!(true));
    assert_eq!(again["paykit"], json!({"attempt_id": null}));

    if matches!(end, End::Refused) {
        // The refusal ends nothing: a contract may still come back.
        let mut recovered = again.clone();
        contract(&mut recovered);
        recovered["recovered"] = json!(true);
        let written = write(&marked, &recovered).await;
        assert!(
            matches!(written, Ok(SwapWrite::Written { .. })),
            "{written:?}"
        );
        return Ok(());
    }
    // It is never compacted, but a compacted copy read before replaces it whole.
    let mut compact = again.clone();
    compacted(&mut compact);
    let refused = write(&marked, &compact).await;
    assert!(
        matches!(refused, Err(WalletError::InvalidInput { .. })),
        "{refused:?}"
    );
    for member in ["disputed", "uploaded"] {
        compact[member] = json!(false);
    }
    compact["observed"]["claim_txid"] = Value::Null;
    // One that shows another swap, or another end, replaces nothing.
    for (member, value) in [("dir", json!("submarine")), ("owner_ref", json!("other"))] {
        let mut other = compact.clone();
        other[member] = value;
        let refused = write(&other.to_string(), &other).await?;
        assert!(
            matches!(&refused, SwapWrite::Conflict { member: named } if named == member),
            "{member}: {refused:?}"
        );
    }
    let mut other = compact.clone();
    other["compacted"]["contract"] = Value::Null;
    let refused = write(&other.to_string(), &other).await?;
    assert!(
        matches!(&refused, SwapWrite::Conflict { member } if member == "contract"),
        "{refused:?}"
    );
    for member in ["quote", "commit", "contract"] {
        let mut other = compact.clone();
        other["compacted"][member] = json!(b64(&[9; 32]));
        let refused = write(&other.to_string(), &other).await?;
        assert!(
            matches!(&refused, SwapWrite::Conflict { member: named } if named == member),
            "{member}: {refused:?}"
        );
    }
    let written = write(&compact.to_string(), &compact).await;
    assert!(
        matches!(written, Ok(SwapWrite::Written { .. })),
        "{written:?}"
    );
    let after: Value = serde_json::from_str(&read().await?.ok_or("no record")?.json)?;
    assert!(after["compacted"].is_object());
    assert_ne!(after["disputed"], json!(true));
    assert_eq!(after["uploaded"], json!(false));
    assert_eq!(
        after["observed"]["claim_txid"],
        mine["observed"]["claim_txid"]
    );
    Ok(())
}

/// After a provider loss, the compacted copy the host read before replaces an upload, marked or
/// not, whole, also one with no contract, and the host marks none disputed.
async fn compacted_over_upload(world: &World, before: Option<fn(&mut Value)>) -> TestResult {
    let (wallet, provider, ..) = lost_wallet(world, before).await?;
    upload(&wallet).await;
    let read = || wallet.swap_read_record(pubky_id(&provider), QID.into());
    let uploaded = read().await?.ok_or("no record")?;
    assert!(uploaded.upload_current && !uploaded.divergent);
    let mut compact: Value = serde_json::from_str(&uploaded.json)?;
    compact["failed_back"] = json!(true);
    contract(&mut compact);
    compacted(&mut compact);
    // Marked by the first write over it, where it holds a contract.
    if before.is_some() {
        let mut mine: Value = serde_json::from_str(&uploaded.json)?;
        mine["disputed"] = json!(true);
        mine["observed"]["claim_txid"] = json!("cd".repeat(32));
        let written = wallet
            .swap_write_record(Some(uploaded.json), mine.to_string())
            .await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        let marked: Value = serde_json::from_str(&read().await?.ok_or("no record")?.json)?;
        assert_eq!(marked["uploaded"], json!(true));
        assert_ne!(marked["disputed"], json!(true));
    }
    let written = wallet
        .swap_write_record(Some(compact.to_string()), compact.to_string())
        .await?;
    assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
    let after: Value = serde_json::from_str(&read().await?.ok_or("no record")?.json)?;
    if before.is_some() {
        compact["observed"]["claim_txid"] = json!("cd".repeat(32));
    }
    assert_eq!(after, compact);
    Ok(())
}

#[test]
fn test_swap_record_compacted_copy_replaces_an_upload() {
    run(Backend::Scripted, async |world: &World| {
        compacted_over_upload(world, Some(contract)).await
    });
}

#[test]
fn test_swap_record_compacted_copy_replaces_an_upload_with_no_contract() {
    run(Backend::Scripted, async |world: &World| {
        compacted_over_upload(world, None).await
    });
}

/// A compacted copy that a first try dropped as stale is no compacted copy on the next one: the
/// record another app marked disputed meanwhile keeps its mark, and the end the copy showed
/// fails no payment.
async fn stale_compaction_goes_again(world: &World) -> TestResult {
    let scopes = || WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (one, owner) = wallet_with(world, "twin", scopes(), true).await?;
    let (other, _) = wallet_with(world, "twin", scopes(), false).await?;
    let provider = world.identity("provider")?.public();
    let mut first: Value =
        serde_json::from_str(&record(&one, provider, owner, world.now_ms()).await?)?;
    first["paykit"] = Value::Null;
    one.swap_commit(pubky_id(&provider), commit_body(), first.to_string(), None)
        .await?;
    put_past_rules(&one, provider, contract).await?;
    let read = || one.swap_read_record(pubky_id(&provider), QID.into());
    let live = read().await?.ok_or("no record")?;
    let mut compact: Value = serde_json::from_str(&live.json)?;
    compact["unfunded"] = json!(true);
    compacted(&mut compact);

    // The first try finds the live record, which isn't final; the other app's write lands first.
    world.hold_back_next("POST", "/ops");
    let meanwhile = async {
        while world.held_back_now() < 1 {
            tokio::task::yield_now().await;
        }
        let marked = put_past_rules(&other, provider, |record| {
            record["disputed"] = json!(true);
            record["uploaded"] = json!(true);
        })
        .await;
        world.let_go();
        marked
    };
    let (written, marked) = tokio::join!(
        one.swap_write_record(Some(compact.to_string()), compact.to_string()),
        meanwhile
    );
    marked?;
    assert!(
        matches!(written, Ok(SwapWrite::Written { .. })),
        "{written:?}"
    );
    let kept: Value = serde_json::from_str(&read().await?.ok_or("no record")?.json)?;
    assert!(kept["compacted"].is_null() && !kept["contract"].is_null());
    assert_eq!(kept["unfunded"], json!(true));
    assert_eq!(kept["disputed"], json!(true));
    assert_eq!(kept["uploaded"], json!(true));
    Ok(())
}

#[test]
fn test_swap_record_stale_compaction_that_conflicts_keeps_the_mark() {
    run(Backend::Scripted, stale_compaction_goes_again);
}

/// Compacts `record`, final since then.
fn compacted(record: &mut Value) {
    let hashed = |text: &Value| {
        let bytes = text.as_str().and_then(|text| unb64(text).ok());
        bytes.map(|bytes| b64(&hash(&bytes)))
    };
    record["compacted"] = json!({"quote": hashed(&record["quote"]),
        "commit": hashed(&record["commit"]["msg"]),
        "contract": hashed(&record["contract"]["msg"]),
        "refusal": null, "valid_until": 1, "amount_sat": "20000",
        "payment_hash": "00".repeat(32), "provider_pubkey": null, "lock": null});
    for member in ["quote", "commit", "contract", "refusal"] {
        record[member] = Value::Null;
    }
    record["final_at"] = json!("2026-12-18T11:00:00.000Z");
}

/// What the laptop's own copy shows of the swap's end.
#[derive(Clone, Copy)]
enum End {
    None,
    Unfunded,
    /// A timeout from before any mark, which any write undoes.
    Timeout,
    /// A timeout the swap became final on after the mark.
    TimedOut,
    Refused,
    Compacted,
    /// None, and another device's write drops the copies while the laptop's is on its way: one
    /// that leaves them unmarked, or one that keeps an earlier mark and an end set after it.
    Crossed {
        marked: bool,
    },
}

#[test]
fn test_swap_record_write_over_conflicting_copies_undoes_a_timeout() {
    run(Backend::Scripted, async |world: &World| {
        conflicting_copies(world, End::Timeout).await
    });
}

#[test]
fn test_swap_record_write_over_conflicting_copies_marks_it() {
    run(Backend::Scripted, async |world: &World| {
        conflicting_copies(world, End::None).await
    });
}

#[test]
fn test_swap_record_write_marks_the_copies_that_another_one_dropped_meanwhile() {
    for marked in [false, true] {
        run(Backend::Scripted, async move |world: &World| {
            conflicting_copies(world, End::Crossed { marked }).await
        });
    }
}

#[test]
fn test_swap_record_write_over_conflicting_copies_takes_back_an_end() {
    run(Backend::Scripted, async |world: &World| {
        conflicting_copies(world, End::Unfunded).await
    });
}

#[test]
fn test_swap_record_write_over_conflicting_copies_takes_back_a_final_timeout() {
    run(Backend::Scripted, async |world: &World| {
        conflicting_copies(world, End::TimedOut).await
    });
}

#[test]
fn test_swap_record_write_over_conflicting_copies_takes_back_a_refusal() {
    run(Backend::Scripted, async |world: &World| {
        conflicting_copies(world, End::Refused).await
    });
}

#[test]
fn test_swap_record_write_over_conflicting_copies_keeps_a_compacted_one() {
    run(Backend::Scripted, async |world: &World| {
        conflicting_copies(world, End::Compacted).await
    });
}

/// Writes `change` over the record read now, expecting it refused for `member`.
async fn awaits(
    wallet: &NativeWallet,
    provider: [u8; 32],
    member: &str,
    change: impl FnOnce(&mut Value),
) -> TestResult {
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?;
    let mut mine: Value = serde_json::from_str(&read.json)?;
    change(&mut mine);
    let written = wallet
        .swap_write_record(Some(read.json), mine.to_string())
        .await?;
    assert_eq!(
        written,
        SwapWrite::AwaitsRecovery {
            member: member.into()
        }
    );
    Ok(())
}

async fn contractless_upload(world: &World) -> TestResult {
    let (wallet, provider, host, app_id) = lost_wallet(world, None).await?;
    upload(&wallet).await;

    // Recovery asks the provider first; the request is kept beside its hold, for a refusal to
    // be recorded with it, also after a restart (Section 6, `refusal`).
    let status = wallet
        .swap_request_status(pubky_id(&provider), QID.into())
        .await?;
    wallet.shutdown().await?;
    let wallet = host.load(app_id).await?;
    let held = wallet.swap_held().await?;
    let request = held
        .iter()
        .find(|h| h.hash == status.hash)
        .ok_or("request not held")?;
    let kept: KeptMessage = serde_json::from_str(request.kept.as_deref().ok_or("not kept")?)?;
    kept.check()?;
    assert_eq!(kept.accepted_at, None);
    let msg: Value = serde_json::from_slice(&unb64(&kept.msg)?)?;
    assert_eq!(msg["kind"], "swap.status_request");
    assert_eq!(msg["body"]["quote_id"], QID);
    assert!(held
        .iter()
        .any(|h| h.kind == SwapHeldKind::Commit && h.kept.is_none()));

    // Before recovery, the record takes no status, final_at, refusal or plain contract
    // (Section 6, "Several devices").
    awaits(&wallet, provider, "detail", in_transit).await?;
    awaits(&wallet, provider, "refusal", |r| {
        r["refusal"] = json!({"message": r["commit"].clone(), "request": kept_json(&kept)});
    })
    .await?;
    awaits(&wallet, provider, "contract", |r| {
        r["contract"] = r["commit"].clone();
    })
    .await?;
    awaits(&wallet, provider, "final_at", |r| {
        r["final_at"] = json!("2026-12-18T12:00:06.000Z");
    })
    .await?;
    // A write the merge leaves with no change of its own doesn't make the record live.
    awaits(&wallet, provider, "uploaded", |_| {}).await?;

    // The user confirms the swap never ran; then the record may be final, and still takes a
    // contract recovered later.
    let resolved = write_change(&wallet, provider, |r| r["user_resolved"] = json!(true)).await?;
    assert!(resolved.user_resolved && resolved.uploaded);
    awaits(&wallet, provider, "detail", in_transit).await?;
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?;
    let mut mine: Value = serde_json::from_str(&read.json)?;
    mine["final_at"] = json!("2026-12-18T12:00:06.000Z");
    let SwapWrite::Written { .. } = wallet
        .swap_write_record(Some(read.json), mine.to_string())
        .await?
    else {
        return Err("final_at wasn't written".into());
    };
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?;
    let mut mine: Value = serde_json::from_str(&read.json)?;
    mine["contract"] = mine["commit"].clone();
    mine["recovered"] = json!(true);
    let SwapWrite::Written { json } = wallet
        .swap_write_record(Some(read.json), mine.to_string())
        .await?
    else {
        return Err("the recovered contract wasn't written".into());
    };
    let recovered: SwapRecord = serde_json::from_str(&json)?;
    assert!(recovered.contract.is_some() && recovered.recovered == Some(true));
    Ok(())
}

fn kept_json(kept: &KeptMessage) -> Value {
    serde_json::to_value(kept).unwrap_or_default()
}

fn final_without_contract(record: &mut Value) {
    record["final_at"] = json!("2026-12-18T12:00:04.000Z");
}

async fn recovered_contract(world: &World) -> TestResult {
    // A contract recovered first makes the record a live write again: other changes follow.
    // One final with no contract before the loss takes it too, no longer final.
    let (wallet, provider, ..) = lost_wallet(world, Some(final_without_contract)).await?;
    upload(&wallet).await;
    awaits(&wallet, provider, "state", |r| {
        r["contract"] = r["commit"].clone();
        r["recovered"] = json!(true);
        r["state"] = json!("in_transit");
        r["state_at"] = json!("2026-12-18T12:00:05.000Z");
    })
    .await?;
    let written = write_change(&wallet, provider, |r| {
        r["contract"] = r["commit"].clone();
        r["recovered"] = json!(true);
    })
    .await?;
    assert!(written.uploaded && written.recovered == Some(true));
    assert!(written.final_at.is_none());
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?;
    let mut mine: Value = serde_json::from_str(&read.json)?;
    in_transit(&mut mine);
    assert!(matches!(
        wallet
            .swap_write_record(Some(read.json), mine.to_string())
            .await?,
        SwapWrite::Written { .. }
    ));
    Ok(())
}

async fn corrupt_held(world: &World) -> TestResult {
    let (wallet, owner) = wallet(world, "corrupter", true).await?;
    let provider = world.identity("provider")?.public();
    let record = record(&wallet, provider, owner, world.now_ms()).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_body(), record, None)
        .await?;
    let hash = wallet
        .swap_held()
        .await?
        .first()
        .ok_or("no held slot")?
        .hash
        .clone();
    // A take for a hash nothing holds writes nothing.
    assert!(matches!(
        wallet.swap_take("09".repeat(32), SwapRole::Contract).await,
        Err(WalletError::InvalidInput { .. })
    ));
    let key = format!("held/{hash}").into_bytes();
    let slot = wallet
        .with_wallet({
            let key = key.clone();
            move |app| Box::pin(async move { Ok(app.app().protocol_get(PROTOCOL, &key).await?) })
        })
        .await?
        .ok_or("no slot value")?;
    let mut bad_provider: Value = serde_json::from_slice(&slot)?;
    bad_provider["provider"] = json!(b64(&[7; 16]));
    // A released slot is deleted, never emptied, and a provider is a whole key: either
    // otherwise is a corrupt store.
    for value in [Vec::new(), serde_json::to_vec(&bad_provider)?] {
        let key = key.clone();
        wallet
            .with_wallet(move |app| {
                Box::pin(async move {
                    app.app_mut()
                        .protocol_commit(PROTOCOL, &[LocalWrite::Put { key, value }])
                        .await?;
                    Ok(())
                })
            })
            .await?;
        assert!(wallet.swap_held().await.is_err());
    }
    // A request kept that doesn't parse is a corrupt store too.
    wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                app.app_mut()
                    .protocol_commit(
                        PROTOCOL,
                        &[
                            LocalWrite::Put { key, value: slot },
                            LocalWrite::Put {
                                key: format!("sent/{hash}").into_bytes(),
                                value: b"{}".to_vec(),
                            },
                        ],
                    )
                    .await?;
                Ok(())
            })
        })
        .await?;
    assert!(wallet.swap_held().await.is_err());
    Ok(())
}

/// A Dispatch that drops chain stubs behind a checkpoint once three may go, holding them for
/// a cursor only a minute (Dispatch wire 7.4.4 "Checkpoints"), so an app behind them
/// continues unverified while what it queued is still within its delivery deadline.
fn small_retention() -> pubky_dispatch::limits::Limits {
    pubky_dispatch::limits::Limits {
        checkpoint_behind: 3,
        retention_per_request: 8,
        cursor_hold_ms: 60_000,
        ..pubky_dispatch::limits::Limits::default()
    }
}

/// The swap messages of `wallet` that a restore still holds, and those queued, each in order.
pub(super) async fn swap_queue(wallet: &NativeWallet) -> Res<(Vec<String>, Vec<String>)> {
    Ok(wallet
        .with_wallet(|app| {
            Box::pin(async move {
                let all = app.app().queued_messages(PROTOCOL).await?;
                let mut held = Vec::new();
                for queued in &all {
                    if crate::swap_requests::from_restore(app, queued).await? {
                        held.push(queued.msg_id.clone());
                    }
                }
                let mut queued: Vec<String> = all.into_iter().map(|q| q.msg_id).collect();
                held.sort();
                queued.sort();
                Ok((held, queued))
            })
        })
        .await?)
}

/// The message IDs of `wallet`'s held swap requests, in queue order.
async fn held_requests(wallet: &NativeWallet) -> Res<Vec<String>> {
    Ok(wallet
        .with_wallet(|app| {
            Box::pin(async move {
                Ok(app
                    .app()
                    .queued_messages(PROTOCOL)
                    .await?
                    .into_iter()
                    .filter(|queued| queued.kind != "swap.commit" && queued.held)
                    .map(|queued| queued.msg_id)
                    .collect())
            })
        })
        .await?)
}

/// A wallet that runs Paykit and `swap`, whose backup holds a swap commit and two swap
/// requests and a position behind a checkpoint, is restored: its continuity is
/// unverified. The first confirmed
/// end, `swap`'s when `swap_first`, else Paykit's, ends it for both; the other, made after,
/// still settles what the restore held of its own messages. In either order nothing stays
/// held and nothing is queued twice (`specs/swap/spec.md` Section 9.3; Dispatch spec 8.3,
/// 12.4).
/// A wallet that runs `swap`, beside the user's phone, queues a swap commit and two swap
/// requests, is backed up and restored on a new host, which receives. With `gap`, the phone
/// wrote on behind a checkpoint first, so the restored wallet continues unverified. Returns
/// the restored wallet with its host and the host's directory, the phone, the commit and the two requests,
/// sorted.
async fn restored_swap_wallet(
    world: &World,
    gap: bool,
) -> Res<(Restored, Arc<NativeWallet>, String, Vec<String>)> {
    use pubky_dispatch_client::app::OutgoingMessage;
    let name = "gapper";
    let swap_scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (wallet, _) = wallet_on(world, name, swap_scopes, Some(small_retention())).await?;
    let phone_scopes = WalletScopes {
        pay: true,
        contacts: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (phone, _) = wallet_with(world, name, phone_scopes, false).await?;
    // The other app writes on; once the cursor hold passed, the stubs after the wallet's
    // last read go behind a checkpoint.
    for n in 1..=if gap { 6u8 } else { 0 } {
        let peer = world.identity(&format!("peer{n}"))?.public();
        phone.keep_peer(peer.into()).await?;
        phone.receive_and_look_up().await?;
        world.advance_ms(1_000);
    }
    if gap {
        world.advance_ms(120_000);
        phone
            .keep_peer(world.identity("peer7")?.public().into())
            .await?;
        phone.receive_and_look_up().await?;
    }
    // The wallet, idle since its last read, queues a swap commit and two requests and is
    // backed up: the backup's position lies behind the checkpoint, and nothing it holds is
    // past its delivery deadline.
    let provider = world.identity("provider")?.public();
    let commit = wallet
        .with_wallet(move |app| {
            Box::pin(async move {
                let commit = OutgoingMessage::new(provider, "swap.commit", serde_json::Map::new());
                Ok(app.app_mut().queue(commit).await?)
            })
        })
        .await?;
    let status = wallet
        .swap_request_status(pubky_id(&provider), QID.into())
        .await?
        .msg_id;
    let list = wallet
        .swap_request_list(pubky_id(&provider), None, None, true)
        .await?
        .msg_id;
    let app_id = wallet.app_id().await?;
    let backup = wallet.backup().await?;
    wallet.shutdown().await?;

    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::open(dir.path(), world.clock().clone()));
    let restored_host = host(world, dir.path(), account);
    let restored = restored_host.restore(app_id, backup).await?;
    for _ in 0..4 {
        receive(&restored).await?;
        let behind = restored
            .with_wallet(|app| Box::pin(async move { Ok(app.app().chain_gap()) }))
            .await?;
        if behind || !gap {
            break;
        }
    }
    assert_eq!(
        restored
            .with_wallet(|app| Box::pin(async move { Ok(app.app().chain_gap()) }))
            .await?,
        gap
    );
    let mut requests = vec![status, list];
    requests.sort();
    Ok(((restored, (restored_host, dir)), phone, commit, requests))
}

/// A restored wallet, with its host and the directory the host keeps its files in, which
/// live as long.
type Restored = (Arc<NativeWallet>, (Arc<WalletHost>, tempfile::TempDir));

/// The restored wallet's queue is as both finishes leave it: reconcile mode over with
/// the continuity, nothing the restore held, each request queued once, the commit gone.
async fn assert_finished(restored: &NativeWallet, commit: &str, requests: &[String]) -> TestResult {
    assert!(!restored.restore_state().await?.reconciling);
    assert!(
        !restored
            .with_wallet(|app| Box::pin(async move { Ok(app.app().chain_gap()) }))
            .await?
    );
    let (held, queued) = swap_queue(restored).await?;
    assert!(held.is_empty(), "{held:?}");
    assert_eq!(queued, requests);
    assert!(!queued.iter().any(|id| id == commit));
    Ok(())
}

/// `restored`, shut down and opened again by `host` on a store that `fault` makes fail, given
/// the message IDs of the held swap requests in queue order.
async fn failing_store(
    host: &WalletHost,
    restored: Arc<NativeWallet>,
    fault: impl FnOnce(&FaultStore, &[String]),
) -> Res<Arc<NativeWallet>> {
    let app_id = restored.app_id().await?;
    let held = held_requests(&restored).await?;
    restored.shutdown().await?;
    let id = crate::fixed(app_id, "app_id")?;
    let slot = std::sync::Mutex::new(None);
    let faulty = host
        .open_wallet(id, async |mut env| {
            let store = Arc::new(FaultStore::new(env.store.store().clone(), Fault::None));
            *slot.lock().unwrap() = Some(Arc::clone(&store));
            env.store = StoreHandle::new(store);
            Ok(load_app(host, env, id).await?)
        })
        .await?;
    let store = slot
        .lock()
        .unwrap()
        .take()
        .ok_or("the wallet opened no store")?;
    fault(&store, &held);
    // The wallet keeps its own handle: the store is released when the wallet shuts down.
    drop(store);
    Ok(faulty)
}

/// Finish both protocols of a restored `swap` wallet with no user step, in either order.
async fn finishes_in_either_order(world: &World, swap_first: bool) -> TestResult {
    let ((restored, _dir), phone, commit, requests) = restored_swap_wallet(world, false).await?;
    let (held, _) = swap_queue(&restored).await?;
    assert_eq!(held, requests);
    if !swap_first {
        finish(&restored).await?;
        assert!(
            restored.restore_state().await?.reconciling,
            "swap's part waits"
        );
    }
    assert!(matches!(
        restored.finish_swap_reconciliation().await?,
        ReconciliationFinish::Done { report: None }
    ));
    if swap_first {
        assert!(
            restored.restore_state().await?.reconciling,
            "Paykit's part waits"
        );
        finish(&restored).await?;
    }
    assert!(!restored.restore_state().await?.reconciling);
    let (held, queued) = swap_queue(&restored).await?;
    assert!(held.is_empty(), "{held:?}");
    assert_eq!(queued, requests);
    assert!(!queued.contains(&commit));
    restored.shutdown().await?;
    phone.shutdown().await?;
    Ok(())
}

#[test]
fn test_swap_finish_after_paykit_with_no_user_step() {
    run(Backend::Scripted, async |world: &World| {
        finishes_in_either_order(world, false).await
    });
}

#[test]
fn test_swap_finish_before_paykit_with_no_user_step() {
    run(Backend::Scripted, async |world: &World| {
        finishes_in_either_order(world, true).await
    });
}

/// One protocol's finish, then a stop and a reopen, then the other's: the reopened wallet
/// finishes the other part and the mode, with nothing held and each request queued once.
async fn finishes_across_a_reopen(world: &World, swap_first: bool) -> TestResult {
    let ((restored, (restored_host, _dir)), phone, commit, requests) =
        restored_swap_wallet(world, false).await?;
    let app_id = restored.app_id().await?;
    if swap_first {
        assert!(matches!(
            restored.finish_swap_reconciliation().await?,
            ReconciliationFinish::Done { .. }
        ));
    } else {
        finish(&restored).await?;
    }
    restored.shutdown().await?;
    let reopened = restored_host.load(app_id).await?;
    assert!(reopened.restore_state().await?.reconciling);
    if !swap_first {
        receive(&reopened).await?;
        assert!(matches!(
            reopened.finish_swap_reconciliation().await?,
            ReconciliationFinish::Done { .. }
        ));
    } else {
        finish(&reopened).await?;
    }
    assert_finished(&reopened, &commit, &requests).await?;
    reopened.shutdown().await?;
    phone.shutdown().await?;
    Ok(())
}

#[test]
fn test_swap_finish_paykit_first_across_a_reopen() {
    run(Backend::Scripted, async |world: &World| {
        finishes_across_a_reopen(world, false).await
    });
}

#[test]
fn test_swap_finish_swap_first_across_a_reopen() {
    run(Backend::Scripted, async |world: &World| {
        finishes_across_a_reopen(world, true).await
    });
}

#[test]
fn test_swap_finish_before_a_read_waits_and_keeps_the_held_messages() {
    // Reopened and not yet read, the swap's finish waits and changes nothing: what the
    // restore held of the swap's stays held and queued. After a receive it ends the swap's
    // part and settles them (Dispatch spec 12.4).
    run(Backend::Scripted, async |world: &World| {
        let ((restored, (restored_host, _dir)), phone, commit, requests) =
            restored_swap_wallet(world, false).await?;
        let app_id = restored.app_id().await?;
        restored.shutdown().await?;
        let reopened = restored_host.load(app_id).await?;
        let before = swap_queue(&reopened).await?;
        assert_eq!(before.0, requests);
        for _ in 0..2 {
            assert!(matches!(
                reopened.finish_swap_reconciliation().await?,
                ReconciliationFinish::Later
            ));
            assert_eq!(swap_queue(&reopened).await?, before);
        }
        finish(&reopened).await?;
        assert!(matches!(
            reopened.finish_swap_reconciliation().await?,
            ReconciliationFinish::Done { .. }
        ));
        assert_finished(&reopened, &commit, &requests).await?;
        reopened.shutdown().await?;
        phone.shutdown().await?;
        Ok(())
    });
}

#[test]
fn test_swap_finish_stopped_at_the_first_release_finishes_on_reopen() {
    // The swap's finish ends its part first, the last one here, and is stopped at the first
    // message it releases: reconcile mode is over with the messages still held. Reopened, the
    // same call settles them and answers `Done` (Dispatch spec 12.4).
    run(Backend::Scripted, async |world: &World| {
        let ((restored, (restored_host, _dir)), phone, commit, requests) =
            restored_swap_wallet(world, false).await?;
        let app_id = restored.app_id().await?;
        let faulty = failing_store(&restored_host, restored, |store, held| {
            // The write that releases the first request the restore holds.
            store.fail_put_once(format!("out/{}", held[0]).as_bytes());
        })
        .await?;
        finish(&faulty).await?;
        assert!(faulty.restore_state().await?.reconciling);
        let stopped = faulty.finish_swap_reconciliation().await;
        assert!(stopped.is_err(), "the release went through");
        faulty.shutdown().await?;
        let reopened = restored_host.load(app_id).await?;
        assert!(!reopened.restore_state().await?.reconciling);
        assert_eq!(swap_queue(&reopened).await?.0, requests);
        assert!(matches!(
            reopened.finish_swap_reconciliation().await?,
            ReconciliationFinish::Done { report: None }
        ));
        assert_finished(&reopened, &commit, &requests).await?;
        reopened.shutdown().await?;
        phone.shutdown().await?;
        Ok(())
    });
}

#[test]
fn test_swap_finishes_end_an_unverified_continuity() {
    // The two finishes end reconcile mode and the gap with it, asking nothing (Dispatch spec
    // 8.3).
    run(Backend::Scripted, async |world: &World| {
        let ((restored, _dir), phone, commit, requests) = restored_swap_wallet(world, true).await?;
        let mut reads = 0;
        while !matches!(
            restored.finish_reconciliation().await?,
            ReconciliationFinish::Done { .. }
        ) {
            reads += 1;
            assert!(reads < 8, "Paykit's finish never ended its part");
            restored.receive_and_look_up().await?;
        }
        assert!(restored.restore_state().await?.reconciling);
        assert!(matches!(
            restored.finish_swap_reconciliation().await?,
            ReconciliationFinish::Done { .. }
        ));
        assert_finished(&restored, &commit, &requests).await?;
        restored.shutdown().await?;
        phone.shutdown().await?;
        Ok(())
    });
}

#[test]
fn test_swap_contractless_upload_takes_only_recovery_writes() {
    run(Backend::Scripted, contractless_upload);
}

#[test]
fn test_swap_recovered_contract_makes_the_record_live() {
    run(Backend::Scripted, recovered_contract);
}

#[test]
fn test_swap_held_refuses_corrupt_slots() {
    run(Backend::Scripted, corrupt_held);
}

#[test]
fn test_swap_commit_writes_the_reply_grant_every_time() {
    run(Backend::Scripted, reply_grant_every_commit);
}

#[test]
fn test_swap_record_writes_that_conflict_go_again() {
    run(Backend::Scripted, concurrent_writes_retry);
}

#[test]
fn test_swap_record_write_over_an_upload_marks_it() {
    run(Backend::Scripted, write_over_upload);
}

#[test]
fn test_swap_record_write_before_its_upload_marks_it() {
    run(Backend::Scripted, write_before_upload);
}

#[test]
fn test_swap_record_write_over_an_uploaded_timeout_is_not_final() {
    run(Backend::Scripted, timeout_over_upload);
}

#[test]
fn test_swap_commit_records_before_it_queues_and_holds_its_answers() {
    run(Backend::Scripted, commit_and_record);
}

#[test]
fn test_swap_record_writes_merge_on_newer_versions() {
    run(Backend::Scripted, record_writes_merge);
}

#[test]
fn test_swap_calls_refused_without_swap() {
    run(Backend::Scripted, refusals);
}

/// A wallet with a committed swap whose record `change` edits asks for its state, and another
/// own app removes the provider's grant; the wallet is restored from the backup taken before
/// that and finishes. Returns whether the request is still queued, and whether the provider
/// holds a grant again.
async fn settled_request(world: &World, change: fn(&mut Value)) -> Res<(bool, bool)> {
    settled_after(world, change, Case::default()).await
}

/// What [`settled_after`] does besides.
#[derive(Default)]
struct Case {
    /// The request was answered before the backup.
    answered: bool,
    /// The user blocks the provider after the restore.
    blocked: bool,
    /// The wallet asks again once the record is written.
    asked_again: bool,
    /// A late lockup then reopens the swap, which ends again with the same contract.
    ended_again: bool,
    /// The Dispatch first answers the reads of the record as it stood before the record.
    answered_from_before: bool,
}

/// A transport that, while `on`, answers each read of one record as the Dispatch stood before
/// it held any: none there, under `head`, the first the Dispatch gave. The app has seen the
/// record since, so such an answer says nothing of it now (Dispatch spec 10.3).
struct BeforeTheRecord {
    inner: Arc<dyn Transport>,
    service_secret: [u8; 32],
    head: Arc<Mutex<Option<String>>>,
    on: AtomicBool,
}

impl Transport for BeforeTheRecord {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        let earlier = self.on.load(Ordering::SeqCst)
            && request.method == "GET"
            && request.path_and_query.contains("/records/");
        Box::pin(async move {
            let mut response = self.inner.send(request.clone()).await?;
            if earlier {
                response.status = 404;
                response.body = br#"{"code":"not_found","message":"no record"}"#.to_vec();
                let shown = response
                    .headers
                    .iter_mut()
                    .find(|h| h.name.eq_ignore_ascii_case(header::HEAD))
                    .unwrap();
                shown.value = self.head.lock().unwrap().clone().unwrap();
                sign_again(self.service_secret, &request, &mut response);
            }
            Ok(response)
        })
    }
}

/// [`settled_request`], as `case` says.
async fn settled_after(world: &World, change: fn(&mut Value), case: Case) -> Res<(bool, bool)> {
    let first_head = Arc::new(Mutex::new(None));
    let seen = first_head.clone();
    world.distort(move |_, response| {
        if let Some(head) = response.header(header::HEAD) {
            seen.lock().unwrap().get_or_insert_with(|| head.to_owned());
        }
    });
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (wallet, owner) = wallet_with(world, "settler", scopes, true).await?;
    let provider = world.identity("provider")?.public();
    let first = record(&wallet, provider, owner, world.now_ms()).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_body(), first, None)
        .await?;
    let mut sent = wallet
        .swap_request_status(pubky_id(&provider), QID.into())
        .await?;
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?
        .json;
    let mut mine: Value = serde_json::from_str(&read)?;
    change(&mut mine);
    wallet
        .swap_write_record(Some(read), mine.to_string())
        .await?;
    if case.asked_again {
        sent = wallet
            .swap_request_status(pubky_id(&provider), QID.into())
            .await?;
    }
    if case.ended_again {
        for change in [
            (|record: &mut Value| {
                record["observed"]["funding_txid"] = json!("ab".repeat(32));
                record["unfunded"] = json!(false);
                record["timed_out"] = json!(false);
                record["final_at"] = Value::Null;
            }) as fn(&mut Value),
            |record| {
                assert!(record["final_at"].is_null(), "the lockup reopened the swap");
                record["final_at"] = json!("2100-01-02T00:00:00.000Z");
            },
        ] {
            let read = wallet
                .swap_read_record(pubky_id(&provider), QID.into())
                .await?
                .ok_or("no record")?
                .json;
            let mut mine: Value = serde_json::from_str(&read)?;
            change(&mut mine);
            wallet
                .swap_write_record(Some(read), mine.to_string())
                .await?;
        }
    }
    if case.answered {
        // The slot of an answer the host has taken stays, empty.
        wallet
            .swap_take(sent.hash.clone(), SwapRole::Answer)
            .await?;
    }
    let app_id = wallet.app_id().await?;
    let backup = wallet.backup().await?;
    prune(&wallet, provider).await?;
    wallet.shutdown().await?;

    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::open(dir.path(), world.clock().clone()));
    let mut restored_host =
        Arc::into_inner(host(world, dir.path(), account)).ok_or("unique host handle")?;
    let before = Arc::new(BeforeTheRecord {
        inner: restored_host.transport.clone(),
        // Both backends sign every answer of a Dispatch with the key seeded from its origin.
        service_secret: Seeds::default().seed("service/https://settler.payments.test"),
        head: first_head,
        on: AtomicBool::new(false),
    });
    restored_host.transport = before.clone();
    let restored_host = Arc::new(restored_host);
    let restored = restored_host.restore(app_id, backup).await?;
    receive(&restored).await?;
    assert!(swap_queue(&restored).await?.0.contains(&sent.msg_id));
    if case.blocked {
        restored.block(provider.into()).await?;
    }
    if case.answered_from_before {
        // The finish leaves the request held by the restore.
        before.on.store(true, Ordering::SeqCst);
        let unread = restored.finish_swap_reconciliation().await.err();
        assert!(
            matches!(unread, Some(WalletError::RetryLater { .. })),
            "{unread:?}"
        );
        assert!(swap_queue(&restored).await?.0.contains(&sent.msg_id));
        before.on.store(false, Ordering::SeqCst);
    }
    assert!(matches!(
        restored.finish_swap_reconciliation().await?,
        ReconciliationFinish::Done { .. }
    ));
    if case.answered_from_before {
        // Settled, it still goes with no flush that can't tell whether it needs the grant.
        before.on.store(true, Ordering::SeqCst);
        restored.flush().await?;
        assert!(waits(&restored, &sent.msg_id).await?);
        assert!(!reply_granted(&restored, provider).await?);
        before.on.store(false, Ordering::SeqCst);
    }
    let (held, queued) = swap_queue(&restored).await?;
    assert!(held.is_empty(), "{held:?}");
    // Nothing the outbox does later adds a grant.
    restored.flush().await?;
    let granted = reply_granted(&restored, provider).await?;
    restored.shutdown().await?;
    Ok((queued.contains(&sent.msg_id), granted))
}

pub(super) fn funded(record: &mut Value) {
    contract(record);
    record["funding_started"] = json!(true);
}

fn failed_back(record: &mut Value) {
    funded(record);
    record["failed_back"] = json!(true);
}

/// A contract whose time to fund passed with no funding started.
fn never_funded(record: &mut Value) {
    contract(record);
    record["contract"]["accepted_at"] = json!("2020-01-01T00:00:00.000Z");
}

fn finished(record: &mut Value) {
    funded(record);
    record["final_at"] = json!("2100-01-01T00:00:00.000Z");
}

#[test]
fn test_swap_finish_grants_again_only_for_a_swap_that_needs_the_provider() {
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(settled_request(world, funded).await?, (true, true));
        Ok(())
    });
}

/// A swap whose record `change` edits, and its claim, which the phone attempts and the restored
/// wallet reads, with the attempt open or, when `settled`, recorded done. The Dispatch then
/// deletes the claim, and the phone starts it anew with an attempt that fails. Returns whether a
/// request the wallet makes then, while it still reconciles, has the provider's grant written.
async fn granted_on_a_claim_started_anew(
    world: &World,
    change: fn(&mut Value),
    settled: bool,
) -> Res<bool> {
    let scopes = || WalletScopes {
        pay: true,
        swap: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (wallet, owner) = wallet_with(world, "driver", scopes(), true).await?;
    let (phone, _) = wallet_with(world, "driver", scopes(), false).await?;
    let provider = world.identity("provider")?.public();
    let first = record(&wallet, provider, owner, world.now_ms()).await?;
    wallet
        .swap_commit(pubky_id(&provider), commit_body(), first, None)
        .await?;
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?
        .json;
    let mut mine: Value = serde_json::from_str(&read)?;
    change(&mut mine);
    wallet
        .swap_write_record(Some(read), mine.to_string())
        .await?;
    let app_id = wallet.app_id().await?;
    let backup = wallet.backup().await?;
    prune(&wallet, provider).await?;
    wallet.shutdown().await?;
    let dir = tempfile::tempdir()?;
    let account = Arc::new(Account::open(dir.path(), world.clock().clone()));
    let restored_host = host(world, dir.path(), account);
    let restored = restored_host.restore(app_id, backup).await?;
    restored.receive().await?;

    let input = collection::claim_input(&provider, &uuid_bytes(QID).ok_or("a quote ID")?);
    let pinned = world.now_ms() + 60 * 60 * 1_000;
    let write = |op: ClaimOp| OpBatch::new().op(op.kind());
    let key = phone
        .lend(async |app| -> Res<[u8; 32]> {
            let key = app.app().blind(&input);
            let app = app.app_mut();
            app.submit_batch(write(ClaimOp::attempt(key, 0, [1; 16], 300, Some(pinned))))
                .await?;
            if settled {
                let done = ClaimOp::done(key, 1, [1; 16], Basis::Owner, Some([2; 32]))?;
                app.submit_batch(write(done)).await?;
            }
            Ok(key)
        })
        .await??;
    let seen = restored
        .lend(async |app| app.app_mut().read_claim(&key).await)
        .await??;
    assert_eq!(
        seen.ok_or("no claim")?.view.status,
        if settled {
            ClaimStatus::Settled
        } else {
            ClaimStatus::Attempting
        }
    );
    phone
        .lend(async |app| -> TestResult {
            if !settled {
                let done = ClaimOp::done(key, 1, [1; 16], Basis::Owner, Some([2; 32]))?;
                app.app_mut().submit_batch(write(done)).await?;
            }
            world.advance_ms(60 * 60 * 1_000 + RECONCILIATION_MS + 1_000);
            assert!(app.app_mut().read_claim(&key).await?.is_none());
            for op in [
                ClaimOp::attempt(key, 0, [3; 16], 300, None),
                ClaimOp::failed(key, 1, [3; 16]),
            ] {
                app.app_mut().submit_batch(write(op)).await?;
            }
            Ok(())
        })
        .await??;

    let sent = restored
        .swap_request_status(pubky_id(&provider), QID.into())
        .await?;
    restored.flush().await?;
    assert!(!waits(&restored, &sent.msg_id).await?);
    let granted = reply_granted(&restored, provider).await?;
    restored.shutdown().await?;
    phone.shutdown().await?;
    Ok(granted)
}

#[test]
fn test_swap_claim_started_anew_keeps_the_doubt_of_the_attempt_before_it() {
    // The payment failed back, but the attempt the wallet last saw open may have broadcast a
    // claim, whatever the claim started anew shows: the swap still needs its provider (Section
    // 6, `failed_back`, "Record before revealing"; Dispatch spec 6.3).
    run(Backend::Scripted, async |world: &World| {
        assert!(granted_on_a_claim_started_anew(world, failed_back, false).await?);
        Ok(())
    });
}

#[test]
fn test_swap_claim_started_anew_keeps_the_spend_seen_confirmed_before_it() {
    // The wallet saw the lockup's spend confirmed: the swap needs its provider no more,
    // whatever the claim started anew shows (Section 6, "One driver").
    run(Backend::Scripted, async |world: &World| {
        assert!(!granted_on_a_claim_started_anew(world, funded, true).await?);
        Ok(())
    });
}

#[test]
fn test_swap_finish_releases_without_a_grant_where_nothing_needs_the_provider() {
    // A live record with no contract proves nothing was funded.
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(settled_request(world, |_| {}).await?, (true, false));
        Ok(())
    });
}

#[test]
fn test_swap_finish_grants_nothing_for_a_swap_never_funded_in_time() {
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(settled_request(world, never_funded).await?, (true, false));
        Ok(())
    });
}

#[test]
fn test_swap_finish_grants_again_for_a_swap_still_in_its_time_to_fund() {
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(settled_request(world, contract).await?, (true, true));
        Ok(())
    });
}

#[test]
fn test_swap_finish_withdraws_a_request_from_before_the_swap_became_final() {
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(settled_request(world, finished).await?, (false, false));
        Ok(())
    });
}

#[test]
fn test_swap_finish_keeps_a_request_made_once_the_swap_was_seen_final() {
    // `finished` ends the swap at a time no clock has reached: what counts is that the wallet
    // had seen the end.
    run(Backend::Scripted, async |world: &World| {
        let case = Case {
            asked_again: true,
            ..Default::default()
        };
        assert_eq!(settled_after(world, finished, case).await?, (true, false));
        Ok(())
    });
}

/// The wallet asks once it saw the swap time out; a late lockup may then reopen it.
async fn asked_after_the_timeout(world: &World, ended_again: bool) -> Res<(bool, bool)> {
    let case = Case {
        asked_again: true,
        ended_again,
        ..Default::default()
    };
    settled_after(world, timed_out, case).await
}

#[test]
fn test_swap_finish_keeps_a_request_made_after_the_timeout() {
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(asked_after_the_timeout(world, false).await?, (true, false));
        Ok(())
    });
}

#[test]
fn test_swap_finish_withdraws_a_request_from_before_the_swaps_second_end() {
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(asked_after_the_timeout(world, true).await?, (false, false));
        Ok(())
    });
}

#[test]
fn test_swap_finish_withdraws_a_request_already_answered() {
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(
            settled_after(
                world,
                funded,
                Case {
                    answered: true,
                    ..Default::default()
                }
            )
            .await?,
            (false, false)
        );
        Ok(())
    });
}

#[test]
fn test_swap_finish_releases_a_blocked_providers_request_without_a_grant() {
    run(Backend::Scripted, async |world: &World| {
        assert_eq!(
            settled_after(
                world,
                funded,
                Case {
                    blocked: true,
                    ..Default::default()
                }
            )
            .await?,
            (true, false)
        );
        Ok(())
    });
}

#[test]
fn test_swap_restored_request_waits_for_a_read_that_shows_the_record() {
    // The Dispatch's answer for the swap's record is from before the record, so it says nothing
    // of it now. Taken as no record, it would let the request go with no reply grant.
    run(Backend::Scripted, async |world: &World| {
        let case = Case {
            answered_from_before: true,
            ..Default::default()
        };
        assert_eq!(settled_after(world, funded, case).await?, (true, true));
        Ok(())
    });
}

#[test]
fn test_swap_wallet_stopped_with_a_queued_commit_still_loads() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, _, wallet_host, app_id) = lost_wallet(world, None).await?;
        assert_eq!(swap_queue(&wallet).await?.1.len(), 1);
        wallet
            .with_wallet(|app| {
                Box::pin(async move {
                    app.app_mut().raise_rollback("paykit", "test").await?;
                    Ok(())
                })
            })
            .await?;
        wallet.shutdown().await?;
        let stopped = wallet_host.load(app_id).await?;
        assert!(stopped.restore_state().await?.alarm.is_some());
        assert_eq!(swap_queue(&stopped).await?.1.len(), 1);
        assert!(matches!(
            stopped.flush().await,
            Err(WalletError::Recovery { failure }) if failure.code == "stopped"
        ));
        // The signer declared the loss, so the read follows it and the alarm ends (Dispatch
        // spec 10.1), with the commit still queued until the records are uploaded.
        stopped.receive_and_look_up().await?;
        assert!(stopped.restore_state().await?.alarm.is_none());
        assert_eq!(swap_queue(&stopped).await?.1.len(), 1);
        stopped.shutdown().await?;
        Ok(())
    });
}

#[test]
fn test_swap_wallet_paused_with_a_queued_commit_still_loads() {
    // The wallet restored on another device took over, and this one paused with a swap commit
    // queued. It still opens, so the host can tell the user, and sends nothing (Dispatch spec
    // 3.6).
    run(Backend::Scripted, async |world: &World| {
        let (root, other) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let account = Arc::new(Account::open(root.path(), world.clock().clone()));
        let scopes = WalletScopes {
            pay: true,
            swap: true,
            ..Default::default()
        };
        let enrolled = enrolled_wallet(world, root.path(), account, scopes, None);
        let (wallet_host, wallet, app_id, _signer) = Box::pin(enrolled).await?;
        receive(&wallet).await?;
        let backup = wallet.backup().await?;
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
        let account = Arc::new(Account::open(other.path(), world.clock().clone()));
        let copy = host(world, other.path(), account)
            .restore(app_id.clone(), backup)
            .await?;
        receive(&copy).await?;
        // It lists its records first, over more than one read.
        let mut report = wallet.receive_and_look_up().await?;
        while report.more {
            report = wallet.receive_and_look_up().await?;
        }
        assert!(report.stopped);
        wallet.shutdown().await?;

        let paused = wallet_host.load(app_id).await?;
        assert_eq!(swap_queue(&paused).await?.1, [commit]);
        let told = paused.unacknowledged_events().await?;
        assert!(
            told.iter().any(|event| matches!(
                event.data,
                WalletEventData::Account {
                    event: AccountEvent::RegisteredElsewhere { .. }
                }
            )),
            "the pause isn't told"
        );
        assert!(matches!(
            paused.flush().await,
            Err(WalletError::Recovery { failure }) if failure.code == "paused"
        ));
        // Nor does it ask a provider for anything.
        assert!(matches!(
            paused.clone().swap_offers(pubky_id(&provider)).await,
            Err(WalletError::Recovery { failure }) if failure.code == "paused"
        ));
        paused.shutdown().await?;
        copy.shutdown().await?;
        Ok(())
    });
}

#[test]
fn test_swap_request_waits_while_the_client_owes_an_upload() {
    run(Backend::Scripted, async |world: &World| {
        let ((wallet, provider, ..), request) =
            lost_after_asking(world, Some(contract), true).await?;
        let request = request.ok_or("no request")?;
        world.unreachable("POST", "/recovery/upload");
        let _ = Box::pin(wallet.receive_and_look_up()).await;
        let refused = wallet
            .with_wallet(move |app| {
                Box::pin(async move {
                    let batch = OpBatch::new().op(OpKind::AllowPut {
                        pubky: provider,
                        reason: PeerReason::Reply,
                    });
                    let refused = app.app_mut().submit_batch(batch).await;
                    send_requests(app).await?;
                    Ok(refused)
                })
            })
            .await?;
        assert!(
            matches!(refused, Err(AppError::Refused(Refusal::NotNow(_)))),
            "{refused:?}"
        );
        assert!(waits(&wallet, &request).await?);
        upload(&wallet).await;
        wallet.flush().await?;
        assert!(!waits(&wallet, &request).await?);
        assert!(reply_granted(&wallet, provider).await?);
        Ok(())
    });
}

#[test]
fn test_swap_evidence_leaves_out_a_record_no_step_may_rely_on() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, ..) = lost_wallet(world, None).await?;
        wallet
            .with_wallet(|app| {
                Box::pin(async move {
                    let held = app.app().records_of(collection::SWAPS).await?.remove(0);
                    assert!(crate::swap_requests::trusted_record(&held).is_some());
                    for change in [
                        |held: &mut SharedRecord| held.doubtful = true,
                        |held: &mut SharedRecord| held.flagged = true,
                        |held: &mut SharedRecord| held.not_taken = true,
                    ] {
                        let mut held = held.clone();
                        change(&mut held);
                        assert!(crate::swap_requests::trusted_record(&held).is_none());
                    }
                    Ok(())
                })
            })
            .await?;
        Ok(())
    });
}

#[test]
fn test_swap_request_made_while_reconciling_needs_evidence_after_it_too() {
    run(Backend::Scripted, async |world: &World| {
        let ((restored, _host), phone, ..) = restored_swap_wallet(world, false).await?;
        let other = world.identity("other-provider")?.public();
        let sent = restored
            .swap_request_status(pubky_id(&other), QID2.into())
            .await?;
        finish_with_swap(&restored).await?;
        assert!(!restored.restore_state().await?.reconciling);
        // It waits past the end for the evidence: no flush can read a record at first, for it
        // or for the restored request.
        for _ in 0..2 {
            world.unreachable("GET", "/records/");
        }
        restored.flush().await?;
        assert!(waits(&restored, &sent.msg_id).await?);
        for _ in 0..world.faults_left() + 1 {
            restored.flush().await?;
        }
        assert!(!waits(&restored, &sent.msg_id).await?);
        assert!(!reply_granted(&phone, other).await?);
        restored.shutdown().await?;
        phone.shutdown().await?;
        Ok(())
    });
}

/// A wallet that reconciles asks a provider for a listing: only the user's choice has the
/// grant written.
async fn listing_while_reconciling(world: &World, user_chose: bool) -> TestResult {
    let ((restored, _host), phone, ..) = restored_swap_wallet(world, false).await?;
    assert!(restored.restore_state().await?.reconciling);
    let other = world.identity("other-provider")?.public();
    let sent = restored
        .swap_request_list(pubky_id(&other), None, None, user_chose)
        .await?;
    restored.flush().await?;
    assert!(!waits(&restored, &sent.msg_id).await?);
    assert_eq!(reply_granted(&phone, other).await?, user_chose);
    restored.shutdown().await?;
    phone.shutdown().await?;
    Ok(())
}

#[test]
fn test_swap_listing_the_user_chose_is_granted_while_reconciling() {
    run(Backend::Scripted, async |world: &World| {
        listing_while_reconciling(world, true).await
    });
}

#[test]
fn test_swap_listing_no_one_chose_is_sent_without_a_grant_while_reconciling() {
    run(Backend::Scripted, async |world: &World| {
        listing_while_reconciling(world, false).await
    });
}

/// The user blocks the provider on another own app: once the wallet's copy of the lists is due
/// and while it can't be read, nothing here writes the provider a grant.
async fn blocked_on_another_app(world: &World) -> TestResult {
    let scopes = || WalletScopes {
        pay: true,
        swap: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (wallet, owner) = wallet_with(world, "blocker", scopes(), true).await?;
    let (phone, _) = wallet_with(world, "blocker", scopes(), false).await?;
    let provider = world.identity("provider")?.public();
    let sent = wallet
        .swap_request_status(pubky_id(&provider), QID.into())
        .await?;
    phone.block(provider.into()).await?;
    world.advance_ms(paykit_sdk::LISTS_REFRESH_MS + 1);

    // The read of the lists fails: the copy can't tell.
    let first = record_for(&wallet, provider, owner, world.now_ms(), QID).await?;
    for _ in 0..4 {
        world.unreachable("GET", "/allow");
    }
    let refused = wallet
        .swap_commit(pubky_id(&provider), commit_for(QID), first.clone(), None)
        .await
        .err()
        .ok_or("a commit with an unknown deny list")?;
    assert!(
        matches!(&refused, WalletError::RetryLater { failure } if failure.code() == "read_again"),
        "{refused:?}"
    );
    wallet.flush().await?;
    assert!(waits(&wallet, &sent.msg_id).await?);

    // Once it is read, it names the provider.
    let mut reads = 0;
    let refused = loop {
        let refused = wallet
            .swap_commit(pubky_id(&provider), commit_for(QID), first.clone(), None)
            .await;
        if refused_blocked(&refused) || reads == 4 {
            break refused;
        }
        reads += 1;
    };
    assert!(refused_blocked(&refused), "{refused:?}");
    wallet.flush().await?;
    assert!(waits(&wallet, &sent.msg_id).await?);
    assert!(!reply_granted(&phone, provider).await?);
    Ok(())
}

#[test]
fn test_swap_provider_blocked_on_another_app_gets_no_grant() {
    run(Backend::Scripted, blocked_on_another_app);
}

/// The protocol of a provider that takes every swap kind but `swap.list_request`, which is
/// optional (Section 3).
pub(super) struct NoListing(pub(super) SwapProtocol);

impl Protocol for NoListing {
    fn name(&self) -> String {
        self.0.name()
    }
    fn has_keys(&self, scope: &str) -> bool {
        self.0.has_keys(scope)
    }
    fn sent_between_own_apps(&self, kind: &str) -> bool {
        self.0.sent_between_own_apps(kind)
    }
    fn resend_needed(&self, needed: &ResendNeeded) -> Result<Vec<LocalWrite>, StoreFailure> {
        self.0.resend_needed(needed)
    }
    fn missed(&self, entries: &MissedEntries) -> Result<Vec<LocalWrite>, StoreFailure> {
        self.0.missed(entries)
    }
    fn check_scopes(&self, message: &Message, from: &AppCert, own: &AppCert) -> Result<(), String> {
        self.0.check_scopes(message, from, own)
    }
    fn accepts(&self, cert: &AppCert) -> Vec<String> {
        let mut kinds = self.0.accepts(cert);
        kinds.retain(|kind| kind != "swap.list_request");
        kinds
    }
    fn check_body(&self, message: &ReceivedMessage) -> Result<(), String> {
        self.0.check_body(message)
    }
    fn receive(&self, message: &ReceivedMessage, cx: &mut ReceiveContext<'_>) -> Outcome {
        self.0.receive(message, cx)
    }
}

/// The app of a provider that runs `protocol` on its own Dispatch and takes messages from
/// `owner`.
pub(super) async fn provider_desk(
    world: &World,
    owner: [u8; 32],
    protocol: Arc<dyn Protocol>,
) -> Res<App> {
    let mut signer = signer::serving(world, "provider").await?;
    let provider = world.identity("provider")?;
    let asking = Asking::for_scope(world.app_keys(&provider, "desk")?, "swap_provide")?;
    let reviewed = signer.review(asking.request.signed(), &asking.auth)?;
    let approval = Box::pin(signer.approve(reviewed)).await?;
    let mut desk = App::join(
        world.app_env(Arc::new(MemoryStore::new())),
        protocol,
        AppConfig::default(),
        asking.join_request(provider.public(), &approval)?,
    )
    .await?;
    signer.claim_delivered(&approval.request).await?;
    desk.invite(&owner).await?;
    Ok(desk)
}

/// Whether the batch `request` carries adds a peer to the allow list.
fn adds_peer(request: &Request) -> bool {
    let batch: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let ops = batch["ops"].as_array().into_iter().flatten();
    let mut bodies = ops.filter_map(|op| unb64(op["body"].as_str()?).ok());
    bodies.any(|body| String::from_utf8_lossy(&body).contains("allow.put"))
}

/// A provider that takes its messages gets every request waiting for it in one flush, each
/// after a grant of its own.
#[test]
fn test_swap_flush_delivers_all_requests_of_a_provider() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let _desk = provider_desk(world, owner, Arc::new(SwapProtocol::new())).await?;
        let provider = world.identity("provider")?.public();
        for quote in [QID, QID2, QID3] {
            wallet
                .swap_request_status(pubky_id(&provider), quote.into())
                .await?;
        }
        assert_eq!(swap_queue(&wallet).await?.1.len(), 3);
        let grants = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = grants.clone();
        world.distort(move |request, _| {
            // The flush may move the cursor in a batch of its own.
            if request.url().contains("/ops") && adds_peer(request) {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        wallet.flush().await?;
        assert!(swap_queue(&wallet).await?.1.is_empty());
        assert_eq!(grants.load(std::sync::atomic::Ordering::SeqCst), 3);
        Ok(())
    });
}

/// A listing request the provider doesn't take holds up no status request made after it.
#[test]
fn test_swap_flush_delivers_a_status_request_past_a_refused_listing() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let protocol = NoListing(SwapProtocol::new());
        let _desk = provider_desk(world, owner, Arc::new(protocol)).await?;
        let provider = pubky_id(&world.identity("provider")?.public());
        let listing = wallet
            .swap_request_list(provider.clone(), None, None, true)
            .await?;
        world.advance_ms(1_000);
        wallet.swap_request_status(provider, QID.into()).await?;
        wallet.flush().await?;
        assert_eq!(tries(&wallet, &listing.msg_id).await?, 1);
        assert_eq!(swap_queue(&wallet).await?.1, [listing.msg_id]);
        Ok(())
    });
}

/// The service's time can't be read for one retry, which makes no try: the provider's other
/// request of the kind still goes in the same flush.
#[test]
fn test_swap_flush_goes_on_past_a_request_that_made_no_try() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let _desk = provider_desk(world, owner, Arc::new(SwapProtocol::new())).await?;
        let provider = pubky_id(&world.identity("provider")?.public());
        for quote in [QID, QID2] {
            wallet
                .swap_request_status(provider.clone(), quote.into())
                .await?;
        }
        // Each was sent once and its answer lost, so a retry needs the service's time.
        for _ in 0..2 {
            world.lose_answer("POST", "/inbox");
            wallet.flush().await?;
        }
        let queued = swap_queue(&wallet).await?.1;
        assert_eq!(queued.len(), 2);
        for msg_id in &queued {
            assert_eq!(tries(&wallet, msg_id).await?, 1);
        }
        world.unreachable("GET", "/feed");
        wallet.flush().await?;
        let left = swap_queue(&wallet).await?.1;
        assert_eq!(left.len(), 1);
        assert_eq!(tries(&wallet, &left[0]).await?, 1);
        Ok(())
    });
}

/// A provider that still can't be reached costs a flush one try, whose request then isn't
/// counted as tried again: its other request of the kind waits.
#[test]
fn test_swap_flush_tries_a_provider_out_of_reach_once() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, owner) = wallet(world, "asker", true).await?;
        let _desk = provider_desk(world, owner, Arc::new(SwapProtocol::new())).await?;
        let provider = pubky_id(&world.identity("provider")?.public());
        for quote in [QID, QID2] {
            wallet
                .swap_request_status(provider.clone(), quote.into())
                .await?;
        }
        // Its Homeserver is down, so the wallet goes on with the copy it holds.
        world.unreachable("POST", "/inbox");
        wallet.flush().await?;
        world.files().set_down(true);
        for _ in 0..3 {
            world.advance_ms(DOC_CACHE_MS);
            world.unreachable("POST", "/inbox");
            wallet.flush().await?;
            assert_eq!(swap_queue(&wallet).await?.1.len(), 2);
        }
        world.files().set_down(false);
        wallet.flush().await?;
        assert!(swap_queue(&wallet).await?.1.is_empty());
        Ok(())
    });
}

/// The wallet `buyer`, with a status request to each of `providers` queued on a store that
/// `fault` makes fail, and the requests' message IDs. The providers' Dispatches refuse the
/// wallet, so each try is counted.
async fn asking_on_a_failing_store(
    world: &World,
    root: &std::path::Path,
    providers: &[&str],
    fault: impl FnOnce(&FaultStore, &[String]),
) -> Res<(Arc<NativeWallet>, Vec<String>)> {
    let account = Arc::new(Account::open(root, world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (host, wallet, ..) = Box::pin(enrolled_wallet(world, root, account, scopes, None)).await?;
    receive(&wallet).await?;
    let mut sent = Vec::new();
    for provider in providers {
        signer::serving(world, provider).await?;
        let provider = pubky_id(&world.identity(provider)?.public());
        sent.push(
            wallet
                .swap_request_status(provider, QID.into())
                .await?
                .msg_id,
        );
        world.advance_ms(1_000);
    }
    Ok((failing_store(&host, wallet, fault).await?, sent))
}

/// The store fails each write that holds an undelivered request again, three times: the flush's
/// two, and that of `call`, which works the outbox next. `call` fails before it sends anything,
/// and the next one holds the request first.
async fn left_unheld(
    world: &World,
    call: impl AsyncFn(&NativeWallet) -> Result<(), WalletError>,
) -> TestResult {
    let root = tempfile::tempdir()?;
    let (wallet, sent) =
        asking_on_a_failing_store(world, root.path(), &["provider"], |store, _| {
            store.refuse_puts_as_too_large_times(b"outheld/", 3);
        })
        .await?;
    assert!(wallet.flush().await.is_err());
    assert_eq!(tries(&wallet, &sent[0]).await?, 1);
    assert!(call(&wallet).await.is_err());
    assert_eq!(tries(&wallet, &sent[0]).await?, 1);
    call(&wallet).await?;
    assert_eq!(held_requests(&wallet).await?, sent);
    assert_eq!(tries(&wallet, &sent[0]).await?, 1);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_swap_request_left_unheld_is_held_before_payments_resume() {
    run(Backend::Scripted, async |world: &World| {
        left_unheld(world, async |wallet| {
            wallet.resume_payments().await.map(drop)
        })
        .await
    });
}

#[test]
fn test_swap_request_left_unheld_is_held_before_a_reconcile() {
    run(Backend::Scripted, async |world: &World| {
        left_unheld(world, async |wallet| loop {
            // Called again while it goes on listing the records.
            match wallet.reconcile().await {
                Err(WalletError::RetryLater { failure }) if failure.code == "records_unlisted" => {}
                done => return done.map(drop),
            }
        })
        .await
    });
}

#[test]
fn test_swap_request_left_unheld_is_held_before_a_finish() {
    run(Backend::Scripted, async |world: &World| {
        left_unheld(world, async |wallet| {
            wallet.finish_reconciliation().await.map(drop)
        })
        .await
    });
}

/// One request's grant doesn't fit the store, and the store fails as another is held again: the
/// flush returns an error, and every other provider still gets its turn.
#[test]
fn test_swap_flush_that_fails_gives_every_provider_its_turn() {
    run(Backend::Scripted, async |world: &World| {
        let root = tempfile::tempdir()?;
        let providers = ["provider", "other-provider", "third-provider"];
        let (wallet, sent) =
            asking_on_a_failing_store(world, root.path(), &providers, |store, _| {
                store.refuse_puts_as_too_large_once(b"opq/");
                store.fail_put_once(b"outheld/");
            })
            .await?;
        let error = wallet.flush().await.expect_err("both failed");
        assert!(matches!(error, WalletError::Storage { .. }), "{error:?}");
        let mut tried = Vec::new();
        for sent in &sent {
            tried.push(tries(&wallet, sent).await?);
        }
        tried.sort_unstable();
        assert_eq!(tried, [0, 1, 1]);
        wallet.shutdown().await?;
        Ok(())
    });
}

/// Each grant takes long: every flush still tries each request once.
#[test]
fn test_swap_flush_tries_each_request_however_long_the_grants_take() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, _) = wallet(world, "asker", true).await?;
        let mut sent = Vec::new();
        for provider in ["provider", "other-provider", "third-provider"] {
            signer::serving(world, provider).await?;
            let provider = pubky_id(&world.identity(provider)?.public());
            sent.push(wallet.swap_request_status(provider, QID.into()).await?);
        }
        let clock = world.clock().clone();
        world.distort(move |request, _| {
            if request.method == "POST" && request.url().contains("/ops") {
                clock.advance_ms(21_000);
            }
        });
        for flushes in 1..=2 {
            wallet.flush().await?;
            for sent in &sent {
                assert_eq!(tries(&wallet, &sent.msg_id).await?, flushes);
            }
        }
        Ok(())
    });
}

/// The store fails as a flush holds an undelivered request again: the flush returns that
/// error, the request is held all the same, and only the next flush tries it.
#[test]
fn test_swap_flush_holds_a_request_again_after_a_store_failure() {
    run(Backend::Scripted, async |world: &World| {
        let root = tempfile::tempdir()?;
        let (wallet, sent) =
            asking_on_a_failing_store(world, root.path(), &["provider"], |store, _| {
                store.fail_put_once(b"outheld/");
            })
            .await?;
        let error = wallet.flush().await.expect_err("the store failed");
        assert!(matches!(error, WalletError::Storage { .. }), "{error:?}");
        assert_eq!(tries(&wallet, &sent[0]).await?, 1);
        wallet.resume_payments().await?;
        assert_eq!(tries(&wallet, &sent[0]).await?, 1);
        wallet.flush().await?;
        assert_eq!(tries(&wallet, &sent[0]).await?, 2);
        wallet.shutdown().await?;
        Ok(())
    });
}

/// A grant that can't be written holds up every request to its provider: a flush tries it once.
#[test]
fn test_swap_flush_tries_a_providers_failing_grant_once() {
    run(Backend::Scripted, async |world: &World| {
        let scopes = WalletScopes {
            pay: true,
            swap: true,
            ..Default::default()
        };
        let (wallet, _) = wallet_with(world, "asker", scopes, true).await?;
        // With no cursor move left, a flush writes nothing but the grants.
        wallet.flush().await?;
        let provider = world.identity("provider")?.public();
        let mut sent = Vec::new();
        for quote in [QID, QID2, QID3] {
            sent.push(
                wallet
                    .swap_request_status(pubky_id(&provider), quote.into())
                    .await?,
            );
        }
        // A second try in the same flush would go through.
        world.unreachable("POST", "/ops");
        wallet.flush().await?;
        for sent in &sent {
            assert!(waits(&wallet, &sent.msg_id).await?);
        }
        // The provider takes none yet, so one of them is tried and the others wait with it.
        wallet.flush().await?;
        let mut tried = 0;
        for sent in &sent {
            tried += tries(&wallet, &sent.msg_id).await?;
        }
        assert_eq!(tried, 1);
        assert!(reply_granted(&wallet, provider).await?);
        Ok(())
    });
}

/// The lists can't be read while several requests wait: the flush reads them once for the
/// wallet and once for the requests, not once for each. Then one flush tries every request,
/// more than the outbox's pass tries at a time.
#[test]
fn test_swap_flush_reads_the_lists_once_for_all_waiting_requests() {
    run(Backend::Scripted, async |world: &World| {
        let scopes = WalletScopes {
            pay: true,
            swap: true,
            manage_contacts: true,
            ..Default::default()
        };
        let (wallet, _) = wallet_with(world, "asker", scopes, true).await?;
        let mut sent = Vec::new();
        for n in 0..6 {
            let provider = world.identity(&format!("provider{n}"))?.public();
            sent.push(
                wallet
                    .swap_request_status(pubky_id(&provider), QID.into())
                    .await?,
            );
        }
        world.advance_ms(paykit_sdk::LISTS_REFRESH_MS + 1);
        for _ in 0..2 {
            world.unreachable("GET", "/allow");
        }
        wallet.flush().await?;
        for sent in &sent {
            assert!(waits(&wallet, &sent.msg_id).await?);
        }
        wallet.flush().await?;
        for sent in &sent {
            assert!(!waits(&wallet, &sent.msg_id).await?);
        }
        Ok(())
    });
}

/// A restored request whose record can't be read now leaves the others their turn, and the
/// finish answers that it must be made again.
#[test]
fn test_swap_unread_record_holds_up_no_other_restored_request() {
    run(Backend::Scripted, async |world: &World| {
        let ((restored, _host), phone, _, requests) = restored_swap_wallet(world, false).await?;
        world.unreachable("GET", "/records/");
        let unread = restored.finish_swap_reconciliation().await.err();
        assert!(
            matches!(unread, Some(WalletError::RetryLater { .. })),
            "{unread:?}"
        );
        assert_eq!(swap_queue(&restored).await?.0.len(), requests.len() - 1);
        assert!(matches!(
            restored.finish_swap_reconciliation().await?,
            ReconciliationFinish::Done { .. }
        ));
        assert!(swap_queue(&restored).await?.0.is_empty());
        restored.shutdown().await?;
        phone.shutdown().await?;
        Ok(())
    });
}

/// A request made while the wallet reconciles after a feed gap or a provider loss, with no
/// restore, is granted as any other is (Section 4.4).
#[test]
fn test_swap_request_made_after_a_provider_loss_needs_no_evidence() {
    run(Backend::Scripted, async |world: &World| {
        let (wallet, ..) = lost_wallet(world, None).await?;
        upload(&wallet).await;
        assert!(wallet.restore_state().await?.reconciling);
        let other = world.identity("other-provider")?.public();
        let sent = wallet
            .swap_request_status(pubky_id(&other), QID2.into())
            .await?;
        wallet.flush().await?;
        assert!(!waits(&wallet, &sent.msg_id).await?);
        assert!(reply_granted(&wallet, other).await?);
        Ok(())
    });
}

/// A stop between the steps that settle a restored request leaves it the restore's, so it is
/// settled again and still goes only on evidence.
#[test]
fn test_swap_restored_request_half_settled_is_settled_again() {
    run(Backend::Scripted, async |world: &World| {
        let ((restored, _host), phone, _, requests) = restored_swap_wallet(world, false).await?;
        let ids = requests.clone();
        restored
            .with_wallet(move |app| {
                Box::pin(async move {
                    let swap = app.app_mut();
                    for id in &ids {
                        swap.hold_message(PROTOCOL, id).await?;
                        swap.release_restore_hold(PROTOCOL, id, ReplyGrantOnRelease::Withheld)
                            .await?;
                    }
                    send_requests(app).await
                })
            })
            .await?;
        for id in &requests {
            assert!(waits(&restored, id).await?);
        }
        finish_with_swap(&restored).await?;
        assert!(swap_queue(&restored).await?.0.is_empty());
        restored.flush().await?;
        for id in &requests {
            assert!(!waits(&restored, id).await?);
        }
        let provider = world.identity("provider")?.public();
        assert!(!reply_granted(&phone, provider).await?);
        Ok(())
    });
}
