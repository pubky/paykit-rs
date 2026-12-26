//! An enrolled shop for exercising the native host clients on the local Dispatch harness.
use crate::{
    fixture_relay::Relay, relay::Relays, Amount, EndpointSupport, HostRail, MethodDeclaration,
    PaymentMethod, RequestId, RuntimeTimer, WalletConfig, WalletError, WalletHost, WalletStore,
};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    PaymentReference,
};
use paykit_sdk::{AppScopes, Paykit, RequestDestination, RequestDraft, RequestRef};
use pubky_dispatch_client::{
    store::{MemoryStore, StateStore, StoreError},
    testing::TestIdentity,
    transport::{BoxFuture, FirstSend, Request, Response, Transport, TransportError},
};
use pubky_dispatch_core::{
    records::{AppRequest, AuthRequest},
    sig::SignedDoc,
};
use pubky_dispatch_harness::{parties::Asking, World};
use pubky_dispatch_signer::Signer;
use std::{
    collections::BTreeMap,
    error::Error,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Mutex;

use crate::fixture_signer as signer;

/// The reference push relay's registration URL (Dispatch wire 8.3). The checkout service
/// answers it itself, so the host programs' fake device tokens never reach the network.
const PUSH_RELAY_REGISTER: &str = "https://push.example/v1/register";

// Poll the in-process service on its own task, as a remote service would be. The host
// executor still runs the wallet and its actual protocol verifiers. It also stands in for the
// reference push relay.
struct CheckoutService {
    service: Arc<dyn Transport>,
    push_handles: AtomicU64,
}

impl CheckoutService {
    /// A push relay's `POST /v1/register` (Dispatch wire 8.3): a new handle, or a lasting
    /// `400 bad_request` for a device token starting with `refused-`.
    fn register_push(&self, request: &Request) -> Response {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let refused = body["device_token"]
            .as_str()
            .is_some_and(|token| token.starts_with("refused-"));
        let (status, body) = if refused {
            (400, serde_json::json!({ "code": "bad_request" }))
        } else {
            let n = self.push_handles.fetch_add(1, Ordering::Relaxed) + 1;
            (200, serde_json::json!({ "handle": format!("handle-{n}") }))
        };
        Response {
            status,
            headers: vec![],
            body: body.to_string().into_bytes(),
        }
    }
}

impl Transport for CheckoutService {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.service.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        if request.method == "POST" && request.url() == PUSH_RELAY_REGISTER {
            let response = self.register_push(&request);
            return Box::pin(async move { Ok(response) });
        }
        let service = self.service.clone();
        Box::pin(async move {
            tokio::spawn(async move { service.send(request).await })
                .await
                .expect("local checkout service stopped")
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        self.service.send_before(request, first)
    }
}

/// A local seller and independent approving signer, available with the test-wallet feature.
#[derive(uniffi::Object)]
pub struct CheckoutFixture {
    world: Mutex<Option<World>>,
    host: Arc<WalletHost>,
    method: Method,
    signer: Mutex<Signer>,
    seller: Mutex<Paykit>,
    buyer: [u8; 32],
    payee: [u8; 32],
}

impl CheckoutFixture {
    async fn open(
        store: Arc<dyn WalletStore>,
        method: Method,
        config: paykit_sdk::PaykitConfig,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        let world = crate::fixture_service::start()?;
        let buyer = world.identity("buyer")?.public();
        let owner = world.identity("shop")?;
        let signer = Box::pin(signer::serving(&world, "buyer")).await?;
        let mut issuer = Box::pin(signer::serving(&world, "shop")).await?;
        let rail = Arc::new(device_rail(&method));
        let host = Arc::new(WalletHost {
            config,
            clock: world.clock().clone(),
            transport: Arc::new(CheckoutService {
                service: world.transport(),
                push_handles: AtomicU64::new(0),
            }),
            home: world.files().clone(),
            writer: world.files().clone(),
            history: world.files().clone(),
            store,
            rail: rail.clone(),
            timer: Arc::new(RuntimeTimer),
            relays: Relays::Loopback,
            signer_turn: Arc::default(),
        });
        // The shop sells, pays the requests a payee wallet sends it, and proposes Allowances
        // in either role (Paykit spec 3.1).
        let scopes = AppScopes::new().request().allowance_execute().build()?;
        let names: Vec<_> = scopes.scopes.iter().map(String::as_str).collect();
        let asking = Asking::for_scopes(world.app_keys(&owner, "wallet")?, &names)?;
        let review = issuer.review(asking.request.signed(), &asking.auth)?;
        let approval = Box::pin(issuer.approve(review)).await?;
        // The shop publishes its record when the wallet under test does (Paykit spec 4).
        let mut shop = paykit_sdk::PaykitConfig::default();
        shop.app.publishes_record = host.config.app.publishes_record;
        let mut seller = Box::pin(Paykit::join(
            world.app_env(Arc::new(MemoryStore::new())),
            shop,
            asking.join_request(owner.public(), &approval)?,
            rail,
            Arc::new(RuntimeTimer),
        ))
        .await?;
        issuer.claim_delivered(&approval.request).await?;
        Box::pin(seller.allow_connect(&buyer)).await?;
        // The shop lists its records and its deny list before it sends (Paykit spec 3.1, 6).
        Box::pin(shop_listed(&mut seller)).await?;
        Ok(Arc::new(Self {
            world: Mutex::new(Some(world)),
            host,
            method,
            signer: Mutex::new(signer),
            seller: Mutex::new(seller),
            buyer,
            payee: owner.public(),
        }))
    }

    async fn approve_request(
        &self,
        signed: &[u8],
        secret: [u8; 32],
    ) -> Result<Vec<u8>, Box<dyn Error>> {
        let document: SignedDoc = serde_json::from_slice(signed)?;
        let request = AppRequest::verify(&document)?;
        let auth = AuthRequest {
            client_id: request.body().client_id.clone(),
            client_key: request.body().client_key,
            caps: request.body().caps.clone(),
            secret,
        };
        let mut signer = self.signer.lock().await;
        let reviewed = signer.review(&document, &auth)?;
        let approved = Box::pin(signer.approve(reviewed)).await?;
        Ok(approved.claim)
    }
}

// The harness signer and service changes use local futures. Keep them on a native worker
// while Swift and Kotlin drive the regular Send wallet API and their own method callbacks.
async fn harness<T: Send + 'static>(
    operation: impl AsyncFnOnce() -> Result<T, WalletError> + Send + 'static,
) -> Result<T, WalletError> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || runtime.block_on(operation()))
        .await
        .map_err(|_| WalletError::invalid("local checkout worker"))?
}

