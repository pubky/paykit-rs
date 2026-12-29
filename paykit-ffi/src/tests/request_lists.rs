//! Both request lists from one read, and one payment by its attempt.

use super::{
    periods::{receive, Wallets},
    storage::DeviceStore,
    wallet::{load_app, run},
};
use crate::{
    fixed, NativeWallet, OneTimeRequestStatus, PaymentDecision, PaymentEntry, PaymentOptions,
    PaymentOutcome, WalletError,
};
use pubky_dispatch_client::{
    store::{AcquireOutcome, CommitOutcome, KeyValue},
    store::{StateStore, StoreHandle, StoreOwner, WriteBatch},
    StoreError,
};
use pubky_dispatch_harness::{Backend, World};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Every member of a record, as the bindings hand it to the host.
fn handed_over<T: uniffi::Lower<crate::UniFfiTag>>(value: T) -> Vec<u8> {
    let mut bytes = Vec::new();
    T::write(value, &mut bytes);
    bytes
}

/// What both lists hold, once `request_lists` has been found to answer as the two single
/// calls do, member for member.
pub(super) struct Listed {
    pub(super) one_time: usize,
    pub(super) recurring: usize,
    pub(super) left_out: u64,
    pub(super) complete: bool,
}

pub(super) async fn same_lists(wallet: &NativeWallet) -> TestResult<Listed> {
    let both = wallet.request_lists().await?;
    let one_time = wallet.requests().await?;
    let recurring = wallet.recurring_requests().await?;
    let listed = Listed {
        one_time: both.one_time.entries.len(),
        recurring: both.recurring.entries.len(),
        left_out: both.one_time.left_out,
        complete: both.one_time.complete,
    };
    assert_eq!(handed_over(both.one_time), handed_over(one_time));
    assert_eq!(handed_over(both.recurring), handed_over(recurring));
    Ok(listed)
}

/// The host's store, counting what is read from it.
struct CountingStore {
    store: Arc<dyn StateStore>,
    gets: AtomicUsize,
    scans: AtomicUsize,
    entries: AtomicUsize,
}

impl CountingStore {
    /// What was read since the last call: gets, scans and the entries they returned.
    fn take(&self) -> [usize; 3] {
        [&self.gets, &self.scans, &self.entries].map(|count| count.swap(0, Ordering::SeqCst))
    }
}

impl StateStore for CountingStore {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.store.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        let found = self.store.scan(ns, prefix, after, limit)?;
        self.scans.fetch_add(1, Ordering::SeqCst);
        self.entries.fetch_add(found.len(), Ordering::SeqCst);
        Ok(found)
    }

    fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.store.commit(batch)
    }

    fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.store.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: StoreOwner,
        batch: WriteBatch,
    ) -> Result<CommitOutcome, StoreError> {
        self.store.commit_if(ns, owner, batch)
    }
}

/// Opens the payer's wallet again over a [`CountingStore`].
async fn counting(w: &mut Wallets) -> TestResult<Arc<CountingStore>> {
    let id = fixed(w.app_id.clone(), "app id")?;
    w.payer.shutdown().await?;
    let slot = Mutex::new(None);
    let host = w.host.clone();
    w.payer = host
        .open_wallet(id, async |mut env| {
            let store = Arc::new(CountingStore {
                store: env.store.store().clone(),
                gets: AtomicUsize::new(0),
                scans: AtomicUsize::new(0),
                entries: AtomicUsize::new(0),
            });
            env.store = StoreHandle::new(store.clone());
            let app = load_app(&host, env, id).await?;
            // Not before the app is loaded: a failed opening waits until nothing holds the store.
            *slot.lock().unwrap() = Some(store);
            Ok(app)
        })
        .await?;
    let store = slot.lock().unwrap().take().ok_or("no store was opened")?;
    Ok(store)
}

fn assert_same_entry(mut one: PaymentEntry, listed: PaymentEntry) {
    // The handle is an object, so each answer holds its own, made of these two members.
    one.attempt = listed.attempt.clone();
    assert_eq!(handed_over(one), handed_over(listed));
}

async fn lists(world: &World) -> TestResult {
    let mut w = Box::pin(Wallets::open_managing_contacts(world)).await?;
    let paid = w.send_request("btc", false).await?;
    let rejected = w.send_request("btc", false).await?;
    w.send_request("btc", false).await?;
    let subscription = w.send_request("btc", true).await?;
    w.send_request("btc", true).await?;
    w.payer.accept_subscription(subscription, None).await?;
    w.payer.reject_request(rejected, None).await?;
    let result = w.payer.pay_request(paid, PaymentOptions::default()).await?;
    let PaymentDecision::Outcome {
        outcome: PaymentOutcome::Paid { attempt_id, .. },
    } = result.decision
    else {
        return Err("expected a payment".into());
    };
    receive(&w.payer).await?;

    let listed = same_lists(&w.payer).await?;
    assert_eq!((listed.one_time, listed.recurring), (3, 2));
    assert!(listed.complete);

    w.payer.block(w.seller.identity().await?).await?;
    let listed = same_lists(&w.payer).await?;
    assert_eq!((listed.one_time, listed.recurring), (3, 2));
    let both = w.payer.request_lists().await?;
    let entries = &both.one_time.entries;
    assert!(entries
        .iter()
        .any(|r| matches!(r.status, OneTimeRequestStatus::Blocked)));

    // The payment alone is the entry the list gives.
    let mut payments = w.payer.payments().await?;
    assert_eq!(payments.len(), 1);
    let entry = payments.pop().ok_or("no payment")?;
    assert_eq!(entry.attempt_id, attempt_id);
    let one = w.payer.payment(attempt_id.clone()).await?;
    assert_same_entry(one.ok_or("no payment")?, entry);
    let unknown = paykit_lib::AttemptId::from_bytes([7; 16]).to_text();
    assert!(w.payer.payment(unknown).await?.is_none());
    assert!(matches!(
        w.payer.payment("not an attempt".into()).await,
        Err(WalletError::InvalidInput { .. })
    ));

    // No other payment is read: it answers while the list of them can't be read.
    let root = w.root();
    DeviceStore::hold_payment_scans(&root, true);
    assert!(w.payer.payments().await.is_err());
    assert!(w.payer.payment(attempt_id).await?.is_some());
    DeviceStore::hold_payment_scans(&root, false);

    // The one call reads what one of the two reads.
    let store = counting(&mut w).await?;
    same_lists(&w.payer).await?;
    store.take();
    w.payer.requests().await?;
    let one_time = store.take();
    w.payer.recurring_requests().await?;
    let recurring = store.take();
    w.payer.request_lists().await?;
    let both = store.take();
    assert!(both[0] > 0 && both[2] > 0);
    assert_eq!(both, one_time);
    assert_eq!(both, recurring);
    // The reopened wallet's shutdown answers once nothing holds the host's store.
    drop(store);
    w.close().await
}

#[test]
fn test_request_lists_answer_as_both_lists_from_one_read() {
    run(Backend::Scripted, lists);
    run(Backend::Service, lists);
}
