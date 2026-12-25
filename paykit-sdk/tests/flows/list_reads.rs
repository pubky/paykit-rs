//! How often a list read binds a record: once per record it lists. Each bind checks every
//! stored message the record holds (Paykit wire 5.3), so a list that bound a record again
//! for its periods, its kept stops or its pause would cost a multiple of that. And how often
//! it reads the store: the stops it keeps once per list, whatever the number of records, and
//! at a resume the notices once for the payments that are over.

use std::sync::{Arc, Mutex};

use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitConfig, ReceiptsOf, RequestStatus,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_client::store::{
    AcquireOutcome, CommitOutcome, KeyValue, MemoryStore, StateStore, StoreOwner, Write, WriteBatch,
};

use crate::common::{draft, request_from, store, World};

/// A store that notes the key or the prefix of every read.
#[derive(Default)]
pub(crate) struct ReadStore {
    inner: MemoryStore,
    reads: Mutex<Vec<String>>,
    /// A value of Paykit's to keep, by its key, with the next write that finishes a payment.
    with_finished: Mutex<Option<(String, Vec<u8>)>>,
}

impl ReadStore {
    /// The reads since the last call.
    pub(crate) fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.reads.lock().unwrap())
    }

    /// Keep `value` at `key` of Paykit's state with the next write that finishes a payment.
    pub(crate) fn keep_with_finished(&self, key: String, value: Vec<u8>) {
        *self.with_finished.lock().unwrap() = Some((key, value));
    }

    /// Whether the value given last is kept.
    pub(crate) fn kept_with_finished(&self) -> bool {
        self.with_finished.lock().unwrap().is_none()
    }

    /// `batch`, with the value to keep if it finishes a payment.
    fn with_kept(&self, mut batch: WriteBatch) -> WriteBatch {
        let finished = br#""stage":"finished""#;
        let ns = batch.writes().iter().find_map(|write| match write {
            Write::Put { ns, key, value }
                if key.starts_with(b"p/paykit/j/")
                    && value.windows(finished.len()).any(|part| part == finished) =>
            {
                Some(ns.clone())
            }
            _ => None,
        });
        if let Some(ns) = ns {
            if let Some((key, value)) = self.with_finished.lock().unwrap().take() {
                batch.put(&ns, format!("p/paykit/{key}"), value).unwrap();
            }
        }
        batch
    }

    fn note(&self, key: &[u8]) {
        let key = String::from_utf8_lossy(key).into_owned();
        self.reads.lock().unwrap().push(key);
    }
}

impl StateStore for ReadStore {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.note(key);
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        self.note(prefix);
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.inner.commit(self.with_kept(batch))
    }

    fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: StoreOwner,
        batch: WriteBatch,
    ) -> Result<CommitOutcome, StoreError> {
        self.inner.commit_if(ns, owner, self.with_kept(batch))
    }
}

/// How many of `reads` are of Paykit's keys of `family`.
pub(crate) fn of_family(reads: &[String], family: &str) -> usize {
    let family = format!("p/paykit/{family}/");
    reads.iter().filter(|key| key.starts_with(&family)).count()
}

#[tokio::test]
async fn test_list_reads_look_the_kept_stops_up_once_per_list() {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let mut wallet = w.wallet_on("wallet", reads.clone()).await;
    let mut shop = w.shop().await;
    let mut looked = Vec::new();
    for more in [10, 70] {
        for _ in 0..more {
            request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        }
        wallet.receive(None).await.unwrap();
        reads.take();
        let shown = wallet.requests().await.unwrap().len();
        let read = reads.take();
        looked.push((shown, ["kc", "uc"].map(|family| of_family(&read, family))));
    }
    assert_eq!(looked, [(10, [1, 1]), (80, [1, 1])]);
}

#[tokio::test]
async fn test_list_reads_resume_looks_the_notices_up_once_for_finished_payments() {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let mut wallet = w.wallet_on("wallet", reads.clone()).await;
    let mut shop = w.shop().await;
    let mut looked = Vec::new();
    for more in [10, 70] {
        for _ in 0..more {
            let request = draft("1", w.clock.now_ms());
            let request = request_from(&mut shop, w.alice_id(), request).await;
            wallet.receive(None).await.unwrap();
            let paid = wallet.pay_request(&request, PayOptions::default()).await;
            let paid = paid.outcome.unwrap();
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
        }
        wallet.resume_payments().await.unwrap();
        reads.take();
        wallet.resume_payments().await.unwrap();
        let read = reads.take();
        let finished = wallet.payments().await.unwrap().len();
        looked.push((finished, of_family(&read, "nt")));
    }
    assert_eq!(looked, [(10, 1), (80, 1)]);
}