/// How long the test wallets wait for the host's `pay` before recording it as possibly sent.
const TEST_PAY_LIMIT: Duration = Duration::from_secs(2);

/// Each test device keeps its own record of payments in flight, as separate devices do.
fn device_rail(method: &Method) -> HostRail {
    HostRail::new(
        method.method.clone(),
        method.declaration.clone(),
        method.endpoints.clone(),
    )
    .with_pay_limit(TEST_PAY_LIMIT)
    .with_own_flights()
}

/// The host's payment method and the data it declares with it.
struct Method {
    method: Arc<dyn PaymentMethod>,
    declaration: MethodDeclaration,
    endpoints: Vec<crate::method::SupportedEndpoint>,
}

fn invoice() -> paykit_lib::Result<RequestDraft> {
    Ok(RequestDraft::new(
        PaymentAmount {
            asset: Asset::new("btc")?,
            value: Decimal::new("7")?,
        },
        PaymentReference::new("checkout-7")?,
        RequestDestination::Endpoints(BTreeMap::from([(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11")?,
            PaymentEndpointPayload::new("lnbc1checkout")?,
        )])),
    ))
}

/// Enroll a local shop and use the supplied foreign store and method on the buyer's wallet,
/// with the declaration and endpoints the host would give `WalletHost`.
#[uniffi::export(default(config = None))]
pub async fn enrolled_test_checkout(
    store: Arc<dyn WalletStore>,
    method: Arc<dyn PaymentMethod>,
    declaration: MethodDeclaration,
    endpoints: Vec<EndpointSupport>,
    config: Option<WalletConfig>,
) -> Result<Arc<CheckoutFixture>, WalletError> {
    let config = config
        .map(paykit_sdk::PaykitConfig::try_from)
        .transpose()?
        .unwrap_or_default();
    let method = Method {
        method,
        declaration,
        endpoints: crate::environment::supported_endpoints(endpoints)?,
    };
    crate::runtime::run(move || async move {
        harness(async move || {
            CheckoutFixture::open(store, method, config)
                .await
                .map_err(|_| WalletError::invalid("test checkout setup"))
        })
        .await
    })
    .await
}

#[uniffi::export]
impl CheckoutFixture {
    /// Use the original SDK wallet and host callbacks with the local test services.
    pub fn host(&self) -> Arc<WalletHost> {
        self.host.clone()
    }
    /// Open a second device's store against the same enrolled services and payment account.
    pub fn host_for_store(&self, store: Arc<dyn WalletStore>) -> Arc<WalletHost> {
        Arc::new(WalletHost {
            config: self.host.config.clone(),
            clock: self.host.clock.clone(),
            transport: self.host.transport.clone(),
            home: self.host.home.clone(),
            writer: self.host.writer.clone(),
            history: self.host.history.clone(),
            // Another device: the host's calls in progress on this one are not its own.
            rail: Arc::new(device_rail(&self.method)),
            timer: self.host.timer.clone(),
            relays: self.host.relays,
            signer_turn: Arc::default(),
            store,
        })
    }

