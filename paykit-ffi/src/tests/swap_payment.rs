//! Paying a Paykit attempt with a swap (`specs/v0.2/capabilities-and-routing.md` Section 4.2).

use super::{
    contacts::host_with_fault,
    lookups::{as_time_passes, soon},
    method::Account,
    reconcile::{receive, shop},
    storage::DeviceStore,
    swap::{self, hash_of, local, record_with, Res, KEY, PAYMENT_HASH, QID},
    wallet::{enrolled_wallet, run},
    TestResult,
};
use crate::swap::{deadline_between, funding_deadline_ms, quote_of};
use crate::swap_payment::settled;
use crate::swap_requests::may_lack;
use crate::{
    swap_payment_outcome, Amount, BillingPeriod, NativeWallet, PaymentDecision, PaymentEntry,
    PaymentOptions, PaymentOutcome, PaymentRefusal, PaymentStage, StorageError, SwapFacts,
    SwapFunding, SwapHeldKind, SwapLockup, SwapOpening, SwapPayment, SwapPaymentOutcome,
    SwapRecordRead, SwapSent, SwapSpend, SwapWrite, WalletError, WalletHost, WalletScopes,
};
use paykit_lib::bodies::ListEndpoint;
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{Paykit, RequestDestination, RequestDraft, RequestRef};
use pubky_dispatch_client::app::{LocalWrite, RecordContent, RecordTarget, SharedRecord};
use pubky_dispatch_core::enc::{b64, hash, pubky_id, unb64};
use pubky_dispatch_core::message::{message_hash, Message, Sender};
use pubky_dispatch_core::time::rfc3339;
use pubky_dispatch_harness::{Backend, World};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use swap_protocol::collection;
use swap_protocol::kinds::{uuid_bytes, Dir};
use swap_protocol::record::SwapRecord;
use swap_protocol::PROTOCOL;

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
        self.open_for(self.request()).await
    }

    async fn open_for(&self, payment: SwapPayment) -> Res<String> {
        let opened = Box::pin(self.wallet.swap_open_payment(self.frame()?, payment)).await?;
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
        let payment = self.payment(attempt).await.ok();
        let claim_key = payment.map(|payment| b64(&payment.obligation));
        self.commit_with(json!({"attempt_id": attempt, "claim_key": claim_key, "pay_to": pay_to}))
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
        self.contract_for(world, &attempt).await?;
        Ok(attempt)
    }

    /// Commits for the open `attempt` and records the contract that answers it.
    async fn contract_for(&self, world: &World, attempt: &str) -> TestResult {
        let commit = self.commit(attempt).await?;
        let contract = self.contract(world, &commit).await?;
        let written = self
            .write(|record| {
                record["contract"] = contract;
                record["recovered"] = json!(false);
            })
            .await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        Ok(())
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

    /// The identity's Dispatch provider is lost, and the wallet uploads its records to another.
    async fn lose_provider(&mut self, world: &World) -> TestResult {
        self.declare_loss(world).await?;
        self.wallet = self.host.load(self.app_id.clone()).await?;
        for _ in 0..8 {
            let _ = Box::pin(self.wallet.receive_and_look_up()).await;
        }
        Ok(())
    }

    /// The identity's Dispatch provider is lost, with the wallet stopped.
    async fn declare_loss(&mut self, world: &World) -> TestResult {
        self.wallet.shutdown().await?;
        let owner = world.identity("buyer")?;
        Box::pin(world.set_account_missing("https://buyer.payments.test", &owner, true)).await?;
        let successor = "https://swap-successor.payments.test";
        world.add_dispatch(successor, &[&owner]).await?;
        Box::pin(self.signer.declare_provider_loss(
            successor,
            pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
        ))
        .await?;
        Ok(())
    }

    fn target(&self) -> Res<RecordTarget> {
        let quote_id = uuid_bytes(QID).ok_or("qid")?;
        let natural = collection::natural_key(&self.provider, &quote_id);
        Ok(RecordTarget::new(collection::collection(), &natural))
    }

    /// Puts the record read now with `change`, past the swap rules, as another app's write or
    /// one from before a loss may stand.
    async fn put(&self, change: impl FnOnce(&mut Value)) -> TestResult {
        let mut record = serde_json::to_value(self.read().await?)?;
        change(&mut record);
        self.put_value(serde_json::to_vec(&record)?).await
    }

    /// Puts a quote of `body` in the place of the recorded one, with the commit and the
    /// contract made over it.
    async fn requote(&self, world: &World, body: Value) -> TestResult {
        let owner = world.identity("buyer")?.public();
        let now_ms = world.now_ms();
        let other = record_with(&self.wallet, self.provider, owner, now_ms, body).await?;
        let other: Value = serde_json::from_str(&other)?;
        let quote = quote_of(other["quote"].as_str().ok_or("quote")?).ok_or("quote")?;
        let mut record = serde_json::to_value(self.read().await?)?;
        record["quote"] = other["quote"].clone();
        let mut answered = quote.hash;
        for kept in ["commit", "contract"] {
            let json = unb64(record[kept]["msg"].as_str().ok_or("message")?)?;
            let mut message = Message::parse(&json, &[])?;
            message.refs = vec![answered];
            let json = message.to_json()?;
            answered = message_hash(&json);
            record[kept]["msg"] = json!(b64(&json));
        }
        self.put_value(serde_json::to_vec(&record)?).await
    }

    /// Puts `value` in the record's place, whatever it holds.
    async fn put_value(&self, value: Vec<u8>) -> TestResult {
        let target = self.target()?;
        self.wallet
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

    /// Records the provider's refusal with `code` of the commit, or of a status request when
    /// `asked`.
    async fn refuse(
        &self,
        world: &World,
        commit: &SwapSent,
        code: &str,
        asked: bool,
    ) -> TestResult {
        let (answered, request) = if asked {
            let sent = self
                .wallet
                .swap_request_status(pubky_id(&self.provider), QID.into())
                .await?;
            let mut held = self.wallet.swap_held().await?.into_iter();
            let kept = held
                .find(|held| held.kind == SwapHeldKind::StatusRequest)
                .and_then(|held| held.kept)
                .ok_or("request not kept")?;
            (sent.hash, serde_json::from_str(&kept)?)
        } else {
            (commit.hash.clone(), Value::Null)
        };
        let body = json!({"code": code, "reason": "no"});
        let message = self.kept(world, "swap.refusal", &answered, body).await?;
        let written = self
            .write(|record| record["refusal"] = json!({"message": message, "request": request}))
            .await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        Ok(())
    }

    /// The payee cancels the request, and the waiting attempt ends with nothing started.
    async fn cancelled(&mut self) -> TestResult {
        let sale = self.shop.payee_activity().await?;
        let sale = sale.entries.first().ok_or("no sale")?.record;
        Box::pin(self.shop.cancel_sent_request(&sale, None)).await?;
        receive(&self.wallet, 0).await?;
        self.wallet.resume_payments().await?;
        Ok(())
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

/// A wait the host makes the same call again after, with nothing to show the user.
fn waits<T>(result: Result<T, WalletError>) -> bool {
    waits_ref(&result)
}

fn waits_ref<T>(result: &Result<T, WalletError>) -> bool {
    matches!(result, Err(WalletError::RetryLater { .. }))
}

/// A refusal no repeat clears, with `code`.
fn needs_user<T>(result: Result<T, WalletError>, code: &str) -> bool {
    matches!(result, Err(error) if swap::needs_user(&error, code))
}

/// The refusal of a second commit to a quote.
fn quote_used<T>(result: Result<T, WalletError>) -> bool {
    matches!(result, Err(WalletError::Permanent { failure })
        if failure.code() == "swap_quote_used")
}

fn invalid<T>(result: Result<T, WalletError>) -> bool {
    matches!(result, Err(WalletError::InvalidInput { .. }))
}

/// The refusal of the quote itself.
fn refuses_the_quote<T>(result: Result<T, WalletError>) -> bool {
    matches!(result, Err(WalletError::InvalidInput { field }) if field == "quote")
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

/// Fund the swap while the method takes long, answers `told`, and read the wallet's payments
/// meanwhile. A refusal ends the swap unfunded, as one that comes at once does.
async fn funds_beside_another_call(world: &World, told: &'static str) -> TestResult {
    let buyer = buyer(world, Dir::Reverse).await?;
    let attempt = buyer.contracted(world).await?;
    let account = &buyer.account;
    account.park.store(true, Ordering::SeqCst);
    account.fail_pay.store(told == "failed", Ordering::SeqCst);
    account
        .refuse_pay
        .store(told == "refused", Ordering::SeqCst);
    let meanwhile = async {
        account.entered.notified().await;
        let payment = buyer.payment(&attempt).await?;
        assert!(matches!(payment.stage, PaymentStage::Paying));
        account.finish.notify_one();
        TestResult::Ok(())
    };
    let (funded, meanwhile) =
        soon(async { tokio::join!(Box::pin(buyer.fund(world, &attempt)), meanwhile) }).await;
    meanwhile?;
    let refused = told == "refused";
    let expected = if refused {
        ("unfunded", "failed")
    } else {
        ("funded", told)
    };
    assert_eq!(ended(funded)?, expected);
    assert_eq!(buyer.read().await?.unfunded, refused);
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_swap_payment_holds_up_no_other_call_and_answers_its_outcome() {
    for told in ["paid", "failed", "refused"] {
        run(Backend::Scripted, async move |world: &World| {
            funds_beside_another_call(world, told).await
        });
    }
}

/// The attempt of `buyer`'s swap whose funding the method holds, the call that funds it gone:
/// the method refuses it once the account's `finish` is notified.
async fn refusal_held(world: &World, buyer: &Buyer) -> Res<String> {
    let attempt = buyer.contracted(world).await?;
    let account = &buyer.account;
    account.park.store(true, Ordering::SeqCst);
    account.refuse_pay.store(true, Ordering::SeqCst);
    {
        let mut funding = Box::pin(buyer.fund(world, &attempt));
        let entered = soon(async {
            tokio::select! {
                _ = &mut funding => false,
                () = account.entered.notified() => true,
            }
        });
        assert!(entered.await);
    }
    // The wallet goes on.
    assert!(matches!(
        buyer.payment(&attempt).await?.stage,
        PaymentStage::Paying
    ));
    Ok(attempt)
}

/// The method refuses to fund the swap once the call that funds it is gone: the wallet ends the
/// attempt and records the swap unfunded by itself, and the next call of either kind (`funds`)
/// says so.
async fn refused_once_the_call_is_gone(world: &World, funds: bool) -> TestResult {
    let buyer = buyer(world, Dir::Reverse).await?;
    let attempt = refusal_held(world, &buyer).await?;
    let account = &buyer.account;
    account.finish.notify_one();
    let over = async {
        while !matches!(buyer.payment(&attempt).await?.stage, PaymentStage::Finished) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        TestResult::Ok(())
    };
    soon(over).await?;
    assert!(buyer.read().await?.unfunded);
    let next = if funds {
        buyer.fund(world, &attempt).await
    } else {
        buyer.fail(&attempt).await
    };
    assert_eq!(ended(next)?, ("unfunded", "resolved"));
    assert!(buyer.read().await?.unfunded);
    assert_eq!(account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_swap_payment_refused_once_its_call_is_gone_ends_by_itself() {
    for funds in [true, false] {
        run(Backend::Scripted, async move |world: &World| {
            refused_once_the_call_is_gone(world, funds).await
        });
    }
}

/// The same refusal while the store lists no payments, though it gives each by its key: the
/// wallet records the swap unfunded all the same.
async fn refused_while_no_payments_are_listed(world: &World) -> TestResult {
    let buyer = buyer(world, Dir::Reverse).await?;
    let attempt = refusal_held(world, &buyer).await?;
    let unlisted = async || {
        matches!(
            buyer.wallet.payments().await,
            Err(WalletError::Storage {
                failure: StorageError::Unavailable
            })
        )
    };
    DeviceStore::hold_payment_scans(buyer.root.path(), true);
    assert!(unlisted().await);
    buyer.account.finish.notify_one();
    let over = async {
        while !buyer.read().await?.unfunded {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        TestResult::Ok(())
    };
    soon(over).await?;
    assert!(unlisted().await);
    DeviceStore::hold_payment_scans(buyer.root.path(), false);
    assert!(matches!(
        buyer.payment(&attempt).await?.stage,
        PaymentStage::Finished
    ));
    assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn test_swap_payment_refused_while_no_payments_are_listed_ends_by_itself() {
    run(Backend::Scripted, refused_while_no_payments_are_listed);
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
        let sale = sale.entries.first().ok_or("no sale")?.record;
        Box::pin(buyer.shop.cancel_sent_request(&sale, None)).await?;
        receive(&buyer.wallet, 0).await?;
        let funding = buyer.fund(world, &attempt).await?;
        // Told in the bindings' fixed words.
        let SwapFunding::Unfunded {
            outcome: PaymentOutcome::Failed { reason, .. },
        } = funding
        else {
            return Err("not told failed".into());
        };
        assert!(reason.contains("attempt_failed"), "{reason}");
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
        buyer.lose_provider(world).await?;
        assert!(needs_user(
            buyer.fund(world, &attempt).await,
            "swap_not_fundable"
        ));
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
        assert!(buyer.wallet.swap_records().await?.records.is_empty());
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
    buyer.refuse(world, &commit, code, asked).await?;
    let failed = buyer.fail(&attempt).await;
    if waits_ref(&failed) {
        assert!(buyer.payment(&attempt).await?.commit_pending);
        return Ok(false);
    }
    assert_eq!(ended(failed)?, ("unfunded", "failed"));
    buyer.assert_never_paid(&attempt).await?;
    // Proven to have made no swap, the commit is awaited no more after a provider loss.
    buyer.put(|record| record["uploaded"] = json!(true)).await?;
    let (how, _) = ended(buyer.fail(&attempt).await)?;
    assert_eq!(how, "unfunded");
    Ok(true)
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

/// The attempt of a recorded swap ends in time also where its quote is one no wallet takes
/// now, as another version may have recorded it: it lasts too long, and its `member` is out of
/// bounds.
fn ends_whatever_its_quote(contracted: bool, member: &'static str, value: u64) {
    run(Backend::Scripted, async move |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = if contracted {
            buyer.contracted(world).await?
        } else {
            let attempt = buyer.open().await?;
            buyer.commit(&attempt).await?;
            attempt
        };
        let owner = world.identity("buyer")?.public();
        let now_ms = world.now_ms();
        let mut body = quote(Dir::Reverse, now_ms / 1000 + 400);
        body[member] = json!(value);
        let other = record_with(&buyer.wallet, buyer.provider, owner, now_ms, body).await?;
        let other: Value = serde_json::from_str(&other)?;
        buyer
            .put(|record| record["quote"] = other["quote"].clone())
            .await?;
        let provider = pubky_id(&buyer.provider);
        let answers = async || -> Res<SwapPaymentOutcome> {
            let read = buyer.wallet.swap_read_record(provider.clone(), QID.into());
            let read = read.await?.ok_or("no record")?;
            let facts = SwapFacts::default();
            Ok(swap_payment_outcome(attempt.clone(), read, facts)?)
        };
        assert!(waits(buyer.fail(&attempt).await));
        assert_eq!(answers().await?, SwapPaymentOutcome::Unavailable);

        world.advance_ms(if contracted { FUND_MS } else { 401_000 });
        assert_eq!(answers().await?, SwapPaymentOutcome::Failed);
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        buyer.assert_never_paid(&attempt).await
    });
}

/// Confirmations that leave the claim too few blocks, and a timeout and confirmations below the
/// least a quote may have (swap spec Section 5).
const OUT_OF_BOUNDS: [(&str, u64); 3] = [
    ("required_confirmations", 144 - 42 + 1),
    ("required_confirmations", 0),
    ("htlc_timeout_blocks", 71),
];

/// Before its funding deadline a contract is funded only while its quote is within the bounds a
/// wallet pays by (swap spec Section 5): over any other, nothing is handed over.
#[test]
fn test_swap_payment_funds_no_contract_over_a_quote_out_of_bounds() {
    for (member, value, funded) in [
        ("htlc_timeout_blocks", 144, true),
        ("htlc_timeout_blocks", 71, false),
        ("required_confirmations", 0, false),
    ] {
        run(Backend::Scripted, async move |world: &World| {
            let buyer = buyer(world, Dir::Reverse).await?;
            let attempt = buyer.contracted(world).await?;
            let mut body = quote(Dir::Reverse, (world.now_ms() + VALID_MS) / 1000);
            body[member] = json!(value);
            buyer.requote(world, body).await?;
            let answer = buyer.fund(world, &attempt).await;
            if funded {
                assert_eq!(ended(answer)?, ("funded", "paid"));
                return Ok(());
            }
            assert!(
                matches!(&answer, Err(WalletError::InvalidInput { field }) if field == "contract")
            );
            assert!(!buyer.read().await?.funding_started);
            assert!(buyer.payment(&attempt).await?.commit_pending);
            world.advance_ms(FUND_MS);
            assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
            buyer.assert_never_paid(&attempt).await
        });
    }
}

#[test]
fn test_swap_payment_with_a_contract_ends_whatever_its_quote() {
    for (member, value) in OUT_OF_BOUNDS {
        ends_whatever_its_quote(true, member, value);
    }
}

#[test]
fn test_swap_payment_with_no_contract_ends_whatever_its_quote() {
    for (member, value) in OUT_OF_BOUNDS {
        ends_whatever_its_quote(false, member, value);
    }
}

#[test]
fn test_swap_payment_commit_names_its_claim_and_the_payees_exact_amount() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let pay_to = |sats: &str| json!({"address": "payee-destination", "amount_sat": sats});
        let claim_key = b64(&buyer.payment(&attempt).await?.obligation);
        let other_claim = b64(&[9; 32]);
        for paykit in [
            json!({"attempt_id": attempt, "claim_key": claim_key}),
            json!({"attempt_id": attempt, "pay_to": pay_to("20600"), "claim_key": claim_key}),
            json!({"attempt_id": attempt, "pay_to": pay_to("20000")}),
            json!({"attempt_id": attempt, "pay_to": pay_to("20000"), "claim_key": other_claim}),
        ] {
            assert!(invalid(buyer.commit_with(paykit).await));
        }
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

/// Put the request on hold as messages missed until now do (Paykit spec 7.2). Each `epoch` is
/// another hold.
async fn hold(world: &World, wallet: &NativeWallet, epoch: u8) -> TestResult {
    let kept = |key: &str, data: Value| LocalWrite::Put {
        key: key.into(),
        value: json!({ "v": 11, "d": data }).to_string().into_bytes(),
    };
    let writes = [
        kept("he", json!(b64(&[epoch; 16]))),
        kept("mh", json!({ "bound_ms": world.now_ms() })),
    ];
    wallet
        .lend(async move |app| app.app_mut().protocol_commit("paykit", &writes).await)
        .await??;
    Ok(())
}

/// The refusal a result that needs the user carries with `code`.
fn refused<T>(result: Result<T, WalletError>, code: &str) -> Res<Arc<PaymentRefusal>> {
    match result {
        Err(WalletError::NeedsUser { failure }) if failure.code() == code => {
            Ok(failure.refusal().ok_or("no refusal")?)
        }
        Err(error) => Err(format!("{error:?} instead of {code}").into()),
        Ok(_) => Err(format!("no {code}").into()),
    }
}

#[test]
fn test_swap_payment_held_as_possibly_cancelled_goes_on_once_confirmed() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        let id = crate::RequestId::from(buyer.request);
        let confirm = |held| buyer.wallet.confirm_possibly_cancelled(id.clone(), held);
        hold(world, &buyer.wallet, 1).await?;
        let first = refused(buyer.fund(world, &attempt).await, "held_after_restore")?;
        let listed = buyer.wallet.requests().await?.entries;
        assert!(listed.iter().any(|request| request.held.is_some()));

        // A payment confirmed anew doesn't let the one already started go on.
        let options = PaymentOptions {
            confirmed_refusals: vec![first.clone()],
            ..PaymentOptions::default()
        };
        let again = buyer.wallet.pay_request(id.clone(), options).await?;
        assert!(matches!(again.decision, PaymentDecision::Error { .. }));
        refused(buyer.fund(world, &attempt).await, "held_after_restore")?;

        // More was missed since the user was asked: nothing is confirmed by the earlier answer.
        hold(world, &buyer.wallet, 2).await?;
        let second = refused(confirm(first).await, "held_after_restore")?;
        refused(buyer.fund(world, &attempt).await, "held_after_restore")?;
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
        assert!(buyer.payment(&attempt).await?.commit_pending);

        confirm(second).await?;
        assert_eq!(
            ended(buyer.fund(world, &attempt).await)?,
            ("funded", "paid")
        );
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 1);
        Ok(())
    });
}

#[test]
fn test_request_possibly_cancelled_takes_no_other_refusal() {
    let other = Arc::new(PaymentRefusal(paykit_sdk::Refusal::PeriodNotStarted));
    run(Backend::Scripted, async move |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let id = crate::RequestId::from(buyer.request);
        let confirmed = buyer
            .wallet
            .confirm_possibly_cancelled(id, other.clone())
            .await;
        assert!(matches!(confirmed, Err(WalletError::InvalidInput { field }) if field == "held"));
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
            DeviceStore::withhold(buyer.root.path(), true);
            buyer.account.park.store(false, Ordering::SeqCst);
            buyer.account.finish.notify_one();
        };
        let (funding, ()) = tokio::join!(buyer.fund(world, &attempt), stop);
        DeviceStore::withhold(buyer.root.path(), false);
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
        assert!(needs_user(
            buyer.fund(world, &attempt).await,
            "swap_not_fundable"
        ));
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
        assert!(needs_user(written, "swap_not_fundable"));
        assert!(!buyer.read().await?.funding_started);
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
        Ok(())
    });
}

#[test]
fn test_swap_payment_ended_before_its_claim_shows_it_is_told_pending() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        // The evidence is written, and the payment held.
        world.unreachable("GET", "/claims");
        assert!(buyer.fund(world, &attempt).await.is_err());
        let sale = buyer.shop.payee_activity().await?;
        let sale = sale.entries.first().ok_or("no sale")?.record;
        Box::pin(buyer.shop.cancel_sent_request(&sale, None)).await?;
        receive(&buyer.wallet, 0).await?;
        // The claim's `failed` gets no answer.
        world.unreachable("POST", "/ops");
        assert_eq!(
            ended(buyer.fund(world, &attempt).await)?,
            ("unfunded", "pending")
        );
        assert!(buyer.read().await?.unfunded);
        buyer.wallet.resume_payments().await?;
        assert_eq!(
            ended(buyer.fund(world, &attempt).await)?,
            ("unfunded", "resolved")
        );
        buyer.assert_never_paid(&attempt).await
    });
}

