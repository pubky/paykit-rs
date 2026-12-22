//! Paying a Paykit attempt with a swap (`specs/v0.2/capabilities-and-routing.md` Section 4.2).

use super::{
    method::Account,
    reconcile::{receive, shop},
    storage::DeviceStore,
    swap::{hash_of, local, record_with, refused_not_now, Res, KEY, PAYMENT_HASH, QID},
    wallet::{enrolled_wallet, run},
    TestResult,
};
use crate::{
    NativeWallet, PaymentDecision, PaymentEntry, PaymentOptions, PaymentOutcome, PaymentStage,
    SwapFunding, SwapHeldKind, SwapLockup, SwapPayment, SwapSent, SwapWrite, WalletError,
    WalletHost, WalletScopes,
};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{Paykit, RequestDestination, RequestDraft, RequestRef};
use pubky_dispatch_core::enc::{b64, pubky_id};
use pubky_dispatch_core::message::{Message, Sender};
use pubky_dispatch_core::time::rfc3339;
use pubky_dispatch_harness::{Backend, World};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use swap_protocol::kinds::Dir;
use swap_protocol::record::SwapRecord;

const LIGHTNING: &str = "btc-lightning-bolt11";
const ONCHAIN: &str = "btc-regtest-p2wpkh";
const TXID: &str = "4f3c2b1a4f3c2b1a4f3c2b1a4f3c2b1a4f3c2b1a4f3c2b1a4f3c2b1a4f3c2b1a";
/// The quote's `valid_until` after now, and its `fund_within_secs`, in milliseconds.
const VALID_MS: u64 = 300_000;
const FUND_MS: u64 = 600_000;

fn quote(dir: Dir, valid_until_s: u64) -> Value {
    // A reverse quote locks up the claim's fee budget too.
    let (name, from, to, amount, total) = match dir {
        Dir::Reverse => ("reverse", LIGHTNING, ONCHAIN, "20600", "21308"),
        Dir::Submarine => ("submarine", ONCHAIN, LIGHTNING, "20000", "20708"),
    };
    json!({"quote_id": QID, "dir": name, "from": from, "to": to, "amount_sat": amount,
        "service_fee_sat": "150", "onchain_fee_sat": "558", "total_sat": total,
        "fee_rate_sat_vb": 2, "htlc_timeout_blocks": 144, "required_confirmations": 1,
        "fund_within_secs": 600, "lock_profiles": ["p2wsh"], "valid_until": valid_until_s})
}

/// A buyer's wallet with a shop's open request for 0.0002 BTC and a provider's quote for it.
struct Buyer {
    wallet: Arc<NativeWallet>,
    host: Arc<WalletHost>,
    app_id: Vec<u8>,
    signer: pubky_dispatch_signer::Signer,
    account: Arc<Account>,
    shop: Paykit,
    request: RequestRef,
    provider: [u8; 32],
    dir: Dir,
    /// The swap's record before its commit, naming no attempt.
    record: Value,
    /// Where the wallet's store is.
    root: tempfile::TempDir,
}

async fn buyer(world: &World, dir: Dir) -> Res<Buyer> {
    let pays = match dir {
        Dir::Reverse => ONCHAIN,
        Dir::Submarine => LIGHTNING,
    };
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()).paying(pays));
    let scopes = WalletScopes {
        pay: true,
        swap: true,
        ..Default::default()
    };
    let (host, wallet, app_id, signer) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account.clone(),
        scopes,
        None,
    ))
    .await?;
    receive(&wallet, 0).await?;
    let mut shop = Box::pin(shop(world, &wallet)).await?;
    let owner = world.identity("buyer")?.public();
    let draft = RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("0.0002")?,
        },
        PaymentReference::new("swap-paid")?,
        RequestDestination::Endpoints(BTreeMap::from([(
            PaymentEndpointIdentifier::new(pays)?,
            PaymentEndpointPayload::new("payee-destination")?,
        )])),
    );
    let request = Box::pin(shop.send_request(owner, draft))
        .await?
        .request
        .ok_or("missing request")?;
    receive(&wallet, 0).await?;
    let provider = world.identity("provider")?.public();
    let now_ms = world.now_ms();
    let body = quote(dir, (now_ms + VALID_MS) / 1000);
    let record = record_with(&wallet, provider, owner, now_ms, body).await?;
    Ok(Buyer {
        wallet,
        host,
        app_id,
        signer,
        account,
        shop,
        request,
        provider,
        dir,
        record: serde_json::from_str(&record)?,
        root,
    })
}

