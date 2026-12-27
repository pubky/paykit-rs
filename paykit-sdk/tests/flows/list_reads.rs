//! How often a list read binds a record: once per record it lists. Each bind checks every
//! stored message the record holds (Paykit wire 5.3), so a list that bound a record again
//! for its periods, its kept stops or its pause would cost a multiple of that. How often a
//! handle checks a message or a certificate: once. And how often it reads the store: the stops
//! and the pauses it keeps once per list, whatever the number of records, and at a resume the
//! notices once for the payments that are over.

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
async fn test_list_reads_look_the_kept_stops_and_pauses_up_once_per_list() {
    let w = World::new();
    let reads = Arc::new(ReadStore::default());
    let mut wallet = w.wallet_on("wallet", reads.clone()).await;
    let till = Arc::new(ReadStore::default());
    let mut shop = crate::divergent::shop_on(&w, till.clone()).await;
    let (mut looked, mut by_payee) = (Vec::new(), Vec::new());
    for more in [10, 70] {
        for _ in 0..more {
            request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        }
        wallet.receive(None).await.unwrap();
        reads.take();
        let shown = wallet.requests().await.unwrap().len();
        let read = reads.take();
        let families = ["kc", "uc", "dv", "dw"];
        looked.push((shown, families.map(|family| of_family(&read, family))));
        till.take();
        let shown = shop.payee_activity().await.unwrap().len();
        let read = till.take();
        by_payee.push((shown, ["dv", "dw"].map(|family| of_family(&read, family))));
    }
    assert_eq!(looked, [(10, [1; 4]), (80, [1; 4])]);
    assert_eq!(by_payee, [(10, [1; 2]), (80, [1; 2])]);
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
    Box::pin(requests(w, store, 5, 3)).await
}