#[test]
fn test_swap_payment_rebuilt_record_is_recorded_unfunded() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        // As rebuilt from the provider's listing, which names no attempt.
        for paykit in [json!({"attempt_id": null}), Value::Null] {
            buyer
                .put(|record| {
                    record["paykit"] = paykit;
                    record["recovered"] = json!(true);
                })
                .await?;
            assert!(waits(buyer.fail(&attempt).await), "it may still be funded");
        }
        assert!(needs_user(
            buyer.fund(world, &attempt).await,
            "swap_not_fundable"
        ));
        world.advance_ms(FUND_MS);
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        assert!(buyer.read().await?.unfunded);
        buyer.assert_never_paid(&attempt).await
    });
}

/// What a disputed record says ends nothing: a copy that is gone may have shown more. It counts
/// as an upload also where its writer left that out.
#[test]
fn test_swap_payment_of_a_disputed_record_is_never_funded_nor_ended_by_it() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        buyer.put(|record| record["disputed"] = json!(true)).await?;
        assert!(needs_user(
            buyer.fund(world, &attempt).await,
            "swap_not_fundable"
        ));
        buyer.put(|record| record["unfunded"] = json!(true)).await?;
        assert!(waits(buyer.fail(&attempt).await), "it may still be funded");
        // Nor does its funding deadline: only the user's word ends it.
        world.advance_ms(FUND_MS);
        assert!(needs_user(
            buyer.fund(world, &attempt).await,
            "swap_not_fundable"
        ));
        assert!(waits(buyer.fail(&attempt).await), "the user ends it");
        assert!(buyer.payment(&attempt).await?.commit_pending);
        // Nor does `final_at`, which may stand for a refund or a payment.
        buyer
            .put(|record| record["final_at"] = json!("2027-01-18T12:00:00.000Z"))
            .await?;
        assert!(waits(buyer.fail(&attempt).await), "final isn't unfunded");
        buyer
            .put(|record| {
                record.as_object_mut().map(|r| r.remove("final_at"));
            })
            .await?;
        let resolved = buyer
            .write(|record| record["user_resolved"] = json!(true))
            .await?;
        assert!(matches!(resolved, SwapWrite::Written { .. }));
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        buyer.assert_never_paid(&attempt).await
    });
}

/// Nor does the user's word on a disputed record that shows the swap was funded, or that doesn't
/// say whether its contract was recovered.
#[test]
fn test_swap_payment_of_a_disputed_funded_swap_stays_open() {
    let shown = [
        (Dir::Submarine, json!({"preimage": "11".repeat(32)})),
        (
            Dir::Reverse,
            json!({"observed": {"claim_txid": "22".repeat(32)}}),
        ),
        (
            Dir::Reverse,
            json!({"observed": {"funding_txid": "33".repeat(32)}}),
        ),
        (Dir::Reverse, json!({"recovered": null})),
    ];
    for (dir, shown) in shown {
        run(Backend::Scripted, async move |world: &World| {
            let buyer = buyer(world, dir).await?;
            let attempt = buyer.contracted(world).await?;
            buyer
                .put(|record| {
                    record["disputed"] = json!(true);
                    record["user_resolved"] = json!(true);
                    for (member, value) in shown.as_object().into_iter().flatten() {
                        match value {
                            Value::Null => {
                                record.as_object_mut().map(|r| r.remove(member));
                            }
                            value => record[member] = value.clone(),
                        }
                    }
                })
                .await?;
            world.advance_ms(FUND_MS);
            assert!(needs_user(buyer.fail(&attempt).await, "swap_resolved"));
            assert!(needs_user(
                buyer.fund(world, &attempt).await,
                "swap_not_fundable"
            ));
            assert!(!buyer.read().await?.unfunded);
            assert!(buyer.payment(&attempt).await?.commit_pending);
            Ok(())
        });
    }
}

/// Nor does the user's word on a disputed record whose contract was recovered: the record doesn't
/// tell whether the word was given on that contract.
#[test]
fn test_swap_payment_of_a_disputed_recovered_contract_stays_open() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        buyer
            .put(|record| {
                record["disputed"] = json!(true);
                record["uploaded"] = json!(true);
            })
            .await?;
        let contract = buyer.contract(world, &commit).await?;
        for change in [
            json!({"contract": contract, "recovered": true}),
            json!({"user_resolved": true}),
        ] {
            let written = buyer
                .write(|record| {
                    for (member, value) in change.as_object().into_iter().flatten() {
                        record[member] = value.clone();
                    }
                })
                .await?;
            assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        }
        world.advance_ms(VALID_MS + FUND_MS);
        assert!(needs_user(buyer.fail(&attempt).await, "swap_resolved"));
        assert!(needs_user(
            buyer.fund(world, &attempt).await,
            "swap_not_fundable"
        ));
        assert!(!buyer.read().await?.unfunded);
        assert!(buyer.payment(&attempt).await?.commit_pending);
        Ok(())
    });
}

/// So it does where another device's write marks the record while the call writes it.
#[test]
fn test_swap_payment_waits_where_its_record_is_disputed_meanwhile() {
    for funding in [false, true] {
        run(Backend::Scripted, async move |world: &World| {
            let buyer = buyer(world, Dir::Reverse).await?;
            let attempt = buyer.contracted(world).await?;
            let scopes = WalletScopes {
                pay: true,
                swap: true,
                ..Default::default()
            };
            let (other, _) = swap::wallet_with(world, "buyer", scopes, false).await?;
            world.advance_ms(VALID_MS + FUND_MS);
            world.hold_back_next("POST", "/ops");
            let meanwhile = async {
                while world.held_back_now() < 1 {
                    tokio::task::yield_now().await;
                }
                let put = swap::put_past_rules(&other, buyer.provider, |record| {
                    record["disputed"] = json!(true);
                    record["uploaded"] = json!(true);
                });
                let put = put.await;
                world.let_go();
                put
            };
            if funding {
                let (funded, put) = tokio::join!(buyer.fund(world, &attempt), meanwhile);
                put?;
                assert!(needs_user(funded, "swap_not_fundable"));
            } else {
                let (failed, put) = tokio::join!(buyer.fail(&attempt), meanwhile);
                put?;
                assert!(waits(failed), "the user ends it");
            }
            assert!(buyer.payment(&attempt).await?.commit_pending);
            Ok(())
        });
    }
}