impl Buyer {
    fn frame(&self) -> Res<String> {
        Ok(self.record["quote"].as_str().ok_or("quote")?.to_owned())
    }

    fn request(&self) -> SwapPayment {
        SwapPayment::Request {
            id: self.request.into(),
            options: PaymentOptions::default(),
        }
    }

    /// Opens the attempt, which waits.
    async fn open(&self) -> Res<String> {
        let opened = Box::pin(self.wallet.swap_open_payment(self.frame()?, self.request())).await?;
        match opened.result.decision {
            PaymentDecision::Outcome {
                outcome: PaymentOutcome::Pending { attempt_id },
            } => {
                let attempt = opened.attempt.ok_or("no attempt")?;
                assert_eq!(attempt.attempt_id, attempt_id);
                assert_eq!(attempt.payload, "payee-destination");
                Ok(attempt_id)
            }
            PaymentDecision::Outcome { outcome } => Err(name(&outcome).into()),
            PaymentDecision::Error { error } => Err(error.into()),
        }
    }

    /// Commits to the quote for `attempt`.
    async fn commit(&self, attempt: &str) -> Result<SwapSent, WalletError> {
        let pay_to = match self.dir {
            Dir::Reverse => json!({"address": "payee-destination", "amount_sat": "20000"}),
            Dir::Submarine => Value::Null,
        };
        self.commit_with(json!({"attempt_id": attempt, "pay_to": pay_to}))
            .await
    }

    async fn commit_with(&self, paykit: Value) -> Result<SwapSent, WalletError> {
        let mut record = self.record.clone();
        record["paykit"] = paykit;
        let mut body = json!({"quote_id": QID, "lock_profile": "p2wsh",
            "payment_hash": PAYMENT_HASH, "owner_ref": "bitkit-swap-v4:test"});
        match self.dir {
            Dir::Reverse => body["claim_pubkey"] = json!(KEY),
            Dir::Submarine => {
                body["refund_pubkey"] = json!(KEY);
                body["invoice"] = json!("lnbcrt1payee");
            }
        }
        self.wallet
            .swap_commit(
                pubky_id(&self.provider),
                body.to_string(),
                record.to_string(),
                None,
            )
            .await
    }

    async fn read(&self) -> Res<SwapRecord> {
        let read = self
            .wallet
            .swap_read_record(pubky_id(&self.provider), QID.into())
            .await?;
        Ok(serde_json::from_str(&read.ok_or("no record")?.json)?)
    }

    /// Writes `change` over the record read now.
    async fn write(&self, change: impl FnOnce(&mut Value)) -> Res<SwapWrite> {
        let read = serde_json::to_string(&self.read().await?)?;
        let mut mine: Value = serde_json::from_str(&read)?;
        change(&mut mine);
        Ok(self
            .wallet
            .swap_write_record(Some(read), mine.to_string())
            .await?)
    }

    /// `kind` from the provider in answer to `refs`, as a record keeps it.
    async fn kept(&self, world: &World, kind: &str, refs: &str, body: Value) -> Res<Value> {
        let from = Sender {
            identity: self.provider,
            app_id: [5; 16],
        };
        let now_ms = world.now_ms();
        let json = Message::new(
            kind,
            from,
            world.identity("buyer")?.public(),
            now_ms,
            vec![hash_of(refs)?],
            body.as_object().cloned().ok_or("body")?,
        )?
        .to_json()?;
        // Its certificate and signature are the host's to check; any serves here.
        let cert = serde_json::to_value(self.read().await?.commit.ok_or("commit")?.cert)?;
        Ok(
            json!({"app_id": from.app_id_text(), "sig": b64(&[0; 64]), "msg": b64(&json),
            "cert": cert, "accepted_at": rfc3339(now_ms)}),
        )
    }

