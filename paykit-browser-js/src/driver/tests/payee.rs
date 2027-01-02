//! What a payee does through the driver: requests, credits and Private Payment Lists. The wallet sends
//! nothing inside its calls here ([`Paykit::send_apart`]), as outside of tests.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use paykit_lib::bodies::ListEndpoint;
use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
use paykit_sdk::{
    PayeeActivity, PayeeStatus, PaymentEndpointIdentifier, PaymentEndpointPayload, ReceiptDetails,
    SentRequest,
};
use pubky_dispatch_client::testing::{Router, TestSigner, START_MS};

use super::removed_app::code;
use super::*;
use crate::test_world::{amount, draft, invite, received, remove_app, World, BOLT11, REQUEST};
use crate::testing::{no_dispatch, SlowDispatch};

const LIST: &str = "paykit.private_payment_list";
const CANCELLATION: &str = "paykit.payment_request_cancellation";

/// The payee of a [`World`], whose wallet has the driver, and the wallet of its payer.
struct Payee {
    signer: TestSigner,
    payer_signer: TestSigner,
    router: Arc<Router>,
    runtime: TestRuntime,
    payer: Paykit,
    /// The App ID of the payee's wallet.
    app: [u8; 16],
    driver: Driver,
}

impl Payee {
    async fn new() -> Self {
        let host = TestHost::default();
        let runtime = host.runtime.clone();
        let (rail, timer) = (host.rail(), Arc::new(runtime.clone()));
        let (world, payer) = World::new(Arc::clone(&rail) as Arc<_>, timer).await;
        let World {
            payee: signer,
            payer: payer_signer,
            router,
            mut shop,
            ..
        } = world;
        shop.send_apart(true);
        Self {
            signer,
            payer_signer,
            router,
            runtime,
            payer,
            app: shop.app_id(),
            driver: Driver::start(shop, rail, no_dispatch()),
        }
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
        self.runtime.settled().await;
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
    p.runtime.settled().await;
    let closed = tokio::spawn(p.driver.close());
    p.runtime.settled().await;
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
    let monthly = AnchoredRule::new(START_MS, 1, Unit::Month).unwrap();
    let monthly = Recurrence::new(monthly, START_MS, None).unwrap();
    let recurring = draft(amount("btc", "0.002")).with_recurrence(monthly);
    let sent = p.driver.send_request(p.payer.identity(), recurring);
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

#[tokio::test]
async fn test_driver_list_calls_wait_for_no_contact() {
    let mut p = Payee::new().await;
    let payer = p.payer.identity();
    let slow = SlowDispatch::before(&p.payer_signer, &p.router);
    slow.held.store(true, Ordering::SeqCst);
    let published = p.driver.publish_list_to(payer, list("lnbc1one"));
    published.await.unwrap();
    p.runtime.settled().await;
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
        p.runtime.settled().await;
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