/// Nor does its refusal, or its quote's end with no contract.
#[test]
fn test_swap_payment_refused_on_a_disputed_record_waits() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        buyer.refuse(world, &commit, "quote_expired", false).await?;
        buyer.put(|record| record["disputed"] = json!(true)).await?;
        assert!(waits(buyer.fail(&attempt).await));
        world.advance_ms(VALID_MS);
        assert!(waits(buyer.fail(&attempt).await));
        assert!(buyer.payment(&attempt).await?.commit_pending);
        Ok(())
    });
}

/// A commit whose answer was lost stands in the swap's record: the same commit made again is
/// `swap_quote_used`, and the record names the attempt, which goes on with that swap.
#[test]
fn test_swap_payment_commit_repeated_after_a_lost_answer_finds_its_own_record() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        world.lose_answer("POST", "/ops");
        let lost = buyer.commit(&attempt).await;
        assert!(
            matches!(&lost, Err(WalletError::OutcomeUnknown { .. })),
            "{lost:?}"
        );
        assert!(quote_used(buyer.commit(&attempt).await));
        let names = buyer
            .read()
            .await?
            .paykit
            .and_then(|paykit| paykit.attempt_id);
        assert_eq!(names.as_ref(), Some(&attempt));
        // Its swap may still be made, so the attempt isn't ended for another quote yet.
        assert!(waits(buyer.fail(&attempt).await));
        assert!(buyer.payment(&attempt).await?.commit_pending);
        Ok(())
    });
}

/// A commit made again once its quote ended is told what became of the first, never that its
/// quote is refused: the record holds it, or its write may still land.
#[test]
fn test_swap_payment_commit_repeated_after_its_quote_ended_keeps_its_answer() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        world.lose_answer("POST", "/ops");
        let lost = buyer.commit(&attempt).await;
        assert!(
            matches!(&lost, Err(WalletError::OutcomeUnknown { .. })),
            "{lost:?}"
        );
        world.advance_ms(VALID_MS);
        assert!(quote_used(buyer.commit(&attempt).await));
        Ok(())
    });
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        world.unreachable("POST", "/ops");
        assert!(buyer.commit(&attempt).await.is_err());
        world.advance_ms(VALID_MS);
        assert!(waits(buyer.commit(&attempt).await));
        // It lands with a later call.
        receive(&buyer.wallet, 0).await?;
        assert!(quote_used(buyer.commit(&attempt).await));
        Ok(())
    });
    // One that pays no attempt is sent by the repeat itself.
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        world.unreachable("POST", "/ops");
        assert!(buyer.commit_with(Value::Null).await.is_err());
        world.advance_ms(VALID_MS);
        // While it can't be sent, the repeat waits too.
        world.unreachable("POST", "/ops");
        assert!(waits(buyer.commit_with(Value::Null).await));
        assert!(quote_used(buyer.commit_with(Value::Null).await));
        assert!(buyer.read().await?.commit.is_some());
        Ok(())
    });
}

#[test]
fn test_swap_payment_commits_to_no_quote_that_ended() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        world.advance_ms(VALID_MS);
        assert!(refuses_the_quote(buyer.commit(&attempt).await));
        assert!(refuses_the_quote(buyer.commit_with(Value::Null).await));
        assert!(buyer.wallet.swap_records().await?.records.is_empty());
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        buyer.assert_never_paid(&attempt).await
    });
}

/// Opens the attempt for the shop's request, or for a payment without one, and again before and
/// after the quote ended: it waits already. Once it ended too, the quote opens no other.
fn opened_again(requested: bool) {
    run(Backend::Scripted, async move |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        if !requested {
            let offer = ListEndpoint {
                payload: PaymentEndpointPayload::new("payee-destination")?,
                single_use: false,
            };
            let list = BTreeMap::from([(PaymentEndpointIdentifier::new(ONCHAIN)?, offer)]);
            let owner = world.identity("buyer")?.public();
            Box::pin(buyer.shop.publish_list_to(owner, list)).await?;
            receive(&buyer.wallet, 0).await?;
        }
        let payment = || match requested {
            true => buyer.request(),
            false => SwapPayment::WithoutRequest {
                payee: buyer.request.payee.into(),
                amount: Amount {
                    asset: "btc".into(),
                    value: "0.0002".into(),
                },
                options: PaymentOptions::default(),
            },
        };
        let open = async || -> Res<Result<SwapOpening, WalletError>> {
            let frame = buyer.frame()?;
            Ok(Box::pin(buyer.wallet.swap_open_payment(frame, payment())).await)
        };
        let in_progress = |opened: SwapOpening| {
            opened.attempt.is_none()
                && matches!(opened.result.decision, PaymentDecision::Error { error }
                    if error.failure().is_some_and(|f| f.code() == "payment_in_progress"))
        };
        let attempt = open().await??.attempt.ok_or("no attempt")?.attempt_id;
        assert!(in_progress(open().await??));
        world.advance_ms(VALID_MS);
        assert!(in_progress(open().await??));
        let payments = buyer.wallet.payments().await?;
        let waiting = payments.iter().filter(|payment| payment.commit_pending);
        assert!(waiting.map(|payment| &payment.attempt_id).eq([&attempt]));
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        assert!(refuses_the_quote(open().await?));
        Ok(())
    });
}

#[test]
fn test_swap_payment_opened_again_after_its_quote_ended_is_in_progress() {
    opened_again(true);
}

#[test]
fn test_swap_payment_opened_again_without_a_request_after_its_quote_ended_is_in_progress() {
    opened_again(false);
}

/// A record that doesn't parse is the user's to see from either call, whether the attempt
/// waits or ended: no wait changes it.
#[test]
fn test_swap_payment_with_an_unreadable_record_is_no_wait() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        buyer.put_value(br#"{"v":1}"#.to_vec()).await?;
        for ended in [false, true] {
            if ended {
                buyer.cancelled().await?;
            }
            let code = "swap_record_unreadable";
            assert!(needs_user(buyer.fund(world, &attempt).await, code));
            assert!(needs_user(buyer.fail(&attempt).await, code));
            assert_eq!(buyer.payment(&attempt).await?.commit_pending, !ended);
        }
        buyer.assert_never_paid(&attempt).await
    });
}

/// A record that reads but can't be relied on now stays a wait, as one that doesn't open yet
/// does: each of the two calls reads the record through `settled` first.
#[test]
fn test_swap_payment_waits_while_its_record_is_doubtful() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        buyer.commit(&attempt).await?;
        let held = buyer
            .wallet
            .with_wallet(|app| {
                Box::pin(async move { Ok(app.app().records_of(collection::SWAPS).await?) })
            })
            .await?;
        let held = held.into_iter().next().ok_or("no record")?;
        assert!(settled(&held)?.is_some());
        for doubt in [
            (|held| held.doubtful = true) as fn(&mut SharedRecord),
            |held| held.flagged = true,
            |held| held.not_taken = true,
        ] {
            let mut held = held.clone();
            doubt(&mut held);
            assert!(waits(settled(&held)));
        }
        Ok(())
    });
}

#[test]
fn test_swap_payment_with_its_record_lost_waits_for_it() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        // As after a provider loss that left no record: the attempt keeps its commit's hash, so
        // the record's absence proves nothing.
        let key = format!("committed/{attempt}").into_bytes();
        let committed = LocalWrite::Put {
            key,
            value: vec![7; 32],
        };
        buyer
            .wallet
            .with_wallet(move |app| {
                Box::pin(async move {
                    app.app_mut().protocol_commit("swap", &[committed]).await?;
                    Ok(())
                })
            })
            .await?;
        assert!(waits(buyer.fail(&attempt).await));
        assert!(buyer.payment(&attempt).await?.commit_pending);
        // Nor is it committed again, which would replace the hash its record is known by.
        assert!(quote_used(buyer.commit(&attempt).await));
        // The same once the attempt ended by itself, from either call.
        buyer.cancelled().await?;
        buyer.assert_never_paid(&attempt).await?;
        assert!(waits(buyer.fail(&attempt).await));
        assert!(waits(buyer.fund(world, &attempt).await));
        Ok(())
    });
}

#[test]
fn test_swap_payment_ended_before_its_contract_is_recovered_waits_for_it() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        let contract = buyer.contract(world, &commit).await?;
        buyer.cancelled().await?;
        // A live record with no contract is no wait.
        let told = ("unfunded", "resolved");
        assert_eq!(ended(buyer.fail(&attempt).await)?, told);
        buyer.put(|record| record["uploaded"] = json!(true)).await?;
        assert!(waits(buyer.fail(&attempt).await));
        assert!(waits(buyer.fund(world, &attempt).await));
        buyer
            .put(|record| {
                record["contract"] = contract;
                record["recovered"] = json!(true);
            })
            .await?;
        assert_eq!(ended(buyer.fail(&attempt).await)?, told);
        assert!(buyer.read().await?.unfunded);
        buyer.assert_never_paid(&attempt).await
    });
}

#[test]
fn test_swap_payment_ended_with_its_swap_resolved_is_no_wait() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        buyer.commit(&attempt).await?;
        buyer.cancelled().await?;
        buyer
            .put(|record| {
                record["uploaded"] = json!(true);
                record["user_resolved"] = json!(true);
            })
            .await?;
        let told = ("unfunded", "resolved");
        assert_eq!(ended(buyer.fail(&attempt).await)?, told);
        Ok(())
    });
}

#[test]
fn test_swap_payment_ended_while_its_commit_may_land_waits() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let sale = buyer.shop.payee_activity().await?;
        let sale = sale.entries.first().ok_or("no sale")?.record;
        Box::pin(buyer.shop.cancel_sent_request(&sale, None)).await?;
        receive(&buyer.wallet, 0).await?;
        world.unreachable("POST", "/ops");
        assert!(buyer.commit(&attempt).await.is_err());
        // The cancelled payment ends while the commit's batch is kept to be sent again.
        for _ in 0..8 {
            world.unreachable("POST", "/ops");
        }
        let _ = buyer.wallet.resume_payments().await;
        assert!(!buyer.payment(&attempt).await?.commit_pending);
        let marker = format!("committing/{attempt}").into_bytes();
        assert!(local(&buyer.wallet, marker).await?.is_some());
        assert!(waits(buyer.fail(&attempt).await));
        Ok(())
    });
}

#[test]
fn test_swap_payment_the_user_resolved_with_no_contract_is_no_wait() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        buyer.commit(&attempt).await?;
        // The commit's hash is kept with it, once its write applied.
        let key = format!("committed/{attempt}").into_bytes();
        assert_eq!(
            local(&buyer.wallet, key).await?.map(|hash| hash.len()),
            Some(32)
        );
        buyer
            .put(|record| record["user_resolved"] = json!(true))
            .await?;
        assert!(needs_user(buyer.fail(&attempt).await, "swap_resolved"));
        assert!(buyer.payment(&attempt).await?.commit_pending);
        Ok(())
    });
}

#[test]
fn test_swap_payment_leaves_the_rebuilt_record_of_another_commit() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        // One attempt opened and never committed, beside a commit that paid none.
        let attempt = buyer.open().await?;
        let commit = buyer.commit_with(Value::Null).await?;
        let contract = buyer.contract(world, &commit).await?;
        buyer
            .put(|record| {
                record["contract"] = contract;
                record["recovered"] = json!(true);
            })
            .await?;
        assert!(invalid(buyer.fund(world, &attempt).await));
        world.advance_ms(FUND_MS);
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        assert!(!buyer.read().await?.unfunded, "another swap's record");
        buyer.assert_never_paid(&attempt).await
    });
}

/// A timeout pair a provider loss undid, on the upload itself or as another app's write
/// `rewritten` it on a live record.
fn undone_pair(rewritten: bool) {
    run(Backend::Scripted, async move |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        buyer
            .put(|record| {
                record["unfunded"] = json!(true);
                record["timed_out"] = json!(true);
            })
            .await?;
        buyer.lose_provider(world).await?;
        // The upload undoes the pair: before the deadline it proves nothing.
        assert!(waits(buyer.fail(&attempt).await));
        assert!(!buyer.read().await?.uploaded);
        if rewritten {
            buyer.put(|record| record["uploaded"] = json!(true)).await?;
            assert!(waits(buyer.fail(&attempt).await));
        }
        assert!(needs_user(
            buyer.fund(world, &attempt).await,
            "swap_not_fundable"
        ));
        world.advance_ms(FUND_MS);
        let (how, _) = ended(buyer.fail(&attempt).await)?;
        assert_eq!(how, "unfunded");
        // The funder's own write stands on a live record now.
        let record = buyer.read().await?;
        assert!(record.unfunded && record.uploaded);
        assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
        Ok(())
    });
}

#[test]
fn test_swap_payment_with_an_undone_timeout_pair_is_recorded_unfunded_again() {
    undone_pair(false);
}

#[test]
fn test_swap_payment_with_an_undone_timeout_pair_rewritten_waits_for_the_deadline() {
    undone_pair(true);
}

#[test]
fn test_swap_payment_refused_before_a_provider_loss_is_no_wait() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        buyer
            .refuse(world, &commit, "liquidity_unavailable", false)
            .await?;
        buyer.put(|record| record["uploaded"] = json!(true)).await?;
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "failed"));
        buyer.assert_never_paid(&attempt).await
    });
}

#[test]
fn test_swap_payment_ended_with_no_swap_made_is_no_wait_after_a_provider_loss() {
    for refusal in [true, false] {
        run(Backend::Scripted, async move |world: &World| {
            let mut buyer = buyer(world, Dir::Reverse).await?;
            let attempt = buyer.open().await?;
            let commit = buyer.commit(&attempt).await?;
            buyer.cancelled().await?;
            if refusal {
                buyer
                    .refuse(world, &commit, "liquidity_unavailable", false)
                    .await?;
            } else {
                world.advance_ms(VALID_MS + 1000);
            }
            let told = ("unfunded", "resolved");
            assert_eq!(ended(buyer.fail(&attempt).await)?, told);
            // The provider's loss takes the refusal along.
            buyer
                .put(|record| {
                    record["uploaded"] = json!(true);
                    record["refusal"] = Value::Null;
                })
                .await?;
            assert_eq!(ended(buyer.fail(&attempt).await)?, told);
            buyer.assert_never_paid(&attempt).await
        });
    }
}

#[test]
fn test_swap_payment_ended_and_refused_before_a_provider_loss_is_no_wait() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        buyer
            .refuse(world, &commit, "liquidity_unavailable", false)
            .await?;
        buyer.cancelled().await?;
        buyer.put(|record| record["uploaded"] = json!(true)).await?;
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", "resolved"));
        buyer.assert_never_paid(&attempt).await
    });
}

