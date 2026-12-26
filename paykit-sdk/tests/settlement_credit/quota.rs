//! Merchant wallets confirming distinct requests against a shared record quota.

use super::*;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use pubky_dispatch_client::app::{Collection as DispatchCollection, RecordTarget};
use pubky_dispatch_client::store::{
    AcquireOutcome, CommitOutcome, Fault, FaultStore, KeyValue, StateStore, StoreOwner, Write,
    WriteBatch,
};
use pubky_dispatch_client::StoreError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

#[tokio::test]
async fn test_settlement_credit_after_a_record_quota_refusal_keeps_one_receipt() -> TestResult {
    quota_case(NoticeStore::Works).await
}

#[tokio::test]
async fn test_a_failed_bucket_notice_reports_the_warning_and_the_credit_waits() -> TestResult {
    quota_case(NoticeStore::FailsOnce).await
}

#[tokio::test]
async fn test_a_failed_bucket_notice_is_reported_when_the_store_stays_down() -> TestResult {
    quota_case(NoticeStore::StaysDown).await
}

/// What the wallet's store does as the bucket's notice is written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NoticeStore {
    Works,
    FailsOnce,
    /// It fails that write and every later call.
    StaysDown,
}

const BUCKET_NOTICES: &[u8] = b"p/paykit/nt/settlement/";

/// A store that is down from the first write of a bucket's notice on.
struct DownFromNotice {
    inner: Arc<dyn StateStore>,
    down: AtomicBool,
}

impl DownFromNotice {
    fn up(&self) -> Result<&dyn StateStore, StoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(StoreError::Unavailable);
        }
        Ok(self.inner.as_ref())
    }

    fn takes(&self, batch: &WriteBatch) -> Result<&dyn StateStore, StoreError> {
        if batch
            .writes()
            .iter()
            .any(|write| matches!(write, Write::Put { key, .. } if key.starts_with(BUCKET_NOTICES)))
        {
            self.down.store(true, Ordering::SeqCst);
        }
        self.up()
    }
}

impl StateStore for DownFromNotice {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.up()?.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        self.up()?.scan(ns, prefix, after, limit)
    }

    fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.takes(&batch)?.commit(batch)
    }

    fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.up()?.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: StoreOwner,
        batch: WriteBatch,
    ) -> Result<CommitOutcome, StoreError> {
        self.takes(&batch)?.commit_if(ns, owner, batch)
    }
}

async fn quota_case(notice: NoticeStore) -> TestResult {
    let Some(world) = World::start(Backend::Service)? else {
        return Ok(());
    };
    let result = Box::pin(confirm_after_quota(&world, notice)).await;
    world.close().await?;
    result
}

