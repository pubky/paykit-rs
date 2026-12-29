//! What recording a late answer reads of the host's store: no more after many payments than
//! after a few, since every other call of the wallet waits for it.

use super::*;
use crate::{StorageError, StoreEntry, StoreWrite, WalletStore};
use std::sync::mpsc;

/// Where Paykit keeps the entry of each payment in the host's store.
const PAYMENTS: &[u8] = b"p/paykit/j/";

/// What a store was asked for. It leaves out how many values a scan gave besides the entries of
/// payments: a resume scans one small row and one outcome of every payment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Reads {
    /// The calls that read, each of one key or of one page of a scan.
    calls: usize,
    /// The entries of payments those calls gave.
    payments: usize,
}

/// The store of a device, counting what is read of it.
struct Counted {
    inner: DeviceStore,
    reads: Mutex<Reads>,
}

impl Counted {
    /// Count a call that gave the value of each of `keys`.
    fn count<'a>(&self, keys: impl Iterator<Item = &'a Vec<u8>>) {
        let mut reads = self.reads.lock().unwrap();
        reads.calls += 1;
        reads.payments += keys.filter(|key| key.starts_with(PAYMENTS)).count();
    }

    /// The reads since the last call.
    fn take(&self) -> Reads {
        std::mem::take(&mut self.reads.lock().unwrap())
    }
}

impl WalletStore for Counted {
    fn get(&self, namespace: String, key: Vec<u8>) -> Result<Option<Vec<u8>>, StorageError> {
        let found = self.inner.get(namespace, key.clone())?;
        self.count(found.iter().map(|_| &key));
        Ok(found)
    }

    fn scan(
        &self,
        namespace: String,
        prefix: Vec<u8>,
        after: Option<Vec<u8>>,
        limit: u32,
    ) -> Result<Vec<StoreEntry>, StorageError> {
        let found = self.inner.scan(namespace, prefix, after, limit)?;
        self.count(found.iter().map(|entry| &entry.key));
        Ok(found)
    }

    fn acquire(&self, namespace: String, owner: Vec<u8>) -> Result<bool, StorageError> {
        self.inner.acquire(namespace, owner)
    }

    fn release(&self, namespace: String, owner: Vec<u8>) -> Result<(), StorageError> {
        self.inner.release(namespace, owner)
    }

    fn commit_if(
        &self,
        namespace: String,
        owner: Vec<u8>,
        writes: Vec<StoreWrite>,
    ) -> Result<bool, StorageError> {
        self.inner.commit_if(namespace, owner, writes)
    }
}

/// What the wallet reads to record one late answer after `past` payments.
async fn reads_after(world: &World, past: usize) -> TestResult<Reads> {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (_host, wallet, id, _signer) =
        Box::pin(enrolled_payer(world, root.path(), account)).await?;
    receive(&wallet, 0).await?;
    let mut shop = Box::pin(shop(world, &wallet)).await?;
    let buyer = world.identity("buyer")?.public();
    for _ in 0..past {
        let sent = Box::pin(shop.send_request(buyer, draft()?)).await?;
        let request = sent.request.ok_or("missing request")?;
        receive(&wallet, 0).await?;
        let paying = wallet.pay_request(request.into(), PaymentOptions::default());
        let PaymentDecision::Outcome { outcome } = Box::pin(paying).await?.decision else {
            return Err("a payment was refused".into());
        };
        assert!(matches!(outcome, PaymentOutcome::Paid { .. }));
        wallet.acknowledge_payment_outcome(outcome).await?;
    }
    // A resume reads each payment that ended since the resume before it.
    Box::pin(wallet.resume_payments()).await?;
    wallet.flush().await?;
    wallet.shutdown().await?;

    // The same device, whose next `pay` answers late.
    let account = Arc::new(Account::open_held(root.path(), world.clock().clone()));
    let opened = host(world, root.path(), account.clone());
    let mut opened = Arc::into_inner(opened).ok_or("unique host handle")?;
    let store = Arc::new(Counted {
        inner: DeviceStore::open(root.path()),
        reads: Mutex::default(),
    });
    opened.store = store.clone();
    let wallet = Arc::new(opened).load(id.clone()).await?;
    let app: AppId = crate::fixed(id, "app id")?;
    let sent = Box::pin(shop.send_request(buyer, draft()?)).await?;
    let request = sent.request.ok_or("missing request")?;
    receive(&wallet, 0).await?;
    let attempt = Box::pin(pay_held(&wallet, &request)).await?;
    wallet.flush().await?;
    // The answer comes while the wallet is lent, so its worker doesn't record it first.
    let reads = wallet
        .lend(async |sdk| -> TestResult<Reads> {
            answer(&account, &attempt).await?;
            assert!(keeps_paid(&account, &attempt));
            store.take();
            assert!(settle(sdk, &account.flights, &app).await);
            Ok(store.take())
        })
        .await??;
    assert!(account.flights.late(&attempt).is_none());
    assert_eq!(wallet.payments().await?.len(), past + 1);
    wallet.shutdown().await?;
    Ok(reads)
}

/// [`reads_after`] in a world of its own.
fn reads(past: usize) -> Reads {
    let (tell, told) = mpsc::channel();
    run(Backend::Scripted, async move |world: &World| {
        tell.send(reads_after(world, past).await?)?;
        Ok(())
    });
    told.recv().unwrap()
}

#[test]
fn test_late_answer_recorded_with_as_many_reads_after_more_payments() {
    let few = reads(2);
    assert!(few.payments > 0, "{few:?}");
    assert_eq!(few, reads(12));
}
