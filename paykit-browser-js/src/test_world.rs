//! A wallet with a Payment Request to pay, at the Dispatch client's scripted Dispatch, for the
//! tests that need the SDK's own wallet. It builds on every target.

use std::collections::BTreeMap;
#[cfg(not(target_arch = "wasm32"))]
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use paykit_lib::bodies::Conversion;
use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
use paykit_lib::scopes::{keyed_scopes, PAYKIT_SCOPE_NAMES};
use paykit_lib::Rate;
use paykit_sdk::rail::FakeRail;
#[cfg(target_arch = "wasm32")]
use paykit_sdk::Resolution;
use paykit_sdk::{
    AppEnv, AppScopes, AttemptId, Paykit, PaykitConfig, PaymentAmount, PaymentDoubt,
    PaymentEndpointIdentifier, PaymentEndpointPayload, PaymentReference, Rail, ReceiptDetails,
    Refusal, RequestDestination, RequestDraft, RequestRef, RequestedScopes, Timer,
};
#[cfg(not(target_arch = "wasm32"))]
use paykit_sdk::{PayOptions, PayResult, PaymentMode, RequestStatus, UnrequestedPayment};
#[cfg(not(target_arch = "wasm32"))]
use pubky_dispatch_client::app::EventId;
#[cfg(target_arch = "wasm32")]
use pubky_dispatch_client::app::DOC_CACHE_MS;
use pubky_dispatch_client::app::{AppConfig, AppEvent, UserConfirmed};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::{Fault, FaultStore, MemoryStore};
#[cfg(not(target_arch = "wasm32"))]
use pubky_dispatch_client::testing::ScriptedDispatch;
use pubky_dispatch_client::testing::{
    AppSpec, ProtocolSpec, Router, Seeds, TestHomeserver, TestIdentity, TestSigner, START_MS,
};
use pubky_dispatch_core::records::{
    AppCert, AppCertBody, AppRequest, Approval, ApprovalClaim, AuthRequest, ListedApp, RemovedApp,
    DEFAULT_CERT_LIFETIME_MS,
};
use serde_json::{Map, Value};

use crate::driver::Driver;
#[cfg(not(target_arch = "wasm32"))]
use crate::error::WalletError;
use crate::input;
use crate::own_dispatch::OwnDispatch;
#[cfg(not(target_arch = "wasm32"))]
use crate::testing::{NoWait, TestRuntime};

const DAY_MS: u64 = 86_400_000;

/// The kinds of a request, and of its rejection.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const REQUEST: &str = "paykit.payment_request";
pub(crate) const REJECTION: &str = "paykit.payment_request_rejection";

/// The endpoint the request is paid to.
pub(crate) const BOLT11: &str = "btc-lightning-bolt11";
pub(crate) const PAYLOAD: &str = "lnbc1invoice";
/// The one public endpoint of the payee, once it publishes it ([`World::ask_for_any_endpoint`]).
#[cfg(target_arch = "wasm32")]
pub(crate) const PUBLIC_PAYLOAD: &str = "lnbc1public";

/// What a signer knows of Paykit: the scopes an approval carries keys for.
pub(crate) fn paykit_spec() -> ProtocolSpec {
    ProtocolSpec {
        keyed_scopes: keyed_scopes(&PAYKIT_SCOPE_NAMES.map(str::to_owned)),
        ..ProtocolSpec::default()
    }
}

/// The payer, and the payee's request for 0.001 btc.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // Only native tests use all of it.
pub(crate) struct World {
    pub(crate) payer: TestSigner,
    pub(crate) payee: TestSigner,
    pub(crate) router: Arc<Router>,
    /// The transport of the wallet that [`Self::new`] gives, for its driver.
    pub(crate) own_dispatch: Arc<OwnDispatch>,
    /// The wallet's store.
    pub(crate) store: Arc<FaultStore>,
    /// The payee's app, whose calls send their messages before they return.
    pub(crate) shop: Paykit,
    /// The payment method of the payee's app.
    pub(crate) shop_rail: Arc<FakeRail>,
    /// The store of the payee's app, to load it again.
    pub(crate) shop_store: Arc<MemoryStore>,
    pub(crate) request: RequestRef,
}

