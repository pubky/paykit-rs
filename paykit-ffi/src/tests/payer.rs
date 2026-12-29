//! The one-time payer's calls, through the bindings.

use super::{
    method::Account,
    payee::{invalid, refused},
    signer,
    wallet::{
        configured_shop_seller, enrolled_payer, enrolled_wallet, receive, recorded_paid, run,
    },
    TestResult,
};
use crate::{
    Amount, NativeWallet, OneTimeRequestStatus, PayeePublicEndpoint, PaymentDecision,
    PaymentOptions, PaymentOutcome, PaymentResult, PublicFailureKind, RefusalKind, RuntimeTimer,
    WalletError, WalletHost, WalletScopes,
};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{AppScopes, Paykit, PaykitConfig, RequestDestination, RequestDraft};
use pubky_dispatch_client::{
    app::{AppConfig, LocalWrite, Publication},
    store::MemoryStore,
    transport::{BoxFuture, FirstSend, Request, Response, Transport, TransportError},
};
use pubky_dispatch_core::enc::zbase32_encode;
use pubky_dispatch_harness::{parties::Asking, Backend, World};
use pubky_dispatch_signer::Signer;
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
        payload_hash: vec![9; 32],
    };
    assert_eq!(
        format!("{endpoint:?}"),
        r#"PayeePublicEndpoint { app_id: [1, 2], identifier: "btc-lightning-bolt11", payload_bytes: 8 }"#
    );
}

#[test]
fn test_shown_destination_debug_shows_only_payload_length() {
    let shown = crate::ShownDestination {
        app_id: vec![1, 2],
        identifier: IDENTIFIER.into(),
        payload: "destin\u{e9}".into(),
        payload_hash: vec![9; 32],
        amount: btc("1"),
        confirmations: Vec::new(),
    };
    assert_eq!(
        format!("{shown:?}"),
        r#"ShownDestination { app_id: [1, 2], identifier: "btc-lightning-bolt11", payload_bytes: 8, confirmations: 0 }"#
    );
}

#[test]
fn test_payment_options_name_the_shown_destination_in_either_mode() {
    // Every payment by hand names what its user was shown, public or not (Paykit spec 8.1, 8.4).
    for public in [false, true] {
        let named = PaymentOptions {
            list_app: Some(vec![3; 16]),
            endpoint: Some(IDENTIFIER.into()),
            public_endpoints_confirmed: public,
            expected_payload_hash: Some(vec![5; 32]),
            expected_amount: Some(btc("1")),
            ..PaymentOptions::default()
        };
        let options = paykit_sdk::PayOptions::try_from(named).unwrap();
        assert_eq!(options.expected_amount, Some(btc("1").try_into().unwrap()));
        assert_eq!(options.expected_payload_hash, Some([5; 32]));
        assert_eq!(options.list_app, Some([3; 16]));
        assert_eq!(options.endpoint.unwrap().as_str(), IDENTIFIER);
    }
}

#[test]
fn test_payment_options_expected_amount_only_with_what_was_shown() {
    // The amount shown is named with the hash it was shown with, and only a public endpoint
    // may be named without one (Paykit spec 8.1, 8.4).
    let options = |hash: bool, amount: Option<&str>, public: bool| PaymentOptions {
        list_app: Some(vec![3; 16]),
        endpoint: Some(IDENTIFIER.into()),
        public_endpoints_confirmed: public,
        expected_payload_hash: hash.then(|| vec![5; 32]),
        expected_amount: amount.map(btc),
        ..PaymentOptions::default()
    };
    for (hash, amount) in [(true, None), (false, Some("1")), (true, Some("one"))] {
        invalid(
            paykit_sdk::PayOptions::try_from(options(hash, amount, false)),
            "expected amount",
        );
    }
    let public = paykit_sdk::PayOptions::try_from(options(true, None, true)).unwrap();
    assert_eq!(public.expected_amount, None);
}