    async fn contract(&self, world: &World, commit: &SwapSent) -> Res<Value> {
        let mut body = json!({"quote_id": QID, "swap_id": "7c9e6679-7425-40de-944b-e07fc1f90ae7",
            "lock_profile": "p2wsh", "onchain_amount_sat": "20708",
            "timeout_block_height": 1000, "provider_pubkey": KEY,
            "lock": {"address": "bcrt1qlockup", "script": "51"}});
        if self.dir == Dir::Reverse {
            body["onchain_amount_sat"] = json!("20600");
            body["invoice"] = json!("lnbcrt1hold");
        }
        self.kept(world, "swap.contract", &commit.hash, body).await
    }

    /// An attempt whose swap's record holds its contract.
    async fn contracted(&self, world: &World) -> Res<String> {
        let attempt = self.open().await?;
        let commit = self.commit(&attempt).await?;
        let contract = self.contract(world, &commit).await?;
        let written = self
            .write(|record| {
                record["contract"] = contract;
                record["recovered"] = json!(false);
            })
            .await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        Ok(attempt)
    }

    /// The signed lockup of a submarine swap, whose invoice lives another day.
    fn lockup(&self, world: &World) -> Option<SwapLockup> {
        (self.dir == Dir::Submarine).then(|| SwapLockup {
            txid: TXID.into(),
            invoice_expires_at_s: world.now_ms() / 1000 + 86_400,
        })
    }

    async fn fund(&self, world: &World, attempt: &str) -> Result<SwapFunding, WalletError> {
        let lockup = self.lockup(world);
        Box::pin(self.wallet.swap_fund_payment(attempt.into(), lockup)).await
    }

    async fn fail(&self, attempt: &str) -> Result<SwapFunding, WalletError> {
        Box::pin(self.wallet.swap_fail_payment(attempt.into())).await
    }

    async fn payment(&self, attempt: &str) -> Res<PaymentEntry> {
        let mut payments = self.wallet.payments().await?.into_iter();
        Ok(payments
            .find(|payment| payment.attempt_id == attempt)
            .ok_or("no payment")?)
    }

    /// The payment method was never called, and the attempt is over.
    async fn assert_never_paid(&self, attempt: &str) -> TestResult {
        assert_eq!(self.account.calls.load(Ordering::SeqCst), 0);
        let payment = self.payment(attempt).await?;
        assert!(matches!(payment.stage, PaymentStage::Finished));
        assert!(!payment.commit_pending && !payment.paid_by_method);
        Ok(())
    }
}

fn name(outcome: &PaymentOutcome) -> &'static str {
    match outcome {
        PaymentOutcome::Paid { .. } => "paid",
        PaymentOutcome::Failed { .. } => "failed",
        PaymentOutcome::Pending { .. } => "pending",
        PaymentOutcome::Resolved { .. } => "resolved",
        _ => "other",
    }
}

/// How a funding call ended, with its payment's outcome.
fn ended(result: Result<SwapFunding, WalletError>) -> Res<(&'static str, &'static str)> {
    Ok(match result? {
        SwapFunding::Funded { outcome } => ("funded", name(&outcome)),
        SwapFunding::Unfunded { outcome } => ("unfunded", name(&outcome)),
        SwapFunding::Conflict { .. } => ("conflict", ""),
    })
}

fn waits<T>(result: Result<T, WalletError>) -> bool {
    matches!(result, Err(error) if refused_not_now(&error))
}

fn invalid<T>(result: Result<T, WalletError>) -> bool {
    matches!(result, Err(WalletError::InvalidInput { .. }))
}