/// Each of a record's deadlines counts as passed during a read when it lies between the
/// service times before and after it.
#[test]
fn test_swap_record_deadline_can_pass_while_it_is_read() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        buyer.contracted(world).await?;
        let record = buyer.read().await?;
        let quote = quote_of(record.quote.as_deref().ok_or("no quote")?).ok_or("no quote")?;
        let funding = funding_deadline_ms(&record).ok_or("no contract")?;
        let mut ends = [quote.body.valid_until * 1000, funding];
        ends.sort_unstable();
        assert!(ends[0] + 4 < ends[1]);
        for end in ends {
            let between = |before, after| deadline_between(&record, before, Some(after));
            assert!(between(Some(end - 1), end + 1) && between(Some(end), end + 1));
            assert!(!between(Some(end - 2), end - 1) && !between(Some(end + 1), end + 2));
        }
        assert!(deadline_between(&record, None, Some(ends[0] + 1)));
        assert!(!deadline_between(&record, None, None));
        Ok(())
    });
}

/// A record whose quote ended since the last answer is read twice, and judged at the time
/// before the second read; one with no deadline in between is read once.
#[test]
fn test_swap_record_read_across_a_deadline_is_read_again() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        buyer.commit(&attempt).await?;
        let sent = async || -> Res<(usize, u64)> {
            let before = world.requests_sent();
            let read = buyer
                .wallet
                .swap_read_record(pubky_id(&buyer.provider), QID.into())
                .await?
                .ok_or("no record")?;
            let at_ms = read.service_time_ms.ok_or("no time")?;
            Ok((world.requests_sent() - before, at_ms))
        };
        let (once, at_ms) = sent().await?;
        world.advance_ms(VALID_MS + 1000);
        let (twice, later_ms) = sent().await?;
        assert_eq!(twice, 2 * once);
        assert!(later_ms > at_ms + VALID_MS);
        assert_eq!(sent().await?.0, once);
        Ok(())
    });
}

/// Funding goes by the latest time verified: once the record is read again, a deadline or an
/// invoice's life that ran out during those reads starts no payment.
#[test]
fn test_swap_payment_is_not_funded_when_its_time_runs_out_while_the_record_is_read() {
    // The first record read from here on takes `ms`.
    fn slow_read(world: &World, ms: u64) {
        let (clock, slow) = (world.clock().clone(), AtomicBool::new(true));
        world.distort(move |request, _| {
            if request.method == "GET"
                && request.url().contains("/records")
                && slow.swap(false, Ordering::SeqCst)
            {
                clock.advance_ms(ms);
            }
        });
    }
    run(Backend::Scripted, async |world: &World| {
        // Funding evidence is written already, so no fenced write stands before the handoff.
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        world.unreachable("GET", "/claims");
        assert!(buyer.fund(world, &attempt).await.is_err());
        assert!(buyer.read().await?.funding_started);
        world.advance_ms(VALID_MS + 1000);
        slow_read(world, FUND_MS - VALID_MS);
        assert_eq!(
            ended(buyer.fund(world, &attempt).await)?,
            ("unfunded", "failed")
        );
        buyer.assert_never_paid(&attempt).await
    });
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Submarine).await?;
        let attempt = buyer.contracted(world).await?;
        world.advance_ms(VALID_MS + 1000);
        let lockup = SwapLockup {
            txid: TXID.into(),
            invoice_expires_at_s: world.now_ms() / 1000 + 600 + 600 * 7 + 50,
        };
        slow_read(world, 100_000);
        let funding = Box::pin(
            buyer
                .wallet
                .swap_fund_payment(attempt.clone(), Some(lockup)),
        );
        assert_eq!(ended(funding.await)?, ("unfunded", "failed"));
        buyer.assert_never_paid(&attempt).await
    });
}

/// The first claim read from here on takes `ms`: funding reads it only once its evidence is
/// written.
fn slow_claim_read(world: &World, ms: u64) {
    let (clock, slow) = (world.clock().clone(), AtomicBool::new(true));
    world.distort(move |request, _| {
        if request.method == "GET"
            && request.url().contains("/claims")
            && slow.swap(false, Ordering::SeqCst)
        {
            clock.advance_ms(ms);
        }
    });
}

/// The funding deadline is judged again after the reads before the handoff: one that passes
/// during them starts no payment, though funding was recorded as started in time, and one still
/// ahead after them changes nothing (swap spec Section 5, "Funding deadline").
#[test]
fn test_swap_payment_is_not_funded_when_the_deadline_passes_right_before_the_handoff() {
    for dir in [Dir::Reverse, Dir::Submarine] {
        for (slow_ms, told) in [
            (30_000, ("funded", "paid")),
            (60_000, ("unfunded", "failed")),
        ] {
            run(Backend::Scripted, async move |world: &World| {
                let buyer = buyer(world, dir).await?;
                let attempt = buyer.contracted(world).await?;
                // A minute is left to fund, far less than any other limit of the handoff.
                let accepted_ms = world.now_ms() + 60_000 - FUND_MS;
                buyer
                    .put(|record| record["contract"]["accepted_at"] = json!(rfc3339(accepted_ms)))
                    .await?;
                slow_claim_read(world, slow_ms);
                assert_eq!(ended(buyer.fund(world, &attempt).await)?, told);
                let record = buyer.read().await?;
                assert!(record.funding_started || record.observed.funding_txid.is_some());
                let paid = told.0 == "funded";
                assert_eq!(record.unfunded, !paid);
                if paid {
                    assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 1);
                    return Ok(());
                }
                buyer.assert_never_paid(&attempt).await?;
                assert_eq!(
                    ended(buyer.fund(world, &attempt).await)?,
                    ("unfunded", "resolved")
                );
                Ok(())
            });
        }
    }
}

/// So is a submarine invoice's life, where it runs short before the funding deadline (swap spec
/// Section 5, "Submarine invoice lifetime").
#[test]
fn test_swap_payment_is_not_funded_when_the_invoice_runs_short_right_before_the_handoff() {
    for (slow_ms, told) in [
        (30_000, ("funded", "paid")),
        (90_000, ("unfunded", "failed")),
    ] {
        run(Backend::Scripted, async move |world: &World| {
            let buyer = buyer(world, Dir::Submarine).await?;
            let attempt = buyer.contracted(world).await?;
            let lockup = SwapLockup {
                txid: TXID.into(),
                invoice_expires_at_s: world.now_ms() / 1000 + 600 + 600 * 7 + 60,
            };
            slow_claim_read(world, slow_ms);
            let funding = Box::pin(
                buyer
                    .wallet
                    .swap_fund_payment(attempt.clone(), Some(lockup)),
            );
            assert_eq!(ended(funding.await)?, told);
            let record = buyer.read().await?;
            assert!(record.observed.funding_txid.is_some());
            assert_eq!(record.unfunded, told.0 == "unfunded");
            if record.unfunded {
                buyer.assert_never_paid(&attempt).await?;
            }
            Ok(())
        });
    }
}

/// The payee's withdrawal of the Private Payment List a swap pays, read but not judged yet, is
/// judged before the handoff: the call ends the attempt and records the swap unfunded (Paykit
/// spec 8.1, "Messages not judged yet").
#[test]
fn test_swap_payment_of_a_withdrawn_list_not_judged_yet_is_recorded_unfunded() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let owner = world.identity("buyer")?.public();
        let payee = world.identity("shop")?.public();
        let offered = BTreeMap::from([(
            PaymentEndpointIdentifier::new(ONCHAIN)?,
            ListEndpoint {
                payload: PaymentEndpointPayload::new("payee-destination")?,
                single_use: false,
            },
        )]);
        Box::pin(buyer.shop.publish_list_to(owner, offered)).await?;
        receive(&buyer.wallet, 0).await?;
        let payment = SwapPayment::WithoutRequest {
            payee: payee.into(),
            amount: Amount {
                asset: "btc".into(),
                value: "0.0002".into(),
            },
            options: PaymentOptions::default(),
        };
        let attempt = buyer.open_for(payment).await?;
        buyer.contract_for(world, &attempt).await?;
        Box::pin(buyer.shop.withdraw_list_from(owner)).await?;
        // The wallet's copy of the payee's identity is too old by now to judge the withdrawal.
        world.advance_ms(FUND_MS + 60_000);
        let accepted_ms = world.now_ms();
        buyer
            .put(|record| record["contract"]["accepted_at"] = json!(rfc3339(accepted_ms)))
            .await?;
        buyer.wallet.receive().await?;
        // A screen that shows the payee reads that copy again, which judges nothing.
        let _ = buyer
            .wallet
            .payee_public_endpoints(payee.into(), false)
            .await;
        let waits = buyer
            .wallet
            .with_wallet(move |app| {
                Box::pin(async move { Ok(app.has_unjudged_message_from(&payee).await?) })
            })
            .await?;
        assert!(waits);
        assert_eq!(ended(buyer.fund(world, &attempt).await)?.0, "unfunded");
        assert!(buyer.read().await?.unfunded);
        buyer.assert_never_paid(&attempt).await
    });
}

/// Whatever the copy that is read shows, conflicting copies fund and end no attempt: each of
/// those calls reads the record through `settled` first.
#[test]
fn test_swap_payment_waits_while_its_record_has_conflicting_copies() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        buyer.commit(&attempt).await?;
        let held = buyer
            .wallet
            .with_wallet(|app| {
                Box::pin(async move { Ok(app.app().records_of(collection::SWAPS).await?) })
            })
            .await?;
        let mut held = held.into_iter().next().ok_or("no record")?;
        assert!(settled(&held)?.is_some());
        assert!(!may_lack(&held));
        let mut other = held.clone();
        other.different_write_at_held_version = true;
        assert!(may_lack(&other));
        other.different_write_at_held_version = false;
        other.divergent = true;
        assert!(may_lack(&other));
        held.divergent = true;
        assert!(waits(settled(&held)));
        // So does one that shows an end, or stands beside another write at its version.
        let RecordContent::Value(json) = held.content.clone() else {
            return Err("no value".into());
        };
        let mut ended: Value = serde_json::from_slice(&json)?;
        ended["refusal"] = json!({"message": ended["commit"], "request": null});
        held.content = RecordContent::Value(serde_json::to_vec(&ended)?);
        assert!(waits(settled(&held)));
        held.divergent = false;
        held.different_write_at_held_version = true;
        assert!(waits(settled(&held)));
        held.different_write_at_held_version = false;
        // A deleted record is none only while nothing about it is in doubt.
        held.content = RecordContent::Deleted;
        assert!(settled(&held)?.is_none());
        let doubts: [fn(&mut SharedRecord); 6] = [
            |held| held.divergent = true,
            |held| held.doubtful = true,
            |held| held.flagged = true,
            |held| held.not_taken = true,
            |held| held.different_write_at_held_version = true,
            |held| held.authenticated = false,
        ];
        for doubt in doubts {
            let mut held = held.clone();
            doubt(&mut held);
            assert!(waits(settled(&held)));
        }
        Ok(())
    });
}

/// While its quote's record names another attempt, one with a commit of its own waits, and one
/// that made none ends.
#[test]
fn test_swap_payment_waits_for_its_own_commit_beside_a_record_of_another_attempt() {
    beside_another_attempt(false, "failed");
}

#[test]
fn test_swap_payment_ended_waits_for_its_own_commit_beside_a_record_of_another_attempt() {
    beside_another_attempt(true, "resolved");
}

fn beside_another_attempt(cancelled: bool, outcome: &'static str) {
    run(Backend::Scripted, async move |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        buyer
            .put(|record| record["paykit"]["attempt_id"] = json!("0".repeat(32)))
            .await?;
        if cancelled {
            buyer.cancelled().await?;
        }
        assert!(waits(buyer.fund(world, &attempt).await));
        assert!(waits(buyer.fail(&attempt).await));
        assert_eq!(buyer.payment(&attempt).await?.commit_pending, !cancelled);
        let key = format!("committed/{attempt}").into_bytes();
        assert!(local(&buyer.wallet, key.clone()).await?.is_some());
        buyer
            .wallet
            .with_wallet(move |app| {
                Box::pin(async move {
                    let forget = LocalWrite::Delete { key };
                    app.app_mut().protocol_commit(PROTOCOL, &[forget]).await?;
                    Ok(())
                })
            })
            .await?;
        if !cancelled {
            assert!(invalid(buyer.fund(world, &attempt).await));
        }
        assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", outcome));
        buyer.assert_never_paid(&attempt).await
    });
}

/// A compacted record that names no attempt, uploaded after a provider loss, ends the wait of
/// an attempt, and is no wait for one that ended.
fn compacted(cancelled: bool, funds: bool, outcome: &'static str) {
    run(Backend::Scripted, async move |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        buyer.commit(&attempt).await?;
        if cancelled {
            buyer.cancelled().await?;
        }
        let key = format!("committed/{attempt}").into_bytes();
        let own = local(&buyer.wallet, key).await?.ok_or("no commit hash")?;
        buyer
            .put(|record| {
                record["compacted"] = json!({
                    "quote": b64(&[1; 32]),
                    "commit": b64(&own),
                    "contract": null,
                    "refusal": null,
                    "valid_until": 1,
                    "amount_sat": "1",
                    "payment_hash": "11".repeat(32),
                    "provider_pubkey": null,
                    "lock": null,
                });
                record["quote"] = Value::Null;
                record["commit"] = Value::Null;
                record["paykit"] = Value::Null;
                record["final_at"] = json!("2026-12-18T12:00:00.000Z");
                record["uploaded"] = json!(true);
            })
            .await?;
        // A failure that didn't come through leaves the attempt matched to its swap.
        if !cancelled {
            world.unreachable("GET", "/claims");
            assert!(buyer.fail(&attempt).await.is_err());
            assert!(buyer.payment(&attempt).await?.commit_pending);
        }
        let result = if funds {
            buyer.fund(world, &attempt).await
        } else {
            buyer.fail(&attempt).await
        };
        assert_eq!(ended(result)?, ("unfunded", outcome));
        let key = format!("committed/{attempt}").into_bytes();
        assert!(local(&buyer.wallet, key).await?.is_none());
        buyer.assert_never_paid(&attempt).await
    });
}

#[test]
fn test_swap_payment_of_a_compacted_swap_fails() {
    compacted(false, false, "failed");
}

#[test]
fn test_swap_payment_of_a_compacted_swap_is_never_funded() {
    compacted(false, true, "failed");
}

#[test]
fn test_swap_payment_ended_with_its_swap_compacted_is_no_wait() {
    compacted(true, false, "resolved");
}