impl World {
    /// The world, and the payer's wallet on `rail`, which has received the request. Its calls
    /// send their messages before they return, unless it is told to [`Paykit::send_apart`].
    pub(crate) async fn new(rail: Arc<dyn Rail>, timer: Arc<dyn Timer>) -> (Self, Paykit) {
        paykit_sdk::send_before_return();
        let clock = Arc::new(TestClock::new(START_MS));
        let homeserver = Arc::new(TestHomeserver::new());
        let router = Arc::new(Router::new());
        let payer = signer("payer", &clock, &homeserver, &router);
        let store = Arc::new(FaultStore::new(Arc::new(MemoryStore::new()), Fault::None));
        let transport = Arc::clone(&router) as Arc<_>;
        let mut env = payer.env_with(Arc::clone(&store) as Arc<_>, transport);
        let own_dispatch = OwnDispatch::before(&mut env);
        let pay = AppScopes::new().pay().manage_contacts();
        let config = PaykitConfig::default();
        let mut wallet = join(&payer, env, config, pay, rail, Arc::clone(&timer)).await;

        let payee = signer("payee", &clock, &homeserver, &router);
        let shop_store = Arc::new(MemoryStore::new());
        let (mut shop, shop_rail) = shop(&payee, &shop_store, &router, timer).await;
        let request = ask_to_pay(&mut shop, &mut wallet).await;
        let world = Self {
            payer,
            payee,
            router,
            own_dispatch,
            store,
            shop,
            shop_rail,
            shop_store,
            request,
        };
        (world, wallet)
    }

    /// Another payee, `name`, with its app.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) async fn another_shop(&self, name: &str, timer: Arc<dyn Timer>) -> Paykit {
        let (clock, homeserver) = (self.payer.clock(), self.payer.homeserver());
        let payee = signer(name, clock, homeserver, &self.router);
        let store = Arc::new(MemoryStore::new());
        shop(&payee, &store, &self.router, timer).await.0
    }

    /// The payer's Dispatch.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn own_dispatch(&self) -> &ScriptedDispatch {
        self.payer.dispatch()
    }

    /// Have the payer's Dispatch hold a wait on the feed, as the service does, until the feed shows
    /// something or the wait has passed by [`Self::clock`]
    /// ([`ScriptedDispatch::release_held_reads`]). Without this it answers every wait at once.
    pub(crate) fn hold_feed_waits(&self) {
        let dispatch = self.payer.dispatch().holding_transport();
        self.router.add(self.payer.origin(), dispatch);
    }

    /// The payer's Dispatch can't be reached.
    pub(crate) fn lose_own_dispatch(&self) {
        self.router.remove(self.payer.origin());
    }

    /// The wall clock of everyone here.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn clock(&self) -> &TestClock {
        self.payer.clock()
    }

    /// What the wallet runs on, to load it again.
    pub(crate) fn env(&self) -> AppEnv {
        let router = Arc::clone(&self.router) as Arc<_>;
        self.payer
            .env_with(Arc::clone(&self.store) as Arc<_>, router)
    }

    /// A message to the payer expired unread a moment ago. Once the wallet read that, it holds the
    /// requests whose cancellation it may have been.
    pub(crate) fn miss_a_message(&self) {
        let now = self.payer.clock().now_ms();
        self.payer.dispatch().push_missed(1, now - 1_000, now);
    }

    /// Have the payee receive the proof of `attempt`, which has the payment method's `proof`, and
    /// answer it with a receipt.
    pub(crate) async fn confirm_payment(
        &mut self,
        attempt: &AttemptId,
        proof: Map<String, Value>,
        details: ReceiptDetails,
    ) {
        let rail = &self.shop_rail;
        rail.confirm_payment(attempt, None, amount("btc", "0.001"), proof);
        Box::pin(self.shop.receive(None)).await.unwrap();
        let record = self.shop.payee_activity().await.unwrap()[0].record;
        // The payee's method may find no settlement in the proof.
        let details = details.with_maybe_credited_confirmed(UserConfirmed::new());
        let receipt = Box::pin(self.shop.confirm_payment_with(&record, details)).await;
        assert!(receipt.unwrap().is_some());
    }

    /// Have the payee publish `payload` as its one public endpoint, in place of an earlier one.
    #[cfg(target_arch = "wasm32")]
    pub(crate) async fn publish_endpoint(&mut self, payload: &str) {
        let endpoint = PaymentEndpointIdentifier::new(BOLT11).unwrap();
        let payload = PaymentEndpointPayload::new(payload).unwrap();
        let published = Box::pin(self.shop.set_public_endpoint(endpoint, payload)).await;
        published.unwrap();
    }

    /// Have the payee publish [`PUBLIC_PAYLOAD`], and then ask for 0.001 btc with no endpoint named.
    /// The world's request is that one from now on, once the wallet receives it.
    #[cfg(target_arch = "wasm32")]
    pub(crate) async fn ask_for_any_endpoint(&mut self) {
        self.publish_endpoint(PUBLIC_PAYLOAD).await;
        let mut draft = draft(amount("btc", "0.001"));
        draft.destination = RequestDestination::Any;
        let payer = self.payer.identity().public();
        self.request = send(&mut self.shop, payer, draft).await;
    }

    /// The payee's Dispatch can't be reached, and what the wallet knows of the payee's apps is too
    /// old to pay a public endpoint by.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn lose_payee_dispatch(&self) {
        self.router.remove(self.payee.origin());
        self.payer.clock().advance_ms(DOC_CACHE_MS);
    }

    /// The Dispatch takes the payer's `app` no more, and nothing says that it was removed.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn revoke(&self, app: [u8; 16]) {
        self.payer.dispatch().revoke(app).unwrap();
    }

    /// The payer's signer removes `app` ([`remove_app`]).
    pub(crate) fn remove(&self, app: [u8; 16]) {
        remove_app(&self.payer, app);
    }
}