async fn funds(world: &World, dir: Dir) -> TestResult {
    let buyer = buyer(world, dir).await?;
    let attempt = buyer.contracted(world).await?;
    assert!(buyer.payment(&attempt).await?.commit_pending);
    assert_eq!(
        ended(buyer.fund(world, &attempt).await)?,
        ("funded", "paid")
    );
    let record = buyer.read().await?;
    match dir {
        Dir::Reverse => assert!(record.funding_started),
        Dir::Submarine => assert_eq!(record.observed.funding_txid.as_deref(), Some(TXID)),
    }
    assert!(!record.unfunded);
    // The method was handed the payee's exact amount, once: a second call funds nothing.
    let (asset, amount, _) = buyer.account.handed(&attempt).ok_or("not handed")?;
    assert_eq!((asset.as_str(), amount.as_str()), ("btc", "0.0002"));
    assert!(buyer.fund(world, &attempt).await.is_err());
    assert!(buyer.fail(&attempt).await.is_err());
    assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 1);
    assert!(!buyer.read().await?.unfunded);
    Ok(())
}

#[test]
fn test_swap_payment_funds_a_submarine_swap_once() {
    run(Backend::Scripted, async |world: &World| {
        funds(world, Dir::Submarine).await
    });
}

#[test]
fn test_swap_payment_funds_a_reverse_swap_once() {
    run(Backend::Scripted, async |world: &World| {
        funds(world, Dir::Reverse).await
    });
}

#[test]
fn test_swap_payment_funds_only_after_its_evidence_is_written() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        // The write's answer never comes: nothing is handed off, and the next call goes on.
        world.unreachable("POST", "/ops");
        assert!(buyer.fund(world, &attempt).await.is_err());
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
        assert!(buyer.payment(&attempt).await?.commit_pending);
        assert_eq!(
            ended(buyer.fund(world, &attempt).await)?,
            ("funded", "paid")
        );
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 1);
        Ok(())
    });
}

#[test]
fn test_swap_payment_past_the_funding_deadline_is_never_funded() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        assert!(waits(buyer.fail(&attempt).await), "it may still be funded");
        world.advance_ms(FUND_MS);
        assert_eq!(
            ended(buyer.fund(world, &attempt).await)?,
            ("unfunded", "failed")
        );
        let record = buyer.read().await?;
        assert!(record.unfunded && !record.funding_started);
        buyer.assert_never_paid(&attempt).await?;
        // A repeat of either call answers the same.
        for again in [
            buyer.fund(world, &attempt).await,
            buyer.fail(&attempt).await,
        ] {
            assert_eq!(ended(again)?, ("unfunded", "resolved"));
        }
        Ok(())
    });
}

#[test]
fn test_swap_payment_stops_where_the_dispatch_closes_its_fence() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        // The deadline passes while the write is on its way.
        world.hold_back_next("POST", "/ops");
        let late = async {
            while world.held_back_now() < 1 {
                tokio::task::yield_now().await;
            }
            world.advance_ms(FUND_MS);
            world.let_go();
        };
        let (funding, ()) = tokio::join!(buyer.fund(world, &attempt), late);
        assert_eq!(ended(funding)?, ("unfunded", "failed"));
        let record = buyer.read().await?;
        assert!(record.unfunded && !record.funding_started);
        buyer.assert_never_paid(&attempt).await
    });
}

#[test]
fn test_swap_payment_with_an_invoice_expiring_too_soon_is_never_funded() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Submarine).await?;
        let attempt = buyer.contracted(world).await?;
        // One lockup for each direction, and a txid that is one.
        for lockup in [
            None,
            Some(SwapLockup {
                txid: "ab".into(),
                invoice_expires_at_s: u64::MAX / 1000,
            }),
        ] {
            assert!(invalid(
                buyer
                    .wallet
                    .swap_fund_payment(attempt.clone(), lockup)
                    .await
            ));
        }
        // One second short of the funding window and seven blocks.
        let lockup = SwapLockup {
            txid: TXID.into(),
            invoice_expires_at_s: world.now_ms() / 1000 + 600 + 600 * 7 - 1,
        };
        let funding = Box::pin(
            buyer
                .wallet
                .swap_fund_payment(attempt.clone(), Some(lockup)),
        )
        .await;
        assert_eq!(ended(funding)?, ("unfunded", "failed"));
        let record = buyer.read().await?;
        assert!(record.unfunded && record.observed.funding_txid.is_none());
        buyer.assert_never_paid(&attempt).await
    });
}

