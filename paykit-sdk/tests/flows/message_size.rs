//! A message its recipient would drop for its size is refused by the call that would send it,
//! with nothing written or sent, and one of exactly the limit goes through (Paykit wire 4.1).

use std::sync::Arc;

use paykit_lib::amount::Asset;
use paykit_lib::bodies::PeriodDetails;
use paykit_lib::identifiers::MAX_ENDPOINT_IDENTIFIER_LEN;
use paykit_lib::kinds::MAX_RECORDED_KIND_LEN;
use paykit_lib::records::{ActivityRecord, ActivitySide, StoredMessage};
use paykit_lib::PaymentEndpointPayload;
use paykit_sdk::{
    AppScopes, PayOptions, Paykit, PaykitConfig, PaykitError, ReceiptDetails, Refusal,
    RequestDraft, RequestRef, RequestStatus,
};
use pubky_dispatch_client::app::RecordTarget;
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::StateStore;
use serde_json::json;

use crate::common::{draft, endpoint, request_from, World};
use crate::outcome_record::payer_record;
use crate::periods::{january, monthly, payee_period_at, payee_request_at};

const DAY_MS: u64 = 86_400_000;

/// A store that records the key of every write it commits.
#[derive(Default)]
pub(crate) struct Recording {
    inner: pubky_dispatch_client::store::MemoryStore,
    pub(crate) keys: std::sync::Mutex<Vec<String>>,
}

impl StateStore for Recording {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.inner.get(ns, key)
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<pubky_dispatch_client::store::KeyValue>, pubky_dispatch_client::error::StoreError>
    {
        self.inner.scan(ns, prefix, after, limit)
    }

    fn commit(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        self.commit_with(batch, |batch| {
            self.inner
                .commit(batch)
                .map(|()| pubky_dispatch_client::store::CommitOutcome::Applied)
        })
        .map(|_| ())
    }

    fn acquire(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
    ) -> Result<
        pubky_dispatch_client::store::AcquireOutcome,
        pubky_dispatch_client::error::StoreError,
    > {
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: pubky_dispatch_client::store::StoreOwner,
        batch: pubky_dispatch_client::store::WriteBatch,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
    }
}

impl Recording {
    fn commit_with(
        &self,
        batch: pubky_dispatch_client::store::WriteBatch,
        apply: impl FnOnce(
            pubky_dispatch_client::store::WriteBatch,
        ) -> Result<
            pubky_dispatch_client::store::CommitOutcome,
            pubky_dispatch_client::error::StoreError,
        >,
    ) -> Result<pubky_dispatch_client::store::CommitOutcome, pubky_dispatch_client::error::StoreError>
    {
        let mut keys = self.keys.lock().unwrap();
        for write in batch.writes() {
            let key = match write {
                pubky_dispatch_client::store::Write::Put { key, .. }
                | pubky_dispatch_client::store::Write::Delete { key, .. } => key,
                pubky_dispatch_client::store::Write::DeletePrefix { prefix, .. } => prefix,
            };
            keys.push(String::from_utf8_lossy(key).into_owned());
        }
        drop(keys);
        apply(batch)
    }
}

/// An app, with the store that records what it writes.
struct App {
    paykit: Paykit,
    store: Arc<Recording>,
}

/// Alice's wallet and bob's shop, each on a recording store.
async fn parties(w: &World) -> (App, App) {
    let store = Arc::new(Recording::default());
    let wallet = App {
        paykit: w.wallet_on("wallet", store.clone()).await,
        store,
    };
    let store = Arc::new(Recording::default());
    let shop = App {
        paykit: w
            .join_with(
                &w.bob,
                "shop",
                AppScopes::new().request().build().unwrap(),
                PaykitConfig::default(),
                store.clone(),
            )
            .await,
        store,
    };
    (wallet, shop)
}

/// Where the requests the Dispatches were asked stand, with `app`'s writes so far forgotten.
fn mark(w: &World, app: &App) -> usize {
    app.store.keys.lock().unwrap().clear();
    w.router.log().len()
}

/// What the client's store holds of a record it read from the Dispatch.
const READ_CACHE: [&str; 4] = ["ocert/", "rec/", "recc/", "clwrite/"];