/// `signer` removes its `app`: revoked at the Dispatch, then published (Dispatch spec 12.2).
pub(crate) fn remove_app(signer: &TestSigner, app: [u8; 16]) {
    signer.dispatch().revoke(app).unwrap();
    let removed = RemovedApp {
        app_id: app,
        distrust_from: START_MS,
    };
    let published = signer.next_doc(|body| {
        body.apps.retain(|listed| listed.app_id != app);
        body.removed.push(removed);
        body.data_epoch += 1;
    });
    published.unwrap();
}

/// A [`World`], the payer's wallet, and its payment method.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn world() -> (World, Paykit, Arc<FakeRail>) {
    let rail = Arc::new(FakeRail::new());
    let (world, wallet) = World::new(Arc::clone(&rail) as Arc<_>, Arc::new(NoWait)).await;
    (world, wallet, rail)
}

/// The signer of `name`, whose account has a Dispatch of its own.
fn signer(
    name: &str,
    clock: &Arc<TestClock>,
    homeserver: &Arc<TestHomeserver>,
    router: &Router,
) -> TestSigner {
    let signer = TestSigner::at(
        TestIdentity::new(&Seeds::default(), name),
        &format!("https://{name}-dispatch.example"),
        Arc::clone(clock),
        Arc::clone(homeserver),
        paykit_spec(),
    );
    router.add_dispatch(signer.origin(), signer.dispatch());
    signer
}

/// The signer of someone with a Dispatch of their own, and no app yet.
#[cfg(target_arch = "wasm32")]
pub(crate) fn newcomer() -> TestSigner {
    let clock = Arc::new(TestClock::new(START_MS));
    let homeserver = Arc::new(TestHomeserver::new());
    signer("newcomer", &clock, &homeserver, &Router::new())
}

/// The claim by which `signer` approves the app's signed request, made at the sign-in `auth`, for
/// `scopes`. An app approved before gets another certificate.
pub(crate) fn approve(
    signer: &TestSigner,
    auth: &AuthRequest,
    signed_request: &[u8],
    scopes: &RequestedScopes,
) -> Vec<u8> {
    let key = signer.identity().key();
    let request = AppRequest::verify(&serde_json::from_slice(signed_request).unwrap()).unwrap();
    let body = AppCertBody::new(
        signer.identity().public(),
        request.body().signing_key,
        request.body().bundle_key,
        scopes.scopes.clone(),
        &scopes.permissions,
        START_MS,
        START_MS + DEFAULT_CERT_LIFETIME_MS,
    );
    let cert = AppCert::issue(key, body).unwrap();
    let listed = ListedApp {
        app_id: cert.app_id(),
        cert: cert.hash(),
    };
    let doc = signer.next_doc(|doc| {
        doc.apps.retain(|app| app.app_id != listed.app_id);
        doc.apps.push(listed);
    });
    let doc = doc.unwrap();
    let has_keys = |scope: &str| signer.spec().has_keys(scope);
    let approval = Approval::issue(key, &request, cert, doc, &has_keys).unwrap();
    let claim = ApprovalClaim::sign(key, auth, &approval).unwrap();
    claim.plaintext()
}