#[test]
fn test_swap_payment_of_a_cancelled_request_is_recorded_unfunded() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        let sale = buyer.shop.payee_activity().await?;
        let sale = sale.first().ok_or("no sale")?.record;
        Box::pin(buyer.shop.cancel_sent_request(&sale, None)).await?;
        receive(&buyer.wallet, 0).await?;
        let (how, _) = ended(buyer.fund(world, &attempt).await)?;
        assert_eq!(how, "unfunded");
        assert!(buyer.read().await?.unfunded);
        buyer.assert_never_paid(&attempt).await
    });
}

#[test]
fn test_swap_payment_restored_from_a_backup_is_never_funded() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        let backup = buyer.wallet.backup().await?;
        buyer.wallet.shutdown().await?;
        buyer.wallet = buyer.host.restore(buyer.app_id.clone(), backup).await?;
        receive(&buyer.wallet, 0).await?;
        assert!(buyer.fund(world, &attempt).await.is_err());
        assert!(buyer.fail(&attempt).await.is_err());
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
        let record = buyer.read().await?;
        assert!(!record.funding_started && !record.unfunded);
        Ok(())
    });
}

#[test]
fn test_swap_payment_is_not_funded_on_an_upload_after_a_provider_loss() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        buyer.wallet.shutdown().await?;
        let owner = world.identity("buyer")?;
        Box::pin(world.set_account_missing("https://buyer.payments.test", &owner, true)).await?;
        let successor = "https://swap-successor.payments.test";
        world.add_dispatch(successor, &[&owner]).await?;
        Box::pin(buyer.signer.declare_provider_loss(
            successor,
            pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
        ))
        .await?;
        buyer.wallet = buyer.host.load(buyer.app_id.clone()).await?;
        for _ in 0..8 {
            let _ = Box::pin(buyer.wallet.receive()).await;
        }
        assert!(waits(buyer.fund(world, &attempt).await));
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
        assert!(!buyer.read().await?.funding_started);
        Ok(())
    });
}

#[test]
fn test_swap_payment_with_no_commit_fails_on_its_own() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        assert!(waits(buyer.fund(world, &attempt).await));
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        buyer.assert_never_paid(&attempt).await?;
        // Its commit can't be made any more.
        assert!(invalid(buyer.commit(&attempt).await));
        assert!(buyer.wallet.swap_records().await?.is_empty());
        Ok(())
    });
}

#[test]
fn test_swap_payment_waits_while_its_commit_may_land() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        world.unreachable("POST", "/ops");
        assert!(buyer.commit(&attempt).await.is_err());
        let marker = format!("committing/{attempt}").into_bytes();
        assert!(local(&buyer.wallet, marker.clone()).await?.is_some());
        assert!(waits(buyer.fail(&attempt).await));
        assert!(buyer.payment(&attempt).await?.commit_pending);
        // It lands with a later call, and names no batch any more.
        receive(&buyer.wallet, 0).await?;
        assert!(buyer.read().await?.commit.is_some());
        assert!(local(&buyer.wallet, marker).await?.is_none());
        Ok(())
    });
}

/// Records a refusal with `code` of the commit, or of a status request when `asked`, and says
/// whether the attempt fails on it.
async fn fails_on(world: &World, code: &str, asked: bool) -> Res<bool> {
    let buyer = buyer(world, Dir::Reverse).await?;
    let attempt = buyer.open().await?;
    let commit = buyer.commit(&attempt).await?;
    assert!(waits(buyer.fail(&attempt).await), "nothing is proven yet");
    let (answered, request) = if asked {
        let sent = buyer
            .wallet
            .swap_request_status(pubky_id(&buyer.provider), QID.into())
            .await?;
        let mut held = buyer.wallet.swap_held().await?.into_iter();
        let kept = held
            .find(|held| held.kind == SwapHeldKind::StatusRequest)
            .and_then(|held| held.kept)
            .ok_or("request not kept")?;
        (sent.hash, serde_json::from_str(&kept)?)
    } else {
        (commit.hash, Value::Null)
    };
    let body = json!({"code": code, "reason": "no"});
    let message = buyer.kept(world, "swap.refusal", &answered, body).await?;
    let written = buyer
        .write(|record| record["refusal"] = json!({"message": message, "request": request}))
        .await?;
    assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
    let failed = buyer.fail(&attempt).await;
    if waits_ref(&failed) {
        assert!(buyer.payment(&attempt).await?.commit_pending);
        return Ok(false);
    }
    assert_eq!(ended(failed)?, ("unfunded", "failed"));
    buyer.assert_never_paid(&attempt).await?;
    Ok(true)
}