    /// Start another identity, whose key the host holds, for a wallet kept in `store` that isn't
    /// enrolled yet, and an app that asks to join the identity over a sign-in relay.
    pub async fn app_approval(
        self: Arc<Self>,
        store: Arc<dyn WalletStore>,
    ) -> Result<Arc<AppApprovalFixture>, WalletError> {
        crate::runtime::run(move || async move {
            harness(async move || {
                AppApprovalFixture::open(self, store)
                    .await
                    .map_err(|_| WalletError::invalid("test app approval setup"))
            })
            .await
        })
        .await
    }

    /// Let the current device rotate its receive key on its next ordinary foreground read.
    pub async fn pass_rotation_interval(self: Arc<Self>) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            let world = self.world.lock().await;
            let world = world
                .as_ref()
                .ok_or(WalletError::invalid("test service closed"))?;
            world.advance_ms(pubky_dispatch_client::app::DEFAULT_ROTATION_MS + 1);
            Ok(())
        })
        .await
    }
    /// The identity that signs the buyer's enrollment.
    pub fn identity(&self) -> Vec<u8> {
        self.buyer.into()
    }
    /// The test services' clock now, in Unix milliseconds, which a host's test payment
    /// method dates its payments by.
    pub fn now_ms(&self) -> u64 {
        self.host.clock.now_ms()
    }
    /// The identity of the enrolled shop.
    pub fn payee(&self) -> Vec<u8> {
        self.payee.into()
    }
    /// The SDK's pre-loss acceptance and confirmed withdrawal, projected for the host enum check.
    pub fn allowance_recovery_notice_kinds(&self) -> Vec<crate::WalletNoticeKind> {
        use paykit_sdk::NoticeKind::{AllowanceAcceptanceBeforeLoss, AllowanceWithdrawalConfirmed};
        vec![
            AllowanceAcceptanceBeforeLoss.into(),
            AllowanceWithdrawalConfirmed.into(),
        ]
    }
    /// Approve the actual host request using the independent signer.
    pub async fn approve(
        self: Arc<Self>,
        request: Vec<u8>,
        secret: Vec<u8>,
    ) -> Result<Vec<u8>, WalletError> {
        crate::runtime::run(move || async move {
            let secret = crate::fixed(secret, "test authentication secret")?;
            harness(async move || {
                self.approve_request(&request, secret)
                    .await
                    .map_err(|_| WalletError::ApprovalRefused)
            })
            .await
        })
        .await
    }
    /// Restore the shop with one Private Payment List whose delivery is unknown (Paykit spec 8.4.1, 9).
    pub async fn restored_list_seller(
        self: Arc<Self>,
    ) -> Result<Arc<crate::NativeWallet>, WalletError> {
        crate::runtime::run(move || async move {
            let (id, backup) = {
                let mut shop = self.seller.lock().await;
                (shop.app_id(), shop.backup().await?.to_bytes()?)
            };
            let world = self.world.lock().await;
            let world = world
                .as_ref()
                .ok_or_else(|| WalletError::invalid("test service closed"))?;
            Box::pin(crate::lists::restored_list_seller(
                world,
                &self.host,
                id.into(),
                backup,
                self.buyer,
            ))
            .await
        })
        .await
    }
    /// Wait until the enrolled service actually holds the payer's long feed read.
    pub async fn wait_for_held_feed(self: Arc<Self>) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let held = self
                        .world
                        .lock()
                        .await
                        .as_ref()
                        .ok_or(WalletError::invalid("test service closed"))?
                        .held_reads();
                    if held > 0 {
                        return Ok(());
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .map_err(|_| WalletError::invalid("service did not hold the feed read"))?
        })
        .await
    }

    /// Send a seven-unit signed checkout from the shop after the buyer admits its conversation.
    pub async fn send_checkout(self: Arc<Self>) -> Result<RequestId, WalletError> {
        crate::runtime::run(move || async move {
            let mut seller = self.seller.lock().await;
            let draft = invoice().map_err(paykit_sdk::PaykitError::from)?;
            let sent = Box::pin(seller.send_request(self.buyer, draft)).await?;
            Box::pin(shop_sends(&mut seller)).await?;
            Ok(sent
                .request
                .ok_or(WalletError::invalid("signed test checkout"))?
                .into())
        })
        .await
    }
    /// Send a daily recurring seven-unit checkout from the shop, its first period starting now
    /// (Paykit spec 8.2, Paykit wire 4.4).
    pub async fn send_recurring_checkout(self: Arc<Self>) -> Result<RequestId, WalletError> {
        use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
        crate::runtime::run(move || async move {
            let start = self.host.clock.now_ms();
            let terms = AnchoredRule::new(start, 1, Unit::Day)
                .and_then(|rule| Recurrence::new(rule, start, None))
                .map_err(paykit_sdk::PaykitError::from)?;
            let draft = invoice()
                .map_err(paykit_sdk::PaykitError::from)?
                .with_recurrence(terms);
            let mut seller = self.seller.lock().await;
            let sent = Box::pin(seller.send_request(self.buyer, draft)).await?;
            Box::pin(shop_sends(&mut seller)).await?;
            Ok(sent
                .request
                .ok_or(WalletError::invalid("signed recurring checkout"))?
                .into())
        })
        .await
    }
    /// Have the shop publish its checkout endpoint as a public Payment Endpoint (Paykit spec 4),
    /// which it can when `config` has `publishes_record`.
    pub async fn publish_checkout_endpoint(self: Arc<Self>) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            let identifier = PaymentEndpointIdentifier::new("btc-lightning-bolt11")
                .map_err(paykit_sdk::PaykitError::from)?;
            let payload = PaymentEndpointPayload::new("lnbc1checkout")
                .map_err(paykit_sdk::PaykitError::from)?;
            let mut seller = self.seller.lock().await;
            Box::pin(seller.set_public_endpoint(identifier, payload)).await?;
            Ok(())
        })
        .await
    }
    /// Have the enrolled seller verify the original payer proof and issue its signed receipt.
    pub async fn confirm_payment(
        self: Arc<Self>,
        request: RequestId,
    ) -> Result<String, WalletError> {
        crate::runtime::run(move || async move {
            let request: RequestRef = request.try_into()?;
            let mut seller = self.seller.lock().await;
            Box::pin(shop_listed(&mut seller)).await?;
            let found = seller
                .payee_activity()
                .await?
                .entries
                .into_iter()
                .find(|entry| {
                    entry.payer == self.buyer
                        && entry.request_hash == Some(request.request_hash)
                        && request.payee == self.payee
                });
            let entry = found.ok_or(WalletError::invalid("original payer proof"))?;
            let receipt = Box::pin(seller.confirm_payment(&entry.record)).await?;
            Box::pin(shop_sends(&mut seller)).await?;
            receipt.ok_or(WalletError::invalid("original seller receipt"))
        })
        .await
    }
    /// Have the shop pay a request the buyer's wallet sent it, through the host's payment
    /// method, so the buyer's wallet holds the proof as the payee (Paykit spec 7.2, 8.1).
    pub async fn pay_request(self: Arc<Self>, request: RequestId) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            let request: RequestRef = request.try_into()?;
            let mut seller = self.seller.lock().await;
            Box::pin(shop_holds(&mut seller, &request)).await?;
            let outcome = Box::pin(seller.pay_request(&request, Default::default()))
                .await
                .outcome?;
            Box::pin(shop_sends(&mut seller)).await?;
            shop_paid(outcome)
        })
        .await
    }
    /// Have the shop accept a recurring request the buyer's wallet sent it and pay `period`
    /// through the host's payment method (Paykit spec 8.2).
    pub async fn pay_period(
        self: Arc<Self>,
        request: RequestId,
        period: crate::BillingPeriod,
    ) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            let request: RequestRef = request.try_into()?;
            let period = paykit_lib::periods::PeriodRef {
                starts_at: period.starts_at,
                ends_at: period.ends_at,
            };
            let mut seller = self.seller.lock().await;
            Box::pin(shop_holds(&mut seller, &request)).await?;
            Box::pin(seller.accept_subscription(&request)).await?;
            let outcome = Box::pin(seller.pay_period(&request, &period, Default::default()))
                .await
                .outcome?;
            Box::pin(shop_sends(&mut seller)).await?;
            shop_paid(outcome)
        })
        .await
    }
    /// Have the shop propose an Allowance in which the buyer takes `role`: the shop pays the
    /// buyer when the buyer is allowee, and is paid when it is allower. Return the Allowance
    /// ID (Paykit spec 8.3.1).
    pub async fn propose_allowance(
        self: Arc<Self>,
        role: crate::AllowanceRole,
    ) -> Result<String, WalletError> {
        crate::runtime::run(move || async move {
            let terms = paykit_lib::allowances::AllowanceTerms::from_json(&serde_json::json!({
                "asset": "btc",
                "per_payment_amount": {"minimum": "0.01", "maximum": "2.00"},
                "period_limits": [{
                    "amount_limit": null,
                    "payment_count_limit": 3,
                    "period": {"kind": "rolling", "every": 1, "unit": "week"},
                }],
                "lifetime_amount_limit": "10.0",
                "active_from": null,
                "expires_at": null,
                "allowed_payment_endpoint_identifiers": ["btc-lightning-bolt11"],
            }))
            .map_err(paykit_sdk::PaykitError::from)?;
            let mut seller = self.seller.lock().await;
            // What the shop received since its last read is listed first (Paykit spec 6).
            Box::pin(shop_listed(&mut seller)).await?;
            let sent = match role {
                crate::AllowanceRole::Allower => {
                    Box::pin(seller.propose_allowance(
                        self.buyer,
                        paykit_sdk::AllowanceRole::Allowee,
                        terms,
                    ))
                    .await?
                }
                crate::AllowanceRole::Allowee => {
                    Box::pin(seller.propose_executable_allowance(
                        self.buyer,
                        terms,
                        paykit_sdk::UserConfirmed::new(),
                    ))
                    .await?
                }
                crate::AllowanceRole::Other => return Err(WalletError::invalid("role")),
            };
            Box::pin(shop_sends(&mut seller)).await?;
            Ok(sent.allowance_id.as_str().into())
        })
        .await
    }
    /// Withhold or reattach the actual enrolled payer account at its provider for signed recovery notices.
    pub async fn set_account_missing(self: Arc<Self>, missing: bool) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            harness(async move || {
                let world = self.world.lock().await;
                let world = world
                    .as_ref()
                    .ok_or(WalletError::invalid("test service closed"))?;
                let buyer = world
                    .identity("buyer")
                    .map_err(|_| WalletError::invalid("test payer"))?;
                Box::pin(world.set_account_missing("https://buyer.payments.test", &buyer, missing))
                    .await
                    .map_err(|_| WalletError::invalid("test service account"))
            })
            .await
        })
        .await
    }

    /// Seed the same observed divergent-write marker used in the SDK's checkout tests.
    /// The wallet must be closed so this fixture can acquire its own protected writer.
    pub async fn mark_divergent(
        self: Arc<Self>,
        app_id: Vec<u8>,
        record: Vec<u8>,
    ) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            let app_id = crate::fixed(app_id, "test app ID")?;
            let record: [u8; 32] = crate::fixed(record, "test record key")?;
            let namespace = pubky_dispatch_client::store::client_namespace(&app_id);
            let session =
                crate::WalletStoreSession::open(self.host.store.clone(), namespace.clone()).await?;
            let owner = session.ownership.clone();
            let result = show_divergent(&session, namespace, &record).await;
            drop(session);
            owner.finish().await?;
            Ok(result?)
        })
        .await
    }

    /// Replace the buyer's lost provider through its enrolled identity signer. Leave
    /// the wallet's receive, reconciliation and user statements to the language caller.
    pub async fn replace_lost_provider(self: Arc<Self>, second: bool) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            harness(async move || {
                let world = self.world.lock().await;
                let world = world
                    .as_ref()
                    .ok_or(WalletError::invalid("test service closed"))?;
                let first = "https://recovered-buyer.payments.test";
                let (old, next) = if second {
                    (first, "https://next-buyer.payments.test")
                } else {
                    ("https://buyer.payments.test", first)
                };
                let buyer = world
                    .identity("buyer")
                    .map_err(|_| WalletError::invalid("test identity"))?;
                world.advance_ms(11 * 60_000);
                world
                    .set_account_missing(old, &buyer, true)
                    .await
                    .map_err(|_| WalletError::invalid("test lost service account"))?;
                world
                    .add_dispatch(next, &[&buyer])
                    .await
                    .map_err(|_| WalletError::invalid("test replacement service"))?;
                let mut signer = self.signer.lock().await;
                Box::pin(signer.declare_provider_loss(
                    next,
                    pubky_dispatch_signer::UserConfirmed::shown_and_confirmed(),
                ))
                .await
                .map_err(|_| WalletError::invalid("test provider loss declaration"))?;
                Box::pin(signer.end_staged_admission())
                    .await
                    .map_err(|_| WalletError::invalid("test admission"))?;
                Ok(())
            })
            .await
        })
        .await
    }

    /// Close both enrolled test services after the host shuts down its wallet.
    pub async fn finish(self: Arc<Self>) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            harness(async move || {
                if let Some(world) = self.world.lock().await.take() {
                    world
                        .close()
                        .await
                        .map_err(|_| WalletError::invalid("test service shutdown"))?;
                }
                Ok(())
            })
            .await
        })
        .await
    }
}