#[test]
fn test_swap_write_record_takes_no_upload_mark_from_the_host() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        buyer.contracted(world).await?;
        buyer
            .write(|record| record["uploaded"] = json!(true))
            .await?;
        assert!(!buyer.read().await?.uploaded);
        // Nor does it lift the rule on funding evidence.
        let forged = buyer.write(|record| {
            record["uploaded"] = json!(true);
            record["funding_started"] = json!(true);
        });
        assert!(forged.await.is_err());
        assert!(!buyer.read().await?.funding_started);
        Ok(())
    });
}

/// Opens the attempt on a quote of `quoted` satoshis where the method transfers `moves`
/// instead of the 20,000 satoshis asked for, which the user confirms: whether it waits.
async fn opens_moving(world: &World, quoted: &str, moves: &str) -> Res<bool> {
    let buyer = buyer(world, Dir::Submarine).await?;
    *buyer.account.other_transfer.lock().unwrap() = Some(crate::Amount {
        asset: "btc".into(),
        value: moves.into(),
    });
    let owner = world.identity("buyer")?.public();
    let now_ms = world.now_ms();
    let mut body = quote(Dir::Submarine, (now_ms + VALID_MS) / 1000);
    body["amount_sat"] = json!(quoted);
    body["total_sat"] = json!((quoted.parse::<u64>()? + 708).to_string());
    let record = record_with(&buyer.wallet, buyer.provider, owner, now_ms, body).await?;
    let record: Value = serde_json::from_str(&record)?;
    let frame = record["quote"].as_str().ok_or("quote")?.to_owned();
    let open = |payment| Box::pin(buyer.wallet.swap_open_payment(frame.clone(), payment));
    let asked = open(buyer.request()).await?;
    assert!(asked.attempt.is_none(), "opened with nothing confirmed");
    let PaymentDecision::Error { error } = asked.result.decision else {
        return Err("the transfer was not asked about".into());
    };
    let refusal = error.failure().and_then(|failure| failure.refusal());
    let opened = open(SwapPayment::Request {
        id: buyer.request.into(),
        options: PaymentOptions {
            confirmed_refusals: vec![refusal.ok_or("no refusal")?],
            ..Default::default()
        },
    })
    .await?;
    assert_eq!(buyer.account.calls.load(Ordering::SeqCst), 0);
    Ok(opened.attempt.is_some())
}

/// A Billing Period named for a one-time request is the caller's mistake, and answered as one,
/// not as a store that doesn't read.
#[test]
fn test_swap_payment_of_a_period_of_a_one_time_request_is_a_usage_error() {
    run(Backend::Scripted, async |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        // The payee's servers name where to pay, so they are looked up before the payment.
        let draft = RequestDraft::new(
            PaymentAmount {
                asset: Asset::new("btc")?,
                value: Decimal::new("0.0002")?,
            },
            PaymentReference::new("one-time")?,
            RequestDestination::Any,
        );
        let owner = world.identity("buyer")?.public();
        let sent = Box::pin(buyer.shop.send_request(owner, draft)).await?;
        receive(&buyer.wallet, 0).await?;
        let payment = SwapPayment::Period {
            id: sent.request.ok_or("missing request")?.into(),
            period: BillingPeriod {
                starts_at: 0,
                ends_at: world.now_ms(),
            },
            options: PaymentOptions::default(),
        };
        let opening = buyer.wallet.swap_open_payment(buyer.frame()?, payment);
        let opened = Box::pin(opening).await?;
        assert!(opened.attempt.is_none());
        let PaymentDecision::Error { error } = opened.result.decision else {
            return Err("the period was taken".into());
        };
        let failure = error.failure().ok_or("no failure")?;
        assert_eq!(failure.code(), "usage");
        Ok(())
    });
}

#[test]
fn test_swap_payment_opens_on_the_transfer_the_user_confirmed() {
    run(Backend::Scripted, async |world: &World| {
        assert!(opens_moving(world, "21000", "0.00021").await?);
        Ok(())
    });
}

#[test]
fn test_swap_payment_of_another_confirmed_transfer_is_never_opened() {
    run(Backend::Scripted, async |world: &World| {
        // The quote delivers what was asked for, and the method would move more.
        assert!(!opens_moving(world, "20000", "0.00021").await?);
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
fn test_swap_write_record_takes_no_recovered_mark_on_a_live_record() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        let contract = buyer.contract(world, &commit).await?;
        // It comes with the contract, never alone, and the contract never without it.
        let alone = |record: &mut Value| record["recovered"] = json!(true);
        assert!(buyer.write(alone).await.is_err());
        let unmarked = contract.clone();
        assert!(buyer
            .write(|record| record["contract"] = unmarked)
            .await
            .is_err());
        // A late contract stays late.
        let late = contract.clone();
        world.advance_ms(VALID_MS + 1000);
        assert!(buyer
            .write(|record| {
                record["contract"] = late;
                record["recovered"] = json!(true);
            })
            .await
            .is_err());
        let record = buyer.read().await?;
        assert!(record.contract.is_none() && record.recovered.is_none());
        Ok(())
    });
}

#[test]
fn test_swap_write_record_rebuilds_a_lost_record_only_as_recovered() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let commit = buyer.commit_with(Value::Null).await?;
        let mut record = serde_json::to_value(buyer.read().await?)?;
        record["contract"] = buyer.contract(world, &commit).await?;
        // Under an ID the Dispatch holds no record for.
        record["quote_id"] = json!("0d4a3c52-8f0e-4b57-9a55-6a4f0a3f2b11");
        for (recovered, written) in [(false, false), (true, true)] {
            record["recovered"] = json!(recovered);
            let write = buyer.wallet.swap_write_record(None, record.to_string());
            assert_eq!(write.await.is_ok(), written);
        }
        Ok(())
    });
}

/// Rebuilt from the store of a removed wallet (Section 9.2), nothing missing from a record is
/// evidence: its payment isn't failed once its deadlines pass.
fn rebuilt_from_another_store(dir: Dir) {
    run(Backend::Scripted, async move |world: &World| {
        let buyer = buyer(world, dir).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        let bare = serde_json::to_value(buyer.read().await?)?;
        let mut held = bare.clone();
        held["contract"] = buyer.contract(world, &commit).await?;
        held["recovered"] = json!(true);
        held["observed"]["funding_txid"] = json!(TXID);
        held["funding_started"] = json!(dir == Dir::Reverse);
        let refusal = |code: &'static str| {
            let body = json!({"code": code, "reason": "no"});
            buyer.kept(world, "swap.refusal", &commit.hash, body)
        };
        let refused = json!({"refusal": {"message": refusal("busy").await?, "request": null}});
        let refused = with(bare.clone(), refused);
        let unsure = refusal("internal_error").await?;
        let unsure = json!({"refusal": {"message": unsure, "request": null}});
        let unsure = with(bare.clone(), unsure);
        let marked = with(bare.clone(), json!({"disputed": true}));
        let both = with(held.clone(), json!({"disputed": true, "unfunded": true}));
        // Compacted, it is final as it is.
        let mut done = held.clone();
        for member in ["quote", "commit", "contract"] {
            done[member] = Value::Null;
        }
        done["recovered"] = json!(false);
        done["funding_started"] = json!(dir == Dir::Reverse);
        let done = with(done, compacted_with(true, PAYMENT_HASH));
        let unpaid = json!({"paykit": {"attempt_id": null}});
        world.advance_ms(VALID_MS + FUND_MS);
        for (n, (record, outcome)) in [
            (held, SwapPaymentOutcome::Pending),
            (both, SwapPaymentOutcome::Pending),
            (marked.clone(), SwapPaymentOutcome::Unavailable),
            // Left unmarked, it is marked: another device may have held a contract.
            (bare.clone(), SwapPaymentOutcome::Unavailable),
            (done, SwapPaymentOutcome::Pending),
            // The user's mark that it pays no request may be older than another copy.
            (
                with(marked, unpaid.clone()),
                SwapPaymentOutcome::Unavailable,
            ),
            (with(bare, unpaid), SwapPaymentOutcome::Unavailable),
            // Only a refusal that shows its commit made no swap ends it.
            (refused, SwapPaymentOutcome::Failed),
            (unsure, SwapPaymentOutcome::Unavailable),
        ]
        .into_iter()
        .enumerate()
        {
            // Under an ID the Dispatch holds no record for.
            let id = format!("0d4a3c52-8f0e-4b57-9a55-6a4f0a3f2b1{n}");
            let mut record = with(record, json!({"quote_id": id}));
            record["final_at"] = json!("2026-12-18T12:00:00.000Z");
            let is_marked = record["disputed"] == json!(true) || [3, 6, 8].contains(&n);
            let written = buyer
                .wallet
                .swap_write_record(None, record.to_string())
                .await?;
            assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
            let read = buyer
                .wallet
                .swap_read_record(pubky_id(&buyer.provider), id)
                .await?
                .ok_or("no record")?;
            let kept: Value = serde_json::from_str(&read.json)?;
            let rebuilt = is_marked || record["recovered"] == json!(true);
            assert_eq!(kept["uploaded"], json!(rebuilt), "{n}");
            assert_eq!(kept["disputed"] == json!(true), is_marked, "{n}");
            assert_eq!(kept["funding_started"], record["funding_started"], "{n}");
            if [5, 6].contains(&n) {
                assert!(kept["paykit"].is_null());
            } else {
                assert_eq!(kept["paykit"], record["paykit"], "{n}");
            }
            assert_eq!(kept["final_at"].is_null(), rebuilt, "{n}");
            let answer = swap_payment_outcome(attempt.clone(), read, SwapFacts::default())?;
            assert_eq!(answer, outcome, "{n}");
        }
        Ok(())
    });
}

/// A record rebuilt as disputed marks the one another device wrote meanwhile, so neither's end is
/// evidence.
#[test]
fn test_swap_write_record_rebuilt_as_disputed_marks_what_another_device_wrote() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        let held = serde_json::to_value(buyer.read().await?)?;
        let bare = with(
            held.clone(),
            json!({"contract": null, "recovered": null, "swap_id": null, "lockup": null}),
        );
        let refused = with(
            bare.clone(),
            json!({"refusal": {"message": held["commit"], "request": null}}),
        );
        let rebuilt = with(held.clone(), json!({"recovered": true, "uploaded": true}));
        let ended = with(rebuilt.clone(), json!({"unfunded": true}));
        let end = "2026-12-18T12:00:00.000Z";
        let mark = json!({"disputed": true, "final_at": end});
        world.advance_ms(VALID_MS + FUND_MS);
        for (n, (stored, mine)) in [
            (&rebuilt, &ended),
            (&ended, &rebuilt),
            // Uploaded by the other device, its contract isn't one it recovered.
            (&with(held, json!({"uploaded": true})), &ended),
            (&refused, &bare),
            (&bare, &refused),
            (&refused, &rebuilt),
        ]
        .into_iter()
        .enumerate()
        {
            let stored = with(stored.clone(), json!({"final_at": end}));
            buyer.put(|record| *record = stored).await?;
            let mine = with(mine.clone(), mark.clone());
            let written = buyer.wallet.swap_write_record(None, mine.to_string());
            let written = written.await?;
            assert!(
                matches!(written, SwapWrite::Written { .. }),
                "{n}: {written:?}"
            );
            let read = buyer
                .wallet
                .swap_read_record(pubky_id(&buyer.provider), QID.into());
            let read = read.await?.ok_or("no record")?;
            let kept: Value = serde_json::from_str(&read.json)?;
            assert_eq!(kept["disputed"], json!(true), "{n}");
            assert_eq!(kept["uploaded"], json!(true), "{n}");
            assert!(kept["final_at"].is_null(), "{n}");
            let answer = swap_payment_outcome(attempt.clone(), read, SwapFacts::default())?;
            let open = if kept["contract"].is_null() {
                SwapPaymentOutcome::Unavailable
            } else {
                SwapPaymentOutcome::Pending
            };
            assert_eq!(answer, open, "{n}");
        }
        Ok(())
    });
}

/// A contract rebuilt as recovered where another device uploaded it stands as uploaded.
#[test]
fn test_swap_write_record_rebuilt_contract_stands_as_another_device_uploaded_it() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        buyer.contracted(world).await?;
        buyer.put(|record| record["uploaded"] = json!(true)).await?;
        let stored = buyer.read().await?;
        let mine = with(
            serde_json::to_value(&stored)?,
            json!({"recovered": true, "observed": {"funding_txid": TXID, "claim_txid": null}}),
        );
        let written = buyer.wallet.swap_write_record(None, mine.to_string());
        let written = written.await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        let kept = buyer.read().await?;
        assert_eq!(kept.recovered, stored.recovered);
        assert!(kept.uploaded);
        assert_eq!(kept.observed.funding_txid.as_deref(), Some(TXID));

        // The user's mark that it pays no request isn't taken from the other store.
        let listed = json!({"recovered": true, "paykit": null});
        buyer
            .put(|record| *record = with(record.clone(), listed))
            .await?;
        let unpaid = json!({"recovered": true, "paykit": {"attempt_id": null}});
        let mine = with(serde_json::to_value(buyer.read().await?)?, unpaid);
        let written = buyer.wallet.swap_write_record(None, mine.to_string());
        let written = written.await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        assert!(buyer.read().await?.paykit.is_none());
        Ok(())
    });
}

/// Rebuilt from the provider's list, a record keeps its messages as listed. The old store's then
/// adds what the list can't tell, and one of another contract or quote stays a conflict.
#[test]
fn test_swap_write_record_rebuilt_fills_a_listed_record() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        let contract = buyer.contract(world, &commit).await?;
        let bare = serde_json::to_value(buyer.read().await?)?;
        let old = with(
            bare,
            json!({"contract": contract, "recovered": true, "funding_started": true,
                "observed": {"funding_txid": null, "claim_txid": TXID}}),
        );
        let mut listed = with(
            old.clone(),
            json!({"uploaded": true, "paykit": null, "funding_started": false,
                "observed": {}, "quote_checked_at": "2026-12-18T10:00:00.000Z"}),
        );
        listed["contract"]["accepted_at"] = Value::Null;
        listed["commit"]["accepted_at"] = json!("2026-12-18T10:01:00.000Z");
        assert_ne!(listed["contract"], old["contract"]);
        let stored = listed.clone();
        buyer.put(|record| *record = stored).await?;

        world.advance_ms(1000);
        let mut contract = old.clone();
        contract["contract"] = buyer.contract(world, &commit).await?;
        assert_ne!(contract["contract"]["msg"], old["contract"]["msg"]);
        let quote = with(old.clone(), json!({"quote": "e30"}));
        for (mine, differs) in [(contract, "contract"), (quote, "quote")] {
            let written = buyer.wallet.swap_write_record(None, mine.to_string());
            let written = written.await?;
            assert!(
                matches!(&written, SwapWrite::Conflict { member } if member == differs),
                "{written:?}"
            );
            assert_eq!(serde_json::to_value(buyer.read().await?)?, listed);
        }

        let written = buyer.wallet.swap_write_record(None, old.to_string());
        let written = written.await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        let kept = serde_json::to_value(buyer.read().await?)?;
        for member in ["contract", "commit", "quote_checked_at"] {
            assert_eq!(kept[member], listed[member], "{member}");
        }
        for member in ["paykit", "funding_started"] {
            assert_eq!(kept[member], old[member], "{member}");
        }
        assert_eq!(kept["observed"]["claim_txid"], json!(TXID));
        let read = buyer
            .wallet
            .swap_read_record(pubky_id(&buyer.provider), QID.into());
        let read = read.await?.ok_or("no record")?;
        let answer = swap_payment_outcome(attempt, read, SwapFacts::default())?;
        assert_eq!(answer, SwapPaymentOutcome::Pending);
        Ok(())
    });
}