fn waits_ref<T>(result: &Result<T, WalletError>) -> bool {
    matches!(result, Err(error) if refused_not_now(error))
}

#[test]
fn test_swap_payment_fails_on_a_refusal_that_made_no_swap() {
    run(Backend::Scripted, async |world: &World| {
        assert!(fails_on(world, "liquidity_unavailable", false).await?);
        Ok(())
    });
}

#[test]
fn test_swap_payment_fails_on_a_status_request_answered_not_found() {
    run(Backend::Scripted, async |world: &World| {
        assert!(fails_on(world, "not_found", true).await?);
        Ok(())
    });
}

#[test]
fn test_swap_payment_waits_on_a_refusal_that_proves_nothing() {
    run(Backend::Scripted, async |world: &World| {
        assert!(!fails_on(world, "internal_error", false).await?);
        Ok(())
    });
}

#[test]
fn test_swap_payment_fails_once_the_quote_expired_with_no_contract() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        let contract = buyer.contract(world, &commit).await?;
        assert!(waits(buyer.fail(&attempt).await));
        world.advance_ms(VALID_MS + 1000);
        // A contract is refused by its fence from then on, with no fence for the host to set.
        let late = buyer
            .write(|record| {
                record["contract"] = contract;
                record["recovered"] = json!(false);
            })
            .await?;
        assert_eq!(late, SwapWrite::FenceClosed);
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        buyer.assert_never_paid(&attempt).await
    });
}

#[test]
fn test_swap_payment_commit_pays_the_payee_its_exact_amount() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let pay_to = |sats: &str| json!({"address": "payee-destination", "amount_sat": sats});
        let other_claim = b64(&[9; 32]);
        for paykit in [
            json!({"attempt_id": attempt}),
            json!({"attempt_id": attempt, "pay_to": pay_to("20600")}),
            json!({"attempt_id": attempt, "pay_to": pay_to("20000"), "claim_key": other_claim}),
        ] {
            assert!(invalid(buyer.commit_with(paykit).await));
        }
        let claim_key = b64(&buyer.payment(&attempt).await?.obligation);
        let paykit =
            json!({"attempt_id": attempt, "pay_to": pay_to("20000"), "claim_key": claim_key});
        buyer.commit_with(paykit).await?;
        Ok(())
    });
}

#[test]
fn test_swap_payment_held_before_its_handoff_is_not_called_funded() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        // The claim can't be read: the payment is held and the attempt still waits.
        world.unreachable("GET", "/claims");
        let held = buyer.fund(world, &attempt).await;
        if held.is_ok() {
            return Err("a held payment was called funded".into());
        }
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
        assert!(buyer.payment(&attempt).await?.commit_pending);
        assert_eq!(
            ended(buyer.fund(world, &attempt).await)?,
            ("funded", "paid")
        );
        Ok(())
    });
}

#[test]
fn test_swap_payment_made_as_the_wallet_stops_is_told_funded() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        buyer.account.park.store(true, Ordering::SeqCst);
        // The store is taken from the wallet while the method pays: the journal can't be read
        // after the call.
        let stop = async {
            buyer.account.entered.notified().await;
            DeviceStore::hold_installation(buyer.root.path(), true);
            buyer.account.park.store(false, Ordering::SeqCst);
            buyer.account.finish.notify_one();
        };
        let (funding, ()) = tokio::join!(buyer.fund(world, &attempt), stop);
        DeviceStore::hold_installation(buyer.root.path(), false);
        assert_eq!(ended(funding)?, ("funded", "pending"));
        assert!(buyer.fund(world, &attempt).await.is_err());
        buyer.wallet.resume_payments().await?;
        assert!(buyer.payment(&attempt).await?.paid_by_method);
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 1);
        assert!(!buyer.read().await?.unfunded);
        Ok(())
    });
}