/// An identity whose key the host's wallet holds, and an app that asks to join it over a
/// sign-in relay (Dispatch spec 12.1; Dispatch wire 3.10.1).
#[derive(uniffi::Object)]
pub struct AppApprovalFixture {
    checkout: Arc<CheckoutFixture>,
    host: Arc<WalletHost>,
    identity: TestIdentity,
    app: Asking,
    relay: Arc<Relay>,
}

impl AppApprovalFixture {
    const ORIGIN: &str = "https://keeper.payments.test";

    async fn open(
        checkout: Arc<CheckoutFixture>,
        store: Arc<dyn WalletStore>,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        let (identity, app) = {
            let world = checkout.world.lock().await;
            let world = world.as_ref().ok_or("test service closed")?;
            let identity = world.identity("keeper")?;
            world.add_dispatch(Self::ORIGIN, &[&identity]).await?;
            let keys = world.app_keys(&identity, "books")?;
            let paths = ["/pub/pubky.app/profile.json"];
            let app = Asking::for_scopes_with_paths(keys, &["paykit_contacts"], &paths, [9; 32])?;
            (identity, app)
        };
        Ok(Arc::new(Self {
            host: checkout.host_for_store(store),
            relay: Relay::start()?,
            checkout,
            identity,
            app,
        }))
    }
}