async fn confirm_after_quota(world: &World, notice: NoticeStore) -> TestResult {
    let fail_notice = notice != NoticeStore::Works;
    // Two paid requests and a cancelled invoice occupy the merchant's three record slots.
    let origin = "https://shop.payment.test";
    let identity = world.identity("shop")?;
    let limits = serde_json::from_value(serde_json::json!({"max_record_keys": 3}))?;
    world
        .add_dispatch_with(origin, &[&identity], limits)
        .await?;
    let signer = Box::pin(signer_on(world, &identity, origin)).await?;
    let mut wallets = Box::pin(enrolled_merchant_wallets(world, Some(signer))).await?;
    let merchant = wallets.seller_wallet.identity();
    Box::pin(finish_seller_lookups(&mut wallets)).await?;

    let [(settlement, tag)] = transactions_in_one_bucket(wallets.seller_wallet.app().naming_key())?;
    wallets.rail.next(Behaviour::InSettlement(settlement));
    let (mut buyer, winner, winning_key) = Box::pin(paid_request(
        &mut wallets.seller_wallet,
        wallets.buyer,
        "btc-bitcoin-p2wpkh",
        "bcrt1qqyqszqgpqyqszqgpqyqszqgpqyqszqgpvxat9t",
    ))
    .await?;
    wallets.rail.next(Behaviour::InSettlement(settlement));
    let (mut other, loser, losing_key) = Box::pin(paid_request(
        &mut wallets.labelled,
        wallets.other,
        "btc-bitcoin-p2wpkh",
        "bcrt1qqgpqyqszqgpqyqszqgpqyqszqgpqyqszazmwwa",
    ))
    .await?;
    assert_ne!(winning_key, losing_key);
    let executions = wallets.rail.all_executions();
    assert_eq!(executions.len(), 2);
    assert!(executions.values().all(|count| *count == 1));
    assert_eq!(wallets.rail.all_pay_calls(), executions);

    // An unrelated recovery-upload record occupies the merchant's third record slot; unlike
    // `payee_activity`, `recovery_uploads` is deletable (Paykit spec 6).
    let (mut filler, _signer) = join(
        world,
        *wallets.signer,
        "shop",
        "recovery-filler",
        AppScopes::new().recovery().build()?,
        Arc::new(MemoryStore::new()),
        &wallets.rail,
    )
    .await?;
    let collection = Collection::RecoveryUploads;
    let unused_target = RecordTarget::new(
        DispatchCollection::new(collection.name(), collection.fixed_policy()),
        b"quota-filler",
    );
    filler
        .app_mut()
        .put_record(&unused_target, b"{}", vec![])
        .await?;
    let number = settlement_bucket(&tag);
    let key = SettlementBucket::record_key(
        number,
        &wallets.seller_wallet.identity(),
        wallets.seller_wallet.app().naming_key(),
    )?;
    let caller = pubky_dispatch_core::enc::zbase32_encode(&wallets.labelled.app_id());
    let ops_path = format!("/v1/{}/ops", identity.key().id());
    let quota_answers = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&quota_answers);
    // The trace abbreviates the budget name. Read it from this wallet's actual answer.
    world.distort(move |request, answer| {
        if request.origin == origin
            && request.method == "POST"
            && request.path_and_query == ops_path
            && request.header(pubky_dispatch_core::http::header::APP) == Some(caller.as_str())
            && answer.status == 429
        {
            observed.lock().unwrap().push(answer.body.clone());
        }
    });
    if fail_notice {
        let app_id = wallets.labelled.app_id();
        drop(wallets.labelled);
        let inner = wallets.labelled_store.clone();
        let once = Arc::new(FaultStore::new(inner.clone(), Fault::None));
        let store: Arc<dyn StateStore> = if notice == NoticeStore::FailsOnce {
            once.clone()
        } else {
            let down = AtomicBool::new(false);
            Arc::new(DownFromNotice { inner, down })
        };
        wallets.labelled = Box::pin(Paykit::load(
            world.app_env(store),
            Default::default(),
            app_id,
            wallets.rail.clone(),
            Arc::new(TestTimer),
        ))
        .await?;
        wallets.labelled.receive(None).await?;
        once.fail_put_once(BUCKET_NOTICES);
    }
    let start = world.trace().lines.len();
    let checks_before_quota = wallets.rail.proof_checks().len();
    let refused = wallets
        .labelled
        .confirm_payment(&losing_key)
        .await
        .unwrap_err();
    let trace = world.trace();
    let mut refusals = trace.lines[start..].iter().filter(|line| {
        line.call == Some("ops")
            && line.label == "{shop/labelled-wallet} POST /v1/{shop}/ops"
            && line.facts.get("status").map(String::as_str) == Some("429")
    });
    let refusal = refusals
        .next()
        .ok_or_else(|| format!("missing merchant's service quota refusal: {refused:?}"))?;
    assert!(refusals.next().is_none());
    assert!(refusal.facts.contains_key("answer signed with"));
    assert_eq!(
        refusal.facts.get("body.code").map(String::as_str),
        Some("text quota_exceeded")
    );
    let answers = std::mem::take(&mut *quota_answers.lock().unwrap());
    let [answer] = answers.as_slice() else {
        return Err("expected one quota answer from the merchant service".into());
    };
    let body: serde_json::Value = serde_json::from_slice(answer)?;
    assert_eq!(body["code"], "quota_exceeded");
    assert_eq!(body["current"]["limit"], "record_keys");
    assert_eq!(
        refused.code(),
        Some(pubky_dispatch_core::http::ErrorCode::QuotaExceeded)
    );
    assert_eq!(refused.kept_batch(), None);
    if fail_notice {
        assert!(
            matches!(&refused, paykit_sdk::PaykitError::SettlementNoticeUnavailable {
            bucket, submission, storage,
        } if *bucket == number && submission.kept_batch().is_none()
            && matches!(storage.as_ref(), paykit_sdk::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Store(pubky_dispatch_client::StoreError::Unavailable))))
        );
        let app_id = wallets.labelled.app_id();
        drop(wallets.labelled);
        wallets.labelled = Box::pin(Paykit::load(
            world.app_env(wallets.labelled_store.clone()),
            Default::default(),
            app_id,
            wallets.rail.clone(),
            Arc::new(TestTimer),
        ))
        .await?;
    }
    if notice == NoticeStore::StaysDown {
        // What the refused batch left goes at the next receive.
        wallets.labelled.receive(None).await?;
    }
    // Nothing of the refused credit is left.
    let labelled = wallets.labelled.app();
    assert!(labelled.protocol_scan("paykit", b"ri/").await?.is_empty());
    let messages = labelled.queued_messages("paykit").await?;
    assert!(messages
        .iter()
        .all(|item| item.kind != paykit_lib::Kind::PaymentReceipt.as_str()));

    let warnings = wallets.labelled.notices().await?;
    let warning_id = if fail_notice {
        assert!(warnings.is_empty());
        None
    } else {
        let [warning] = warnings.as_slice() else {
            return Err(format!(
                "expected one settlement bucket warning, found {}",
                warnings.len()
            )
            .into());
        };
        assert_eq!(warning.kind, paykit_sdk::NoticeKind::SettlementBucketFull);
        assert_eq!(
            warning.settlement,
            Some(paykit_sdk::SettlementSubject::Bucket(number))
        );
        assert_eq!(warning.counterparty, Some(other.identity()));
        wallets.labelled.acknowledge_notice(&warning.id).await?;
        Some(warning.id.clone())
    };
    let method_checks = wallets.rail.proof_checks();
    let [accepted_check] = &method_checks[checks_before_quota..] else {
        return Err("expected one verified proof before the quota refusal".into());
    };

    assert!(wallets.labelled.app().shared_record(&key).await?.is_none());

    // Removing the unrelated recovery-upload record leaves room for the settlement mark.
    filler
        .app_mut()
        .delete_record(&unused_target, vec![])
        .await?;
    if fail_notice {
        // The next call decides the credit again, with its mark and receipt.
        wallets.labelled.receive(None).await?;
        let credited = wallets.labelled.confirm_payment(&losing_key).await?;
        let credited = credited.ok_or("missing the receipt")?;
        assert!(wallets.labelled.app().shared_record(&key).await?.is_some());
        let signed = receipt_hash(&wallets.labelled, &losing_key, ActivitySide::Payee).await?;
        wallets.labelled.flush().await?;
        other.receive(None).await?;
        let receipts = other.receipts(ReceiptsOf::Request(loser)).await?;
        let [received] = receipts.as_slice() else {
            return Err("expected one merchant receipt".into());
        };
        assert_eq!(received.msg_id, credited);
        assert_eq!(
            receipt_hash(&other, &received.record, ActivitySide::Payer).await?,
            signed
        );
        assert_eq!(wallets.rail.all_pay_calls(), executions);
        assert_eq!(wallets.rail.all_executions(), executions);
        return Ok(());
    }
    let receipt = wallets
        .seller_wallet
        .confirm_payment(&winning_key)
        .await?
        .ok_or("missing winning receipt")?;
    wallets.labelled.receive(None).await?;
    Box::pin(confirm_after_other_credit(
        &mut wallets.labelled,
        &losing_key,
        &wallets.rail,
    ))
    .await?;
    assert_eq!(wallets.rail.proof_checks().last(), Some(accepted_check));
    assert!(wallets
        .labelled
        .notices()
        .await?
        .iter()
        .all(|notice| Some(&notice.id) != warning_id.as_ref()));

    assert!(wallets
        .labelled
        .app()
        .queued_messages("paykit")
        .await?
        .iter()
        .all(|m| m.kind != paykit_lib::Kind::PaymentReceipt.as_str()));

    let current = wallets
        .seller_wallet
        .app()
        .shared_record(&key)
        .await?
        .ok_or("missing settlement")?;
    let naming = wallets.seller_wallet.app().naming_key();
    let bucket = SettlementBucket::bind(
        current.content.value().ok_or("unreadable settlement")?,
        number,
        &wallets.seller_wallet.identity(),
        naming,
        &key,
    )?;
    let occurrence = occurrence_tag(
        naming,
        &natural_key::request_record(&merchant, &winner.request_hash),
    );
    let [mark] = bucket.marks() else {
        return Err("expected one settlement mark".into());
    };
    assert_eq!(mark.settlement, mark_settlement_tag(&tag));
    assert!(mark.names(OccurrenceKind::OneTimeRequest, &occurrence));
    let stored = receipt_hash(&wallets.seller_wallet, &winning_key, ActivitySide::Payee).await?;
    buyer.receive(None).await?;
    other.receive(None).await?;
    let received = buyer.receipts(ReceiptsOf::Request(winner)).await?;
    let [received] = received.as_slice() else {
        return Err("the winning buyer should hold one receipt".into());
    };
    assert_eq!(received.msg_id, receipt);
    assert_eq!(received.request_hash, Some(winner.request_hash));
    assert!(executions.contains_key(&received.attempt_id));
    assert_eq!(
        receipt_hash(&buyer, &received.record, ActivitySide::Payer).await?,
        stored
    );
    assert!(other.receipts(ReceiptsOf::Request(loser)).await?.is_empty());
    assert_eq!(wallets.rail.all_pay_calls(), executions);
    assert_eq!(wallets.rail.all_executions(), executions);
    Ok(())
}

async fn receipt_hash(wallet: &Paykit, key: &[u8; 32], side: ActivitySide) -> TestResult<[u8; 32]> {
    let record = wallet
        .app()
        .shared_record(key)
        .await?
        .ok_or("missing receipt record")?;
    let activity = ActivityRecord::read(
        record.content.value().ok_or("unreadable receipt record")?,
        &wallet.identity(),
        side,
    )?;
    Ok(activity.receipt.ok_or("missing signed receipt")?.hash())
}
