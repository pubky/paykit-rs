//! A wallet with a Payment Request to pay, at the Dispatch client's scripted Dispatch, for the
//! tests that need the SDK's own wallet. It builds on every target.

use std::collections::BTreeMap;
use std::sync::Arc;

use paykit_lib::scopes::{keyed_scopes, PAYKIT_SCOPE_NAMES};
use paykit_sdk::rail::FakeRail;
use paykit_sdk::{
    AppEnv, AppScopes, Asset, Decimal, Paykit, PaykitConfig, PaymentAmount,
    PaymentEndpointIdentifier, PaymentEndpointPayload, PaymentReference, Rail, RequestDestination,
    RequestDraft, RequestRef, Timer,
};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::{MemoryStore, StateStore};
use pubky_dispatch_client::testing::{
    AppSpec, ProtocolSpec, Router, Seeds, TestHomeserver, TestIdentity, TestSigner, START_MS,
};
#[cfg(not(target_arch = "wasm32"))]
use pubky_dispatch_core::records::RemovedApp;

const DAY_MS: u64 = 86_400_000;

/// The endpoint the request is paid to.
pub(crate) const BOLT11: &str = "btc-lightning-bolt11";
pub(crate) const PAYLOAD: &str = "lnbc1invoice";

/// What a signer knows of Paykit: the scopes an approval carries keys for.
pub(crate) fn paykit_spec() -> ProtocolSpec {
    ProtocolSpec {
        keyed_scopes: keyed_scopes(&PAYKIT_SCOPE_NAMES.map(str::to_owned)),
        ..ProtocolSpec::default()
    }
}

/// The payer, and the payee's request for 0.001 btc.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // Only native tests load a wallet again.
pub(crate) struct World {
    payer: TestSigner,
    router: Arc<Router>,
    /// The wallet's store.
    store: Arc<dyn StateStore>,
    pub(crate) request: RequestRef,
}

impl World {
    /// The world, and the payer's wallet on `rail`, which has received the request. Its calls
    /// send their messages before they return.
    pub(crate) async fn new(rail: Arc<dyn Rail>, timer: Arc<dyn Timer>) -> (Self, Paykit) {
        paykit_sdk::send_before_return();
        let clock = Arc::new(TestClock::new(START_MS));
        let homeserver = Arc::new(TestHomeserver::new());
        let router = Arc::new(Router::new());
        let signer = |name: &str| {
            let signer = TestSigner::at(
                TestIdentity::new(&Seeds::default(), name),
                &format!("https://{name}-dispatch.example"),
                Arc::clone(&clock),
                Arc::clone(&homeserver),
                paykit_spec(),
            );
            router.add_dispatch(signer.origin(), signer.dispatch());
            signer
        };
        let (payer, payee) = (signer("payer"), signer("payee"));
        let store: Arc<dyn StateStore> = Arc::new(MemoryStore::new());
        let env = payer.env_with(Arc::clone(&store), Arc::clone(&router) as Arc<_>);
        let pay = AppScopes::new().pay();
        let mut wallet = join(&payer, env, pay, rail, Arc::clone(&timer)).await;
        // The payer starts the conversation, so the payee's request is admitted (Paykit spec 1).
        let payee_id = payee.identity().public();
        wallet.app_mut().invite(&payee_id).await.unwrap();

        let env = payee.env_with(Arc::new(MemoryStore::new()), Arc::clone(&router) as Arc<_>);
        let rail = Arc::new(FakeRail::with_clock(Arc::clone(&clock) as Arc<dyn Clock>));
        let mut shop = join(&payee, env, AppScopes::new().request(), rail, timer).await;
        let endpoint = (
            PaymentEndpointIdentifier::new(BOLT11).unwrap(),
            PaymentEndpointPayload::new(PAYLOAD).unwrap(),
        );
        let draft = RequestDraft::new(
            PaymentAmount {
                value: Decimal::new("0.001").unwrap(),
                asset: Asset::new("btc").unwrap(),
            },
            PaymentReference::new("order-1").unwrap(),
            RequestDestination::Endpoints(BTreeMap::from([endpoint])),
        )
        .with_proposal_expires_at_ms(START_MS + DAY_MS);
        let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await;
        let request = sent.unwrap().request.unwrap();
        Box::pin(wallet.receive(None)).await.unwrap();
        let world = Self {
            payer,
            router,
            store,
            request,
        };
        (world, wallet)
    }

    /// What the wallet runs on, to load it again.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn env(&self) -> AppEnv {
        let router = Arc::clone(&self.router) as Arc<_>;
        self.payer.env_with(Arc::clone(&self.store), router)
    }

    /// The Dispatch takes the payer's `app` no more, and nothing says that it was removed.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn revoke(&self, app: [u8; 16]) {
        self.payer.dispatch().revoke(app).unwrap();
    }

    /// The payer's signer removes `app`: revoked at the Dispatch, then published (Dispatch spec
    /// 12.2).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn remove(&self, app: [u8; 16]) {
        self.revoke(app);
        let removed = RemovedApp {
            app_id: app,
            distrust_from: START_MS,
        };
        let published = self.payer.next_doc(|body| {
            body.apps.retain(|listed| listed.app_id != app);
            body.removed.push(removed);
            body.data_epoch += 1;
        });
        published.unwrap();
    }
}

/// An app of `signer` with `scopes`, joined on `env`.
async fn join(
    signer: &TestSigner,
    env: AppEnv,
    scopes: AppScopes,
    rail: Arc<dyn Rail>,
    timer: Arc<dyn Timer>,
) -> Paykit {
    let scopes = scopes.build().unwrap();
    let names: Vec<&str> = scopes.scopes.iter().map(String::as_str).collect();
    let spec = AppSpec::new(&names).with_permissions(&scopes.permissions);
    let keys = signer.identity().app_keys("app");
    let request = signer.approve(&keys, &spec).unwrap();
    let joined = Paykit::join(env, PaykitConfig::default(), request, rail, timer);
    let mut app = Box::pin(joined).await.unwrap();
    Box::pin(app.receive(None)).await.unwrap();
    app
}