#[test]
fn test_payment_options_hash_without_app_or_endpoint_invalid() {
    // A shown payload is one app's under one identifier (Paykit spec 8.4).
    for (list_app, endpoint) in [
        (None, Some(IDENTIFIER.to_owned())),
        (Some(vec![3; 16]), None),
    ] {
        let unpinned = PaymentOptions {
            list_app,
            endpoint,
            expected_payload_hash: Some(vec![5; 32]),
            ..PaymentOptions::default()
        };
        invalid(
            paykit_sdk::PayOptions::try_from(unpinned),
            "expected payload hash",
        );
    }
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

/// The one destination a preview listed.
fn only(
    mut shown: Vec<crate::ShownDestination>,
) -> Result<crate::ShownDestination, Box<dyn std::error::Error>> {
    match (shown.pop(), shown.is_empty()) {
        (Some(only), true) => Ok(only),
        _ => Err("the preview listed another number of destinations".into()),
    }
}

async fn received(wallet: &NativeWallet) -> TestResult {
    for _ in 0..8 {
        if !Box::pin(wallet.receive_and_look_up()).await?.more {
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
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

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
/// pays it, each paid once and recorded paid; previews show each destination, and a payment
/// naming one replaced since is refused; a payee the user blocked is shown with the block to
/// confirm, and paid with it. A payee whose Dispatch can't confirm its apps is
/// read only on the user's confirmation, an expired record is reported as the app's failure
/// (Paykit spec 4), and a method without a lookup is refused before anything is journaled.
async fn pay_without_request(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let scopes = WalletScopes {
        pay: true,
        manage_contacts: true,
        ..Default::default()
    };
    let (host, payer, app_id, _) = Box::pin(enrolled_wallet(
        world,
        root.path(),
        account.clone(),
        scopes,
        None,
    ))
    .await?;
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
        Box::pin(payer.pay_without_request(
            shop_id.clone(),
            Amount {
                asset: String::new(),
                value: "0.001".into(),
            },
            default(),
        ))
        .await,
        "amount",
    );
    let malformed_endpoint = PaymentOptions {
        endpoint: Some("no spaces".into()),
        ..default()
    };
    invalid(
        Box::pin(payer.pay_without_request(shop_id.clone(), btc("0.001"), malformed_endpoint))
            .await,
        "endpoint identifier",
    );
    let malformed_app = PaymentOptions {
        list_app: Some(vec![3; 15]),
        ..default()
    };
    invalid(
        Box::pin(payer.pay_without_request(shop_id.clone(), btc("0.001"), malformed_app)).await,
        "list app",
    );
    // Each case below pins the app and identifier, so it fails only its own check.
    let pinned = || PaymentOptions {
        list_app: Some(vec![3; 16]),
        endpoint: Some("btc-lightning-bolt11".into()),
        ..default()
    };
    let short_hash = PaymentOptions {
        public_endpoints_confirmed: true,
        expected_payload_hash: Some(vec![5; 31]),
        ..pinned()
    };
    invalid(
        Box::pin(payer.pay_without_request(shop_id.clone(), btc("0.001"), short_hash)).await,
        "expected payload hash",
    );
    // A reviewed payload is one app's under one identifier: bound without either, the
    // hash is refused, for a public endpoint or a list's (Paykit spec 8.4).
    for (public_endpoints_confirmed, list_app, endpoint) in [
        (true, None, Some("btc-lightning-bolt11".to_owned())),
        (true, Some(vec![3; 16]), None),
        (false, None, Some("btc-lightning-bolt11".to_owned())),
        (false, Some(vec![3; 16]), None),
    ] {
        let unpinned = PaymentOptions {
            public_endpoints_confirmed,
            list_app,
            endpoint,
            expected_payload_hash: Some(vec![5; 32]),
            ..default()
        };
        invalid(
            Box::pin(payer.pay_without_request(shop_id.clone(), btc("0.001"), unpinned)).await,
            "expected payload hash",
        );
    }
    // A preview lists every destination: naming one there is refused before the request or the
    // payee is looked up (Paykit spec 8.1).
    let unknown = || crate::RequestId {
        payee: shop_id.clone(),
        request_hash: vec![0; 32],
    };
    let named: [fn() -> PaymentOptions; 4] = [
        || PaymentOptions {
            list_app: Some(vec![3; 16]),
            ..PaymentOptions::default()
        },
        || PaymentOptions {
            endpoint: Some(IDENTIFIER.into()),
            ..PaymentOptions::default()
        },
        || PaymentOptions {
            expected_payload_hash: Some(vec![5; 32]),
            ..PaymentOptions::default()
        },
        || PaymentOptions {
            expected_amount: Some(btc("1")),
            ..PaymentOptions::default()
        },
    ];
    let preview =
        |options| payer.contact_destination_preview(shop_id.clone(), btc("0.001"), options);
    for named in named {
        invalid(
            Box::pin(payer.request_destination_preview(unknown(), named())).await,
            "preview options",
        );
        invalid(Box::pin(preview(named())).await, "preview options");
    }
    invalid(
        Box::pin(payer.contact_destination_preview(vec![7; 31], btc("0.001"), default())).await,
        "payee identity",
    );
    invalid(
        Box::pin(payer.contact_destination_preview(shop_id.clone(), btc("one"), default())).await,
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
        Box::pin(preview(default())).await,
        "retry_later",
        "waiting_for_list",
    )?;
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
    let in_public = || PaymentOptions {
        public_endpoints_confirmed: true,
        ..PaymentOptions::default()
    };
    refused(
        Box::pin(preview(in_public())).await,
        "not_sent",
        "no_destination",
    )?;
    assert_eq!(calls(), 0);
    assert!(payer.payments().await?.is_empty());

    // The payee publishes a public endpoint, and the payer reads it from the payee's record.
    let identifier = PaymentEndpointIdentifier::new(IDENTIFIER)?;
    let publish = async |seller: &mut Paykit, payload: &str| -> TestResult {
        let offer = PaymentEndpointPayload::new(payload)?;
        let published = Box::pin(seller.set_public_endpoint(identifier.clone(), offer)).await?;
        assert!(matches!(published, Publication::Published));
        Ok(())
    };
    Box::pin(publish(&mut seller, "lnbc1reviewed")).await?;
    let listed = Box::pin(payer.payee_public_endpoints(shop_id.clone(), false)).await?;
    assert!(listed.failures.is_empty());
    assert_eq!(listed.endpoints.len(), 1);
    let reviewed = listed.endpoints[0].clone();
    assert_eq!(reviewed.app_id, seller.app_id());
    assert_eq!(reviewed.identifier, IDENTIFIER);
    assert_eq!(reviewed.payload, "lnbc1reviewed");
    assert_eq!(reviewed.payload_hash.len(), 32);

    // The public preview shows that endpoint with the members the payment names.
    let shown = only(Box::pin(preview(in_public())).await?)?;
    assert!(shown.confirmations.is_empty());
    assert_eq!(shown.app_id, reviewed.app_id);
    assert_eq!(shown.identifier, IDENTIFIER);
    assert_eq!(shown.payload_hash, reviewed.payload_hash);
    assert_eq!(shown.payload, "lnbc1reviewed");

    // A usable public endpoint changes nothing for a payment or a preview that didn't choose
    // it: they still wait for the payee's list, and nothing is paid or journaled (Paykit spec
    // 8.4).
    refused(
        Box::pin(preview(default())).await,
        "retry_later",
        "waiting_for_list",
    )?;
    refused(
        refusal(Box::pin(payment()).await),
        "retry_later",
        "waiting_for_list",
    )?;
    assert_eq!(calls(), 0);
    assert!(payer.payments().await?.is_empty());

    // The payee replaces the payload the user reviewed: the payment bound to that review is
    // refused before anything is paid or journaled (Paykit spec 8.4).
    Box::pin(publish(&mut seller, "lnbc1public")).await?;
    let chosen = |row: &PayeePublicEndpoint| PaymentOptions {
        endpoint: Some(row.identifier.clone()),
        list_app: Some(row.app_id.clone()),
        public_endpoints_confirmed: true,
        expected_payload_hash: Some(row.payload_hash.clone()),
        ..PaymentOptions::default()
    };
    refused(
        refusal(
            Box::pin(payer.pay_without_request(shop_id.clone(), btc("0.002"), chosen(&reviewed)))
                .await,
        ),
        "needs_user",
        "public_endpoint_changed",
    )?;
    assert_eq!(calls(), 0);
    assert!(payer.payments().await?.is_empty());

    // The host shows the current row; the payment the user then chooses pays it.
    let listed = Box::pin(payer.payee_public_endpoints(shop_id.clone(), false)).await?;
    assert_eq!(listed.endpoints.len(), 1);
    let current = listed.endpoints[0].clone();
    assert_eq!(current.payload, "lnbc1public");
    assert_ne!(current.payload_hash, reviewed.payload_hash);
    let public_attempt = paid(
        Box::pin(payer.pay_without_request(shop_id.clone(), btc("0.002"), chosen(&current)))
            .await?,
    )?;
    assert_eq!(calls(), 1);
    assert_eq!(
        account.handed(&public_attempt),
        Some(("btc".into(), "0.002".into(), "lnbc1public".into()))
    );

    // The payee shares its Private Payment List, and the private preview shows it. The payee
    // replaces it before the user pays: the payment naming what was shown is refused. The next
    // preview shows the current one, which the method would transfer another amount to: its
    // payment is refused with that transfer until the preview's confirmation is passed back
    // (Paykit spec 8.1, 8.4).
    Box::pin(receive(&mut seller)).await?;
    let share = async |seller: &mut Paykit, payload: &str| -> TestResult {
        let offer = paykit_lib::bodies::ListEndpoint {
            payload: PaymentEndpointPayload::new(payload)?,
            single_use: false,
        };
        Box::pin(seller.publish_list_to(buyer, BTreeMap::from([(identifier.clone(), offer)])))
            .await?;
        Box::pin(received(&payer)).await
    };
    let naming = |shown: &crate::ShownDestination| PaymentOptions {
        endpoint: Some(shown.identifier.clone()),
        list_app: Some(shown.app_id.clone()),
        expected_payload_hash: Some(shown.payload_hash.clone()),
        expected_amount: Some(shown.amount.clone()),
        ..PaymentOptions::default()
    };
    let named = |shown| payer.pay_without_request(shop_id.clone(), btc("0.001"), naming(shown));
    Box::pin(share(&mut seller, "lnbc1earlier")).await?;
    let earlier = only(Box::pin(preview(default())).await?)?;
    assert_eq!(earlier.payload, "lnbc1earlier");
    Box::pin(share(&mut seller, "lnbc1list")).await?;
    refused(
        refusal(Box::pin(named(&earlier)).await),
        "needs_user",
        "destination_changed",
    )?;
    assert_eq!(calls(), 1);
    *account.other_transfer.lock().unwrap() = Some(btc("0.003"));
    let shown = only(Box::pin(preview(default())).await?)?;
    assert_eq!(shown.app_id, seller.app_id());
    assert_eq!(shown.identifier, IDENTIFIER);
    assert_eq!(shown.payload, "lnbc1list");
    assert_eq!(shown.payload_hash.len(), 32);
    assert_eq!(
        (shown.amount.asset.as_str(), shown.amount.value.as_str()),
        ("btc", "0.003")
    );
    let [needed] = shown.confirmations.as_slice() else {
        return Err("the transfer is the one confirmation".into());
    };
    assert!(matches!(needed.kind(), RefusalKind::Transfer { .. }));
    let confirming = |options| PaymentOptions {
        confirmed_refusals: shown.confirmations.clone(),
        ..options
    };
    invalid(
        Box::pin(preview(confirming(default()))).await,
        "preview options",
    );
    refused(
        refusal(Box::pin(named(&shown)).await),
        "needs_user",
        "transfer",
    )?;
    assert_eq!(calls(), 1);
    let confirmed = confirming(naming(&shown));
    let list_attempt =
        paid(Box::pin(payer.pay_without_request(shop_id.clone(), btc("0.001"), confirmed)).await?)?;
    assert_eq!(calls(), 2);
    assert_eq!(
        account.handed(&list_attempt),
        Some(("btc".into(), "0.001".into(), "lnbc1list".into()))
    );
    let payments = payer.payments().await?;
    assert_eq!(payments.len(), 2);
    for (attempt, value) in [(&public_attempt, "0.002"), (&list_attempt, "0.001")] {
        let entry = payments
            .iter()
            .find(|entry| &entry.attempt_id == attempt)
            .ok_or("a payment is missing from the journal")?;
        assert_eq!(entry.payee, shop_id);
        assert!(entry.request_hash.is_none());
        assert_eq!(entry.endpoint, IDENTIFIER);
        assert_eq!(
            (entry.amount.asset.as_str(), entry.amount.value.as_str()),
            ("btc", value)
        );
        assert!(entry.paid_by_method);
        assert!(recorded_paid(entry));
    }

    // The user blocks the payee: the preview still shows the destination, with the block to
    // confirm beside the transfer. A preview takes neither confirmation; the payment is
    // refused without the block's and made with both, no unblock needed (Paykit spec 8.1).
    payer.block(shop_id.clone()).await?;
    let shown = only(Box::pin(preview(default())).await?)?;
    let [transfer, blocked] = shown.confirmations.as_slice() else {
        return Err("the transfer and the block are the confirmations".into());
    };
    assert!(matches!(transfer.kind(), RefusalKind::Transfer { .. }));
    assert!(matches!(blocked.kind(), RefusalKind::Blocked { .. }));
    let confirming = |confirmed: &[&Arc<crate::PaymentRefusal>], options| PaymentOptions {
        confirmed_refusals: confirmed
            .iter()
            .map(|refusal| Arc::clone(refusal))
            .collect(),
        ..options
    };
    invalid(
        Box::pin(preview(confirming(&[blocked], default()))).await,
        "preview options",
    );
    let pay = |options| payer.pay_without_request(shop_id.clone(), btc("0.001"), options);
    refused(
        refusal(Box::pin(pay(confirming(&[transfer], naming(&shown)))).await),
        "needs_user",
        "blocked",
    )?;
    assert_eq!(calls(), 2);
    paid(Box::pin(pay(confirming(&[transfer, blocked], naming(&shown)))).await?)?;
    assert_eq!(calls(), 3);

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
        history: host.history.clone(),
        store: host.store.clone(),
        rail,
        timer: host.timer.clone(),
        relays: host.relays,
        signer_turn: host.signer_turn.clone(),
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
        Box::pin(wallet.contact_destination_preview(shop_id.clone(), btc("0.001"), default()))
            .await,
        Err(WalletError::PaymentMethodWithoutLookup)
    ));
    assert!(matches!(
        Box::pin(wallet.pay_without_request(shop_id, btc("0.001"), default())).await,
        Err(WalletError::PaymentMethodWithoutLookup)
    ));
    assert_eq!(calls(), 3);
    assert_eq!(wallet.payments().await?.len(), 3);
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

/// An app of the shop, approved by the shop's `signer` as `name`, publishing its record and
/// joined on `host`'s rail.
async fn publishing_shop_app(
    world: &World,
    host: &WalletHost,
    signer: &mut Signer,
    name: &str,
) -> Result<Paykit, Box<dyn std::error::Error>> {
    let shop = world.identity("shop")?;
    let scopes = AppScopes::new().request().build()?;
    let names = scopes.scopes.iter().map(String::as_str).collect::<Vec<_>>();
    let asking = Asking::for_scopes(world.app_keys(&shop, name)?, &names)?;
    let review = signer.review(asking.request.signed(), &asking.auth)?;
    let approved = Box::pin(signer.approve(review)).await?;
    let mut app = Box::pin(Paykit::join(
        world.app_env(Arc::new(MemoryStore::new())),
        PaykitConfig::default().with_app(AppConfig {
            publishes_record: true,
            ..AppConfig::default()
        }),
        asking.join_request(shop.public(), &approved)?,
        host.rail.clone(),
        Arc::new(RuntimeTimer),
    ))
    .await?;
    signer.claim_delivered(&approved.request).await?;
    Box::pin(receive(&mut app)).await?;
    Ok(app)
}

/// Two apps of one payee publish the same Payment Endpoint Identifier, each its own payload
/// (Paykit spec 4). Without `list_app` the method is handed both by App ID and pays the first;
/// with `list_app` and `endpoint` from the `PayeePublicEndpoint` the user chose, that app is
/// paid even when its App ID sorts last.
async fn pays_the_chosen_app(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let (host, payer, _, _) = Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let mut signer = Box::pin(signer::serving(world, "shop")).await?;
    let mut first = Box::pin(publishing_shop_app(world, &host, &mut signer, "shop-a")).await?;
    let mut second = Box::pin(publishing_shop_app(world, &host, &mut signer, "shop-b")).await?;
    let identifier = PaymentEndpointIdentifier::new(IDENTIFIER)?;
    for (app, payload) in [(&mut first, "lnbc1a"), (&mut second, "lnbc1b")] {
        let offer = PaymentEndpointPayload::new(payload)?;
        let published = Box::pin(app.set_public_endpoint(identifier.clone(), offer)).await?;
        assert!(matches!(published, Publication::Published));
    }
    Box::pin(received(&payer)).await?;
    let shop_id: Vec<u8> = world.identity("shop")?.public().into();

    let listed = Box::pin(payer.payee_public_endpoints(shop_id.clone(), false)).await?;
    assert!(listed.failures.is_empty());
    assert_eq!(listed.endpoints.len(), 2, "{:?}", listed.endpoints);
    assert!(listed.endpoints.iter().all(|e| e.identifier == IDENTIFIER));
    let lowest = listed
        .endpoints
        .iter()
        .min_by(|a, b| a.app_id.cmp(&b.app_id))
        .ok_or("no endpoint")?;
    let chosen = listed
        .endpoints
        .iter()
        .max_by(|a, b| a.app_id.cmp(&b.app_id))
        .ok_or("no endpoint")?;
    assert_ne!(lowest.payload, chosen.payload);

    // Without `list_app`, the app whose App ID sorts first is paid.
    let unpinned = PaymentOptions {
        endpoint: Some(chosen.identifier.clone()),
        public_endpoints_confirmed: true,
        ..PaymentOptions::default()
    };
    let attempt =
        paid(Box::pin(payer.pay_without_request(shop_id.clone(), btc("0.001"), unpinned)).await?)?;
    assert_eq!(
        account.handed(&attempt).map(|(_, _, payload)| payload),
        Some(lowest.payload.clone())
    );

    // With `list_app` from the chosen row, that app is paid.
    let pinned = PaymentOptions {
        endpoint: Some(chosen.identifier.clone()),
        list_app: Some(chosen.app_id.clone()),
        public_endpoints_confirmed: true,
        ..PaymentOptions::default()
    };
    let attempt = paid(Box::pin(payer.pay_without_request(shop_id, btc("0.002"), pinned)).await?)?;
    assert_eq!(
        account.handed(&attempt),
        Some(("btc".into(), "0.002".into(), chosen.payload.clone()))
    );
    assert_eq!(account.count(), 2);
    payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_payer_pays_the_chosen_app_of_a_shared_identifier_on_scripted() {
    run(Backend::Scripted, pays_the_chosen_app);
}

#[test]
fn test_payer_pays_the_chosen_app_of_a_shared_identifier_on_service() {
    run(Backend::Service, pays_the_chosen_app);
}

/// A preview lists every destination the payment method can pay in the method's order, each
/// with its own confirmations; paying names the destination the user chose and requires its
/// own confirmation (Paykit spec 7.2 step 1, 8.1, 8.4).
async fn pays_the_second_previewed_destination(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(Account::open(root.path(), world.clock().clone()));
    let second_identifier = "btc-bitcoin-p2wpkh";
    *account.other_endpoint.lock().unwrap() = Some(second_identifier.into());
    let (host, payer, _, _) = Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let (shop, mut seller) =
        Box::pin(configured_shop_seller(world, &host, Default::default())).await?;
    let buyer = world.identity("buyer")?.public();
    Box::pin(receive(&mut seller)).await?;
    seller.app_mut().allow_connect(&buyer).await?;
    Box::pin(received(&payer)).await?;
    payer.allow_connect(shop.public().into()).await?;
    let shop_id: Vec<u8> = shop.public().into();
    let calls = || account.calls.load(Ordering::SeqCst);

    let endpoints = BTreeMap::from([
        (
            PaymentEndpointIdentifier::new(IDENTIFIER)?,
            paykit_lib::bodies::ListEndpoint {
                payload: PaymentEndpointPayload::new("lnbc1first")?,
                single_use: false,
            },
        ),
        (
            PaymentEndpointIdentifier::new(second_identifier)?,
            paykit_lib::bodies::ListEndpoint {
                payload: PaymentEndpointPayload::new("bc1qsecond")?,
                single_use: false,
            },
        ),
    ]);
    Box::pin(seller.publish_list_to(buyer, endpoints)).await?;
    Box::pin(received(&payer)).await?;

    *account.other_transfer.lock().unwrap() = Some(btc("0.003"));
    let shown = Box::pin(payer.contact_destination_preview(
        shop_id.clone(),
        btc("0.001"),
        PaymentOptions::default(),
    ))
    .await?;
    let [first, second] = shown.as_slice() else {
        return Err("the preview did not list two destinations".into());
    };
    assert_eq!(first.app_id, seller.app_id());
    assert_eq!(first.identifier, IDENTIFIER);
    assert_eq!(first.payload, "lnbc1first");
    assert_eq!(first.payload_hash.len(), 32);
    assert_eq!(
        (first.amount.asset.as_str(), first.amount.value.as_str()),
        ("btc", "0.003")
    );
    assert_eq!(second.app_id, seller.app_id());
    assert_eq!(second.identifier, second_identifier);
    assert_eq!(second.payload, "bc1qsecond");
    assert_eq!(second.payload_hash.len(), 32);
    assert_ne!(first.payload_hash, second.payload_hash);
    assert_eq!(
        (second.amount.asset.as_str(), second.amount.value.as_str()),
        ("btc", "0.003")
    );
    for destination in [first, second] {
        let [needed] = destination.confirmations.as_slice() else {
            return Err("the transfer is each destination's confirmation".into());
        };
        let RefusalKind::Transfer {
            payee,
            app_id,
            endpoint,
            payload_hash,
            requested,
            amount,
        } = needed.kind()
        else {
            return Err("expected a transfer confirmation".into());
        };
        assert_eq!(payee, shop_id);
        assert_eq!(app_id, destination.app_id);
        assert_eq!(endpoint, destination.identifier);
        assert_eq!(payload_hash, destination.payload_hash);
        assert_eq!(
            (requested.asset.as_str(), requested.value.as_str()),
            ("btc", "0.001")
        );
        let amount = amount.ok_or("missing transfer amount")?;
        assert_eq!(
            (amount.asset.as_str(), amount.value.as_str()),
            ("btc", "0.003")
        );
    }

    let naming = |shown: &crate::ShownDestination| PaymentOptions {
        endpoint: Some(shown.identifier.clone()),
        list_app: Some(shown.app_id.clone()),
        expected_payload_hash: Some(shown.payload_hash.clone()),
        expected_amount: Some(shown.amount.clone()),
        ..PaymentOptions::default()
    };
    let confirming = |shown: &crate::ShownDestination, options| PaymentOptions {
        confirmed_refusals: shown.confirmations.clone(),
        ..options
    };
    let pay = |options| payer.pay_without_request(shop_id.clone(), btc("0.001"), options);

    refused(
        refusal(Box::pin(pay(naming(second))).await),
        "needs_user",
        "transfer",
    )?;
    assert_eq!(calls(), 0);
    assert!(payer.payments().await?.is_empty());

    refused(
        refusal(Box::pin(pay(confirming(first, naming(second)))).await),
        "needs_user",
        "transfer",
    )?;
    assert_eq!(calls(), 0);
    assert!(payer.payments().await?.is_empty());

    let attempt = paid(Box::pin(pay(confirming(second, naming(second)))).await?)?;
    assert_eq!(calls(), 1);
    assert_eq!(account.count(), 1);
    assert_eq!(
        account.handed(&attempt),
        Some(("btc".into(), "0.001".into(), "bc1qsecond".into()))
    );
    let payments = payer.payments().await?;
    let [entry] = payments.as_slice() else {
        return Err("expected one payment in the journal".into());
    };
    assert_eq!(entry.attempt_id, attempt);
    assert_eq!(entry.payee, shop_id);
    assert!(entry.request_hash.is_none());
    assert_eq!(entry.endpoint, second_identifier);
    assert_eq!(
        (entry.amount.asset.as_str(), entry.amount.value.as_str()),
        ("btc", "0.001")
    );
    assert!(entry.paid_by_method);
    assert!(recorded_paid(entry));
    payer.shutdown().await?;
    Ok(())
}

/// Another of the buyer's wallets, which may pay from the account that `payer` pays from.
async fn another_wallet(
    world: &World,
    signer: &mut Signer,
    payer: &NativeWallet,
) -> Result<Arc<NativeWallet>, Box<dyn std::error::Error>> {
    let buyer = world.identity("buyer")?;
    let scopes = AppScopes::new().pay().build()?;
    let names = scopes.scopes.iter().map(String::as_str).collect::<Vec<_>>();
    let asking = Asking::for_scopes(world.app_keys(&buyer, "laptop")?, &names)?;
    let review = signer.review(asking.request.signed(), &asking.auth)?;
    let approval = Box::pin(signer.approve(review)).await?;
    let laptop = Box::pin(Paykit::join(
        world.app_env(Arc::new(MemoryStore::new())),
        Default::default(),
        asking.join_request(buyer.public(), &approval)?,
        payer.rail(),
        Arc::new(RuntimeTimer),
    ))
    .await?;
    signer.claim_delivered(&approval.request).await?;
    Ok(NativeWallet::opened(
        laptop,
        payer.rail(),
        crate::own_dispatch::OwnDispatch::over(world.transport()),
        payer.home.clone(),
        crate::relay::Relays::Loopback,
        None,
    )?)
}

/// A wallet holds the record of a payment without its receipt, which only its own copy of the
/// record has, as one restored after a provider loss may: each list, and the request by itself,
/// shows the seller's receipt.
async fn shows_the_receipt_that_only_a_copy_has(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Account::open(root.path(), world.clock().clone());
    let account = Arc::new(account);
    let (host, payer, _, mut signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let (shop, mut seller) =
        Box::pin(configured_shop_seller(world, &host, Default::default())).await?;
    let buyer = world.identity("buyer")?;
    Box::pin(receive(&mut seller)).await?;
    seller.app_mut().allow_connect(&buyer.public()).await?;
    Box::pin(received(&payer)).await?;
    payer.allow_connect(shop.public().into()).await?;
    let to = BTreeMap::from([(
        PaymentEndpointIdentifier::new(IDENTIFIER)?,
        PaymentEndpointPayload::new("lnbc1requested")?,
    )]);
    let amount = PaymentAmount {
        asset: Asset::new("btc")?,
        value: Decimal::new("7")?,
    };
    let reference = PaymentReference::new("order-1")?;
    let draft = RequestDraft::new(amount, reference, RequestDestination::Endpoints(to));
    let sent = Box::pin(seller.send_request(buyer.public(), draft)).await?;
    let request: crate::RequestId = sent.request.ok_or("no request was sent")?.into();
    Box::pin(received(&payer)).await?;
    let paying = payer.pay_request(request.clone(), PaymentOptions::default());
    paid(Box::pin(paying).await?)?;
    super::finish_sends(&payer).await?;
    let laptop = Box::pin(another_wallet(world, &mut signer, &payer)).await?;
    super::periods::receive(&laptop).await?;
    assert!(laptop.receipts().await?.entries.is_empty());

    Box::pin(receive(&mut seller)).await?;
    let sales = seller.payee_activity().await?;
    let [sale] = &sales[..] else {
        return Err("expected one sale".into());
    };
    let message = Box::pin(seller.confirm_payment(&sale.record))
        .await?
        .ok_or("missing receipt")?;
    Box::pin(seller.flush()).await?;
    Box::pin(received(&payer)).await?;
    let copies = payer.lend(async |app| app.app().protocol_scan("paykit", b"cp/").await);
    let copies: Vec<_> = copies
        .await??
        .into_iter()
        .map(|(key, value)| LocalWrite::Put { key, value })
        .collect();
    assert_eq!(copies.len(), 1);
    laptop
        .lend(async move |app| app.app_mut().protocol_commit("paykit", &copies).await)
        .await??;

    let receipts = [
        laptop.receipts().await?,
        laptop.request_receipts(request.clone()).await?,
    ];
    for receipts in receipts {
        assert!(receipts.complete);
        assert_eq!((receipts.left_out, receipts.not_loaded), (0, 0));
        let [receipt] = receipts.entries.as_slice() else {
            return Err("expected one receipt".into());
        };
        assert_eq!(receipt.message_id, message);
    }
    let requests = laptop.requests().await?;
    assert_eq!((requests.left_out, requests.not_loaded), (0, 0));
    let [listed] = requests.entries.as_slice() else {
        return Err("expected one request".into());
    };
    let alone = laptop.request(request).await?;
    for shown in [listed, &alone] {
        assert!(matches!(shown.status, OneTimeRequestStatus::Paid));
        let receipt = shown.receipt.as_ref().ok_or("missing receipt")?;
        assert_eq!(receipt.message_id, message);
    }
    assert_eq!(account.count(), 1);
    laptop.shutdown().await?;
    payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_payer_shows_the_receipt_that_only_a_copy_has() {
    run(Backend::Scripted, shows_the_receipt_that_only_a_copy_has);
}

/// The receipt of a payment without a request is read with every other one, in the wallet that
/// paid and in another of the identity's wallets, which has no such payment of its own and
/// answers only once it has listed the records (Paykit spec 6, 8.4).
async fn reads_the_receipt_of_an_unrequested_payment(world: &World) -> TestResult {
    let root = tempfile::tempdir()?;
    let account = Account::open(root.path(), world.clock().clone()).stating_payers();
    let account = Arc::new(account);
    *account.payer_answer.lock().unwrap() = Some(true);
    let (host, payer, _, mut signer) =
        Box::pin(enrolled_payer(world, root.path(), account.clone())).await?;
    let (shop, mut seller) =
        Box::pin(configured_shop_seller(world, &host, Default::default())).await?;
    let buyer = world.identity("buyer")?;
    Box::pin(receive(&mut seller)).await?;
    seller.app_mut().allow_connect(&buyer.public()).await?;
    Box::pin(received(&payer)).await?;
    payer.allow_connect(shop.public().into()).await?;
    let shop_id: Vec<u8> = shop.public().into();
    let list = BTreeMap::from([(
        PaymentEndpointIdentifier::new(IDENTIFIER)?,
        paykit_lib::bodies::ListEndpoint {
            payload: PaymentEndpointPayload::new("lnbc1unrequested")?,
            single_use: false,
        },
    )]);
    Box::pin(seller.publish_list_to(buyer.public(), list)).await?;
    Box::pin(received(&payer)).await?;
    let result = payer
        .pay_without_request(shop_id.clone(), btc("0.001"), PaymentOptions::default())
        .await?;
    let attempt = paid(result)?;
    assert!(payer.receipts().await?.entries.is_empty());
    super::finish_sends(&payer).await?;
    Box::pin(receive(&mut seller)).await?;
    let sales = seller.payee_activity().await?;
    let [sale] = &sales[..] else {
        return Err("expected one sale".into());
    };
    let message = Box::pin(seller.confirm_payment(&sale.record))
        .await?
        .ok_or("missing receipt")?;
    Box::pin(seller.flush()).await?;
    Box::pin(received(&payer)).await?;

    let shown = |receipts: crate::ReceiptList| -> TestResult {
        assert!(receipts.complete);
        let [receipt] = receipts.entries.as_slice() else {
            return Err("expected one receipt".into());
        };
        assert_eq!(receipt.message_id, message);
        assert_eq!(receipt.attempt_id, attempt);
        assert_eq!(receipt.payee, shop_id);
        assert!(receipt.request_hash.is_none() && receipt.period.is_none());
        Ok(())
    };
    shown(payer.receipts().await?)?;
    let other_request = crate::RequestId {
        payee: shop_id.clone(),
        request_hash: vec![0; 32],
    };
    let others = payer.request_receipts(other_request).await?;
    assert!(others.entries.is_empty());

    let laptop = Box::pin(another_wallet(world, &mut signer, &payer)).await?;
    let unlisted = laptop.receipts().await?;
    assert!(unlisted.entries.is_empty() && !unlisted.complete);
    assert!(!super::request_lists::same_lists(&laptop).await?.complete);
    super::periods::receive(&laptop).await?;
    assert!(laptop.payments().await?.is_empty());
    shown(laptop.receipts().await?)?;
    laptop.shutdown().await?;
    payer.shutdown().await?;
    Ok(())
}

#[test]
fn test_payer_reads_the_receipt_of_an_unrequested_payment_in_another_wallet() {
    for backend in [Backend::Scripted, Backend::Service] {
        run(backend, reads_the_receipt_of_an_unrequested_payment);
    }
}

#[test]
fn test_payer_pays_the_second_previewed_destination_on_scripted() {
    run(Backend::Scripted, pays_the_second_previewed_destination);
}

#[test]
fn test_payer_pays_the_second_previewed_destination_on_service() {
    run(Backend::Service, pays_the_second_previewed_destination);
}
