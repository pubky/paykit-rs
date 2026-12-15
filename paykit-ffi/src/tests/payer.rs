//! The one-time payer's calls, through the bindings.

use super::{
    method::Account,
    payee::{invalid, refused},
    wallet::{configured_shop_seller, enrolled_payer, receive, recorded_paid, run},
    TestResult,
};
use crate::{
    Amount, NativeWallet, PayeePublicEndpoint, PaymentDecision, PaymentOptions, PaymentOutcome,
    PaymentResult, PublicFailureKind, WalletError, WalletHost,
};
use paykit_lib::{PaymentEndpointIdentifier, PaymentEndpointPayload};
use paykit_sdk::PaykitConfig;
use pubky_dispatch_client::{
    app::{AppConfig, Publication},
    transport::{BoxFuture, FirstSend, Request, Response, Transport, TransportError},
};
use pubky_dispatch_core::enc::zbase32_encode;
use pubky_dispatch_harness::{Backend, World};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const IDENTIFIER: &str = "btc-lightning-bolt11";

fn btc(value: &str) -> Amount {
    Amount {
        asset: "btc".into(),
        value: value.into(),
    }
}

#[test]
fn test_payee_public_endpoint_debug_shows_only_payload_length() {
    let endpoint = PayeePublicEndpoint {
        app_id: vec![1, 2],
        identifier: IDENTIFIER.into(),
        payload: "destin\u{e9}".into(),
    };
    assert_eq!(
        format!("{endpoint:?}"),
        r#"PayeePublicEndpoint { app_id: [1, 2], identifier: "btc-lightning-bolt11", payload_bytes: 8 }"#
    );
}

/// The payment's refusal or failure as an error, for the refusal helpers.
fn refusal(result: Result<PaymentResult, WalletError>) -> Result<(), WalletError> {
    match result?.decision {
        PaymentDecision::Error { error } => Err(error),
        PaymentDecision::Outcome { .. } => Ok(()),
    }
}

/// The attempt ID of a payment the method paid, or why it wasn't.
fn paid(result: PaymentResult) -> Result<String, Box<dyn std::error::Error>> {
    assert!(result.public_failures.is_empty());
    match result.decision {
        PaymentDecision::Outcome {
            outcome: PaymentOutcome::Paid { attempt_id, .. },
        } => Ok(attempt_id),
        PaymentDecision::Outcome { .. } => Err("the payment was not paid".into()),
        PaymentDecision::Error { error } => Err(format!("the payment failed: {error:?}").into()),
    }
}

async fn received(wallet: &NativeWallet) -> TestResult {
    for _ in 0..8 {
        if !Box::pin(wallet.receive()).await?.more {
            return Ok(());
        }
    }
    Err("wallet did not finish its pages".into())
}

/// A Dispatch that, while `down`, fails the public reads of one identity's `identity.json`,
/// so a payer can't have it confirmed (Dispatch spec 4.3).
struct IdentityUnconfirmable {
    inner: Arc<dyn Transport>,
    identity: String,
    down: AtomicBool,
}

impl IdentityUnconfirmable {
    fn fails(&self, request: &Request) -> bool {
        self.down.load(Ordering::SeqCst)
            && request.method == "GET"
            && request.path_and_query.ends_with("/identity")
            && request.path_and_query.contains(&self.identity)
    }
}

impl Transport for IdentityUnconfirmable {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if self.fails(&request) {
            return Box::pin(async { Err(TransportError::Connect("injected offline".into())) });
        }
        self.inner.send(request)
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        if self.fails(&request) {
            return Box::pin(async { Err(TransportError::Connect("injected offline".into())) });
        }
        self.inner.send_before(request, first)
    }
}