/// A contract rebuilt from another store comes with all that store holds, also where the record
/// there has none and waits for its recovery.
#[test]
fn test_swap_write_record_rebuilt_contract_fills_a_record_with_none() {
    for dir in [Dir::Reverse, Dir::Submarine] {
        run(Backend::Scripted, async move |world: &World| {
            let buyer = buyer(world, dir).await?;
            buyer.contracted(world).await?;
            let held = serde_json::to_value(buyer.read().await?)?;
            let bare = with(
                held.clone(),
                json!({"contract": null, "recovered": null, "swap_id": null, "lockup": null,
                    "paykit": null}),
            );
            let end = "2026-12-18T12:00:00.000Z";
            let mut seen = json!({"recovered": true, "final_at": end,
                "state": "in_transit", "detail": "lockup_pending", "state_at": end,
                "observed": {"funding_txid": TXID}});
            match dir {
                Dir::Reverse => {
                    seen["observed"]["claim_txid"] = json!(TXID);
                    seen["failed_back"] = json!(true);
                }
                Dir::Submarine => seen["preimage"] = json!("22".repeat(32)),
            }
            let mine = with(held, seen);
            world.advance_ms(VALID_MS + FUND_MS);
            // A live record's missing contract is evidence: none rebuilt fills it.
            let live = bare.clone();
            buyer.put(|record| *record = live).await?;
            let refused = buyer.wallet.swap_write_record(None, mine.to_string());
            assert!(invalid(refused.await));
            assert!(buyer.read().await?.contract.is_none());
            for mark in [
                json!({"uploaded": true}),
                json!({"uploaded": true, "disputed": true}),
                json!({"user_resolved": true, "final_at": end}),
            ] {
                let stored = with(bare.clone(), mark.clone());
                buyer.put(|record| *record = stored).await?;
                let written = buyer.wallet.swap_write_record(None, mine.to_string());
                let written = written.await?;
                assert!(
                    matches!(written, SwapWrite::Written { .. }),
                    "{mark}: {written:?}"
                );
                let kept = serde_json::to_value(buyer.read().await?)?;
                for member in [
                    "contract",
                    "recovered",
                    "state",
                    "detail",
                    "state_at",
                    "observed",
                    "preimage",
                    "failed_back",
                    "paykit",
                ] {
                    assert_eq!(kept[member], mine[member], "{mark}: {member}");
                }
                assert_eq!(kept["uploaded"], json!(true), "{mark}");
                assert_eq!(kept["disputed"], mark["disputed"], "{mark}");
                assert!(kept["final_at"].is_null(), "{mark}");
            }
            Ok(())
        });
    }
}

/// Another device compacts the swap while its attempt is failed: the attempt still ends, and the
/// compacted record stays as it is.
#[test]
fn test_swap_payment_fails_where_its_swap_is_compacted_meanwhile() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.contracted(world).await?;
        let scopes = WalletScopes {
            pay: true,
            swap: true,
            ..Default::default()
        };
        let (other, _) = swap::wallet_with(world, "buyer", scopes, false).await?;
        let compact = compacted_from(&serde_json::to_value(buyer.read().await?)?)?;
        world.advance_ms(VALID_MS + FUND_MS);
        world.hold_back_next("POST", "/ops");
        let meanwhile = async {
            while world.held_back_now() < 1 {
                tokio::task::yield_now().await;
            }
            let stored = compact.clone();
            let put = swap::put_past_rules(&other, buyer.provider, |record| *record = stored);
            let put = put.await;
            world.let_go();
            put
        };
        let (failed, put) = tokio::join!(buyer.fail(&attempt), meanwhile);
        put?;
        assert_eq!(ended(failed)?, ("unfunded", "failed"));
        assert_eq!(serde_json::to_value(buyer.read().await?)?, compact);
        buyer.assert_never_paid(&attempt).await
    });
}

/// A compacted copy rebuilt with no `read` replaces what another device wrote meanwhile, as it
/// is, and then takes a lockup seen late.
#[test]
fn test_swap_write_record_rebuilt_compacted_replaces_what_another_device_wrote() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Submarine).await?;
        buyer.contracted(world).await?;
        let held = serde_json::to_value(buyer.read().await?)?;
        let mut compact = compacted_from(&held)?;
        for uploaded in [false, true] {
            compact["uploaded"] = json!(uploaded);
            for change in [json!({"uploaded": true}), json!({"disputed": true})] {
                let stored = with(held.clone(), change);
                buyer.put(|record| *record = stored).await?;
                let written = buyer.wallet.swap_write_record(None, compact.to_string());
                let written = written.await?;
                assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
                assert_eq!(serde_json::to_value(buyer.read().await?)?, compact);
            }
        }
        // A record the Dispatch holds no more isn't compacted: another device may have held more.
        let lost = json!({"quote_id": "0d4a3c52-8f0e-4b57-9a55-6a4f0a3f2b11"});
        for contract in [true, false] {
            let mut ended = with(held.clone(), lost.clone());
            let mut mine = with(compact.clone(), lost.clone());
            if !contract {
                ended["contract"] = Value::Null;
                mine["compacted"]["contract"] = Value::Null;
            }
            let written = buyer
                .wallet
                .swap_write_record(Some(ended.to_string()), mine.to_string());
            assert!(invalid(written.await), "{contract}");
        }
        // One read before only adds what was seen since, never another end.
        compact["uploaded"] = json!(false);
        let stored = with(held.clone(), json!({"disputed": true}));
        buyer.put(|record| *record = stored).await?;
        let seen = json!({"observed": {"claim_txid": TXID}});
        let mine = with(
            with(compact.clone(), seen.clone()),
            json!({"unfunded": true, "failed_back": true, "uploaded": true}),
        );
        let written = buyer
            .wallet
            .swap_write_record(Some(compact.to_string()), mine.to_string());
        let written = written.await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        let compact = with(compact, seen);
        assert_eq!(serde_json::to_value(buyer.read().await?)?, compact);
        // Another preimage than the one it holds is a conflict.
        let known = with(compact.clone(), json!({"preimage": "22".repeat(32)}));
        let other = with(compact.clone(), json!({"preimage": "33".repeat(32)}));
        let stored = with(held.clone(), json!({"disputed": true}));
        buyer.put(|record| *record = stored).await?;
        let written = buyer
            .wallet
            .swap_write_record(Some(known.to_string()), other.to_string());
        let written = written.await?;
        assert!(
            matches!(&written, SwapWrite::Conflict { member } if member == "preimage"),
            "{written:?}"
        );
        let stored = compact.clone();
        buyer.put(|record| *record = stored).await?;
        // The other way round it stays as it is, whatever the rebuilt record says.
        for mark in [json!({"disputed": true}), json!({"recovered": true})] {
            let mine = with(with(held.clone(), mark), json!({"user_resolved": true}));
            let written = buyer.wallet.swap_write_record(None, mine.to_string());
            let written = written.await?;
            assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
            assert_eq!(serde_json::to_value(buyer.read().await?)?, compact);
        }
        // Nor does a write built on what another device compacted meanwhile change it, and nothing
        // funds it.
        let before = with(held.clone(), json!({"disputed": true, "uploaded": true}));
        let mine = with(before.clone(), json!({"user_resolved": true}));
        let written = buyer
            .wallet
            .swap_write_record(Some(before.to_string()), mine.to_string());
        let written = written.await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        assert_eq!(serde_json::to_value(buyer.read().await?)?, compact);
        for evidence in [
            json!({"observed": {"funding_txid": TXID, "claim_txid": null}}),
            json!({"funding_started": true}),
        ] {
            let read: SwapRecord = serde_json::from_value(held.clone())?;
            let mine: SwapRecord = serde_json::from_value(with(held.clone(), evidence))?;
            let written = buyer
                .wallet
                .with_wallet(move |app| {
                    Box::pin(
                        async move { crate::swap::write_record(app, Some(read), mine, true).await },
                    )
                })
                .await;
            assert!(needs_user(written, "swap_not_fundable"));
            assert_eq!(serde_json::to_value(buyer.read().await?)?, compact);
        }
        // A final record takes a late lockup with its compaction too.
        let ended = json!({"unfunded": true, "final_at": compact["final_at"]});
        let ended = with(held.clone(), ended);
        let stored = ended.clone();
        buyer.put(|record| *record = stored).await?;
        let late = with(
            compact.clone(),
            json!({"unfunded": true, "uploaded": false,
                "observed": {"funding_txid": TXID}}),
        );
        let written = buyer
            .wallet
            .swap_write_record(Some(ended.to_string()), late.to_string());
        let written = written.await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        assert_eq!(serde_json::to_value(buyer.read().await?)?, late);
        let stored = compact.clone();
        buyer.put(|record| *record = stored).await?;
        let written = buyer
            .write(|record| record["observed"]["funding_txid"] = json!(TXID))
            .await?;
        assert!(matches!(written, SwapWrite::Written { .. }), "{written:?}");
        assert_eq!(
            buyer.read().await?.observed.funding_txid.as_deref(),
            Some(TXID)
        );
        Ok(())
    });
}

#[test]
fn test_swap_write_record_rebuilds_an_open_reverse_swap() {
    rebuilt_from_another_store(Dir::Reverse);
}

#[test]
fn test_swap_write_record_rebuilds_an_open_submarine_swap() {
    rebuilt_from_another_store(Dir::Submarine);
}

#[test]
fn test_swap_write_record_recovers_a_contract_but_starts_no_funding() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        // As rebuilt from the provider's listing, the record names no attempt.
        let commit = buyer.commit_with(Value::Null).await?;
        let contract = buyer.contract(world, &commit).await?;
        buyer.put(|record| record["uploaded"] = json!(true)).await?;
        world.advance_ms(VALID_MS + 1000);
        let written = buyer
            .write(|record| {
                record["contract"] = contract;
                record["recovered"] = json!(true);
            })
            .await?;
        assert!(matches!(written, SwapWrite::Written { .. }));
        let funding = |record: &mut Value| record["funding_started"] = json!(true);
        assert!(buyer.write(funding).await.is_err());
        let record = buyer.read().await?;
        assert!(record.recovered == Some(true) && !record.funding_started);
        // Each mark refuses it on its own.
        for (uploaded, recovered) in [(false, true), (true, false)] {
            buyer
                .put(|record| {
                    record["uploaded"] = json!(uploaded);
                    record["recovered"] = json!(recovered);
                })
                .await?;
            assert!(buyer.write(funding).await.is_err());
            assert!(!buyer.read().await?.funding_started);
        }
        Ok(())
    });
}

#[test]
fn test_swap_write_record_takes_a_lockup_seen_only_with_a_recovered_contract() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Submarine).await?;
        buyer.contracted(world).await?;
        let lockup =
            |record: &mut Value| record["observed"]["funding_txid"] = json!("ab".repeat(32));
        assert!(buyer.write(lockup).await.is_err());
        buyer
            .put(|record| {
                record["uploaded"] = json!(true);
                record["recovered"] = json!(true);
            })
            .await?;
        let written = buyer.write(lockup).await?;
        assert!(matches!(written, SwapWrite::Written { .. }));
        assert!(buyer.read().await?.observed.funding_txid.is_some());
        Ok(())
    });
}

#[test]
fn test_swap_write_record_takes_no_lockup_on_a_refused_upload() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Submarine).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        buyer
            .refuse(world, &commit, "liquidity_unavailable", false)
            .await?;
        buyer.put(|record| record["uploaded"] = json!(true)).await?;
        let lockup =
            |record: &mut Value| record["observed"]["funding_txid"] = json!("ab".repeat(32));
        assert!(buyer.write(lockup).await.is_err());
        assert!(buyer.read().await?.observed.funding_txid.is_none());
        Ok(())
    });
}

#[test]
fn test_swap_write_record_marks_no_contract_afterwards() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        buyer.contracted(world).await?;
        buyer
            .put(|record| record["recovered"] = Value::Null)
            .await?;
        for mark in [false, true] {
            let marked = buyer.write(|record| record["recovered"] = json!(mark));
            assert!(marked.await.is_err());
        }
        assert!(buyer.read().await?.recovered.is_none());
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

        // Nor is one opened for a quote out of bounds, however it came: its funding time, too
        // many confirmations to leave the claim its blocks, or more than 300 seconds to run.
        let owner = world.identity("buyer")?.public();
        let now_ms = world.now_ms();
        for (member, value) in [
            ("fund_within_secs", 0),
            ("fund_within_secs", 144 * 600 + 1),
            ("required_confirmations", 144 - 42 + 1),
            ("valid_until", now_ms / 1000 + 301),
        ] {
            let mut body = quote(Dir::Reverse, (now_ms + VALID_MS) / 1000);
            body[member] = json!(value);
            let other = record_with(&buyer.wallet, buyer.provider, owner, now_ms, body).await?;
            let other: Value = serde_json::from_str(&other)?;
            let frame = other["quote"].as_str().ok_or("quote")?.to_owned();
            assert!(invalid(open(frame, buyer.request()).await));
        }
        // Nor for one signed further ahead than the clock tolerance, however soon it ends.
        let ahead_ms = now_ms + 360_000;
        for lasts_ms in [60_000, VALID_MS] {
            let body = quote(Dir::Reverse, (ahead_ms + lasts_ms) / 1000);
            let other = record_with(&buyer.wallet, buyer.provider, owner, ahead_ms, body).await?;
            let other: Value = serde_json::from_str(&other)?;
            let frame = other["quote"].as_str().ok_or("quote")?.to_owned();
            assert!(invalid(open(frame, buyer.request()).await));
        }

        // A quote that delivers another amount ends the attempt with nothing paid: a reverse
        // one that leaves the claim no fee. Signed within the tolerance, it is taken.
        let ahead_ms = now_ms + 240_000;
        let mut body = quote(Dir::Reverse, (ahead_ms + VALID_MS) / 1000);
        body["amount_sat"] = json!("20000");
        body["total_sat"] = json!("20708");
        let other = record_with(&buyer.wallet, buyer.provider, owner, ahead_ms, body).await?;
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

