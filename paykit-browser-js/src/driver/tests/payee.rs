//! What a payee does through the driver: requests, credits and Private Payment Lists. The wallet sends
//! nothing inside its calls here ([`Paykit::send_apart`]), as outside of tests.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use paykit_lib::bodies::ListEndpoint;
use paykit_lib::periods::PeriodRef;
use paykit_sdk::{
    PayOptions, PayeeActivity, PayeeStatus, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference, ReceiptDetails, ReceiptsOf, SentRequest, UnrequestedPayment,
};
use pubky_dispatch_client::store::MemoryStore;
use pubky_dispatch_client::testing::{Router, TestSigner, START_MS};
use pubky_dispatch_core::ops::Position;

use super::removed_app::code;
use super::*;
use crate::test_world::{
    amount, draft, invite, received, recurring_draft, remove_app, send, send_apart, world, World,
    BOLT11, REQUEST,
};
use crate::testing::{no_dispatch, SlowDispatch};
use crate::views::payee::PayeeActivityView;

const LIST: &str = "paykit.private_payment_list";
const CANCELLATION: &str = "paykit.payment_request_cancellation";

/// The payee of a [`World`], whose wallet has the driver, and the wallet of its payer.
struct Payee {
    signer: TestSigner,
    payer_signer: TestSigner,
    router: Arc<Router>,
    store: Arc<MemoryStore>,
    host: TestHost,
    payer: Paykit,
    /// The App ID of the payee's wallet.
    app: [u8; 16],
    driver: Driver,
}

impl Payee {
    async fn new() -> Self {
        let host = TestHost::default();
        let (rail, timer) = (host.rail(), Arc::new(host.runtime.clone()));
        let (world, payer) = World::new(Arc::clone(&rail) as Arc<_>, timer).await;
        let World {
            payee: signer,
            payer: payer_signer,
            router,
            mut shop,
            shop_store: store,
            ..
        } = world;
        shop.send_apart(true);
        Self {
            signer,
            payer_signer,
            router,
            store,
            host,
            payer,
            app: shop.app_id(),
            driver: Driver::start(shop, rail, no_dispatch()),
        }
    }

    /// Load the wallet again from its store, as a page does that was closed.
    async fn reopen(&mut self) {
        self.driver.close().await.unwrap();
        let (store, router) = (Arc::clone(&self.store), Arc::clone(&self.router));
        let env = self.signer.env_with(store as Arc<_>, router as Arc<_>);
        self.driver = self.host.load(env, self.app).await;
        send_apart(&self.driver).await;
    }

    /// Call `receive` a few times, and `flush` only where the README has a page call it that reads the
    /// feed: after a report with another position than the one before, which is `last`. Tells how often.
    async fn read_as_a_page(&self, last: &mut Position) -> usize {
        let mut flushes = 0;
        for _ in 0..4 {
            let now = self.driver.receive().await.unwrap().report.cursor;
            if std::mem::replace(last, now) != now {
                self.driver.flush().await.unwrap();
                flushes += 1;
            }
        }
        flushes
    }

    /// Ask the payer for 0.002 btc.
    fn send(&self) -> impl Future<Output = Result<SentRequest, WalletError>> + Send {
        let draft = draft(amount("btc", "0.002"));
        self.driver.send_request(self.payer.identity(), draft)
    }

    /// What the payee's list has. One of its requests is the world's.
    async fn listed(&self) -> Vec<PayeeActivity> {
        self.driver.payee_activity().await.unwrap().entries
    }

    /// What the payer receives once the tasks have run as far as they get.
    async fn payer_receives(&mut self) -> Vec<String> {
        self.host.runtime.settled().await;
        received(&mut self.payer).await
    }
}

fn list(payload: &str) -> BTreeMap<PaymentEndpointIdentifier, ListEndpoint> {
    let endpoint = ListEndpoint {
        payload: PaymentEndpointPayload::new(payload).unwrap(),
        single_use: false,
    };
    BTreeMap::from([(PaymentEndpointIdentifier::new(BOLT11).unwrap(), endpoint)])
}

#[tokio::test]
async fn test_driver_sent_request_goes_with_no_further_call() {
    let mut p = Payee::new().await;
    let sent = p.send().await.unwrap();
    assert!(matches!(
        sent.delivery,
        MessageDelivery::Queued { tries: 0, .. }
    ));
    assert_eq!(p.payer_receives().await, [REQUEST]);
}