#[uniffi::export]
impl AppApprovalFixture {
    /// The host of the identity's own wallet.
    pub fn host(&self) -> Arc<WalletHost> {
        self.host.clone()
    }
    /// The identity key the host keeps for its user.
    pub fn identity_secret(&self) -> Vec<u8> {
        self.identity.key().secret_bytes().into()
    }
    /// The Dispatch the identity uses.
    pub fn dispatch_origin(&self) -> String {
        Self::ORIGIN.into()
    }
    /// The sign-in link the app shows.
    pub fn link(&self) -> Result<String, WalletError> {
        self.relay
            .link(&self.app)
            .map_err(|_| WalletError::invalid("test sign-in link"))
    }
    /// The app reads its approval from the relay and joins the identity with it.
    pub async fn app_joins(self: Arc<Self>) -> Result<(), WalletError> {
        crate::runtime::run(move || async move {
            harness(async move || {
                let world = self.checkout.world.lock().await;
                let world = world
                    .as_ref()
                    .ok_or(WalletError::invalid("test service closed"))?;
                let (identity, rail) = (self.identity.public(), self.host.rail.clone());
                self.relay
                    .joins(world, &self.app, identity, rail)
                    .await
                    .map_err(|_| WalletError::invalid("test app join"))
            })
            .await
        })
        .await
    }
}