/// The app of `payee` on `store`, which publishes its record at the Homeserver, and its payment method.
async fn shop(
    payee: &TestSigner,
    store: &Arc<MemoryStore>,
    router: &Arc<Router>,
    timer: Arc<dyn Timer>,
) -> (Paykit, Arc<FakeRail>) {
    let env = payee.env_with(Arc::clone(store) as Arc<_>, Arc::clone(router) as Arc<_>);
    let clock = Arc::clone(payee.clock()) as Arc<dyn Clock>;
    let rail = Arc::new(FakeRail::with_clock(clock));
    let scopes = AppScopes::new().request();
    let config = PaykitConfig::default().with_app(AppConfig {
        publishes_record: true,
        ..AppConfig::default()
    });
    let shop = join(
        payee,
        env,
        config,
        scopes,
        Arc::clone(&rail) as Arc<_>,
        timer,
    )
    .await;
    (shop, rail)
}

/// Have `shop` ask `wallet` for 0.001 btc, and `wallet` receive that.
pub(crate) async fn ask_to_pay(shop: &mut Paykit, wallet: &mut Paykit) -> RequestRef {
    // The payer starts the conversation, so the payee's request is admitted (Paykit spec 1).
    wallet.app_mut().invite(&shop.identity()).await.unwrap();
    let request = send_request(shop, wallet.identity()).await;
    Box::pin(wallet.receive(None)).await.unwrap();
    request
}

/// Have `shop` ask `payer`, who admits it, for 0.001 btc.
pub(crate) async fn send_request(shop: &mut Paykit, payer: [u8; 32]) -> RequestRef {
    send(shop, payer, draft(amount("btc", "0.001"))).await
}

/// Have `shop` ask `payer`, who admits it, for what `draft` says.
pub(crate) async fn send(shop: &mut Paykit, payer: [u8; 32], draft: RequestDraft) -> RequestRef {
    let sent = Box::pin(shop.send_request(payer, draft)).await;
    sent.unwrap().request.unwrap()
}

/// A request for `amount`, to be paid in btc.
pub(crate) fn draft(amount: PaymentAmount) -> RequestDraft {
    let endpoint = (
        PaymentEndpointIdentifier::new(BOLT11).unwrap(),
        PaymentEndpointPayload::new(PAYLOAD).unwrap(),
    );
    RequestDraft::new(
        amount,
        PaymentReference::new("order-1").unwrap(),
        RequestDestination::Endpoints(BTreeMap::from([endpoint])),
    )
    .with_proposal_expires_at_ms(START_MS + DAY_MS)
}

/// A request for 0.001 btc a month.
pub(crate) fn recurring_draft() -> RequestDraft {
    let rule = AnchoredRule::new(START_MS, 1, Unit::Month).unwrap();
    let schedule = Recurrence::new(rule, START_MS, None).unwrap();
    draft(amount("btc", "0.001")).with_recurrence(schedule)
}

/// A request for 10 usd, to be paid in btc at the payee's rate.
pub(crate) fn priced_draft() -> RequestDraft {
    let PaymentAmount { value, asset } = amount("btc", "0.0000123456");
    let rate = Rate::new(asset, value).unwrap();
    draft(amount("usd", "10")).with_conversion(Conversion::Fixed(vec![rate]))
}

pub(crate) fn amount(asset: &str, value: &str) -> PaymentAmount {
    input::amount(asset, value, "amount").unwrap()
}

/// The refusal of a payment in `doubt`, which a user may confirm.
pub(crate) fn may_be_paid(doubt: PaymentDoubt) -> Refusal {
    Refusal::MayBePaid {
        reason: "outside text".into(),
        doubt: Some(Box::new(doubt)),
    }
}

/// The kinds of the messages `app` receives now, in their order.
pub(crate) async fn received(app: &mut Paykit) -> Vec<String> {
    kinds(Box::pin(app.receive(None)).await.unwrap().report.events)
}