#[tokio::test]
async fn test_driver_request_kept_for_a_lost_dispatch_goes_once_after_the_next_receive() {
    let mut p = Payee::new().await;
    p.router.remove(p.signer.origin());
    let sent = p.send().await.unwrap();
    assert!(
        matches!(sent.delivery, MessageDelivery::Kept { .. }),
        "{:?}",
        sent.delivery
    );
    p.router
        .add_dispatch(p.signer.origin(), p.signer.dispatch());
    assert!(p.payer_receives().await.is_empty());
    p.driver.receive().await.unwrap();
    assert_eq!(p.listed().await.len(), 2);
    assert_eq!(p.payer_receives().await, [REQUEST]);
    p.driver.flush().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
}

/// The rule of the README for a page that opened a wallet.
#[tokio::test]
async fn test_driver_request_kept_by_an_earlier_page_goes_once_with_a_receive_and_a_flush() {
    let mut p = Payee::new().await;
    p.router.remove(p.signer.origin());
    let kept = p.send().await.unwrap().delivery;
    assert!(matches!(kept, MessageDelivery::Kept { .. }), "{kept:?}");
    p.reopen().await;
    p.router
        .add_dispatch(p.signer.origin(), p.signer.dispatch());
    p.driver.receive().await.unwrap();
    p.driver.flush().await.unwrap();
    assert_eq!(p.payer_receives().await, [REQUEST]);
    assert_eq!(p.listed().await.len(), 2);
    p.driver.receive().await.unwrap();
    p.driver.flush().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
}

#[tokio::test]
async fn test_driver_request_that_fails_never_goes() {
    let mut p = Payee::new().await;
    let metadata = serde_json::Map::from_iter([("note".to_owned(), "a".repeat(20_000).into())]);
    let too_long = draft(amount("btc", "0.002")).with_metadata(metadata);
    let too_long = p.driver.send_request(p.payer.identity(), too_long);
    assert_eq!(code(too_long.await), "message_too_large");
    p.driver.flush().await.unwrap();
    p.driver.receive().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
    assert_eq!(p.listed().await.len(), 1);
}

#[tokio::test]
async fn test_driver_closing_during_a_send_tells_what_became_of_the_request() {
    let p = Payee::new().await;
    let slow = SlowDispatch::before(&p.signer, &p.router);
    slow.held.store(true, Ordering::SeqCst);
    let (sent, behind) = (tokio::spawn(p.send()), tokio::spawn(p.send()));
    p.host.runtime.settled().await;
    let closed = tokio::spawn(p.driver.close());
    p.host.runtime.settled().await;
    // Nothing was made for the one that waited.
    assert!(matches!(behind.await.unwrap(), Err(WalletError::Closed)));
    assert!(!sent.is_finished());
    slow.held.store(false, Ordering::SeqCst);
    assert!(sent.await.unwrap().unwrap().request.is_some());
    closed.await.unwrap().unwrap();
}

#[tokio::test]
async fn test_driver_cancelled_request_is_over_and_its_payer_told() {
    let mut p = Payee::new().await;
    let record = p.listed().await[0].record;
    p.driver.cancel_sent_request(record, None).await.unwrap();
    assert_eq!(p.listed().await[0].status, PayeeStatus::Cancelled);
    assert_eq!(p.payer_receives().await, [CANCELLATION]);
    let again = p.driver.cancel_sent_request(record, None);
    assert_eq!(code(again.await), "cancelled");
}

#[tokio::test]
async fn test_driver_recurring_request_is_not_cancelled() {
    let mut p = Payee::new().await;
    let sent = p.driver.send_request(p.payer.identity(), recurring_draft());
    sent.await.unwrap();
    assert_eq!(p.payer_receives().await, [REQUEST]);
    let recurring = |listed: Vec<PayeeActivity>| listed.into_iter().find(|entry| entry.recurring);
    let record = recurring(p.listed().await).unwrap().record;

    let cancelled = p.driver.cancel_sent_request(record, None);
    assert_eq!(code(cancelled.await), "not_found");
    let listed = recurring(p.listed().await).unwrap();
    assert_eq!(listed.status, PayeeStatus::Requested);
    p.driver.flush().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
}