/// `error` refuses the `kind` message for its size, and since `mark` `app` wrote nothing to
/// its store and no Dispatch was asked to write anything. Period details are judged on the
/// request record read again, so that read's copy is kept.
fn assert_refused_untouched(w: &World, app: &App, mark: usize, error: &PaykitError, kind: &str) {
    assert!(
        matches!(
            error.refusal(),
            Some(Refusal::MessageTooLarge { kind: refused, rule })
                if refused == kind && rule.contains("Paykit wire 4.1")
        ),
        "{error:?}"
    );
    let reads_first = kind == "paykit.payment_period_details";
    let written: Vec<String> = app
        .store
        .keys
        .lock()
        .unwrap()
        .iter()
        .filter(|key| !(reads_first && READ_CACHE.iter().any(|cache| key.starts_with(cache))))
        .cloned()
        .collect();
    assert!(written.is_empty(), "{kind}: {written:?}");
    let writes: Vec<String> = w.router.log()[mark..]
        .iter()
        .filter(|line| !line.starts_with("GET "))
        .cloned()
        .collect();
    assert!(writes.is_empty(), "{kind}: {writes:?}");
}

/// The activity record `app` holds at `target`.
async fn record(app: &Paykit, target: &RecordTarget, side: ActivitySide) -> ActivityRecord {
    let key = app.app().record_key(target).unwrap();
    let held = app.app().shared_record(&key).await.unwrap().unwrap();
    ActivityRecord::read(held.content.value().unwrap(), &app.identity(), side).unwrap()
}

fn size(message: Option<&StoredMessage>) -> usize {
    message.unwrap().plaintext().json().len()
}

/// The padding that makes a message of the limit, from one of `len` bytes holding `padding`.
fn fill(len: usize, padding: usize) -> usize {
    MAX_RECORDED_KIND_LEN - (len - padding)
}

fn text(len: usize) -> Option<String> {
    Some("x".repeat(len))
}

fn padded(now: u64, padding: usize) -> RequestDraft {
    let mut draft = draft("1", now);
    draft.metadata = json!({ "note": "x".repeat(padding) }).as_object().cloned();
    draft
}