/// The kinds of the messages among `events`.
pub(crate) fn kinds(events: Vec<AppEvent>) -> Vec<String> {
    let kinds = events.into_iter().filter_map(|event| match event {
        AppEvent::MessageReceived { kind, .. } => Some(kind),
        _ => None,
    });
    kinds.collect()
}

/// The answer of a payment to a payee's public endpoints while the record of its one app can't be
/// read.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn pay_unreadable_payee() -> PayResult {
    let timer = Arc::new(TestRuntime::default());
    let (world, mut wallet) = World::new(Arc::new(FakeRail::new()), timer).await;
    world.payee.homeserver().set_down(true);
    let public = PaymentMode::Public(UserConfirmed::new());
    let payment = UnrequestedPayment::new(world.request.payee, amount("btc", "0.001"))
        .with_options(PayOptions::default().with_mode(public));
    Box::pin(wallet.pay_without_request(payment)).await
}

/// Have the wallet of `driver` send nothing inside its calls from now on, as outside of tests
/// ([`Paykit::send_apart`]).
pub(crate) async fn send_apart(driver: &Driver) {
    let apart = driver.call(|wallet| {
        wallet.send_apart(true);
        Box::pin(async { Ok(()) })
    });
    apart.await.unwrap();
}

/// A call made on the Dispatch client itself, which the Dispatch answers.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn invite(driver: &Driver) -> impl Future<Output = Result<(), WalletError>> + Send {
    let peer = TestIdentity::new(&Seeds::default(), "stranger").public();
    driver.call(move |wallet| {
        Box::pin(async move {
            wallet.app_mut().invite(&peer).await?;
            Ok(())
        })
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn status(driver: &Driver, request: RequestRef) -> RequestStatus {
    driver.request(request).await.unwrap().status
}

/// The user says that `attempt`, the wallet's only payment, failed, whatever the payment method says.
#[cfg(target_arch = "wasm32")]
pub(crate) async fn say_it_failed(driver: &Driver, attempt: AttemptId) {
    let said = driver.call(move |wallet| {
        Box::pin(async move {
            let obligation = wallet.payments().await?[0].obligation;
            let failed = Resolution::Failed;
            let confirmed = UserConfirmed::new();
            let resolved = wallet.resolve_attempt(&obligation, attempt, failed, confirmed);
            resolved.await?;
            Ok(())
        })
    });
    said.await.unwrap();
}

/// Reject `request`, and give the message up before it was sent. Its end is an event that waits
/// for an acknowledgement.
pub(crate) async fn give_up_a_message(driver: &Driver, request: RequestRef) {
    let given_up = driver.call(move |wallet| {
        Box::pin(async move {
            wallet.app_mut().hold_queued(&request.payee).await?;
            wallet.reject_request(&request, None).await?;
            Ok(wallet.app_mut().withdraw_queued(&request.payee).await?)
        })
    });
    assert_eq!(given_up.await.unwrap().len(), 1);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn unacknowledged(driver: &Driver) -> Vec<AppEvent> {
    let listed =
        driver.tidy(|wallet| Box::pin(async move { Ok(wallet.unacknowledged_events().await?) }));
    listed.await.unwrap()
}

/// Acknowledge every event up to `last`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn acknowledge(driver: &Driver, last: EventId) {
    let acknowledged = driver
        .tidy(move |wallet| Box::pin(async move { Ok(wallet.acknowledge_events(last).await?) }));
    acknowledged.await.unwrap();
}

/// An app of `signer` with `scopes`, joined on `env`.
pub(crate) async fn join(
    signer: &TestSigner,
    env: AppEnv,
    config: PaykitConfig,
    scopes: AppScopes,
    rail: Arc<dyn Rail>,
    timer: Arc<dyn Timer>,
) -> Paykit {
    let scopes = scopes.build().unwrap();
    let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
    let spec = AppSpec::new(&names).with_permissions(&scopes.permissions);
    // No two apps of a worker share an App ID, which the record of its `pay` calls goes by.
    static JOINED: AtomicU32 = AtomicU32::new(0);
    let name = format!("app {}", JOINED.fetch_add(1, Ordering::Relaxed));
    let keys = signer.identity().app_keys(&name);
    let request = signer.approve(&keys, &spec).unwrap();
    let joined = Paykit::join(env, config, request, rail, timer);
    let mut app = Box::pin(joined).await.unwrap();
    Box::pin(app.receive(None)).await.unwrap();
    app
}