#[tokio::test]
async fn test_driver_payment_of_a_billing_period_is_credited() {
    let (world, mut payer, _) = world().await;
    let World {
        mut shop,
        shop_rail,
        ..
    } = world;
    let request = send(&mut shop, payer.identity(), recurring_draft()).await;
    Box::pin(payer.receive(None)).await.unwrap();
    Box::pin(payer.accept_subscription(&request)).await.unwrap();
    let january = PeriodRef {
        starts_at: START_MS,
        ends_at: START_MS + 31 * 86_400_000,
    };
    let paid = payer.pay_period(&request, &january, PayOptions::default());
    let attempt = Box::pin(paid).await.outcome.unwrap().attempt_id();
    let proof = payer.payments().await.unwrap().remove(0).proof.unwrap();
    let asked = amount("btc", "0.001");
    shop_rail.confirm_payment(&attempt, None, asked, proof.into_members());

    let driver = Driver::start(shop, TestHost::default().rail(), no_dispatch());
    driver.receive().await.unwrap();
    let listed = driver.payee_activity().await.unwrap().entries;
    let recurring = listed.into_iter().find(|entry| entry.recurring).unwrap();
    let record = recurring.periods[0].record;
    let paid_at = driver.verify_payment(record).await.unwrap();
    assert_eq!(paid_at, Some(START_MS));
    let receipt = driver.confirm_payment(record, ReceiptDetails::new());
    assert!(receipt.await.unwrap().is_some());
}