/// Make the requests the shop's calls left, as its host would: its messages, and the look-ups
/// of the senders it met ([`Paykit::work_due`]).
async fn shop_sends(seller: &mut Paykit) -> Result<(), WalletError> {
    while let Some(work) = seller.work_due().first().cloned() {
        let mut ask = seller.peer_step(&work, None).await?;
        while let Some(asked) = ask {
            let answer = asked.ask().await;
            ask = seller.peer_step(&work, Some(answer)).await?;
        }
    }
    Ok(())
}

/// Read the shop's feed until it is done and every record its scopes read is listed
/// (Paykit spec 6). A message whose sender is still looked up comes with the read after that.
async fn shop_listed(seller: &mut Paykit) -> Result<(), WalletError> {
    let mut looked_up = false;
    for _ in 0..8 {
        let summary = Box::pin(seller.receive(None)).await?;
        let awaited = !seller.work_due().is_empty();
        Box::pin(shop_sends(seller)).await?;
        if summary.report.more || summary.records_unlisted.is_some() {
            continue;
        }
        if !awaited || looked_up {
            return Ok(());
        }
        looked_up = true;
    }
    Err(WalletError::invalid("test shop listing"))
}

/// Read the shop's feed until it holds `request`.
async fn shop_holds(seller: &mut Paykit, request: &RequestRef) -> Result<(), WalletError> {
    for _ in 0..8 {
        Box::pin(shop_listed(seller)).await?;
        if seller
            .requests()
            .await?
            .entries
            .iter()
            .any(|r| &r.request == request)
        {
            return Ok(());
        }
    }
    Err(WalletError::invalid("request the test shop never received"))
}

/// The shop's payment settled; any other outcome fails the host test.
fn shop_paid(outcome: paykit_sdk::PayOutcome) -> Result<(), WalletError> {
    match outcome {
        paykit_sdk::PayOutcome::Paid { .. } => Ok(()),
        _ => Err(WalletError::invalid("test shop payment")),
    }
}

/// What the bindings make of a method's synchronous answers, for the host tests.
#[derive(uniffi::Record)]
pub struct MethodAnswers {
    /// The candidate IDs selected; `None` when `select_endpoints` threw.
    pub selected: Option<Vec<u32>>,
    /// The code the wallet reports for a thrown `select_endpoints`.
    pub selection_failure: Option<String>,
    /// The transfer amount read; `None` when `transfer` threw or can't tell.
    pub transfer_amount: Option<Amount>,
    /// The settlement ID read; `None` when `settlement_id` threw or found none.
    pub settlement_id: Option<Vec<u8>>,
}