/// A payment without a request (Paykit spec 8.4) through the bindings: malformed input is
/// refused before the wallet is reached, a payee with no list waits for one, a public payment
/// to a payee with no public endpoint has no destination, the payee's public endpoints read
/// and a public payment the user chose pays one, a payment to the shared Private Payment List
/// pays it, each paid once and recorded paid. A payee whose Dispatch can't confirm its apps is
/// read only on the user's confirmation, an expired record is reported as the app's failure
/// (Paykit spec 4), and a method without a lookup is refused before anything is journaled.
async fn pay_without_request(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, payer, app_id, _) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let publishing = PaykitConfig::default().with_app(AppConfig {
        publishes_record: true,
        ..AppConfig::default()
    });
    let (shop, mut seller) = Box::pin(configured_shop_seller(world, &host, publishing)).await?;
    let buyer = world.identity("buyer")?.public();
    Box::pin(receive(&mut seller)).await?;
    seller.app_mut().allow_connect(&buyer).await?;
    Box::pin(received(&payer)).await?;
    payer.allow_connect(shop.public().into()).await?;
    let shop_id: Vec<u8> = shop.public().into();
    let calls = || account.calls.load(Ordering::SeqCst);

    // Malformed caller input is refused before the wallet looks at anything.
    let default = PaymentOptions::default;
    invalid(
        Box::pin(payer.pay_without_request(vec![7; 31], btc("0.001"), default())).await,
        "payee identity",
    );
    invalid(
        Box::pin(payer.pay_without_request(shop_id.clone(), btc("one"), default())).await,
        "amount",
    );
    invalid(
        Box::pin(payer.payee_public_endpoints(vec![7; 33], false)).await,
        "payee identity",
    );

    // Before the payee shares a list the payment waits for one; the wallet never switches to
    // the public endpoints on its own (Paykit spec 8.4).
    let payment = || payer.pay_without_request(shop_id.clone(), btc("0.001"), default());
    refused(
        refusal(Box::pin(payment()).await),
        "retry_later",
        "waiting_for_list",
    )?;
    // A public payment to a payee that publishes no public endpoint has no destination.
    let public = || PaymentOptions {
        endpoint: Some(IDENTIFIER.into()),
        public_endpoints_confirmed: true,
        ..PaymentOptions::default()
    };
    let public_payment = || payer.pay_without_request(shop_id.clone(), btc("0.002"), public());
    let listed = Box::pin(payer.payee_public_endpoints(shop_id.clone(), false)).await?;
    assert!(listed.endpoints.is_empty());
    assert!(listed.failures.is_empty());
    refused(
        refusal(Box::pin(public_payment()).await),
        "not_sent",
        "no_destination",
    )?;
    assert_eq!(calls(), 0);
    assert!(payer.payments().await?.is_empty());

    // The payee publishes a public endpoint; the payer reads it from the payee's record, and
    // pays it once the user chose it.
    let identifier = PaymentEndpointIdentifier::new(IDENTIFIER)?;
    let offer = PaymentEndpointPayload::new("lnbc1public")?;
    let published = Box::pin(seller.set_public_endpoint(identifier.clone(), offer)).await?;
    assert!(matches!(published, Publication::Published));
    let listed = Box::pin(payer.payee_public_endpoints(shop_id.clone(), false)).await?;
    assert!(listed.failures.is_empty());
    assert_eq!(listed.endpoints.len(), 1);
    assert_eq!(listed.endpoints[0].app_id, seller.app_id());
    assert_eq!(listed.endpoints[0].identifier, IDENTIFIER);
    assert_eq!(listed.endpoints[0].payload, "lnbc1public");
    let public_attempt = paid(Box::pin(public_payment()).await?)?;
    assert_eq!(calls(), 1);
    assert_eq!(
        account.payload(&public_attempt).as_deref(),
        Some("lnbc1public")
    );

    // The payee shares its Private Payment List; a payment without a request pays it.
    Box::pin(seller.set_list_endpoints(BTreeMap::from([(
        identifier.clone(),
        PaymentEndpointPayload::new("lnbc1list")?,
    )])))
    .await?;
    Box::pin(receive(&mut seller)).await?;
    Box::pin(seller.publish_list_to(buyer)).await?;
    Box::pin(received(&payer)).await?;
    let list_attempt = paid(Box::pin(payment()).await?)?;
    assert_eq!(calls(), 2);
    assert_eq!(account.payload(&list_attempt).as_deref(), Some("lnbc1list"));
    let payments = payer.payments().await?;
    assert_eq!(payments.len(), 2);
    for attempt in [&public_attempt, &list_attempt] {
        let entry = payments
            .iter()
            .find(|entry| &entry.attempt_id == attempt)
            .ok_or("a payment is missing from the journal")?;
        assert_eq!(entry.payee, shop_id);
        assert!(entry.request_hash.is_none());
        assert_eq!(entry.endpoint, IDENTIFIER);
        assert!(recorded_paid(entry));
    }

    // The payee's Dispatch can't confirm its apps once the copy held is old: the read goes on
    // only on the user's confirmation (Dispatch spec 4.3).
    payer.shutdown().await?;
    let unconfirmable = Arc::new(IdentityUnconfirmable {
        inner: host.transport.clone(),
        identity: zbase32_encode(&shop.public()),
        down: AtomicBool::new(true),
    });
    let swapped = |transport: Arc<dyn Transport>, rail| WalletHost {
        config: host.config.clone(),
        clock: host.clock.clone(),
        transport,
        home: host.home.clone(),
        writer: host.writer.clone(),
        store: host.store.clone(),
        rail,
        timer: host.timer.clone(),
    };
    let offline = swapped(unconfirmable.clone(), host.rail.clone());
    world.advance_ms(11 * 60_000);
    let payer = offline.load(app_id.clone()).await?;
    refused(
        Box::pin(payer.payee_public_endpoints(shop_id.clone(), false)).await,
        "needs_user",
        "identity_unconfirmed",
    )?;
    let listed = Box::pin(payer.payee_public_endpoints(shop_id.clone(), true)).await?;
    assert!(listed.failures.is_empty());
    assert_eq!(listed.endpoints.len(), 1);
    assert_eq!(listed.endpoints[0].payload, "lnbc1public");

    // The payee's record expires: its app's endpoints are reported as its failure, and the
    // other apps' would still be offered (Paykit spec 4).
    unconfirmable.down.store(false, Ordering::SeqCst);
    let expires_at = world.now_ms() + 60_000;
    let offer = BTreeMap::from([(identifier, PaymentEndpointPayload::new("lnbc1later")?)]);
    let published = Box::pin(seller.set_public_endpoints(offer, Some(expires_at))).await?;
    assert!(matches!(published, Publication::Published));
    world.advance_ms(120_000);
    let listed = Box::pin(payer.payee_public_endpoints(shop_id.clone(), true)).await?;
    assert!(listed.endpoints.is_empty());
    assert_eq!(listed.failures.len(), 1);
    let failure = &listed.failures[0];
    assert_eq!(failure.app_id, seller.app_id());
    assert!(matches!(failure.kind, PublicFailureKind::Expired));
    assert!(
        failure.reason.starts_with("expired: "),
        "{}",
        failure.reason
    );

    // A method that can't look a payment up is refused before anything is journaled.
    payer.shutdown().await?;
    let without_history = swapped(
        host.transport.clone(),
        Arc::new(account.rail_without_history()),
    );
    let wallet = without_history.load(app_id).await?;
    assert!(matches!(
        Box::pin(wallet.pay_without_request(shop_id, btc("0.001"), default())).await,
        Err(WalletError::PaymentMethodWithoutLookup)
    ));
    assert_eq!(calls(), 2);
    assert_eq!(wallet.payments().await?.len(), 2);
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_payer_pays_without_a_request_on_scripted() {
    run(Backend::Scripted, pay_without_request);
}

#[test]
fn test_payer_pays_without_a_request_on_service() {
    run(Backend::Service, pay_without_request);
}