#[test]
fn test_swap_payment_evidence_is_never_written_on_a_record_resolved_meanwhile() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        buyer
            .write(|record| record["user_resolved"] = json!(true))
            .await?;
        assert!(waits(buyer.fund(world, &attempt).await));
        // The same, for a write built on the record from before it was resolved.
        let mut before = buyer.read().await?;
        before.user_resolved = false;
        let mut mine = before.clone();
        mine.funding_started = true;
        let written = buyer
            .wallet
            .with_wallet(move |app| {
                Box::pin(
                    async move { crate::swap::write_record(app, Some(before), mine, true).await },
                )
            })
            .await;
        assert!(waits(written));
        assert!(!buyer.read().await?.funding_started);
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
        Ok(())
    });
}

#[test]
fn test_swap_write_record_fences_the_funding_of_a_swap_that_pays_no_attempt() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let commit = buyer.commit_with(Value::Null).await?;
        let funding = |record: &mut Value| record["funding_started"] = json!(true);
        // Nothing to fund yet.
        assert!(buyer.write(funding).await.is_err());
        let contract = buyer.contract(world, &commit).await?;
        buyer
            .write(|record| {
                record["contract"] = contract;
                record["recovered"] = json!(false);
            })
            .await?;
        world.advance_ms(FUND_MS + 1000);
        assert_eq!(buyer.write(funding).await?, SwapWrite::FenceClosed);
        assert!(!buyer.read().await?.funding_started);
        Ok(())
    });
}

#[test]
fn test_swap_payment_evidence_is_written_only_by_its_funding() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        buyer.contracted(world).await?;
        let read = serde_json::to_string(&buyer.read().await?)?;
        let mut mine: Value = serde_json::from_str(&read)?;
        mine["funding_started"] = json!(true);
        let written = buyer.wallet.swap_write_record(Some(read), mine.to_string());
        assert!(invalid(written.await));
        assert!(!buyer.read().await?.funding_started);
        Ok(())
    });
}

#[test]
fn test_swap_payment_opens_only_what_the_quote_delivers() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let open =
            |frame: String, payment| Box::pin(buyer.wallet.swap_open_payment(frame, payment));
        // Another endpoint than the quote's.
        let elsewhere = SwapPayment::Request {
            id: buyer.request.into(),
            options: PaymentOptions {
                endpoint: Some(LIGHTNING.into()),
                ..Default::default()
            },
        };
        assert!(invalid(open(buyer.frame()?, elsewhere).await));
        assert!(invalid(open("not a frame".into(), buyer.request()).await));
        // A commit names an attempt opened here for its quote.
        assert!(invalid(buyer.commit("AAAAAAAAAAAAAAAAAAAAAA").await));
        assert!(buyer.wallet.payments().await?.is_empty());

        // A quote that delivers another amount ends the attempt with nothing paid: a reverse
        // one that leaves the claim no fee.
        let owner = world.identity("buyer")?.public();
        let now_ms = world.now_ms();
        let mut body = quote(Dir::Reverse, (now_ms + VALID_MS) / 1000);
        body["amount_sat"] = json!("20000");
        body["total_sat"] = json!("20708");
        let other = record_with(&buyer.wallet, buyer.provider, owner, now_ms, body).await?;
        let other: Value = serde_json::from_str(&other)?;
        let frame = other["quote"].as_str().ok_or("quote")?.to_owned();
        let refused = open(frame, buyer.request()).await?;
        assert!(refused.attempt.is_none());
        assert!(matches!(
            refused.result.decision,
            PaymentDecision::Error { .. }
                | PaymentDecision::Outcome {
                    outcome: PaymentOutcome::Failed { .. }
                }
        ));
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);

        // Nothing is opened for an expired quote.
        world.advance_ms(VALID_MS);
        assert!(invalid(open(buyer.frame()?, buyer.request()).await));
        buyer.wallet.shutdown().await?;
        buyer.wallet = buyer.host.load(buyer.app_id.clone()).await?;
        assert!(!buyer
            .wallet
            .payments()
            .await?
            .iter()
            .any(|payment| payment.commit_pending));
        Ok(())
    });
}