/// Alice's wallet on `store` with five requests from bob's shop, three paid and receipted
/// and two open. Its records hold two certificates: the shop's, on its requests and
/// receipts, and the wallet's own, on its acceptances and proofs.
async fn five_requests(w: &World, store: Arc<dyn StateStore>) -> (Paykit, Paykit) {
    let mut wallet = w.wallet_on("wallet", store).await;
    let mut shop = w.shop().await;
    let mut requests = Vec::new();
    for value in ["1", "2", "3", "4", "5"] {
        requests.push(request_from(&mut shop, w.alice_id(), draft(value, w.clock.now_ms())).await);
    }
    wallet.receive(None).await.unwrap();
    // Three are paid and receipted; two stay open.
    for request in &requests[..3] {
        let paid = wallet
            .pay_request(request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        assert!(matches!(paid, PayOutcome::Paid { .. }), "{paid:?}");
    }
    shop.receive(None).await.unwrap();
    for sale in shop.payee_activity().await.unwrap() {
        if sale.attempt_id.is_some() {
            assert!(shop.confirm_payment(&sale.record).await.unwrap().is_some());
        }
    }
    wallet.receive(None).await.unwrap();
    (wallet, shop)
}

#[tokio::test]
async fn test_list_reads_bind_each_record_once() {
    let w = World::new();
    let (wallet, shop) = Box::pin(five_requests(&w, store())).await;

    let before = wallet.activity_binds();
    let shown = wallet.requests().await.unwrap();
    assert_eq!(
        wallet.activity_binds() - before,
        5,
        "one bind per payer record"
    );
    let paid = shown
        .iter()
        .filter(|view| view.status == RequestStatus::Paid)
        .count();
    assert_eq!((shown.len(), paid), (5, 3), "{shown:?}");

    let before = wallet.activity_binds();
    assert_eq!(wallet.receipts(ReceiptsOf::All).await.unwrap().len(), 3);
    assert_eq!(wallet.activity_binds() - before, 5);

    let before = shop.activity_binds();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 5);
    assert_eq!(
        shop.activity_binds() - before,
        5,
        "one bind per payee record"
    );
}

/// Alice's wallet loaded again from `store`, as at an app's next start.
async fn reloaded(w: &World, store: Arc<dyn StateStore>, app_id: [u8; 16]) -> Paykit {
    w.load_on_clock(&w.alice, store, app_id, Arc::clone(&w.clock))
        .await
}

#[tokio::test]
async fn test_list_reads_verify_each_certificate_once_per_handle() {
    // A fresh handle verifies each of the two certificates its records hold once, at its
    // first read, and none on a repeat read; the handle before it verified them in its own.
    let w = World::new();
    let shared = store();
    let (wallet, _shop) = Box::pin(five_requests(&w, Arc::clone(&shared))).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let wallet = Box::pin(reloaded(&w, Arc::clone(&shared), app_id)).await;
    assert_eq!(wallet.certificate_verifications(), 0);
    assert_eq!(wallet.requests().await.unwrap().len(), 5);
    assert_eq!(wallet.certificate_verifications(), 2);
    assert_eq!(wallet.requests().await.unwrap().len(), 5);
    assert_eq!(wallet.receipts(ReceiptsOf::All).await.unwrap().len(), 3);
    assert_eq!(wallet.payments().await.unwrap().len(), 3);
    assert_eq!(
        wallet.certificate_verifications(),
        2,
        "none on a repeat read"
    );

    // Loaded again, the next handle verifies them again.
    drop(wallet);
    let wallet = Box::pin(reloaded(&w, shared, app_id)).await;
    assert_eq!(wallet.requests().await.unwrap().len(), 5);
    assert_eq!(wallet.certificate_verifications(), 2);
}

#[tokio::test]
async fn test_list_reads_restore_verifies_every_certificate_again() {
    let w = World::new();
    let (mut wallet, _shop) = Box::pin(five_requests(&w, store())).await;
    wallet.requests().await.unwrap();
    let backup = wallet.backup().await.unwrap();
    drop(wallet);
    let mut wallet = Box::pin(Paykit::restore(
        w.env(&w.alice, store()),
        PaykitConfig::default(),
        &backup,
        Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>,
        w.timer(),
    ))
    .await
    .unwrap();
    assert_eq!(wallet.certificate_verifications(), 0);
    Box::pin(crate::common::finish_listing(&mut wallet)).await;
    assert_eq!(wallet.requests().await.unwrap().len(), 5);
    assert_eq!(wallet.certificate_verifications(), 2);
}

#[tokio::test]
async fn test_list_reads_renewed_certificate_clears_the_verified_ones() {
    // The wallet takes a renewal of its own certificate: what it verified under the one
    // before is verified again.
    let w = World::new();
    let (mut wallet, _shop) = Box::pin(five_requests(&w, store())).await;
    wallet.requests().await.unwrap();
    let before = wallet.certificate_verifications();
    let old = wallet.app().cert().clone();
    let me = wallet.app_id();
    let renewed =
        crate::certificate::renew(&w, me, &AppScopes::new().pay().build().unwrap(), 1_000);
    let _ = wallet.receive(None).await;
    crate::certificate::list(&w, me, &old, &renewed);
    wallet.receive(None).await.unwrap();
    wallet.receive(None).await.unwrap();
    assert_eq!(wallet.app().cert().hash(), renewed.hash());
    assert_eq!(wallet.requests().await.unwrap().len(), 5);
    assert_eq!(wallet.certificate_verifications() - before, 2);
}
