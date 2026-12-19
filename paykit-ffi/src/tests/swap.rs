//! Swap messages and records through the bindings (`specs/swap/spec.md` Sections 6 and 9).

use super::{
    method::Account,
    storage::DeviceStore,
    wallet::{host, run},
    TestResult,
};
use std::error::Error;

/// A result whose error is any error.
type Res<T> = Result<T, Box<dyn Error>>;
use crate::{
    NativeWallet, SwapHeldKind, SwapRole, SwapWrite, WalletEnrollment, WalletError, WalletScopes,
};
use pubky_dispatch_client::app::RecordTarget;
use pubky_dispatch_core::enc::{b64, pubky_id, unb64};
use pubky_dispatch_core::message::{Message, Sender};
use pubky_dispatch_core::records::AuthRequest;
use pubky_dispatch_harness::{Backend, World};
use serde_json::{json, Value};
use std::sync::Arc;
use swap_protocol::client::{self, Received, Role};
use swap_protocol::collection;
use swap_protocol::frame::FrameDoc;
use swap_protocol::kinds::uuid_bytes;
use swap_protocol::record::{KeptMessage, SwapRecord};

const QID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
const PAYMENT_HASH: &str = "8ad1e5f1d0b8f5a39a4e1f0a6b7e4f1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f70";
const KEY: &str = "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";

/// A wallet of `name` enrolled with Paykit, and with `swap` when `swap` is set.
async fn wallet(world: &World, name: &str, swap: bool) -> Res<(Arc<NativeWallet>, [u8; 32])> {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let id = world.identity(name)?;
    let secret = id.key().secret_bytes();
    let origin = format!("https://{name}.payments.test");
    world.add_dispatch(&origin, &[&id]).await?;
    let wallet_host = host(world, root.path(), account);
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    let reference = vec![44; 16];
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
                swap,
                ..Default::default()
            },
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
    wallet.receive().await?;
    // The store lives as long as the test's world.
    std::mem::forget(root);
    Ok((wallet, id.public()))
}

fn quote_body(valid_until_s: u64) -> Value {
    json!({"quote_id": QID, "dir": "reverse", "from": "btc-lightning-bolt11",
        "to": "btc-regtest-p2wpkh", "amount_sat": "20000", "service_fee_sat": "150",
        "onchain_fee_sat": "558", "total_sat": "20708", "fee_rate_sat_vb": 2,
        "htlc_timeout_blocks": 144, "required_confirmations": 1, "fund_within_secs": 600,
        "lock_profiles": ["p2wsh"], "valid_until": valid_until_s})
}

fn commit_body() -> String {
    json!({"quote_id": QID, "lock_profile": "p2wsh", "payment_hash": PAYMENT_HASH,
        "owner_ref": "bitkit-swap-v4:test", "claim_pubkey": KEY})
    .to_string()
}

/// The swap's record before its commit, holding a quote frame from `provider` to `owner`.
async fn record(
    wallet: &NativeWallet,
    provider: [u8; 32],
    owner: [u8; 32],
    now_ms: u64,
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
        quote_body(now_ms / 1000 + 300)
            .as_object()
            .cloned()
            .ok_or("quote")?,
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
        json!({"v": 1, "provider": pubky_id(&provider), "dir": "reverse", "quote_id": QID,
        "quote": b64(&serde_json::to_vec(&frame)?), "quote_checked_at": "2026-12-18T12:00:00.000Z",
        "owner_ref": "bitkit-swap-v4:test"})
        .to_string(),
    )
}

fn hash_of(hex: &str) -> Res<[u8; 32]> {
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2).ok_or("hash")?, 16)?;
    }
    Ok(out)
}

fn refused_not_now(error: &WalletError) -> bool {
    format!("{error:?}").contains("client_not_now")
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
    assert!(wallet.swap_records().await?.is_empty());
    // A record before its commit holds nothing that follows it, and when its quote was checked.
    for (member, value) in [
        ("funding_started", json!(true)),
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
    let records = wallet.swap_records().await?;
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
    assert!(matches!(&again, Err(e) if refused_not_now(e)), "{again:?}");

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
    // The latest status is emptied only by a release.
    assert!(matches!(
        wallet.swap_take(sent.hash.clone(), SwapRole::Status).await,
        Err(WalletError::InvalidInput { .. })
    ));

    // A request is held as it is queued, and a release forgets it.
    let status = wallet
        .swap_request_status(pubky_id(&provider), QID.into())
        .await?;
    let held = wallet.swap_held().await?;
    assert!(held
        .iter()
        .any(|h| h.hash == status.hash && h.kind == SwapHeldKind::StatusRequest));
    wallet.swap_release(status.hash.clone()).await?;
    assert!(!wallet
        .swap_held()
        .await?
        .iter()
        .any(|h| h.hash == status.hash));
    let list = wallet
        .swap_request_list(pubky_id(&provider), None, Some(10))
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
            .swap_write_record(Some(other_swap.to_string()), read.clone(), None)
            .await,
        Err(WalletError::InvalidInput { .. })
    ));

    // A status written on the version read.
    let mut status: Value = serde_json::from_str(&read)?;
    status["state"] = json!("in_transit");
    status["detail"] = json!("lockup_pending");
    status["state_at"] = json!("2026-12-18T12:00:05.000Z");
    let written = wallet
        .swap_write_record(Some(read.clone()), status.to_string(), None)
        .await?;
    assert!(matches!(written, SwapWrite::Written { .. }));

    // A write built on the older version keeps the newer status and adds its own change.
    let mut funding: Value = serde_json::from_str(&read)?;
    funding["funding_started"] = json!(true);
    let SwapWrite::Written { json } = wallet
        .swap_write_record(Some(read.clone()), funding.to_string(), None)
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
            .swap_write_record(Some(json.clone()), changed.to_string(), None)
            .await?,
        SwapWrite::Written { .. }
    ));
    assert_eq!(
        wallet
            .swap_write_record(Some(json), other.to_string(), None)
            .await?,
        SwapWrite::Conflict {
            member: "swap_id".into()
        }
    );

    // A fenced write past its fence is refused with no newer record.
    let read = wallet
        .swap_read_record(pubky_id(&provider), QID.into())
        .await?
        .ok_or("no record")?
        .json;
    let mut late: Value = serde_json::from_str(&read)?;
    late["unfunded"] = json!(true);
    assert_eq!(
        wallet
            .swap_write_record(Some(read), late.to_string(), Some(now_ms.saturating_sub(1)))
            .await?,
        SwapWrite::FenceClosed
    );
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
            .swap_request_list(pubky_id(&provider), None, Some(0))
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
    assert!(matches!(&read, Err(e) if refused_not_now(e)), "{read:?}");
    let record = record(&wallet, provider, asker, world.now_ms()).await?;
    let write = wallet.swap_write_record(None, record.clone(), None).await;
    assert!(matches!(&write, Err(e) if refused_not_now(e)), "{write:?}");
    let commit = wallet
        .swap_commit(pubky_id(&provider), commit_body(), record, None)
        .await;
    assert!(
        matches!(&commit, Err(e) if refused_not_now(e)),
        "{commit:?}"
    );
    Ok(())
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