/// As [`five_requests`], with `sent` requests of which `paid` are paid and receipted. Its
/// records hold one message for an open request and four for a paid one.
async fn requests(
    w: &World,
    store: Arc<dyn StateStore>,
    sent: usize,
    paid: usize,
) -> (Paykit, Paykit) {
    let mut wallet = w.wallet_on("wallet", store).await;
    let mut shop = w.shop().await;
    let mut requests = Vec::new();
    for value in 1..=sent {
        let request = draft(&value.to_string(), w.clock.now_ms());
        requests.push(request_from(&mut shop, w.alice_id(), request).await);
    }
    wallet.receive(None).await.unwrap();
    for request in &requests[..paid] {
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
async fn test_list_reads_check_each_message_once_per_handle() {
    // Each list, read first by a handle of its own, checks each message its records hold once
    // and none on a repeat read. They hold more messages than one record can, so a list that
    // doesn't make room for its own would check them again.
    let w = World::new();
    let shared = store();
    let (wallet, shop) = Box::pin(requests(&w, Arc::clone(&shared), 6, 5)).await;
    let app_id = wallet.app_id();
    drop(wallet);
    let (paid, open) = (5 * 4, 1);
    for (list, messages) in [
        ("requests", paid + open),
        ("receipts", paid + open),
        ("payments", paid),
    ] {
        let wallet = Box::pin(reloaded(&w, Arc::clone(&shared), app_id)).await;
        let before = wallet.message_checks();
        for read in ["first", "second"] {
            let shown = match list {
                "requests" => wallet.requests().await.unwrap().len(),
                "receipts" => wallet.receipts(ReceiptsOf::All).await.unwrap().len(),
                _ => wallet.payments().await.unwrap().len(),
            };
            assert_eq!(shown, if list == "requests" { 6 } else { 5 });
            assert_eq!(wallet.message_checks() - before, messages, "{read} {list}");
        }
        // The other lists read the same messages.
        wallet.requests().await.unwrap();
        wallet.payments().await.unwrap();
        wallet.receipts(ReceiptsOf::All).await.unwrap();
        assert_eq!(
            wallet.message_checks() - before,
            paid + open,
            "after {list}"
        );
    }
    shop.payee_activity().await.unwrap();
    let before = shop.message_checks();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 6);
    assert_eq!(shop.message_checks(), before);
}

#[tokio::test]
async fn test_list_reads_refuse_a_changed_message_that_passed_before() {
    // The wallet showed a request, and then the store holds its record with one character of the
    // signed message changed: the same handle leaves the request out.
    let w = World::new();
    let device = store();
    let (wallet, _shop) = Box::pin(requests(&w, Arc::clone(&device), 1, 0)).await;
    let shown = wallet.requests().await.unwrap();
    assert_eq!((shown.len(), shown.left_out), (1, 0));
    let checks = wallet.message_checks();
    let record = shown[0].record;
    crate::divergent::edit_held(&device, &wallet.app_id(), &record, |held| {
        let value = held["content"]["Value"].as_str().unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(value.strip_prefix(':').unwrap()).unwrap();
        let json = value["request"]["plaintext"]["json"].as_str().unwrap();
        let json = pubky_dispatch_core::enc::unb64(json).unwrap();
        let json = String::from_utf8(json).unwrap();
        let changed = json.replacen(r#""value":"1""#, r#""value":"2""#, 1);
        assert_ne!(json, changed);
        let changed = pubky_dispatch_core::enc::b64(changed.as_bytes());
        value["request"]["plaintext"]["json"] = changed.into();
        held["content"]["Value"] = format!(":{value}").into();
    });
    let shown = wallet.requests().await.unwrap();
    assert_eq!((shown.len(), shown.left_out), (0, 1));
    assert_eq!(wallet.message_checks(), checks + 1);
}

#[tokio::test]
async fn test_list_reads_show_the_pause_of_each_record_alone() {
    // Of three requests the first is paused by its mark alone, its view clear again, the second by
    // its view alone, and the third is neither: the lists of both sides show each as it is.
    let w = World::new();
    let (device, till) = (store(), store());
    let mut wallet = w.wallet_on("wallet", Arc::clone(&device)).await;
    let mut shop = crate::divergent::shop_on(&w, Arc::clone(&till)).await;
    let mut requests = Vec::new();
    for _ in 0..3 {
        requests.push(request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await);
    }
    wallet.receive(None).await.unwrap();
    let mut records = Vec::new();
    for request in &requests {
        let listed = shop.payee_activity().await.unwrap();
        let of = |a: &&paykit_sdk::PayeeActivity| a.request_hash == Some(request.request_hash);
        records.push(listed.iter().find(of).unwrap().record);
    }
    let paused = wallet.request(&requests[0]).await.unwrap().record;
    crate::divergent::set_divergent(&device, &wallet, &paused, true);
    let refused = wallet
        .pay_request(&requests[0], PayOptions::default())
        .await;
    assert!(refused.outcome.is_err());
    crate::divergent::set_divergent(&device, &wallet, &paused, false);
    let divergent = wallet.request(&requests[1]).await.unwrap().record;
    crate::divergent::set_divergent(&device, &wallet, &divergent, true);
    let shown = [
        RequestStatus::Divergent,
        RequestStatus::Divergent,
        RequestStatus::Open,
    ];
    for ((request, status), divergent) in requests.iter().zip(shown).zip([true, true, false]) {
        let view = crate::common::as_listed(&wallet, request).await;
        assert_eq!((view.status, view.divergent), (status, divergent));
    }

    crate::divergent::set_divergent(&till, &shop, &records[0], true);
    shop.cancel_sent_request(&records[0], None).await.unwrap();
    crate::divergent::set_divergent(&till, &shop, &records[0], false);
    crate::divergent::set_divergent(&till, &shop, &records[1], true);
    let listed = shop.payee_activity().await.unwrap();
    let divergent = |record| {
        listed
            .iter()
            .find(|a| a.record == record)
            .unwrap()
            .divergent
    };
    assert_eq!(
        records.iter().map(|r| divergent(*r)).collect::<Vec<_>>(),
        [true, true, false]
    );
}

#[tokio::test]
async fn test_list_reads_damage_kept_over_one_record_stops_no_other() {
    // Keys and values under the records' pauses that nobody can read. Over a record that isn't in
    // the list, or over none, they change nothing in it. Over a listed one the list answers as the
    // record's own lookup does.
    let w = World::new();
    let (device, till) = (store(), store());
    let mut wallet = w.wallet_on("wallet", Arc::clone(&device)).await;
    let mut shop = crate::divergent::shop_on(&w, Arc::clone(&till)).await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    let put = |store: &Arc<dyn StateStore>, app: &Paykit, key: &[u8], value: Option<&[u8]>| {
        let ns = pubky_dispatch_client::store::client_namespace(&app.app_id());
        let key = [&b"p/paykit/"[..], key].concat();
        let mut batch = WriteBatch::new();
        match value {
            Some(value) => batch.put(&ns, key, value).unwrap(),
            None => batch.delete(&ns, key).unwrap(),
        };
        store.commit(batch).unwrap();
    };
    // The keys of a mark and of messages over `record`, damaged after its name or in the value.
    let damaged = |record: &[u8; 32]| {
        let record = pubky_dispatch_core::enc::b64(record).into_bytes();
        [
            [&b"dv/"[..], &record].concat(),
            [&b"dw/"[..], &record, b"/proof"].concat(),
            [&b"dw/"[..], &record, b"/proof/\xff"].concat(),
        ]
    };
    let own = wallet.request(&request).await.unwrap().record;
    let listed = shop.payee_activity().await.unwrap()[0].record;
    let shown = wallet.requests().await.unwrap();
    let nobodys = [b"dv/none".to_vec(), b"dw/\xff/proof".to_vec()];
    for key in damaged(&[7; 32]).into_iter().chain(nobodys) {
        put(&device, &wallet, &key, Some(b"damaged"));
        put(&till, &shop, &key, Some(b"damaged"));
    }
    assert_eq!(wallet.requests().await.unwrap()[..], shown[..]);
    assert_eq!(shop.payee_activity().await.unwrap()[0].record, listed);

    for key in damaged(&own) {
        put(&device, &wallet, &key, Some(b"damaged"));
        let single = wallet.request(&request).await.unwrap_err();
        let list = wallet.requests().await.unwrap_err();
        assert_eq!(format!("{list:?}"), format!("{single:?}"));
        put(&device, &wallet, &key, None);
    }
    for key in damaged(&listed) {
        put(&till, &shop, &key, Some(b"damaged"));
        assert!(shop.payee_activity().await.is_err());
        put(&till, &shop, &key, None);
    }
    assert_eq!(wallet.requests().await.unwrap()[..], shown[..]);
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_list_reads_read_no_message_waiting_over_another_record() {
    // Messages wait over a listed record and over fifty that aren't in the list: the list reads
    // and verifies those of the listed one alone, and one without that record none.
    let w = World::new();
    let (till, shop, ..) = Box::pin(crate::divergent::kept_at_the_shop(&w)).await;
    let reads_of_a_list = async || {
        let before = shop.divergent_write_reads();
        assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
        shop.divergent_write_reads() - before
    };
    let own = reads_of_a_list().await;
    assert!(own > 0);
    let ns = pubky_dispatch_client::store::client_namespace(&shop.app_id());
    let waiting = shop.app().protocol_scan("paykit", b"dw/").await.unwrap();
    let mut batch = WriteBatch::new();
    for other in 0..50 {
        for (key, value) in &waiting {
            let rest = std::str::from_utf8(key).unwrap().splitn(3, '/').nth(2);
            let record = pubky_dispatch_core::enc::b64(&[other; 32]);
            let key = format!("p/paykit/dw/{record}/{}", rest.unwrap());
            batch.put(&ns, key, value.clone()).unwrap();
        }
    }
    till.commit(batch).unwrap();
    assert_eq!(reads_of_a_list().await, own);
    let before = shop.divergent_write_reads();
    assert!(shop.requests().await.unwrap().is_empty());
    assert_eq!(shop.divergent_write_reads(), before);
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
    assert_eq!(wallet.message_checks(), 0);
    Box::pin(crate::common::finish_listing(&mut wallet)).await;
    assert_eq!(wallet.requests().await.unwrap().len(), 5);
    assert_eq!(wallet.certificate_verifications(), 2);
    assert_eq!(wallet.message_checks(), 3 * 4 + 2);
}

#[tokio::test]
async fn test_list_reads_renewed_certificate_clears_what_was_checked() {
    // The wallet takes a renewal of its own certificate: what it checked under the one before,
    // certificates and messages, is checked again.
    let w = World::new();
    let (mut wallet, _shop) = Box::pin(five_requests(&w, store())).await;
    wallet.requests().await.unwrap();
    let before = (wallet.certificate_verifications(), wallet.message_checks());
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
    assert_eq!(wallet.certificate_verifications() - before.0, 2);
    assert_eq!(wallet.message_checks() - before.1, 3 * 4 + 2);
}