#[tokio::test]
async fn test_driver_payment_without_a_request_is_listed_and_credited() {
    let (world, mut payer, _) = world().await;
    let World {
        mut shop,
        shop_rail,
        ..
    } = world;
    let shared = shop.publish_list_to(payer.identity(), list("lnbc1one"));
    Box::pin(shared).await.unwrap();
    assert_eq!(received(&mut payer).await, [LIST]);
    let paid = amount("btc", "0.003");
    let payment = UnrequestedPayment::new(shop.identity(), paid.clone());
    let attempt = Box::pin(payer.pay_without_request(payment)).await;
    let attempt = attempt.outcome.unwrap().attempt_id();
    let proof = payer.payments().await.unwrap().remove(0).proof.unwrap();
    shop_rail.confirm_payment(&attempt, None, paid, proof.into_members());

    let driver = Driver::start(shop, TestHost::default().rail(), no_dispatch());
    driver.receive().await.unwrap();
    let listed = driver.payee_activity().await.unwrap();
    let unrequested = |entry: &&PayeeActivity| entry.request_hash.is_none();
    let record = listed.entries.iter().find(unrequested).unwrap().record;
    let listed = serde_json::to_value(PayeeActivityView::from(listed)).unwrap();
    assert_eq!(listed["recurringLeftOut"], 0);
    let listed = listed["entries"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    let unrequested = listed.iter().find(|entry| entry["requestHash"].is_null());
    let unrequested = unrequested.unwrap();
    assert_eq!(unrequested["amount"]["value"], "0.003");
    assert_eq!(unrequested["status"], "ProofReceived");

    let reference = PaymentReference::new("order-2").unwrap();
    let details = ReceiptDetails::new().with_payment_reference(reference);
    let receipt = driver.confirm_payment(record, details).await.unwrap();
    driver.flush().await.unwrap();
    Box::pin(payer.receive(None)).await.unwrap();
    let receipts = payer.receipts(ReceiptsOf::All).await.unwrap().entries;
    assert_eq!(receipts.len(), 1);
    assert_eq!(Some(&receipts[0].msg_id), receipt.as_ref());
    assert_eq!(receipts[0].payment_reference.as_deref(), Some("order-2"));
    let listed = driver.payee_activity().await.unwrap().entries;
    let credited = listed.iter().find(|entry| entry.record == record).unwrap();
    assert_eq!(credited.status, PayeeStatus::Receipted);
}

#[tokio::test]
async fn test_driver_list_goes_with_no_further_call() {
    let mut p = Payee::new().await;
    let payer = p.payer.identity();
    let published = p.driver.publish_list_to(payer, list("lnbc1one"));
    published.await.unwrap();
    assert_eq!(p.payer_receives().await, [LIST]);
    p.driver.withdraw_list_from(payer).await.unwrap();
    assert_eq!(p.payer_receives().await, [LIST]);
    p.driver.flush().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
}

/// What a `receive` queues by itself, as the renewal of a list in the second half of its 30 days, goes
/// with the flush that the README asks for after one.
#[tokio::test]
async fn test_driver_list_renewed_by_a_receive_goes_with_the_flush_after_the_next_one() {
    let mut p = Payee::new().await;
    let published = p
        .driver
        .publish_list_to(p.payer.identity(), list("lnbc1one"));
    published.await.unwrap();
    let mut last = Position::default();
    p.read_as_a_page(&mut last).await;
    assert_eq!(p.payer_receives().await, [LIST]);
    p.signer.clock().advance_ms(16 * 86_400_000);
    p.read_as_a_page(&mut last).await;
    assert_eq!(p.payer_receives().await, [LIST]);
    // Reads that bring nothing ask for no flush.
    assert_eq!(p.read_as_a_page(&mut last).await, 0);
    assert!(p.payer_receives().await.is_empty());
}

/// What the docs of `publishListTo` and `withdrawListFrom` say of a call that failed.
#[tokio::test]
async fn test_driver_list_call_that_failed_still_goes_after_a_later_receive() {
    let mut p = Payee::new().await;
    let payer = p.payer.identity();
    let mut last = Position::default();
    p.read_as_a_page(&mut last).await;
    for shares in [true, false] {
        p.router.remove(p.signer.origin());
        let failed = if shares {
            p.driver.publish_list_to(payer, list("lnbc1one")).await
        } else {
            p.driver.withdraw_list_from(payer).await
        };
        assert_eq!(code(failed), "held_unresolved", "shares: {shares}");
        p.router
            .add_dispatch(p.signer.origin(), p.signer.dispatch());
        assert!(p.payer_receives().await.is_empty(), "shares: {shares}");
        p.read_as_a_page(&mut last).await;
        assert_eq!(p.payer_receives().await, [LIST], "shares: {shares}");
    }
}

#[tokio::test]
async fn test_driver_list_refused_for_a_reused_endpoint_never_goes() {
    let mut p = Payee::new().await;
    let mut reused = list("lnbc1one");
    let mut once = reused.values().next().unwrap().clone();
    once.single_use = true;
    reused.insert(
        PaymentEndpointIdentifier::new("btc-bitcoin-p2wpkh").unwrap(),
        once,
    );
    let refused = p.driver.publish_list_to(p.payer.identity(), reused);
    assert_eq!(code(refused.await), "endpoint_reused");
    p.driver.receive().await.unwrap();
    p.driver.flush().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
}

#[tokio::test]
async fn test_driver_list_calls_wait_for_no_contact() {
    let mut p = Payee::new().await;
    let payer = p.payer.identity();
    let slow = SlowDispatch::before(&p.payer_signer, &p.router);
    slow.held.store(true, Ordering::SeqCst);
    let published = p.driver.publish_list_to(payer, list("lnbc1one"));
    published.await.unwrap();
    p.host.runtime.settled().await;
    assert_eq!(slow.under_way.load(Ordering::SeqCst), 1);
    p.driver.withdraw_list_from(payer).await.unwrap();
    slow.held.store(false, Ordering::SeqCst);
    let told = p.payer_receives().await;
    assert_eq!(told.last().map(String::as_str), Some(LIST));
}

#[tokio::test]
async fn test_driver_list_that_never_left_is_withdrawn_with_nothing_sent() {
    for withdrawn in [true, false] {
        let mut p = Payee::new().await;
        let payer = p.payer.identity();
        let slow = SlowDispatch::before(&p.payer_signer, &p.router);
        slow.held.store(true, Ordering::SeqCst);
        // The list waits behind a request that the payer's Dispatch doesn't answer.
        p.send().await.unwrap();
        let published = p.driver.publish_list_to(payer, list("lnbc1one"));
        published.await.unwrap();
        p.host.runtime.settled().await;
        if withdrawn {
            p.driver.withdraw_list_from(payer).await.unwrap();
        }
        slow.held.store(false, Ordering::SeqCst);
        p.driver.flush().await.unwrap();
        let sent: &[&str] = if withdrawn {
            &[REQUEST]
        } else {
            &[REQUEST, LIST]
        };
        assert_eq!(p.payer_receives().await, sent);
    }
}

#[tokio::test]
async fn test_driver_removed_app_of_a_payee_only_reads() {
    let mut p = Payee::new().await;
    let (payer, record) = (p.payer.identity(), p.listed().await[0].record);
    remove_app(&p.signer, p.app);
    assert_eq!(code(invite(&p.driver).await), "app_removed");

    assert_eq!(p.listed().await.len(), 1);
    let receipts = p.driver.retained_payee_receipts().await.unwrap();
    assert!(receipts.is_empty());

    let d = &p.driver;
    assert_eq!(code(p.send().await), "app_removed");
    let cancelled = d.cancel_sent_request(record, None);
    assert_eq!(code(cancelled.await), "app_removed");
    assert_eq!(code(d.verify_payment(record).await), "app_removed");
    let credited = d.confirm_payment(record, ReceiptDetails::new());
    assert_eq!(code(credited.await), "app_removed");
    let published = d.publish_list_to(payer, list("lnbc1one"));
    assert_eq!(code(published.await), "app_removed");
    assert_eq!(code(d.withdraw_list_from(payer).await), "app_removed");
    assert!(p.payer_receives().await.is_empty());
}