/// What `read` answers for `attempt` with `change` over its record.
fn answers(
    attempt: &str,
    read: &SwapRecordRead,
    change: &Value,
    facts: &SwapFacts,
) -> Res<SwapPaymentOutcome> {
    let mut record: Value = serde_json::from_str(&read.json)?;
    for (member, value) in change.as_object().ok_or("change")? {
        record[member] = value.clone();
    }
    let mut read = read.clone();
    read.json = record.to_string();
    Ok(swap_payment_outcome(attempt.into(), read, facts.clone())?)
}

fn compacted_with(contract: bool, payment_hash: &str) -> Value {
    json!({"quote": null, "commit": null, "contract": null, "refusal": null,
        "compacted": {"quote": "x", "commit": "x", "contract": contract.then_some("x"),
            "refusal": null, "valid_until": 1, "amount_sat": "20000",
            "payment_hash": payment_hash, "provider_pubkey": null, "lock": null}})
}

/// The compacted copy of `held`, a record with its contract.
fn compacted_from(held: &Value) -> Res<Value> {
    let hashed = |text: &Value| -> Res<Value> {
        let bytes = unb64(text.as_str().ok_or("no text")?)?;
        Ok(json!(b64(&hash(&bytes))))
    };
    let mut compact = with(held.clone(), compacted_with(true, PAYMENT_HASH));
    compact["compacted"]["quote"] = hashed(&held["quote"])?;
    compact["compacted"]["commit"] = hashed(&held["commit"]["msg"])?;
    compact["compacted"]["contract"] = hashed(&held["contract"]["msg"])?;
    compact["final_at"] = json!("2026-12-18T12:00:00.000Z");
    Ok(compact)
}

fn with(mut base: Value, more: Value) -> Value {
    for (member, value) in more.as_object().into_iter().flatten() {
        base[member] = value.clone();
    }
    base
}

/// The attempt, and its swap's record read before and after its contract.
async fn outcome_reads(
    world: &World,
    dir: Dir,
) -> Res<(Buyer, String, SwapRecordRead, SwapRecordRead)> {
    let buyer = buyer(world, dir).await?;
    let attempt = buyer.open().await?;
    let commit = buyer.commit(&attempt).await?;
    let provider = pubky_id(&buyer.provider);
    let read = || buyer.wallet.swap_read_record(provider.clone(), QID.into());
    let committed = read().await?.ok_or("no record")?;
    let contract = buyer.contract(world, &commit).await?;
    buyer
        .write(|record| {
            record["contract"] = contract;
            record["recovered"] = json!(false);
        })
        .await?;
    let contracted = read().await?.ok_or("no record")?;
    let listed = buyer.wallet.swap_records().await?.records;
    assert_eq!(listed.first().ok_or("no record")?.service_time_ms, None);
    Ok((buyer, attempt, committed, contracted))
}

/// `read` as of `ms` after it was made.
fn after(read: &SwapRecordRead, ms: u64) -> Res<SwapRecordRead> {
    let mut read = read.clone();
    read.service_time_ms = Some(read.service_time_ms.ok_or("no time")? + ms);
    Ok(read)
}

fn upload(read: &SwapRecordRead) -> SwapRecordRead {
    let mut read = read.clone();
    read.upload_current = true;
    read
}

fn conflicting(read: &SwapRecordRead) -> SwapRecordRead {
    let mut read = read.clone();
    read.divergent = true;
    read
}

#[test]
fn test_swap_outcome_without_a_contract() {
    use SwapPaymentOutcome::{Failed, NotThisPayment, Unavailable};
    run(Backend::Scripted, async move |world: &World| {
        let (_buyer, attempt, open, _) = outcome_reads(world, Dir::Reverse).await?;
        let expired = after(&open, VALID_MS + 1_000)?;
        let mut untimed = expired.clone();
        untimed.service_time_ms = None;
        let forked = conflicting(&expired);
        let none = SwapFacts::default();
        let ruled_out = SwapFacts {
            earlier_funding_ruled_out: true,
            ..none.clone()
        };
        let spent = |spend| SwapFacts {
            spend: Some(spend),
            ..none.clone()
        };
        let (refunded, paid_other) = (spent(SwapSpend::Refunded), spent(SwapSpend::PaidOther));
        let resolved = json!({"user_resolved": true, "uploaded": true});
        let disputed = json!({"disputed": true, "uploaded": true});
        for (read, change, facts, answer) in [
            // The provider may still answer, and no time read proves no expiry.
            (&open, json!({}), &none, Unavailable),
            (&untimed, json!({}), &none, Unavailable),
            (&expired, json!({}), &none, Failed),
            // A provider loss may have cut the contract.
            (&upload(&expired), json!({}), &none, Unavailable),
            // Nor do conflicting copies, whatever this one says; the user ends it.
            (&forked, json!({}), &none, Unavailable),
            (&forked, compacted_with(false, PAYMENT_HASH), &none, Failed),
            (
                &forked,
                json!({"paykit": {"attempt_id": null}}),
                &none,
                Unavailable,
            ),
            (&forked, resolved.clone(), &none, Unavailable),
            (&forked, resolved.clone(), &ruled_out, Failed),
            (&expired, json!({"uploaded": true}), &none, Unavailable),
            // The chain shows the end of a lockup whose contract the loss cut.
            (&expired, json!({"uploaded": true}), &refunded, Failed),
            (&expired, json!({"uploaded": true}), &paid_other, Failed),
            (&upload(&expired), resolved.clone(), &paid_other, Failed),
            // Nor does a disputed record, whose dropped copies may name another attempt too.
            (&expired, disputed.clone(), &none, Unavailable),
            (
                &expired,
                with(disputed.clone(), resolved.clone()),
                &ruled_out,
                Failed,
            ),
            (
                &expired,
                with(disputed.clone(), json!({"paykit": null})),
                &none,
                Unavailable,
            ),
            (
                &expired,
                with(disputed, json!({"paykit": {"attempt_id": null}})),
                &none,
                NotThisPayment,
            ),
            // The user's word alone is no evidence, nor is the history without it.
            (&expired, resolved.clone(), &none, Unavailable),
            (&upload(&expired), resolved.clone(), &ruled_out, Failed),
            (&expired, json!({"uploaded": true}), &ruled_out, Unavailable),
            // Only a final record is compacted, so an upload of it counts too.
            (
                &upload(&open),
                compacted_with(false, PAYMENT_HASH),
                &none,
                Failed,
            ),
            // A swap of another payment, of none, and one rebuilt without its payment.
            (
                &expired,
                json!({"paykit": {"attempt_id": "x"}}),
                &none,
                NotThisPayment,
            ),
            (
                &expired,
                json!({"paykit": {"attempt_id": null}}),
                &none,
                NotThisPayment,
            ),
            (&expired, json!({"paykit": null}), &none, NotThisPayment),
            (
                &expired,
                json!({"paykit": null, "recovered": true}),
                &none,
                Unavailable,
            ),
            // A swap for no payment stays so once uploaded, finished or not.
            (
                &upload(&expired),
                json!({"paykit": null}),
                &none,
                NotThisPayment,
            ),
            (
                &upload(&expired),
                with(json!({"paykit": null}), compacted_with(true, PAYMENT_HASH)),
                &none,
                NotThisPayment,
            ),
            // Another of the conflicting copies may name the attempt.
            (&forked, json!({"paykit": null}), &none, Unavailable),
            (
                &forked,
                json!({"paykit": {"attempt_id": "x"}}),
                &none,
                Unavailable,
            ),
        ] {
            assert_eq!(answers(&attempt, read, &change, facts)?, answer, "{change}");
        }
        for doubt in [
            |read: &mut SwapRecordRead| read.doubtful = true,
            |read: &mut SwapRecordRead| read.not_taken = true,
            |read: &mut SwapRecordRead| read.flagged = true,
        ] {
            let mut read = expired.clone();
            doubt(&mut read);
            assert_eq!(answers(&attempt, &read, &json!({}), &none)?, Unavailable);
        }
        assert!(answers(&attempt, &open, &json!({"v": 2}), &none).is_err());
        let mut unread = open.clone();
        unread.json = "{}".into();
        assert!(invalid(swap_payment_outcome(attempt, unread, none)));
        Ok(())
    });
}

#[test]
fn test_swap_outcome_of_a_refused_commit() {
    use SwapPaymentOutcome::{Failed, Unavailable};
    run(Backend::Scripted, async move |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        let commit = buyer.commit(&attempt).await?;
        let read = buyer
            .wallet
            .swap_read_record(pubky_id(&buyer.provider), QID.into())
            .await?
            .ok_or("no record")?;
        for (code, answer) in [("busy", Failed), ("internal_error", Unavailable)] {
            let body = json!({"code": code, "reason": "no"});
            let message = buyer
                .kept(world, "swap.refusal", &commit.hash, body)
                .await?;
            let refused = json!({"refusal": {"message": message, "request": null}});
            let none = SwapFacts::default();
            assert_eq!(answers(&attempt, &read, &refused, &none)?, answer, "{code}");
            // Conflicting copies may hold a contract instead.
            let forked = answers(&attempt, &conflicting(&read), &refused, &none)?;
            assert_eq!(forked, Unavailable, "{code}");
            // So may one a write over them dropped.
            let disputed = with(refused, json!({"disputed": true, "uploaded": true}));
            let dropped = answers(&attempt, &read, &disputed, &none)?;
            assert_eq!(dropped, Unavailable, "{code}");
        }
        Ok(())
    });
}

#[test]
fn test_swap_outcome_of_a_reverse_contract() {
    use SwapPaymentOutcome::{Failed, NotThisPayment, Paid, Pending, Unavailable};
    run(Backend::Scripted, async move |world: &World| {
        let (_buyer, attempt, _, open) = outcome_reads(world, Dir::Reverse).await?;
        let late = after(&open, FUND_MS + 1_000)?;
        let none = SwapFacts::default();
        let spent = |spend| SwapFacts {
            spend: Some(spend),
            ..none.clone()
        };
        let (paid, other, refunded) = (
            spent(SwapSpend::PaidPayee),
            spent(SwapSpend::PaidOther),
            spent(SwapSpend::Refunded),
        );
        let quiet = SwapFacts {
            no_claim_broadcast: true,
            ..none.clone()
        };
        let answered = SwapFacts {
            answered_failed: true,
            ..none.clone()
        };
        let answered_paid = SwapFacts {
            answered_failed: true,
            ..paid.clone()
        };
        let ruled_out = SwapFacts {
            earlier_funding_ruled_out: true,
            ..none.clone()
        };
        let disputed = json!({"disputed": true, "uploaded": true, "funding_started": true});
        let started = json!({"funding_started": true});
        let back = json!({"funding_started": true, "failed_back": true});
        let recovered = json!({"recovered": true, "uploaded": true});
        let resolved = with(recovered.clone(), json!({"user_resolved": true}));
        let pair = json!({"unfunded": true, "timed_out": true});
        let claimed = json!({"observed": {"claim_txid": TXID}});
        let lockup = json!({"observed": {"funding_txid": TXID}});
        let invalidated = SwapFacts {
            invalidated_funding_txid: Some(TXID.into()),
            ..none.clone()
        };
        for (read, change, facts, answer) in [
            // Nothing started: only the deadline ends it, on a record that would show a start.
            (&open, json!({}), &none, Unavailable),
            (&late, json!({}), &none, Failed),
            (&upload(&late), json!({}), &none, Pending),
            (&late, recovered.clone(), &none, Pending),
            (
                &late,
                json!({"recovered": true, "paykit": null}),
                &none,
                Unavailable,
            ),
            (&late, json!({"paykit": null}), &none, NotThisPayment),
            // Started, it is pending until an end shows.
            (&late, started.clone(), &none, Pending),
            (&late, claimed.clone(), &none, Pending),
            (&late, started.clone(), &paid, Paid),
            (&late, started.clone(), &refunded, Failed),
            (&late, started.clone(), &other, Failed),
            // A payment failed back ends it only with no claim broadcast.
            (&late, back.clone(), &none, Pending),
            (&late, back.clone(), &quiet, Failed),
            (&late, with(back.clone(), claimed), &quiet, Pending),
            (&upload(&late), back.clone(), &quiet, Pending),
            (
                &late,
                with(back.clone(), recovered.clone()),
                &quiet,
                Pending,
            ),
            (&late, started.clone(), &quiet, Pending),
            // Of conflicting copies, none ends it: only the chain does.
            (
                &conflicting(&late),
                json!({"unfunded": true}),
                &none,
                Pending,
            ),
            (
                &conflicting(&late),
                with(back.clone(), compacted_with(true, PAYMENT_HASH)),
                &quiet,
                Failed,
            ),
            (&conflicting(&late), started.clone(), &refunded, Failed),
            (&conflicting(&late), started.clone(), &other, Failed),
            // Nor of a disputed record; the user's word does with the wallet's evidence.
            (
                &late,
                with(disputed.clone(), json!({"unfunded": true})),
                &none,
                Pending,
            ),
            (&late, with(disputed.clone(), back.clone()), &quiet, Pending),
            (&late, disputed.clone(), &refunded, Failed),
            (&late, disputed.clone(), &other, Failed),
            // The chain ends it also where the copy that is left has no contract.
            (
                &late,
                with(disputed.clone(), json!({"contract": null})),
                &other,
                Failed,
            ),
            (
                &late,
                with(disputed.clone(), json!({"contract": null})),
                &none,
                Unavailable,
            ),
            (&late, disputed.clone(), &paid, Paid),
            (&late, disputed.clone(), &ruled_out, Pending),
            (
                &late,
                with(disputed.clone(), json!({"user_resolved": true})),
                &none,
                Pending,
            ),
            (
                &late,
                with(disputed, json!({"user_resolved": true})),
                &ruled_out,
                Failed,
            ),
            (&conflicting(&late), json!({"unfunded": true}), &paid, Paid),
            // Recorded unfunded by its funder, or past the timeout on a live record only.
            (&open, json!({"unfunded": true}), &none, Failed),
            (&open, json!({"unfunded": true}), &other, Failed),
            (&open, with(started.clone(), pair.clone()), &none, Failed),
            (
                &upload(&open),
                with(started.clone(), pair.clone()),
                &none,
                Pending,
            ),
            // A lockup seen undoes the pair, unless a conflicting transaction invalidated it.
            (
                &open,
                with(started.clone(), with(pair.clone(), lockup.clone())),
                &none,
                Pending,
            ),
            (
                &open,
                with(started.clone(), with(pair.clone(), lockup.clone())),
                &invalidated,
                Failed,
            ),
            // Another lockup than the invalidated one stands.
            (
                &open,
                with(
                    with(started.clone(), pair.clone()),
                    json!({"observed": {"funding_txid": "ab".repeat(32)}}),
                ),
                &invalidated,
                Pending,
            ),
            (
                &open,
                with(started.clone(), lockup.clone()),
                &invalidated,
                Pending,
            ),
            (
                &open,
                with(recovered.clone(), with(pair.clone(), lockup)),
                &invalidated,
                Pending,
            ),
            // Nor with a claim that may have been broadcast.
            (
                &open,
                with(
                    with(started.clone(), pair.clone()),
                    json!({"observed": {"funding_txid": TXID, "claim_txid": TXID}}),
                ),
                &invalidated,
                Pending,
            ),
            // A claim that pays another output ends it, whatever the pair says.
            (&open, with(started.clone(), pair.clone()), &other, Failed),
            // Reopened, the pair stays undone once the swap is final or compacted.
            (
                &open,
                with(
                    with(pair.clone(), recovered.clone()),
                    json!({"final_at": "2026-12-18T12:00:00.000Z"}),
                ),
                &none,
                Pending,
            ),
            (
                &open,
                with(
                    compacted_with(true, PAYMENT_HASH),
                    with(pair.clone(), recovered.clone()),
                ),
                &none,
                Pending,
            ),
            (
                &open,
                with(
                    compacted_with(true, PAYMENT_HASH),
                    with(back.clone(), recovered.clone()),
                ),
                &none,
                Pending,
            ),
            // The user's answer stands against a contract recovered later, not against payment.
            (&late, resolved.clone(), &none, Pending),
            (&late, resolved.clone(), &answered, Failed),
            (&late, resolved.clone(), &answered_paid, Paid),
            (&late, resolved, &other, Failed),
            (&late, started.clone(), &answered, Pending),
            // Compacted, it answers as the full record did, an upload too.
            (&open, compacted_with(true, PAYMENT_HASH), &none, Pending),
            (&open, compacted_with(true, PAYMENT_HASH), &paid, Paid),
            (
                &upload(&open),
                with(compacted_with(true, PAYMENT_HASH), pair),
                &none,
                Failed,
            ),
            (
                &upload(&open),
                with(compacted_with(true, PAYMENT_HASH), back),
                &none,
                Failed,
            ),
        ] {
            assert_eq!(answers(&attempt, read, &change, facts)?, answer, "{change}");
        }
        Ok(())
    });
}