#[tokio::test]
async fn test_message_size_request_refused_over_the_limit() {
    let w = World::new();
    let (mut wallet, mut shop) = parties(&w).await;
    let first = request_from(&mut shop.paykit, w.alice_id(), padded(w.clock.now_ms(), 1)).await;
    let held = record(&shop.paykit, &payee_request_at(&first), ActivitySide::Payee).await;
    let fill = fill(size(held.request.as_ref()), 1);

    // The second is too large for any envelope, which the client would refuse as invalid.
    for padding in [fill + 1, 100_000] {
        let from = mark(&w, &shop);
        let draft = padded(w.clock.now_ms(), padding);
        let error = shop
            .paykit
            .send_request(w.alice_id(), draft)
            .await
            .unwrap_err();
        assert_refused_untouched(&w, &shop, from, &error, "paykit.payment_request");
    }
    assert_eq!(shop.paykit.payee_activity().await.unwrap().len(), 1);

    let full = padded(w.clock.now_ms(), fill);
    let full = request_from(&mut shop.paykit, w.alice_id(), full).await;
    let held = record(&shop.paykit, &payee_request_at(&full), ActivitySide::Payee).await;
    assert_eq!(size(held.request.as_ref()), MAX_RECORDED_KIND_LEN);
    wallet.paykit.receive(None).await.unwrap();
    assert_eq!(wallet.paykit.requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn test_message_size_rejection_refused_over_the_limit() {
    let w = World::new();
    let (mut wallet, mut shop) = parties(&w).await;
    let now = w.clock.now_ms();
    let first = request_from(&mut shop.paykit, w.alice_id(), draft("1", now)).await;
    let second = request_from(&mut shop.paykit, w.alice_id(), draft("2", now)).await;
    wallet.paykit.receive(None).await.unwrap();
    wallet.paykit.reject_request(&first, text(1)).await.unwrap();
    let held = record(&wallet.paykit, &payer_record(&first), ActivitySide::Payer).await;
    let fill = fill(size(held.response.as_ref()), 1);

    let from = mark(&w, &wallet);
    let error = wallet
        .paykit
        .reject_request(&second, text(fill + 1))
        .await
        .unwrap_err();
    assert_refused_untouched(
        &w,
        &wallet,
        from,
        &error,
        "paykit.payment_request_rejection",
    );

    wallet
        .paykit
        .reject_request(&second, text(fill))
        .await
        .unwrap();
    let held = record(&wallet.paykit, &payer_record(&second), ActivitySide::Payer).await;
    assert_eq!(size(held.response.as_ref()), MAX_RECORDED_KIND_LEN);
    shop.paykit.receive(None).await.unwrap();
    let held = record(
        &shop.paykit,
        &payee_request_at(&second),
        ActivitySide::Payee,
    )
    .await;
    assert_eq!(size(held.response.as_ref()), MAX_RECORDED_KIND_LEN);
}

#[tokio::test]
async fn test_message_size_payer_cancellation_refused_over_the_limit() {
    let w = World::new();
    let (mut wallet, mut shop) = parties(&w).await;
    let mut subscriptions: Vec<RequestRef> = Vec::new();
    for _ in 0..2 {
        let monthly = monthly(w.clock.now_ms(), None);
        let request = request_from(&mut shop.paykit, w.alice_id(), monthly).await;
        wallet.paykit.receive(None).await.unwrap();
        wallet.paykit.accept_subscription(&request).await.unwrap();
        subscriptions.push(request);
        w.clock.advance_ms(1000);
    }
    let (first, second) = (subscriptions[0], subscriptions[1]);
    wallet.paykit.cancel_request(&first, text(1)).await.unwrap();
    let held = record(&wallet.paykit, &payer_record(&first), ActivitySide::Payer).await;
    let fill = fill(size(held.cancellation.as_ref()), 1);

    let from = mark(&w, &wallet);
    let error = wallet
        .paykit
        .cancel_request(&second, text(fill + 1))
        .await
        .unwrap_err();
    let kind = "paykit.payment_request_cancellation";
    assert_refused_untouched(&w, &wallet, from, &error, kind);

    wallet
        .paykit
        .cancel_request(&second, text(fill))
        .await
        .unwrap();
    let held = record(&wallet.paykit, &payer_record(&second), ActivitySide::Payer).await;
    assert_eq!(size(held.cancellation.as_ref()), MAX_RECORDED_KIND_LEN);
}

#[tokio::test]
async fn test_message_size_payee_cancellation_refused_over_the_limit() {
    let w = World::new();
    let (mut wallet, mut shop) = parties(&w).await;
    let now = w.clock.now_ms();
    let first = request_from(&mut shop.paykit, w.alice_id(), draft("1", now)).await;
    let second = request_from(&mut shop.paykit, w.alice_id(), draft("2", now)).await;
    let sale = |shop: &Paykit, request: &RequestRef| {
        shop.app().record_key(&payee_request_at(request)).unwrap()
    };
    let (first_sale, second_sale) = (sale(&shop.paykit, &first), sale(&shop.paykit, &second));
    shop.paykit
        .cancel_sent_request(&first_sale, text(1))
        .await
        .unwrap();
    let held = record(&shop.paykit, &payee_request_at(&first), ActivitySide::Payee).await;
    let fill = fill(size(held.cancellation.as_ref()), 1);

    let from = mark(&w, &shop);
    let error = shop
        .paykit
        .cancel_sent_request(&second_sale, text(fill + 1))
        .await
        .unwrap_err();
    let kind = "paykit.payment_request_cancellation";
    assert_refused_untouched(&w, &shop, from, &error, kind);

    shop.paykit
        .cancel_sent_request(&second_sale, text(fill))
        .await
        .unwrap();
    let held = record(
        &shop.paykit,
        &payee_request_at(&second),
        ActivitySide::Payee,
    )
    .await;
    assert_eq!(size(held.cancellation.as_ref()), MAX_RECORDED_KIND_LEN);
    wallet.paykit.receive(None).await.unwrap();
    let view = wallet.paykit.request(&second).await.unwrap();
    assert_eq!(view.status, RequestStatus::Cancelled);
}

#[tokio::test]
async fn test_message_size_period_details_refused_over_the_limit() {
    let w = World::new();
    let (mut wallet, mut shop) = parties(&w).await;
    let monthly = monthly(w.clock.now_ms(), None);
    let request = request_from(&mut shop.paykit, w.alice_id(), monthly).await;
    wallet.paykit.receive(None).await.unwrap();
    wallet.paykit.accept_subscription(&request).await.unwrap();
    shop.paykit.receive(None).await.unwrap();
    let sale = shop.paykit.payee_activity().await.unwrap()[0].record;
    let expires_at = w.clock.now_ms() + DAY_MS;
    let details = |padding: usize| PeriodDetails {
        billing_period: january(),
        payment_endpoints: Some(
            [(
                endpoint("btc-lightning-bolt11"),
                PaymentEndpointPayload::new(&"x".repeat(padding)).unwrap(),
            )]
            .into_iter()
            .collect(),
        ),
        rates: None,
        expires_at,
    };
    let target = payee_period_at(&request, january());
    shop.paykit
        .send_period_details(&sale, details(1))
        .await
        .unwrap();
    let held = record(&shop.paykit, &target, ActivitySide::Payee).await;
    let fill = fill(size(held.details().last().copied()), 1);

    let from = mark(&w, &shop);
    let error = shop
        .paykit
        .send_period_details(&sale, details(fill + 1))
        .await
        .unwrap_err();
    assert_refused_untouched(&w, &shop, from, &error, "paykit.payment_period_details");

    let sent = shop
        .paykit
        .send_period_details(&sale, details(fill))
        .await
        .unwrap();
    let held = record(&shop.paykit, &target, ActivitySide::Payee).await;
    // Both were signed at the same time, so the record can hold them in either order.
    let full = held
        .details()
        .into_iter()
        .find(|details| details.message().msg_id == sent.msg_id);
    assert_eq!(size(full), MAX_RECORDED_KIND_LEN);
    wallet.paykit.receive(None).await.unwrap();
    let view = wallet.paykit.request(&request).await.unwrap();
    assert!(view.periods[0]
        .details
        .iter()
        .any(|d| d.msg_id == sent.msg_id));
}

#[tokio::test]
async fn test_message_size_receipt_refused_over_the_limit() {
    let w = World::new();
    let (mut wallet, mut shop) = parties(&w).await;
    let mut sales = Vec::new();
    for invoice in ["lnbc1first", "lnbc1second"] {
        let mut draft = draft("1", w.clock.now_ms());
        draft.destination = paykit_sdk::RequestDestination::Endpoints(
            [(
                endpoint("btc-lightning-bolt11"),
                PaymentEndpointPayload::new(invoice).unwrap(),
            )]
            .into_iter()
            .collect(),
        );
        let request = request_from(&mut shop.paykit, w.alice_id(), draft).await;
        wallet.paykit.receive(None).await.unwrap();
        wallet
            .paykit
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        shop.paykit.receive(None).await.unwrap();
        let sale = shop
            .paykit
            .app()
            .record_key(&payee_request_at(&request))
            .unwrap();
        sales.push((request, sale));
    }
    let details = |padding: usize| {
        let metadata = json!({ "note": "x".repeat(padding) });
        ReceiptDetails::new().with_metadata(metadata.as_object().cloned().unwrap())
    };
    let (first, first_sale) = sales[0];
    let (second, second_sale) = sales[1];
    shop.paykit
        .confirm_payment_with(&first_sale, details(1))
        .await
        .unwrap()
        .unwrap();
    let held = record(&shop.paykit, &payee_request_at(&first), ActivitySide::Payee).await;
    let fill = fill(size(held.receipt.as_ref()), 1);

    let from = mark(&w, &shop);
    let error = shop
        .paykit
        .confirm_payment_with(&second_sale, details(fill + 1))
        .await
        .unwrap_err();
    assert_refused_untouched(&w, &shop, from, &error, "paykit.payment_receipt");

    let msg_id = shop
        .paykit
        .confirm_payment_with(&second_sale, details(fill))
        .await
        .unwrap()
        .unwrap();
    let held = record(
        &shop.paykit,
        &payee_request_at(&second),
        ActivitySide::Payee,
    )
    .await;
    assert_eq!(size(held.receipt.as_ref()), MAX_RECORDED_KIND_LEN);
    wallet.paykit.receive(None).await.unwrap();
    let view = wallet.paykit.request(&second).await.unwrap();
    assert_eq!(view.receipt.unwrap().msg_id, msg_id);
}

#[tokio::test]
async fn test_message_size_unrequested_payment_refused_for_its_asset() {
    // The proof of a payment without a request carries its amount, and can be refused for its
    // size only once the money has moved: an asset no endpoint can have is refused before
    // anything is written or paid, with the payee's Dispatch reached or not.
    let w = World::new();
    let (mut wallet, _shop) = parties(&w).await;
    wallet.paykit.receive(None).await.unwrap();
    let mut payment = crate::public::public_to_bob(&w);
    payment.amount.asset = Asset::new(&"a".repeat(MAX_ENDPOINT_IDENTIFIER_LEN + 1)).unwrap();
    for offline in [false, true] {
        if offline {
            w.router.remove(w.alice.origin());
        }
        let from = mark(&w, &wallet);
        let error = wallet
            .paykit
            .pay_without_request(payment.clone())
            .await
            .outcome
            .unwrap_err();
        assert_refused_untouched(&w, &wallet, from, &error, "paykit.payment_proof");
        let preview = wallet.paykit.contact_destination_preview(&payment).await;
        assert_refused_untouched(
            &w,
            &wallet,
            from,
            &preview.unwrap_err(),
            "paykit.payment_proof",
        );
        assert!(w.rail.all_pay_calls().is_empty());
    }
}