/// What the wallet makes of each host callback that fails, as `<callback>=<answer>` lines, for
/// the host tests to check that a callback which dies, by any throw, answers as unknown and
/// never as success. Each async call is bounded, so one that never answers shows as
/// `no_answer`.
#[uniffi::export]
pub async fn test_callback_answers(
    store: Arc<dyn WalletStore>,
    home: Arc<dyn crate::WalletHomeserver>,
    method: Arc<dyn PaymentMethod>,
    grants: Arc<dyn crate::GrantApprover>,
) -> Result<Vec<String>, WalletError> {
    use crate::{runtime::host_call, GrantError, HomeserverError, MethodError, StorageError};
    fn stored<T>(answer: Result<T, StorageError>) -> &'static str {
        match answer {
            Ok(_) => "answered",
            Err(StorageError::Unknown) => "unknown",
            Err(_) => "refused",
        }
    }
    fn served<T>(answer: Option<Result<T, HomeserverError>>) -> &'static str {
        match answer {
            None => "no_answer",
            Some(Ok(_)) => "answered",
            Some(Err(HomeserverError::Unavailable)) => "unknown",
            Some(Err(_)) => "refused",
        }
    }
    let until = || tokio::time::Instant::now() + Duration::from_secs(2);
    crate::runtime::run(move || async move {
        let space = String::from("callback-check");
        let owner = vec![7; 32];
        let mut answers = vec![
            format!("store.get={}", stored(store.get(space.clone(), vec![1]))),
            format!(
                "store.scan={}",
                stored(store.scan(space.clone(), vec![1], None, 8))
            ),
            format!(
                "store.acquire={}",
                stored(store.acquire(space.clone(), owner.clone()))
            ),
            format!(
                "store.commit_if={}",
                stored(store.commit_if(space.clone(), owner.clone(), Vec::new()))
            ),
            format!("store.release={}", stored(store.release(space, owner))),
        ];
        let identity = vec![5; 32];
        let path = String::from("/pub/example");
        let (host, id, file) = (home.clone(), identity.clone(), path.clone());
        let call = async move { host.get(id, file, 2_000).await };
        answers.push(format!(
            "home.get={}",
            served(host_call(until(), call).await)
        ));
        let (host, id, file) = (home.clone(), identity.clone(), path.clone());
        let call = async move { host.put(id, file, vec![1]).await };
        answers.push(format!(
            "home.put={}",
            served(host_call(until(), call).await)
        ));
        let (host, id, file) = (home.clone(), identity.clone(), path.clone());
        let call = async move { host.delete(id, file).await };
        answers.push(format!(
            "home.delete={}",
            served(host_call(until(), call).await)
        ));
        let (host, id) = (home.clone(), identity.clone());
        let call = async move { host.list(id, path).await };
        answers.push(format!(
            "home.list={}",
            served(host_call(until(), call).await)
        ));
        let call = async move { home.session_is_current(identity).await };
        answers.push(format!(
            "home.session_is_current={}",
            served(host_call(until(), call).await)
        ));
        let payment = crate::MethodPayment {
            payer: vec![5; 32],
            payee: vec![6; 32],
            endpoint: "btc-lightning-bolt11".into(),
            payload: "lnbc1checkout".into(),
            amount: Amount {
                asset: "btc".into(),
                value: "7".into(),
            },
            attempt_id: "AAAAAAAAAAAAAAAAAAAAAA".into(),
            payment_reference: None,
            user_started: true,
            allowance_record_key: None,
        };
        // A `pay` that fails is possibly sent: the wallet keeps the attempt open and asks
        // the lookup later (Paykit spec 7.2).
        let host = method.clone();
        let call = async move { host.pay(payment).await };
        answers.push(format!(
            "method.pay={}",
            match host_call(until(), call).await {
                None => "no_answer",
                Some(Ok(_)) => "answered",
                Some(Err(error)) => match paykit_sdk::RailError::from(error) {
                    paykit_sdk::RailError::Unavailable(_) => "possibly_sent",
                    _ => "refused",
                },
            }
        ));
        let host = method.clone();
        let call = async move { host.payment("AAAAAAAAAAAAAAAAAAAAAA".into()).await };
        answers.push(format!(
            "method.payment={}",
            match host_call(until(), call).await {
                None => "no_answer",
                Some(Ok(_)) => "answered",
                Some(Err(MethodError::Unknown { .. })) => "unknown",
                Some(Err(_)) => "refused",
            }
        ));
        let unknown = |answer: Result<_, MethodError>| match answer {
            Ok(_) => "answered",
            Err(MethodError::Unknown { .. }) => "unknown",
            Err(_) => "refused",
        };
        let host = method.clone();
        let call = async move { host.allowance_history(vec![5; 32]).await };
        answers.push(format!(
            "method.allowance_history={}",
            match host_call(until(), call).await {
                None => "no_answer",
                Some(answer) => unknown(answer.map(|_| ())),
            }
        ));
        let proof = || crate::MethodProof {
            payer: vec![5; 32],
            payee: vec![6; 32],
            endpoint: "btc-lightning-bolt11".into(),
            payload: None,
            amount: Amount {
                asset: "btc".into(),
                value: "7".into(),
            },
            paid_for: crate::PaidFor::Request,
            attempt_id: "AAAAAAAAAAAAAAAAAAAAAA".into(),
            proof_json: b"{}".to_vec(),
        };
        let (host, checked) = (method.clone(), proof());
        let call = async move { host.verify(checked).await };
        answers.push(format!(
            "method.verify={}",
            match host_call(until(), call).await {
                None => "no_answer",
                Some(answer) => unknown(answer.map(|_| ())),
            }
        ));
        let call = async move { method.paid_by(proof(), vec![5; 32]).await };
        answers.push(format!(
            "method.paid_by={}",
            match host_call(until(), call).await {
                None => "no_answer",
                Some(answer) => unknown(answer.map(|_| ())),
            }
        ));
        let text = String::from("callback-check");
        let call = async move { grants.approve_grant(text.clone(), text.clone(), text).await };
        answers.push(format!(
            "grants.approve_grant={}",
            match host_call(until(), call).await {
                None => "no_answer",
                Some(Ok(())) => "answered",
                Some(Err(GrantError::Unknown)) => "unknown",
                Some(Err(GrantError::NotSent)) => "refused",
            }
        ));
        Ok(answers)
    })
    .await
}

