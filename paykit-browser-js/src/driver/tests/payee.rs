//! What a payee sends through the driver: a request and a Private Payment List. The wallet sends
//! nothing inside its calls here ([`Paykit::send_apart`]), as outside of tests.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use paykit_lib::bodies::ListEndpoint;
use paykit_sdk::{ListCall, PaymentEndpointIdentifier, PaymentEndpointPayload, SentRequest};
use pubky_dispatch_client::testing::{Router, TestSigner};

use super::removed_app::code;
use super::*;
use crate::test_world::{amount, draft, received, World, BOLT11, REQUEST};
use crate::testing::SlowDispatch;

const LIST: &str = "paykit.private_payment_list";

/// The payee of a [`World`], whose wallet has the driver, and the wallet of its payer.
struct Payee {
    signer: TestSigner,
    router: Arc<Router>,
    runtime: TestRuntime,
    payer: Paykit,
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
            router,
            mut shop,
            ..
        } = world;
        shop.send_apart(true);
        Self {
            signer,
            router,
            runtime,
            payer,
            driver: Driver::start(shop, rail),
        }
    }

    /// Ask the payer for 0.002 btc.
    fn send(&self) -> impl Future<Output = Result<SentRequest, WalletError>> + Send {
        let payer = self.payer.identity();
        self.driver.call(move |wallet| {
            let draft = draft(amount("btc", "0.002"));
            Box::pin(async move { Ok(wallet.send_request(payer, draft).await?) })
        })
    }

    /// How many requests the payee's list has. One is the world's.
    async fn requests(&self) -> usize {
        let listed = self
            .driver
            .read(|wallet| Box::pin(async move { Ok(wallet.payee_activity().await?.len()) }));
        listed.await.unwrap()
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
async fn test_driver_request_kept_for_a_lost_dispatch_goes_once_with_a_later_flush() {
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
    // The read records the request and queues its message.
    p.driver.receive().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
    assert_eq!(p.requests().await, 2);
    p.driver.flush().await.unwrap();
    assert_eq!(p.payer_receives().await, [REQUEST]);
    p.driver.flush().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
}

#[tokio::test]
async fn test_driver_request_that_fails_never_goes() {
    let mut p = Payee::new().await;
    let payer = p.payer.identity();
    let too_long = p.driver.call(move |wallet| {
        let note = "a".repeat(20_000);
        let metadata = serde_json::Map::from_iter([("note".to_owned(), note.into())]);
        let draft = draft(amount("btc", "0.002")).with_metadata(metadata);
        Box::pin(async move { Ok(wallet.send_request(payer, draft).await?) })
    });
    assert_eq!(code(too_long.await), "message_too_large");
    p.driver.flush().await.unwrap();
    p.driver.receive().await.unwrap();
    assert!(p.payer_receives().await.is_empty());
    assert_eq!(p.requests().await, 1);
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
async fn test_driver_list_goes_by_itself_unless_it_is_only_queued() {
    let mut p = Payee::new().await;
    let payer = p.payer.identity();
    let published = p.driver.call(move |wallet| {
        Box::pin(async move { Ok(wallet.publish_list_to(payer, list("lnbc1one")).await?) })
    });
    published.await.unwrap();
    assert_eq!(p.payer_receives().await, [LIST]);

    let queued = p.driver.call(move |wallet| {
        let call = ListCall::Publish {
            recipient: payer,
            endpoints: list("lnbc1two"),
        };
        Box::pin(async move { Ok(wallet.queue_list(call).await?) })
    });
    queued.await.unwrap();
    assert!(p.payer_receives().await.is_empty());
    p.driver.flush().await.unwrap();
    assert_eq!(p.payer_receives().await, [LIST]);

    let withdrawn = p
        .driver
        .call(move |wallet| Box::pin(async move { Ok(wallet.withdraw_list_from(payer).await?) }));
    withdrawn.await.unwrap();
    assert_eq!(p.payer_receives().await, [LIST]);
}