#[test]
fn test_swap_outcome_of_a_submarine_contract() {
    use SwapPaymentOutcome::{Failed, Paid, Pending, Unavailable};
    run(Backend::Scripted, async move |world: &World| {
        let (_buyer, attempt, _, open) = outcome_reads(world, Dir::Submarine).await?;
        let late = after(&open, FUND_MS + 1_000)?;
        let preimage = "11".repeat(32);
        // The SHA-256 of 32 bytes of 0x11.
        let hash = "02d449a31fbb267c8f352e9968a79e3e5fc95c1bbeaa502fd6454ebde5a4bedc";
        let mut commit: Value = serde_json::from_str::<Value>(&open.json)?["commit"].clone();
        let msg = commit["msg"].as_str().ok_or("msg")?;
        let msg = String::from_utf8(pubky_dispatch_core::enc::unb64(msg)?)?;
        commit["msg"] = json!(b64(msg.replace(PAYMENT_HASH, hash).as_bytes()));
        let hashed = json!({"commit": commit});
        let started = with(hashed.clone(), json!({"observed": {"funding_txid": TXID}}));
        let none = SwapFacts::default();
        let known = SwapFacts {
            preimage: Some(preimage.clone()),
            ..none.clone()
        };
        let invalidated = SwapFacts {
            invalidated_funding_txid: Some(TXID.into()),
            ..none.clone()
        };
        let pair = json!({"unfunded": true, "timed_out": true});
        let refunded = SwapFacts {
            spend: Some(SwapSpend::Refunded),
            ..none.clone()
        };
        let claimed = SwapFacts {
            spend: Some(SwapSpend::PaidPayee),
            ..none.clone()
        };
        for (read, change, facts, answer) in [
            (&open, hashed.clone(), &none, Unavailable),
            (&late, hashed.clone(), &none, Failed),
            (&late, started.clone(), &none, Pending),
            // The preimage pays, from the record or the host, if it is this invoice's.
            (&late, started.clone(), &known, Paid),
            (
                &late,
                with(started.clone(), json!({"preimage": preimage})),
                &none,
                Paid,
            ),
            (
                &late,
                json!({"observed": {"funding_txid": TXID}}),
                &known,
                Pending,
            ),
            (
                &late,
                with(started.clone(), json!({"preimage": "x"})),
                &none,
                Pending,
            ),
            (&upload(&open), compacted_with(true, hash), &known, Paid),
            // Only a reverse lockup counts as never seen once invalidated.
            (&open, with(started.clone(), pair.clone()), &none, Pending),
            (
                &open,
                with(started.clone(), pair.clone()),
                &invalidated,
                Pending,
            ),
            (&open, with(hashed.clone(), pair.clone()), &none, Failed),
            (&open, with(hashed.clone(), pair), &refunded, Pending),
            (
                &open,
                with(hashed.clone(), json!({"unfunded": true})),
                &refunded,
                Pending,
            ),
            // Conflicting copies end nothing, an owner's refund included.
            (
                &conflicting(&late),
                with(hashed.clone(), json!({"unfunded": true})),
                &none,
                Pending,
            ),
            (&conflicting(&late), started.clone(), &refunded, Pending),
            // The provider may have paid before the owner's refund, and a spend is no preimage.
            (&late, started.clone(), &refunded, Pending),
            (&late, started, &claimed, Pending),
        ] {
            assert_eq!(answers(&attempt, read, &change, facts)?, answer, "{change}");
        }
        Ok(())
    });
}

#[test]
fn test_swap_records_are_not_complete_with_one_unread() {
    run(Backend::Scripted, async move |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        buyer.commit_with(Value::Null).await?;
        receive(&buyer.wallet, 0).await?;
        assert!(buyer.wallet.swap_records().await?.complete);
        // Another version's record, which this one can't parse.
        buyer
            .put(|record| record["dir"] = json!("sideways"))
            .await?;
        let listed = buyer.wallet.swap_records().await?;
        assert!(listed.records.is_empty() && !listed.complete);
        Ok(())
    });
}

#[test]
fn test_swap_record_of_a_later_version_is_not_read() {
    run(Backend::Scripted, async move |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        buyer.commit(&attempt).await?;
        receive(&buyer.wallet, 0).await?;
        buyer.put(|record| record["v"] = json!(2)).await?;
        let listed = buyer.wallet.swap_records().await?;
        assert!(listed.records.is_empty() && !listed.complete);
        assert!(buyer.read().await.is_err());
        // No wait makes it readable, so the payment that rests on it is the user's to see.
        assert!(needs_user(
            buyer.fail(&attempt).await,
            "swap_record_unreadable"
        ));
        Ok(())
    });
}

#[test]
fn test_swap_records_name_an_attempt_whose_commit_may_land() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        receive(&buyer.wallet, 0).await?;
        assert!(buyer.wallet.swap_records().await?.complete);
        world.unreachable("POST", "/ops");
        assert!(buyer.commit(&attempt).await.is_err());
        let listed = buyer.wallet.swap_records().await?;
        assert!(listed.records.is_empty());
        assert_eq!(listed.unrecorded_attempts, [attempt]);
        // It first asks whether the Dispatch answers again, with a wait for the feed.
        as_time_passes(world, receive(&buyer.wallet, 0)).await?;
        let listed = buyer.wallet.swap_records().await?;
        assert!(listed.records.len() == 1 && listed.complete);
        assert!(listed.unrecorded_attempts.is_empty());
        Ok(())
    });
}

#[test]
fn test_swap_records_name_an_attempt_whose_record_is_missing() {
    run(Backend::Scripted, async |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        let attempt = buyer.open().await?;
        buyer.commit(&attempt).await?;
        receive(&buyer.wallet, 0).await?;
        let listed = buyer.wallet.swap_records().await?;
        assert!(listed.complete && listed.unrecorded_attempts.is_empty());
        // Rebuilt from the provider's listing it names no attempt, and holds the commit.
        buyer
            .put(|record| {
                record["paykit"] = Value::Null;
                record["recovered"] = json!(true);
            })
            .await?;
        receive(&buyer.wallet, 0).await?;
        let listed = buyer.wallet.swap_records().await?;
        assert!(listed.complete);
        assert_eq!(listed.unrecorded_attempts, [attempt.as_str()]);
        // Nor does the user's mark on it tell the attempt was no swap's.
        buyer
            .put(|record| record["paykit"] = json!({"attempt_id": null}))
            .await?;
        let listed = buyer.wallet.swap_records().await?;
        assert_eq!(listed.unrecorded_attempts, [attempt.as_str()]);
        // A restored backup still names the commit of a record lost with its provider, and one
        // whose write can't be told any more.
        let committed = format!("committed/{}", b64(&[7; 16])).into_bytes();
        let committing = format!("committing/{}", b64(&[8; 16])).into_bytes();
        buyer
            .wallet
            .with_wallet(move |app| {
                Box::pin(async move {
                    let lost = [(committed, vec![7; 32]), (committing, vec![8; 16])]
                        .map(|(key, value)| LocalWrite::Put { key, value });
                    app.app_mut().protocol_commit(PROTOCOL, &lost).await?;
                    Ok(())
                })
            })
            .await?;
        // Each holds up its own attempt only.
        let listed = buyer.wallet.swap_records().await?;
        assert!(listed.records.len() == 1 && listed.complete);
        let mut unrecorded = [attempt, b64(&[7; 16]), b64(&[8; 16])];
        unrecorded.sort();
        let mut named = listed.unrecorded_attempts;
        named.sort();
        assert_eq!(named, unrecorded);
        Ok(())
    });
}

#[test]
fn test_swap_records_name_a_restored_attempt_only_after_a_provider_loss() {
    for lost in [true, false] {
        run(Backend::Scripted, async move |world: &World| {
            let mut buyer = buyer(world, Dir::Reverse).await?;
            // One that ended before the backup made no commit after it.
            let over = buyer.open().await?;
            assert_eq!(ended(buyer.fail(&over).await)?, ("unfunded", "failed"));
            let attempt = buyer.open().await?;
            // The backup knows the attempt's swap, not the commit made since.
            let backup = buyer.wallet.backup().await?;
            if lost {
                buyer.commit(&attempt).await?;
                buyer.declare_loss(world).await?;
            } else {
                buyer.wallet.shutdown().await?;
            }
            buyer.wallet = buyer.host.restore(buyer.app_id.clone(), backup).await?;
            for _ in 0..8 {
                let _ = Box::pin(buyer.wallet.receive_and_look_up()).await;
            }
            receive(&buyer.wallet, 0).await?;
            let listed = buyer.wallet.swap_records().await?;
            assert!(listed.records.is_empty() && listed.complete);
            // With the provider kept, no record in a whole read proves that no commit was made.
            let unrecorded = if lost { vec![attempt] } else { Vec::new() };
            assert_eq!(listed.unrecorded_attempts, unrecorded);
            Ok(())
        });
    }
}

#[test]
fn test_swap_records_forget_a_commit_that_never_went_out_once_its_attempt_ends() {
    for cancelled in [false, true] {
        run(Backend::Scripted, async move |world: &World| {
            let mut buyer = buyer(world, Dir::Reverse).await?;
            let attempt = buyer.open().await?;
            // Its write was refused so long ago that the client no longer tells.
            let key = format!("committing/{attempt}").into_bytes();
            buyer
                .wallet
                .with_wallet(move |app| {
                    Box::pin(async move {
                        let value = vec![8; 16];
                        let old = [LocalWrite::Put { key, value }];
                        app.app_mut().protocol_commit(PROTOCOL, &old).await?;
                        Ok(())
                    })
                })
                .await?;
            let listed = buyer.wallet.swap_records().await?;
            assert_eq!(listed.unrecorded_attempts, [attempt.as_str()]);
            if cancelled {
                buyer.cancelled().await?;
            }
            let told = if cancelled { "resolved" } else { "failed" };
            assert_eq!(ended(buyer.fail(&attempt).await)?, ("unfunded", told));
            let listed = buyer.wallet.swap_records().await?;
            assert!(listed.unrecorded_attempts.is_empty());
            Ok(())
        });
    }
}

#[test]
fn test_swap_records_are_not_complete_until_uploaded_after_a_provider_loss() {
    run(Backend::Scripted, async move |world: &World| {
        let mut buyer = buyer(world, Dir::Reverse).await?;
        buyer.commit_with(Value::Null).await?;
        buyer.declare_loss(world).await?;
        let (host, fault) = host_with_fault(buyer.host);
        fault.fail_on(Some("/recovery/upload"));
        let wallet = host.load(buyer.app_id).await?;
        for _ in 0..4 {
            let _ = Box::pin(wallet.receive_and_look_up()).await;
        }
        let listed = wallet.swap_records().await?;
        assert!(listed.records.len() == 1 && !listed.complete);
        fault.fail_on(None);
        for _ in 0..8 {
            let _ = Box::pin(wallet.receive_and_look_up()).await;
        }
        // Once the upload is through, a read lists the records anew by itself.
        assert!(wallet.swap_records().await?.complete);
        Ok(())
    });
}

#[test]
fn test_swap_records_are_not_complete_before_a_read_of_this_load() {
    run(Backend::Scripted, async move |world: &World| {
        let buyer = buyer(world, Dir::Reverse).await?;
        buyer.commit_with(Value::Null).await?;
        buyer.wallet.shutdown().await?;
        let wallet = buyer.host.load(buyer.app_id).await?;
        let listed = wallet.swap_records().await?;
        assert!(listed.records.len() == 1 && !listed.complete);
        receive(&wallet, 0).await?;
        assert!(wallet.swap_records().await?.complete);
        Ok(())
    });
}