/// Call `method`'s synchronous callbacks as Paykit does for the test checkout's endpoint,
/// with `proof_json` as the proof.
#[uniffi::export]
pub fn test_method_answers(
    method: Arc<dyn PaymentMethod>,
    declaration: MethodDeclaration,
    endpoints: Vec<EndpointSupport>,
    proof_json: Vec<u8>,
) -> Result<MethodAnswers, WalletError> {
    use paykit_sdk::{CandidateId, EndpointSource, PaidFor, PaymentEndpointCandidate, Rail};
    let rail = HostRail::new(
        method,
        declaration,
        crate::environment::supported_endpoints(endpoints)?,
    );
    let invalid = |_| WalletError::invalid("test checkout endpoint");
    let endpoint = PaymentEndpointIdentifier::new("btc-lightning-bolt11").map_err(invalid)?;
    let payload = PaymentEndpointPayload::new("lnbc1checkout").map_err(invalid)?;
    let amount = PaymentAmount {
        asset: Asset::new("btc").map_err(invalid)?,
        value: Decimal::new("7").map_err(invalid)?,
    };
    let candidate = PaymentEndpointCandidate::new(
        CandidateId::new(1),
        endpoint.clone(),
        payload.clone(),
        EndpointSource::PrivatePaymentList,
        PaidFor::Request,
    );
    let proof = serde_json::from_slice(&proof_json).map_err(|_| WalletError::invalid("proof"))?;
    let selection = rail.select_endpoints(&[candidate], Some(&amount));
    Ok(MethodAnswers {
        selected: selection
            .as_ref()
            .ok()
            .map(|s| s.payable.iter().map(|id| id.get()).collect()),
        selection_failure: selection.err().and_then(|error| {
            WalletError::from(paykit_sdk::PaykitError::Rail(error))
                .failure()
                .map(|failure| failure.code.clone())
        }),
        transfer_amount: rail
            .transfer(&endpoint, &payload, &amount)
            .amount
            .as_ref()
            .map(Amount::from),
        settlement_id: rail.settlement_id(&endpoint, &proof),
    })
}

/// Mark `record` divergent in the wallet's store and list it among those needing care, as the
/// Dispatch client does with a view that shows it so.
async fn show_divergent(
    session: &Arc<crate::WalletStoreSession>,
    namespace: String,
    record: &[u8; 32],
) -> Result<(), StoreError> {
    let name = pubky_dispatch_core::enc::b64(record);
    let held = Arc::clone(session);
    let index =
        tokio::task::spawn_blocking(move || held.scan(&namespace, b"recc/", None, u32::MAX))
            .await
            .map_err(|_| StoreError::Unknown)??;
    let collection = index
        .iter()
        .find_map(|(key, _)| {
            let key = std::str::from_utf8(key).ok()?;
            key.strip_prefix("recc/")?.strip_suffix(&format!("/{name}"))
        })
        .ok_or(StoreError::Corrupt)?;
    let list = format!("rcare/{collection}");
    let listed = format!("{list}/{name}");
    let row = |value: serde_json::Value| {
        let version = pubky_dispatch_client::app::SCHEMA_VERSION;
        serde_json::json!({ "v": version, "d": value })
            .to_string()
            .into_bytes()
    };
    session
        .put(
            format!("rcdiv/{name}").as_bytes(),
            row(serde_json::Value::Null),
        )
        .await?;
    if session.get(listed.as_bytes()).await?.is_some() {
        return Ok(());
    }
    let count = match session.get(list.as_bytes()).await? {
        None => 0,
        Some(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|count| count["d"].as_u64())
            .ok_or(StoreError::Corrupt)?,
    };
    session
        .put(listed.as_bytes(), row(serde_json::Value::Null))
        .await?;
    session.put(list.as_bytes(), row((count + 1).into())).await
}

/// A wallet error whose SDK refusal quotes `text`, as one quoting the Dispatch's own message
/// does, for the host tests to check that none of it leaves the bindings.
#[uniffi::export]
pub fn test_outside_text_error(text: String) -> Result<(), WalletError> {
    Err(paykit_sdk::PaykitError::Refused(paykit_sdk::Refusal::DispatchUnavailable(text)).into())
}
