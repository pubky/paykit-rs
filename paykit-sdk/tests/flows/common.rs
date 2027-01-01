//! The world the flow tests run in: two identities, alice (the payer) and bob (the payee),
//! each with its own signer and its own scripted Dispatch at an origin of its own
//! ([`TestSigner::at`]), routed by the client's [`Router`], Paykit apps joined from
//! approvals, and a fake rail.
//!
//! Each Dispatch answers the other identity's apps as a sender sees it: admission by the
//! lists and invite codes, the directory, peer copies of `identity.json` and the inbox. The
//! identities admit each other as real apps do: a payer invites the payee it buys from (a
//! conversation it starts, as at a checkout), and the first message an app sends a
//! counterparty writes its reply grant, so the counterparty's replies are admitted
//! (Paykit spec 1, Dispatch spec 7).

use std::sync::Arc;

use paykit_lib::bodies::RequestDestination;
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
};
use paykit_lib::{AttemptId, Label, PaymentReference};
use paykit_sdk::rail::{Behaviour, FakeRail};
use paykit_sdk::{
    AppScopes, PayOptions, PayOutcome, Paykit, PaykitConfig, RequestDraft, RequestRef,
    RequestedScopes,
};
use pubky_dispatch_client::app::{PeerIdentity, RecordTarget};
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::store::{MemoryStore, StateStore};
use pubky_dispatch_client::testing::{
    AppSpec, ProtocolSpec, Router, Seeds, TestHomeserver, TestIdentity, TestSigner, START_MS,
};
use pubky_dispatch_client::transport::{Request, Response, Transport};
use pubky_dispatch_core::http::{
    header, sign_response, BodyField, ReceivedHeaders, ReceivedRequest, ResponseParts,
    LIST_READS_AT_ONCE,
};
use pubky_dispatch_core::keys::IdentityKey;
use pubky_dispatch_core::ops::{IdInputs, OpKind, RecordPut, RecordVersion};
use pubky_dispatch_core::sealed::SealedValue;
use serde_json::Value;

/// Implements the store trait for a test store that wraps another one in `inner` and steps in
/// where a batch is written: reads and `acquire` go to `inner`, and every write goes through the
/// store's own `commit_with`, which decides what happens before and after it.
macro_rules! store_over_inner {
    ($store:ty) => {
        impl pubky_dispatch_client::store::StateStore for $store {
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
            ) -> Result<
                Vec<pubky_dispatch_client::store::KeyValue>,
                pubky_dispatch_client::error::StoreError,
            > {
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
            ) -> Result<
                pubky_dispatch_client::store::CommitOutcome,
                pubky_dispatch_client::error::StoreError,
            > {
                self.commit_with(batch, |batch| self.inner.commit_if(ns, owner, batch))
            }
        }
    };
}
pub(crate) use store_over_inner;

/// Put a floor check note for `request`'s payer record into `app`'s own state, as the app
/// keeps one: `fo/`, a record waiting for its check against the block floor, or `fh/`, one an
/// own write of the floor settled as dated before it.
pub async fn put_floor_note(app: &mut Paykit, prefix: &str, request: &RequestRef) {
    let collection = paykit_lib::collections::Collection::PayerActivity;
    let target = RecordTarget::new(
        pubky_dispatch_client::app::Collection::new(collection.name(), collection.policy(None)),
        &paykit_lib::derive::natural_key::request_record(&request.payee, &request.request_hash),
    );
    let record_key = app.app().record_key(&target).unwrap();
    // The store's version, as another value the app wrote carries it.
    let (_, held) = app
        .app()
        .protocol_scan("paykit", b"")
        .await
        .unwrap()
        .remove(0);
    let version = serde_json::from_slice::<Value>(&held).unwrap()["v"].clone();
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("{prefix}{}", pubky_dispatch_core::enc::b64(&record_key)).into_bytes(),
                value: serde_json::to_vec(&serde_json::json!({ "v": version, "d": true })).unwrap(),
            }],
        )
        .await
        .unwrap();
}

/// Sign `response` to `request` again with the service key `service_secret` makes, after a
/// test changed it, as an authentic answer of the Dispatch would be.
pub fn sign_again(service_secret: [u8; 32], request: &Request, response: &mut Response) {
    let headers = ReceivedHeaders::of(
        request
            .headers
            .iter()
            .map(|h| (h.name.as_str(), h.value.as_bytes())),
    );
    let server_time = response.header(header::SERVER_TIME).unwrap().to_owned();
    let head = response.header(header::HEAD).map(str::to_owned);
    let sig = sign_response(
        &IdentityKey::from_secret(service_secret),
        &ResponseParts {
            status: response.status,
            request: ReceivedRequest {
                method: &request.method,
                path_and_query: &request.path_and_query,
                body: BodyField::read(&request.body),
                origin: &request.origin,
                headers: &headers,
            },
            server_time: &server_time,
            head: head.as_deref(),
            body: &response.body,
        },
    );
    let signature = response
        .headers
        .iter_mut()
        .find(|h| h.name.eq_ignore_ascii_case(header::SERVICE_SIGNATURE))
        .unwrap();
    signature.value = pubky_dispatch_core::enc::b64(&sig);
}

/// Write `value` at `target` as `writer`, bypassing the SDK's own record checks while keeping
/// the operation's key derivation, expected version, certificate and sealing authentic. The
/// current service version makes this an update; `RecordVersion::NONE` creates the record.
pub async fn inject_raw_value(
    signer: &TestSigner,
    writer_name: &str,
    writer: &mut Paykit,
    target: &RecordTarget,
    value: &[u8],
) {
    let key = writer.app().record_key(target).unwrap();
    inject_value_sealed_at(signer, writer_name, writer, target, value, &key).await;
}

/// [`inject_raw_value`], the value sealed for the record key `sealed_at`: at any other key
/// than `target`'s it doesn't open, so every app refuses the write.
pub async fn inject_value_sealed_at(
    signer: &TestSigner,
    writer_name: &str,
    writer: &mut Paykit,
    target: &RecordTarget,
    value: &[u8],
    sealed_at: &[u8; 32],
) {
    let op = put_sealed_at(signer, writer, target, value, sealed_at);
    signer
        .dispatch()
        .app_op(&signer.identity().app_keys(writer_name), op)
        .unwrap();
}

/// The write [`inject_value_sealed_at`] makes, for a test that applies it later.
pub fn put_sealed_at(
    signer: &TestSigner,
    writer: &Paykit,
    target: &RecordTarget,
    value: &[u8],
    sealed_at: &[u8; 32],
) -> OpKind {
    let key = writer.app().record_key(target).unwrap();
    let expected_version = signer
        .dispatch()
        .record(&key)
        .map_or(RecordVersion::NONE, |record| record.state.version);
    let collection = writer.app().collection_id(&target.collection.name);
    let epoch = writer.app().data_epoch();
    let scope = target.collection.policy.read_scope.as_str();
    let value_sealed = SealedValue::seal(
        &writer.app().scope_key(epoch, scope).unwrap(),
        &writer.identity(),
        epoch,
        scope,
        sealed_at,
        value,
    )
    .unwrap();
    let blinded_key = writer
        .app()
        .naming_key()
        .record_blind(&collection, &target.natural_key);
    OpKind::RecordPut(RecordPut {
        key,
        collection,
        policy: target.collection.policy.clone(),
        expected_version,
        value_sealed,
        id_inputs: IdInputs { blinded_key },
    })
}

/// Deliver two payment requests to `source` and return their references after it receives them.
pub async fn receive_two_payer_requests(
    w: &World,
    source: &mut Paykit,
) -> (RequestRef, RequestRef) {
    source.app_mut().invite(&w.bob_id()).await.unwrap();
    let request = |reference: &str| {
        let body = serde_json::json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": reference,
            "proposal_expires_at": null,
            "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" }
        });
        w.sign_as(
            &w.bob,
            "shop",
            &w.alice,
            "paykit.payment_request",
            Vec::new(),
            body.as_object().cloned().unwrap(),
        )
    };
    let first = request("order-first");
    let second = request("order-second");
    for plaintext in [&first, &second] {
        w.deliver(&w.bob, "shop", &w.alice, &[source.app_id()], plaintext);
    }
    source.receive(None).await.unwrap();
    (
        RequestRef {
            payee: w.bob_id(),
            request_hash: first.hash(),
        },
        RequestRef {
            payee: w.bob_id(),
            request_hash: second.hash(),
        },
    )
}

/// `backup` as the app takes it a moment later, having done nothing between: another backup of
/// the same state. Restored over a store restored from `backup`, it restores again, where
/// `backup` itself only opens the store (Dispatch spec 12.4).
pub fn taken_again(backup: &paykit_sdk::PaykitBackup) -> paykit_sdk::PaykitBackup {
    let mut later: serde_json::Value = serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap();
    later["taken_ms"] = (later["taken_ms"].as_u64().unwrap() + 1).into();
    paykit_sdk::PaykitBackup::from_bytes(&serde_json::to_vec(&later).unwrap()).unwrap()
}

/// `backup` as another copy of the app takes it, which read as far as the app `at` is a backup
/// of and noted nothing on the way: Paykit's state is `backup`'s, the client's is `at`'s.
/// Restored, over that app or into a fresh store, it is clean: the service's cursor isn't past
/// its position (Dispatch spec 12.4, "The held cursor").
pub fn read_as_far(
    backup: &paykit_sdk::PaykitBackup,
    at: &paykit_sdk::PaykitBackup,
) -> paykit_sdk::PaykitBackup {
    let value = |backup: &paykit_sdk::PaykitBackup| -> serde_json::Value {
        serde_json::from_slice(&backup.to_bytes().unwrap()).unwrap()
    };
    let mut later = value(at);
    later["layers"] = value(backup)["layers"].take();
    later["taken_ms"] = (later["taken_ms"].as_u64().unwrap() + 1).into();
    paykit_sdk::PaykitBackup::from_bytes(&serde_json::to_vec(&later).unwrap()).unwrap()
}

/// How many reads a call may make for the first read a restore owes: as many as list every
/// collection of Paykit's once.
pub fn first_call_reads() -> usize {
    use pubky_dispatch_client::app::{Protocol, LISTING_PAGES_PER_READ};
    paykit_sdk::PaykitProtocol::new()
        .collections()
        .len()
        .div_ceil(LISTING_PAGES_PER_READ as usize)
}

/// Deliver the first collection pages of each bounded read, which are asked for at the same time,
/// from before a newer directory.
pub fn delay_listing_pages(signer: &TestSigner, earlier: u64) {
    assert!(signer.dispatch().tip_seq() > earlier);
    for _ in 0..first_call_reads() * LIST_READS_AT_ONCE {
        signer
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Head {
                path: "records?collection".into(),
                at: Some(earlier),
                forked: false,
            });
    }
}

/// The end of a restore as its host makes it.
pub trait FinishRestore {
    /// Finish Paykit's part of reconcile mode, reading again while the finish waits for a read.
    async fn finish_restore(&mut self) -> paykit_sdk::Result<()>;
}

impl FinishRestore for Paykit {
    async fn finish_restore(&mut self) -> paykit_sdk::Result<()> {
        for _ in 0..12 {
            let finish = Box::pin(self.finish_reconcile()).await?;
            if finish != paykit_sdk::ReconcileFinish::Later {
                return Ok(());
            }
            Box::pin(self.receive(None)).await?;
        }
        panic!("the finish never got past Later");
    }
}

/// Reconcile `app`, again while the listing of its records takes another read, as its host
/// does. A client lists at most 4 collections at a read, and an app of all roles reads fewer
/// than 16.
pub async fn reconcile_listed(app: &mut Paykit) {
    for _ in 0..4 {
        let Err(error) = Box::pin(app.reconcile()).await else {
            return;
        };
        assert!(
            matches!(
                error.refusal(),
                Some(paykit_sdk::Refusal::NotNow(
                    paykit_sdk::NotNowReason::RecordsUnlisted { .. }
                ))
            ),
            "{error:?}"
        );
    }
    panic!("the records were never listed");
}

/// Let `first` work on beside `second`, a copy of the same app restored from its backup: it
/// takes `second`'s receive keys, as the devices of one app share them (Dispatch spec 3.1,
/// 3.6), so it doesn't pause for a copy that took over. Called once `second` has read, before
/// `first` reads again.
pub async fn share_keys(first: &mut Paykit, second: &Paykit) {
    let keys = second.app().device_keys();
    first.app_mut().take_device_keys(keys).await.unwrap();
}

/// The client's own first read after a restore: it registers the restored app's receive key,
/// settles its check of the held cursor and moves that cursor (Dispatch spec 12.4). A fault
/// scripted after it meets Paykit's own writes.
pub async fn first_client_read(app: &mut Paykit) {
    app.app_mut().refresh_identity().await.unwrap();
    app.app_mut().receive_and_look_up(None).await.unwrap();
    app.app_mut().flush_cursor().await.unwrap();
}

/// Complete the bounded client and wallet listings used by these small fixtures.
pub async fn finish_listing(wallet: &mut Paykit) {
    for _ in 0..8 {
        let summary = wallet.receive(None).await.unwrap();
        if summary.report.more {
            continue;
        }
        if let Some(reason) = summary.records_unlisted.as_deref() {
            assert!(reason.contains("Call receive again"), "{summary:?}");
            continue;
        }
        assert!(!wallet.app().listing_owed().await.unwrap(), "{summary:?}");
        return;
    }
    panic!("the test wallet's listing did not finish");
}

/// Keep beside `attempt` a sighting of its payment made from `source` (a `PaidSource` as its
/// record spells it), for `obligation`, first seen at `at_ms`, as a record kept from before
/// may hold one.
pub async fn keep_sighting(
    wallet: &mut Paykit,
    attempt: paykit_lib::AttemptId,
    obligation: [u8; 32],
    source: Value,
    at_ms: u64,
) {
    use pubky_dispatch_client::app::LocalWrite;
    let key = format!("jf/{}", attempt.to_text());
    let mut facts = match wallet.app().protocol_get("paykit", key.as_bytes()).await {
        Ok(Some(bytes)) => serde_json::from_slice(&bytes).unwrap(),
        _ => serde_json::json!({ "v": 11, "d": {
            "attempt_id": attempt.to_text(), "proof": null, "paid_at_ms": null,
            "proof_msg_id": null, "method_failed": false, "failed_on_claim": false, "ask_again": false,
            "paid_seen": null, "ledger_dropped": false,
        }}),
    };
    facts["d"]["paid_seen"] = serde_json::json!({
        "source": source,
        "obligation": pubky_dispatch_core::enc::b64(&obligation),
        "first_seen_ms": at_ms,
    });
    wallet
        .app_mut()
        .protocol_commit(
            "paykit",
            &[LocalWrite::Put {
                key: key.into_bytes(),
                value: serde_json::to_vec(&facts).unwrap(),
            }],
        )
        .await
        .unwrap();
}

/// Enroll a wallet with its own identity, Dispatch and signer, using the given app store.
pub async fn enrolled_wallet(
    world: &pubky_dispatch_harness::World,
    name: &str,
    scopes: RequestedScopes,
    config: PaykitConfig,
    rail: &Arc<FakeRail>,
    storage: Arc<dyn StateStore>,
) -> Result<Paykit, Box<dyn std::error::Error>> {
    use pubky_dispatch_harness::parties::Asking;
    use pubky_dispatch_signer::{Protocols, Signer};

    let identity = world.identity(name)?;
    let origin = format!("https://{name}.public.test");
    world.add_dispatch(&origin, &[&identity]).await?;
    let mut env = world.signer_env(&identity, store())?;
    env.protocols = Protocols::new(vec![Arc::new(paykit_lib::signer::PaykitProtocol)])?;
    let mut signer = Box::pin(Signer::create(env, world.keyring(&identity)?, &origin)).await?;
    signer.resume().await?;
    let names = scopes.scopes.iter().map(String::as_str).collect::<Vec<_>>();
    let asking = Asking::for_scopes(world.app_keys(&identity, name)?, &names)?;
    let review = signer.review(asking.request.signed(), &asking.auth)?;
    let approved = Box::pin(signer.approve(review)).await?;
    signer.claim_delivered(&approved.request).await?;
    world.advance_ms(1_000);
    let timer = Arc::new(TestTimer {
        clock: world.clock().clone(),
    });
    paykit_sdk::send_before_return();
    let mut app = Box::pin(Paykit::join(
        world.app_env(storage),
        config,
        asking.join_request(identity.public(), &approved)?,
        rail.clone(),
        timer,
    ))
    .await?;
    finish_listing(&mut app).await;
    Ok(app)
}

/// Read the accepted message and check that its effect is reported exactly once in that read.
pub async fn receive_message(wallet: &mut Paykit, msg_id: &str) {
    for _ in 0..8 {
        let summary = wallet.receive(None).await.unwrap();
        let count = summary
            .applied
            .iter()
            .filter(|id| id.as_str() == msg_id)
            .count();
        if count > 0 {
            assert_eq!(count, 1);
            return;
        }
        if summary.report.more {
            continue;
        }
        if let Some(reason) = summary.records_unlisted.as_deref() {
            assert!(reason.contains("Call receive again"), "{summary:?}");
        }
    }
    panic!("the accepted message {msg_id} did not reach its wallet");
}

/// `app` reads the `identity.json` of `peer` now, so its next read of the feed judges their
/// messages by it. A read that has to look them up first goes over the feed twice.
pub async fn look_up(app: &mut Paykit, peer: [u8; 32]) {
    app.app_mut().identity_of(&peer, false).await.unwrap();
}

/// One turn of a host's loop: a receive, then flushes until each queued message had its try,
/// which send the Private Payment Lists the receive queued. Returns the receive's summary.
pub async fn receive_and_send(app: &mut Paykit) -> paykit_sdk::ReceiveSummary {
    let summary = app.receive(None).await.unwrap();
    app.flush().await.unwrap();
    summary
}

pub const HOUR_MS: u64 = 3_600_000;

/// Where alice's Dispatch is.
pub const ALICE_ORIGIN: &str = "https://alice-dispatch.example";
/// Where bob's Dispatch is.
pub const BOB_ORIGIN: &str = "https://bob-dispatch.example";
/// Where carol's Dispatch is.
pub const CAROL_ORIGIN: &str = "https://carol-dispatch.example";

/// Every scope Paykit gives keys to, for the signers' approvals.
pub fn spec() -> ProtocolSpec {
    ProtocolSpec {
        keyed_scopes: [
            "paykit_pay",
            "paykit_request",
            "paykit_settlements",
            "paykit_recovery",
            "paykit_allowance",
            "paykit_allowance_execute",
            "paykit_contacts",
            "paykit_manage_contacts",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect(),
        ..ProtocolSpec::default()
    }
}

/// Alice, bob, carol, their Dispatches, the Homeserver, the clock and the rail. Carol is a
/// third party to alice's and bob's activity, with no app of her own until a test joins one.
pub struct World {
    pub clock: Arc<TestClock>,
    pub homeserver: Arc<TestHomeserver>,
    pub alice: TestSigner,
    pub bob: TestSigner,
    pub carol: TestSigner,
    pub router: Arc<Router>,
    pub rail: Arc<FakeRail>,
    /// The values another own app wrote over records a provider loss then left divergent,
    /// by record key, so a test can write one of them again as the record's successor.
    pub competing: std::sync::Mutex<std::collections::BTreeMap<[u8; 32], Vec<u8>>>,
}

/// The host's timer in the tests: its sleep moves the test clock on and resolves once polled.
pub struct TestTimer {
    pub clock: Arc<TestClock>,
}

impl paykit_sdk::Timer for TestTimer {
    fn sleep(&self, ms: u64) -> pubky_dispatch_client::transport::BoxFuture<'static, ()> {
        let clock = Arc::clone(&self.clock);
        Box::pin(async move { clock.advance_ms(ms) })
    }
}

impl World {
    /// The host's timer, on the world's clock.
    pub fn timer(&self) -> Arc<dyn paykit_sdk::Timer> {
        Arc::new(TestTimer {
            clock: Arc::clone(&self.clock),
        })
    }

    pub fn new() -> Self {
        Self::at(START_MS)
    }

    pub fn at(now_ms: u64) -> Self {
        let clock = Arc::new(TestClock::new(now_ms));
        Self::on_clocks(Arc::clone(&clock), clock)
    }

    pub fn on_clocks(clock: Arc<TestClock>, bob_clock: Arc<TestClock>) -> Self {
        let seeds = Seeds::default();
        let homeserver = Arc::new(TestHomeserver::new());
        let signer = |name: &str, origin: &str, time: &Arc<TestClock>| {
            TestSigner::at(
                TestIdentity::new(&seeds, name),
                origin,
                Arc::clone(time),
                Arc::clone(&homeserver),
                spec(),
            )
        };
        let alice = signer("alice", ALICE_ORIGIN, &clock);
        let bob = signer("bob", BOB_ORIGIN, &bob_clock);
        let carol = signer("carol", CAROL_ORIGIN, &clock);
        let router = Arc::new(Router::new());
        router.add_dispatch(alice.origin(), alice.dispatch());
        router.add_dispatch(bob.origin(), bob.dispatch());
        router.add_dispatch(carol.origin(), carol.dispatch());
        let rail = Arc::new(FakeRail::with_clock(Arc::clone(&clock) as Arc<dyn Clock>));
        Self {
            clock,
            homeserver,
            alice,
            bob,
            carol,
            router,
            rail,
            competing: Default::default(),
        }
    }

    pub fn alice_id(&self) -> [u8; 32] {
        self.alice.identity().public()
    }

    pub fn bob_id(&self) -> [u8; 32] {
        self.bob.identity().public()
    }

    /// The wallet learns a higher signed version through Bob's recipient directory.
    /// The Homeserver still serves the previous document.
    pub async fn bob_directory_version(
        &self,
        wallet: &mut Paykit,
    ) -> pubky_dispatch_core::records::IdentityDoc {
        use paykit_lib::bodies::PrivatePaymentListRequest;
        use pubky_dispatch_core::message::{Message, Sender};
        use pubky_dispatch_core::records::IdentityDoc;
        let mut body = self.bob.body();
        body.version += 1;
        let higher = IdentityDoc::sign(self.bob.identity().key(), body).unwrap();
        self.bob.dispatch().deliver_identity(&higher).unwrap();
        let message = Message::new(
            "paykit.private_payment_list_request",
            Sender {
                identity: self.alice_id(),
                app_id: wallet.app_id(),
            },
            self.bob_id(),
            self.clock.now_ms(),
            vec![],
            PrivatePaymentListRequest::default().to_body().unwrap(),
        )
        .unwrap();
        wallet
            .app_mut()
            .forget_directory(&self.bob_id())
            .await
            .unwrap();
        assert!(!wallet
            .app_mut()
            .recipients_for(&self.bob_id(), &message)
            .await
            .unwrap()
            .is_empty());
        higher
    }

    /// A signer of its own, `name`, at a Dispatch of its own routed at `origin`.
    pub fn signer(&self, name: &str, origin: &str) -> TestSigner {
        let signer = TestSigner::at(
            TestIdentity::new(&Seeds::default(), name),
            origin,
            Arc::clone(&self.clock),
            Arc::clone(&self.homeserver),
            spec(),
        );
        self.router.add_dispatch(signer.origin(), signer.dispatch());
        signer
    }

    pub fn carol_id(&self) -> [u8; 32] {
        self.carol.identity().public()
    }

    /// The approval of app `name` of `signer` for `scopes`.
    pub fn approve(
        &self,
        signer: &TestSigner,
        name: &str,
        scopes: &RequestedScopes,
    ) -> pubky_dispatch_client::app::JoinRequest {
        let keys = signer.identity().app_keys(name);
        let app = AppSpec::new(&scopes.scopes.iter().map(String::as_str).collect::<Vec<_>>())
            .with_permissions(&scopes.permissions);
        signer.approve(&keys, &app).unwrap()
    }

    /// The environment of an app of `signer` on `store`.
    pub fn env(
        &self,
        signer: &TestSigner,
        store: Arc<dyn StateStore>,
    ) -> pubky_dispatch_client::app::AppEnv {
        paykit_sdk::send_before_return();
        signer.env_with(store, Arc::clone(&self.router) as Arc<dyn Transport>)
    }

    /// Join app `name` of `signer` with `scopes` and `config`, on a store of its own, and
    /// finish the join.
    pub async fn join_with(
        &self,
        signer: &TestSigner,
        name: &str,
        scopes: RequestedScopes,
        config: PaykitConfig,
        store: Arc<dyn StateStore>,
    ) -> Paykit {
        let router = Arc::clone(&self.router) as Arc<dyn Transport>;
        self.join_through(signer, name, scopes, config, store, router)
            .await
    }

    /// [`World::join_with`], the app's requests going through `transport`.
    pub async fn join_through(
        &self,
        signer: &TestSigner,
        name: &str,
        scopes: RequestedScopes,
        config: PaykitConfig,
        store: Arc<dyn StateStore>,
        transport: Arc<dyn Transport>,
    ) -> Paykit {
        let request = self.approve(signer, name, &scopes);
        let mut env = self.env(signer, store);
        env.transport = transport;
        let mut app = Paykit::join(
            env,
            config,
            request,
            Arc::clone(&self.rail) as Arc<dyn paykit_sdk::Rail>,
            self.timer(),
        )
        .await
        .unwrap();
        app.receive(None).await.unwrap();
        app
    }

    /// A device clock of its own, at `ms`, for an app loaded with [`World::load_on_clock`]:
    /// the way to model a device clock that is wrong. The world's clock is the Dispatches'
    /// service time, so moving it back makes every Dispatch answer earlier than it did before,
    /// which the client takes as the service's clock going backwards; a wrong device clock
    /// moves this one instead.
    pub fn device_clock(&self, ms: u64) -> Arc<TestClock> {
        Arc::new(TestClock::new(ms))
    }

    /// Load app `app_id` of `signer` from `store`, its device clock `clock` instead of the
    /// world's, which the Dispatches keep.
    pub async fn load_on_clock(
        &self,
        signer: &TestSigner,
        store: Arc<dyn StateStore>,
        app_id: [u8; 16],
        clock: Arc<TestClock>,
    ) -> Paykit {
        self.load_with(signer, store, app_id, clock, PaykitConfig::default())
            .await
    }

    /// [`World::load_on_clock`], with `config`.
    pub async fn load_with(
        &self,
        signer: &TestSigner,
        store: Arc<dyn StateStore>,
        app_id: [u8; 16],
        clock: Arc<TestClock>,
        config: PaykitConfig,
    ) -> Paykit {
        let mut env = self.env(signer, store);
        env.clock = clock as Arc<dyn Clock>;
        Paykit::load(
            env,
            config,
            app_id,
            Arc::clone(&self.rail) as Arc<dyn paykit_sdk::Rail>,
            self.timer(),
        )
        .await
        .unwrap()
    }

    pub async fn join(&self, signer: &TestSigner, name: &str, scopes: RequestedScopes) -> Paykit {
        self.join_with(signer, name, scopes, PaykitConfig::default(), store())
            .await
    }

    /// Alice's wallet, holding `paykit_pay`. Alice buys from bob: the wallet invites him, a
    /// conversation she starts, as at a checkout, so his first request is admitted (Paykit
    /// spec 1).
    pub async fn wallet(&self, name: &str) -> Paykit {
        self.wallet_on(name, store()).await
    }

    /// Alice's wallet, as [`World::wallet`], on `store`.
    pub async fn wallet_on(&self, name: &str, store: Arc<dyn StateStore>) -> Paykit {
        self.wallet_with(name, store, PaykitConfig::default()).await
    }

    /// Alice's wallet, as [`World::wallet_on`], with `config`.
    pub async fn wallet_with(
        &self,
        name: &str,
        store: Arc<dyn StateStore>,
        config: PaykitConfig,
    ) -> Paykit {
        let mut wallet = self
            .join_with(
                &self.alice,
                name,
                AppScopes::new().pay().build().unwrap(),
                config,
                store,
            )
            .await;
        wallet.app_mut().invite(&self.bob_id()).await.unwrap();
        wallet
    }

    /// Bob's shop, holding `paykit_request`.
    pub async fn shop(&self) -> Paykit {
        self.join(
            &self.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
        )
        .await
    }

    /// Bob's labelled selling app, holding `paykit_request:<label>`.
    pub async fn labelled_shop(&self, name: &str, label: &str) -> Paykit {
        let label = Label::parse(label).unwrap();
        self.join(
            &self.bob,
            name,
            AppScopes::new().request_label(&label).build().unwrap(),
        )
        .await
    }
}

/// A config whose attempts carry a day as `orphan_after`, for the scenarios that repeat a
/// handoff hours after it: the default for the fake rail, its hour plus the pre-handoff
/// budget, would have them orphaned by then.
pub fn day_window() -> PaykitConfig {
    PaykitConfig::default().with_orphan_after_s(86_400)
}

pub fn store() -> Arc<dyn StateStore> {
    Arc::new(MemoryStore::new())
}

/// A store whose reads of single shared records fail once armed, while its scans still
/// answer: a collection listed, then a record of it that can't be read again.
#[derive(Default)]
pub struct FailingRecordReads {
    inner: MemoryStore,
    duty_scans: std::sync::atomic::AtomicUsize,
    armed: std::sync::atomic::AtomicBool,
    /// Once set, the read of a held record that brings it to 1 fails, alone.
    countdown: std::sync::atomic::AtomicU64,
    /// One stored value whose next read exceeds the store's limit.
    limited_key: std::sync::Mutex<Option<String>>,
    /// One held record that stays too large until the store's limit is lifted.
    capped_record: std::sync::Mutex<Option<String>>,
    /// While set, every journal entry reads back as bytes that don't read.
    corrupt_journal: std::sync::atomic::AtomicBool,
    /// While set, every listing of the held records fails.
    scans_armed: std::sync::atomic::AtomicBool,
    /// While set, every commit that removes a stored entry of the client fails, as a crash
    /// right before it would.
    forgets_fail: std::sync::atomic::AtomicBool,
    /// The next listing of local keys under this prefix fails, once.
    failing_scan: std::sync::Mutex<Option<Vec<u8>>>,
    /// Set, the next listing or read armed to fail leaves the store down.
    stays_down: std::sync::atomic::AtomicBool,
    /// While set, every read fails.
    down: std::sync::atomic::AtomicBool,
    /// The next listing of a collection's held records fails, once: a restore's read of the
    /// installation's records starts with one.
    failing_record_listing: std::sync::atomic::AtomicBool,
    /// A read of this key fails once, after the given number of reads of it pass.
    failing_get: std::sync::Mutex<Option<(Vec<u8>, u32)>>,
    /// How many scans of the payment journal, or of one obligation's part of it, were started.
    journal_scans: std::sync::atomic::AtomicUsize,
    /// While set, every read of what the client keeps of a history file's records fails.
    filed_fail: std::sync::atomic::AtomicBool,
}

impl FailingRecordReads {
    /// Full listings of duty events started since the last count.
    pub fn take_duty_scans(&self) -> usize {
        self.duty_scans
            .swap(0, std::sync::atomic::Ordering::Relaxed)
    }

    /// How many scans of the payment journal, whole or for one obligation, were started so far,
    /// one read in pages as one.
    pub fn journal_scans(&self) -> usize {
        self.journal_scans.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn limit_next_record(&self, key: &[u8; 32]) {
        *self.limited_key.lock().unwrap() =
            Some(format!("rec/{}", pubky_dispatch_core::enc::b64(key)));
    }

    /// Hold or release repeated reads of the same local record.
    pub fn cap_record(&self, key: Option<&[u8; 32]>) {
        *self.capped_record.lock().unwrap() =
            key.map(|key| format!("rec/{}", pubky_dispatch_core::enc::b64(key)));
    }

    pub fn limit_next_cursor_time(&self) {
        *self.limited_key.lock().unwrap() = Some("p/paykit/ct".into());
    }

    /// Fail every read of a held record from now on.
    pub fn arm(&self) {
        self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail every listing of the held records from now on.
    pub fn arm_scans(&self) {
        self.scans_armed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The store heals: reads pass again.
    pub fn heal(&self) {
        self.armed.store(false, std::sync::atomic::Ordering::SeqCst);
        self.scans_armed
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.countdown.store(0, std::sync::atomic::Ordering::SeqCst);
        self.down.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Serve every journal entry as bytes that don't read, or stop.
    pub fn corrupt_journal(&self, corrupt: bool) {
        self.corrupt_journal
            .store(corrupt, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail every read of what the client keeps of a history file's records, or stop.
    pub fn fail_filed(&self, fail: bool) {
        self.filed_fail
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    fn filed_fails(&self, key: &[u8]) -> bool {
        key.starts_with(b"histr/") && self.filed_fail.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Fail every commit that removes a stored entry of the client, or stop.
    pub fn fail_forgets(&self, fail: bool) {
        self.forgets_fail
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail the next listing of a collection's held records, once.
    pub fn fail_next_record_listing(&self) {
        self.failing_record_listing
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail the next listing of local keys under `prefix`, once.
    pub fn fail_next_scan(&self, prefix: &[u8]) {
        *self.failing_scan.lock().unwrap() = Some(prefix.to_vec());
    }

    /// Once what [`FailingRecordReads::fail_next_scan`] or
    /// [`FailingRecordReads::fail_get_after`] armed fails, fail every read after it too, until
    /// [`FailingRecordReads::heal`].
    pub fn stay_down(&self) {
        self.stays_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The failure of a read that was armed, which may leave the store down.
    fn fails_as_armed(&self) -> pubky_dispatch_client::error::StoreError {
        let stays = self
            .stays_down
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        self.down.store(stays, std::sync::atomic::Ordering::SeqCst);
        pubky_dispatch_client::error::StoreError::Unavailable
    }

    fn is_down(&self) -> bool {
        self.down.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Fail one read of the local key `key`, held or not, after `skip` reads of it pass.
    pub fn fail_get_after(&self, key: &[u8], skip: u32) {
        *self.failing_get.lock().unwrap() = Some((key.to_vec(), skip));
    }

    /// Whether the read [`FailingRecordReads::fail_get_after`] armed failed. It fails no more.
    pub fn get_failed(&self) -> bool {
        self.failing_get.lock().unwrap().take().is_none()
    }

    /// Fail only the `n`th read of a held record from now on, once.
    pub fn fail_nth(&self, n: u64) {
        self.countdown.store(n, std::sync::atomic::Ordering::SeqCst);
    }
}

impl StateStore for FailingRecordReads {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        if self.is_down() || self.filed_fails(key) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        {
            let mut failing = self.failing_get.lock().unwrap();
            if let Some((armed, skip)) = failing.as_mut() {
                if armed.as_slice() == key {
                    if *skip == 0 {
                        *failing = None;
                        return Err(self.fails_as_armed());
                    }
                    *skip -= 1;
                }
            }
        }
        let mut limited = self.limited_key.lock().unwrap();
        let once = limited.as_deref().map(str::as_bytes) == Some(key);
        let capped = self
            .capped_record
            .lock()
            .unwrap()
            .as_deref()
            .map(str::as_bytes)
            == Some(key);
        if once || capped {
            if let Some(stored) = self.inner.get(ns, key)? {
                if once {
                    *limited = None;
                }
                let size = u64::try_from(stored.len()).unwrap();
                return Err(pubky_dispatch_client::error::StoreError::TooLarge {
                    size,
                    cap: size.saturating_sub(1),
                });
            }
        }
        drop(limited);
        if self
            .corrupt_journal
            .load(std::sync::atomic::Ordering::SeqCst)
            && key.starts_with(b"p/paykit/j/")
        {
            return Ok(Some(b"not a journal entry".to_vec()));
        }
        if key.starts_with(b"rec/") {
            if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(pubky_dispatch_client::error::StoreError::Unavailable);
            }
            let left = self.countdown.load(std::sync::atomic::Ordering::SeqCst);
            if left > 0 {
                self.countdown
                    .store(left - 1, std::sync::atomic::Ordering::SeqCst);
                if left == 1 {
                    return Err(pubky_dispatch_client::error::StoreError::Unavailable);
                }
            }
        }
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
        if self.is_down() || self.filed_fails(prefix) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        if prefix == b"duty/" && after.is_none() {
            self.duty_scans
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // The whole journal, or the rows of one obligation's entries.
        let of_journal = prefix == b"p/paykit/j/"
            || prefix.starts_with(b"p/paykit/jo/") && prefix != b"p/paykit/jo/";
        if of_journal && after.is_none() {
            self.journal_scans
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        // The client lists a collection's records by their index (`recc/`), and all of them
        // by their own keys (`rec/`).
        if (prefix.starts_with(b"recc/") || prefix.starts_with(b"rec/"))
            && self.scans_armed.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        if prefix.starts_with(b"recc/")
            && self
                .failing_record_listing
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        let mut failing = self.failing_scan.lock().unwrap();
        if failing
            .as_deref()
            .is_some_and(|armed| prefix.ends_with(armed))
        {
            *failing = None;
            return Err(self.fails_as_armed());
        }
        drop(failing);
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
impl FailingRecordReads {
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
        let forgets = batch.writes().iter().any(|write| {
            matches!(
                write,
                pubky_dispatch_client::store::Write::Delete { key, .. } if key.starts_with(b"parked/")
            )
        });
        if forgets && self.forgets_fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        apply(batch)
    }
}

/// A store that shows the app's copy of the lists (Dispatch wire 7.4.6) as a test sets it:
/// senders flagged, which the scripted Dispatch never flags (its `FAKES.md`), a copy not
/// known to be complete, as after a restore, and reads of the deny list that fail. It
/// answers the client's own list keys (`lc/flag/<pubky>`, `lc/lists_at`, `lc/deny/<pubky>`)
/// in place of the copy it holds, and a flagged sender in the copy of the flagged senders
/// Paykit keeps from the same `GET /allow` (`fg`), once one is kept; everything else is the
/// inner store's.
#[derive(Default)]
pub struct ListsStore {
    inner: MemoryStore,
    flagged: std::sync::Mutex<Vec<Vec<u8>>>,
    flagged_senders: std::sync::Mutex<Vec<[u8; 32]>>,
    flagged_unknown: std::sync::atomic::AtomicBool,
    unknown: std::sync::atomic::AtomicBool,
    read_unknown: std::sync::atomic::AtomicBool,
    deny_fails: std::sync::atomic::AtomicBool,
    pub missing_list_reads: std::sync::atomic::AtomicUsize,
    pub failed_deny_reads: std::sync::atomic::AtomicUsize,
    pending_unblocks_unreadable: std::sync::atomic::AtomicBool,
    flagged_from_next_copy: std::sync::Mutex<Vec<[u8; 32]>>,
    lists_too_large: std::sync::atomic::AtomicBool,
    forgetting_fails: std::sync::atomic::AtomicBool,
}

impl ListsStore {
    /// Show `pubky` flagged in the client's copy of the lists at once, and in Paykit's copy
    /// of the flagged senders (`fg`) only from the next time Paykit writes it, as a sender
    /// flagged since Paykit's last read of the lists.
    pub fn flag_from_next_copy(&self, pubky: &[u8; 32]) {
        let key = format!("lc/flag/{}", pubky_dispatch_core::enc::pubky_id(pubky));
        self.flagged.lock().unwrap().push(key.into_bytes());
        self.flagged_from_next_copy.lock().unwrap().push(*pubky);
    }

    /// Show `pubky` among the flagged senders of the last `GET /allow`.
    pub fn flag(&self, pubky: &[u8; 32]) {
        let key = format!("lc/flag/{}", pubky_dispatch_core::enc::pubky_id(pubky));
        self.flagged.lock().unwrap().push(key.into_bytes());
        self.flagged_senders.lock().unwrap().push(*pubky);
    }

    /// Show Paykit's copy of the flagged senders (`fg`) as not kept, as past its bound, or
    /// stop.
    pub fn flagged_unknown(&self, unknown: bool) {
        self.flagged_unknown
            .store(unknown, std::sync::atomic::Ordering::SeqCst);
    }

    /// Show `pubky` no longer flagged.
    pub fn unflag(&self, pubky: &[u8; 32]) {
        let key = format!("lc/flag/{}", pubky_dispatch_core::enc::pubky_id(pubky));
        self.flagged
            .lock()
            .unwrap()
            .retain(|k| *k != key.as_bytes());
        self.flagged_senders.lock().unwrap().retain(|p| p != pubky);
    }

    /// Show the copy of the lists as never read (`lc/lists_at` absent), or stop.
    pub fn lists_unknown(&self, unknown: bool) {
        self.unknown
            .store(unknown, std::sync::atomic::Ordering::SeqCst);
    }

    /// Show the copy of the lists as a restore leaves it, or stop: the client's never read
    /// (`lc/lists_at`) and Paykit's read of them (`lr`) both absent, as neither is restored.
    pub fn lists_restored(&self, restored: bool) {
        self.lists_unknown(restored);
        self.read_unknown
            .store(restored, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail every read of a deny-list entry, or stop.
    pub fn deny_reads_fail(&self, fail: bool) {
        self.deny_fails
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Refuse every commit that replaces the client's copy of the lists (`lc/lists_at`) as
    /// too large for one commit, or stop.
    pub fn lists_too_large(&self, too_large: bool) {
        self.lists_too_large
            .store(too_large, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail the next commit that drops the time of Paykit's read of the lists (`lr`).
    pub fn fail_forgetting_once(&self) {
        self.forgetting_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn pending_unblocks_unreadable(&self, unreadable: bool) {
        self.pending_unblocks_unreadable
            .store(unreadable, std::sync::atomic::Ordering::SeqCst);
    }
}

impl StateStore for ListsStore {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        if self.unknown.load(std::sync::atomic::Ordering::SeqCst) && key == b"lc/lists_at" {
            self.missing_list_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Ok(None);
        }
        if self.read_unknown.load(std::sync::atomic::Ordering::SeqCst) && key == b"p/paykit/lr" {
            return Ok(None);
        }
        if key == b"p/paykit/bf"
            && self
                .pending_unblocks_unreadable
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        if self.deny_fails.load(std::sync::atomic::Ordering::SeqCst) && key.starts_with(b"lc/deny/")
        {
            self.failed_deny_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        if self.flagged.lock().unwrap().iter().any(|k| k == key) {
            return Ok(Some(Vec::new()));
        }
        // Paykit's own keys are under the client's protocol namespace, `p/paykit/`.
        if key == b"p/paykit/fg" {
            if self
                .flagged_unknown
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Ok(None);
            }
            let Some(kept) = self.inner.get(ns, key)? else {
                return Ok(None);
            };
            let mut copy: Value = serde_json::from_slice(&kept).unwrap();
            let senders = copy["d"].as_array_mut().unwrap();
            for pubky in self.flagged_senders.lock().unwrap().iter() {
                let pubky = serde_json::to_value(pubky).unwrap();
                if !senders.contains(&pubky) {
                    senders.push(pubky);
                }
            }
            return Ok(Some(serde_json::to_vec(&copy).unwrap()));
        }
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
impl ListsStore {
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
        let copies_flagged = batch.writes().iter().any(|write| {
            matches!(write, pubky_dispatch_client::store::Write::Put { key, .. } if key == b"p/paykit/fg")
        });
        let copies_lists = batch.writes().iter().any(|write| {
            matches!(write, pubky_dispatch_client::store::Write::Put { key, .. } if key == b"lc/lists_at")
        });
        if copies_lists
            && self
                .lists_too_large
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(pubky_dispatch_client::error::StoreError::TooLarge { size: 1, cap: 0 });
        }
        let forgets = batch.writes().iter().any(|write| {
            matches!(write, pubky_dispatch_client::store::Write::Delete { key, .. } if key == b"p/paykit/lr")
        });
        if forgets
            && self
                .forgetting_fails
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        let outcome = apply(batch)?;
        if copies_flagged {
            let from_now = std::mem::take(&mut *self.flagged_from_next_copy.lock().unwrap());
            self.flagged_senders.lock().unwrap().extend(from_now);
        }
        Ok(outcome)
    }
}

pub fn btc(value: &str) -> PaymentAmount {
    PaymentAmount {
        value: Decimal::new(value).unwrap(),
        asset: Asset::new("btc").unwrap(),
    }
}

pub fn endpoint(id: &str) -> PaymentEndpointIdentifier {
    PaymentEndpointIdentifier::new(id).unwrap()
}

/// A one-time request for `value` btc, paid to one invoice of the sending app, expiring a day
/// from now.
pub fn draft(value: &str, now: u64) -> RequestDraft {
    let mut endpoints = std::collections::BTreeMap::new();
    endpoints.insert(
        endpoint("btc-lightning-bolt11"),
        PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
    );
    RequestDraft::new(
        btc(value),
        PaymentReference::new("order-1").unwrap(),
        RequestDestination::Endpoints(endpoints),
    )
    .with_proposal_expires_at_ms(now + 24 * HOUR_MS)
}

/// `draft`, offering a second endpoint: the records then don't tell which of the two a
/// payment went to, so a restore rebuilds no journal entry for one made after its backup
/// (Paykit spec 7.2).
pub fn with_two_endpoints(mut draft: RequestDraft) -> RequestDraft {
    let RequestDestination::Endpoints(endpoints) = &mut draft.destination else {
        panic!("expected endpoint destinations");
    };
    endpoints.insert(
        endpoint("btc-lightning-bolt12"),
        PaymentEndpointPayload::new("lno1second").unwrap(),
    );
    draft
}

/// The settlement a payee's record names beside the receipt of `proof`, by what the fake rail
/// names for it (Paykit wire 5.3, Settlement credited).
pub fn recorded_settlement(
    proof: &paykit_lib::records::StoredMessage,
) -> Option<paykit_lib::records::RecordedSettlement> {
    let paykit_lib::Body::PaymentProof(proof) = proof.body() else {
        panic!("not a proof")
    };
    let id = paykit_sdk::rail::fake_settlement_id(&proof.proof).unwrap();
    let id = paykit_lib::SettlementId::new(id).unwrap();
    Some(paykit_lib::records::RecordedSettlement::Named(id))
}

/// The copy of `peer`'s `identity.json` once its Homeserver was read if a read is due, or
/// with `refresh`; its Dispatch isn't asked.
pub async fn homeserver_copy(app: &mut Paykit, peer: &[u8; 32], refresh: bool) -> PeerIdentity {
    let app = app.app_mut();
    let mut lookup = app.begin_identity_lookup(peer, refresh).await.unwrap();
    if lookup.identity.is_none() {
        let answer = lookup.ask.unwrap().ask().await;
        lookup = app.continue_identity_lookup(answer).await.unwrap();
    }
    lookup.identity.unwrap()
}

/// Bob sends alice a request from `shop`; alice's `wallets` receive it. Returns the request.
pub async fn request_from(shop: &mut Paykit, alice: [u8; 32], draft: RequestDraft) -> RequestRef {
    let sent = shop.send_request(alice, draft).await.unwrap();
    sent.request.expect("the request is accepted at once")
}

/// Join alice's `wallet` and bob's `shop`, and have the wallet receive a request from the shop
/// for `value` btc.
pub async fn received_request(w: &World, value: &str) -> (Paykit, Paykit, RequestRef) {
    let mut wallet = Box::pin(w.wallet("wallet")).await;
    let mut shop = Box::pin(w.shop()).await;
    let request = draft(value, w.clock.now_ms());
    let request = Box::pin(request_from(&mut shop, w.alice_id(), request)).await;
    wallet.receive(None).await.unwrap();
    (wallet, shop, request)
}

/// Pay `request` with the default options while the method call hangs, and return the attempt
/// left in flight.
pub async fn pay_hanging(w: &World, app: &mut Paykit, request: &RequestRef) -> AttemptId {
    w.rail.next(Behaviour::Hang);
    let paid = app.pay_request(request, PayOptions::default()).await;
    match paid.outcome.unwrap() {
        PayOutcome::Pending { attempt_id, .. } => attempt_id,
        outcome => panic!("the payment isn't in flight: {outcome:?}"),
    }
}

impl World {
    /// A message of `kind` with `body` and `refs` from `signer`'s app `app`, entered into the
    /// Dispatch of `to` for its apps `targets`, as if its inbox had accepted it. Returns the
    /// `msg_id`.
    // A test fixture naming the sender, the recipient and the message in full.
    #[allow(clippy::too_many_arguments)]
    pub fn inject(
        &self,
        signer: &TestSigner,
        app: &str,
        to: &TestSigner,
        targets: &[[u8; 16]],
        kind: &str,
        refs: Vec<[u8; 32]>,
        body: serde_json::Map<String, Value>,
    ) -> String {
        let keys = signer.identity().app_keys(app);
        let cert = signer.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
        let message = pubky_dispatch_core::message::Message::new(
            kind,
            pubky_dispatch_core::message::Sender::of_app(signer.identity().public(), &keys),
            to.identity().public(),
            self.clock.now_ms(),
            refs,
            body,
        )
        .unwrap();
        let plaintext = message.sign(&keys).unwrap();
        to.dispatch()
            .send_plaintext(signer.identity().public(), &cert, &plaintext, targets)
            .unwrap();
        message.msg_id
    }

    /// Show the payment `proof` states as one the fake rail confirms, as a payment made
    /// outside it (Paykit spec 8.4, "Opened once verified").
    pub fn confirm_proof(&self, proof: &paykit_lib::bodies::PaymentProof) {
        self.rail.confirm_payment(
            &proof.attempt_id,
            None,
            proof.amount.clone().unwrap(),
            proof.proof.clone(),
        );
    }

    /// A message of `kind` with `body` and `refs`, signed by `signer`'s app `app` for `to`,
    /// and not delivered: [`World::deliver`] enters it later, as a re-send would.
    pub fn sign_as(
        &self,
        signer: &TestSigner,
        app: &str,
        to: &TestSigner,
        kind: &str,
        refs: Vec<[u8; 32]>,
        body: serde_json::Map<String, Value>,
    ) -> pubky_dispatch_core::message::MessagePlaintext {
        let keys = signer.identity().app_keys(app);
        let message = pubky_dispatch_core::message::Message::new(
            kind,
            pubky_dispatch_core::message::Sender::of_app(signer.identity().public(), &keys),
            to.identity().public(),
            self.clock.now_ms(),
            refs,
            body,
        )
        .unwrap();
        message.sign(&keys).unwrap()
    }

    /// Enter `plaintext`, signed by `signer`'s app `app`, into the Dispatch of `to` for its apps
    /// `targets`, as if its inbox had accepted it now.
    pub fn deliver(
        &self,
        signer: &TestSigner,
        app: &str,
        to: &TestSigner,
        targets: &[[u8; 16]],
        plaintext: &pubky_dispatch_core::message::MessagePlaintext,
    ) {
        let keys = signer.identity().app_keys(app);
        let cert = signer.dispatch().app(&keys.app_id_bytes()).cert.unwrap();
        to.dispatch()
            .send_plaintext(signer.identity().public(), &cert, plaintext, targets)
            .unwrap();
    }

    /// Keep in `shop` that `version` of its list offered alice `endpoints` until
    /// `expires_at`, as the write that reserves a version does (Paykit spec 8.4, "Only what it
    /// offered"), for a list a test signs itself.
    pub async fn offered_to_alice(
        &self,
        shop: &mut Paykit,
        version: paykit_lib::ListVersion,
        endpoints: &std::collections::BTreeMap<
            PaymentEndpointIdentifier,
            paykit_lib::bodies::ListEndpoint,
        >,
        expires_at: u64,
    ) {
        let endpoints: serde_json::Map<String, Value> = endpoints
            .iter()
            .map(|(id, endpoint)| {
                let offered = serde_json::json!({
                    "payload": endpoint.payload.as_str(), "single_use": endpoint.single_use
                });
                (id.as_str().to_owned(), offered)
            })
            .collect();
        let offer = serde_json::json!({ "v": 11, "d": {
            "recipient": self.alice_id(), "version": version, "expires": expires_at,
            "endpoints": endpoints,
        }});
        shop.app_mut()
            .protocol_commit(
                "paykit",
                &[pubky_dispatch_client::app::LocalWrite::Put {
                    key: offer_key(&self.alice_id(), version).into_bytes(),
                    value: serde_json::to_vec(&offer).unwrap(),
                }],
            )
            .await
            .unwrap();
    }

    /// Bob's `shop` sends alice's apps `targets` a Private Payment List of `version`, with a
    /// single-use on-chain endpoint and a reusable Lightning offer, for 30 days. Bob shares
    /// his list with alice, a conversation he starts: his Dispatch admits her proofs.
    pub async fn list_to_alice(
        &self,
        shop: &mut Paykit,
        targets: &[[u8; 16]],
        version: paykit_lib::ListVersion,
    ) -> String {
        let mut endpoints = std::collections::BTreeMap::new();
        endpoints.insert(
            endpoint("btc-bitcoin-p2wpkh"),
            paykit_lib::bodies::ListEndpoint {
                payload: PaymentEndpointPayload::new(&single_use_payload(version)).unwrap(),
                single_use: true,
            },
        );
        endpoints.insert(
            endpoint("btc-lightning-bolt12"),
            paykit_lib::bodies::ListEndpoint {
                payload: PaymentEndpointPayload::new("lno1reusable").unwrap(),
                single_use: false,
            },
        );
        self.list_to_alice_with(shop, targets, version, endpoints)
            .await
    }

    /// Bob's `shop` sends alice's apps `targets` a Private Payment List of `version` with
    /// `endpoints`, for 30 days, as [`World::list_to_alice`]. The shop keeps what it offered,
    /// as its own publication does.
    pub async fn list_to_alice_with(
        &self,
        shop: &mut Paykit,
        targets: &[[u8; 16]],
        version: paykit_lib::ListVersion,
        endpoints: std::collections::BTreeMap<
            PaymentEndpointIdentifier,
            paykit_lib::bodies::ListEndpoint,
        >,
    ) -> String {
        shop.app_mut().invite(&self.alice_id()).await.unwrap();
        let expires_at = self.clock.now_ms() + 30 * 24 * HOUR_MS;
        self.offered_to_alice(shop, version, &endpoints, expires_at)
            .await;
        let body = paykit_lib::bodies::PrivatePaymentList {
            version,
            payment_endpoints: endpoints,
            expires_at,
        }
        .to_body()
        .unwrap();
        self.inject(
            &self.bob,
            "shop",
            &self.alice,
            targets,
            "paykit.private_payment_list",
            Vec::new(),
            body,
        )
    }

    /// How many record writes `signer`'s Dispatch applied to the record `key`.
    pub fn record_writes(&self, signer: &TestSigner, key: &[u8; 32]) -> usize {
        signer
            .dispatch()
            .applied()
            .iter()
            .filter(|op| matches!(&op.body().kind, OpKind::RecordPut(put) if put.key == *key))
            .count()
    }
}

/// A Homeserver whose reads of `identity.json` follow a script, once armed: each step names
/// an identity, how long its next read of that identity takes on the clock, and whether it
/// then fails. Every other read goes to the world's Homeserver.
pub struct ScriptedIdentityReads {
    pub inner: Arc<TestHomeserver>,
    pub clock: Arc<TestClock>,
    steps: std::sync::Mutex<std::collections::VecDeque<([u8; 32], u64, bool)>>,
}

impl ScriptedIdentityReads {
    pub fn new(inner: Arc<TestHomeserver>, clock: Arc<TestClock>) -> Self {
        Self {
            inner,
            clock,
            steps: std::sync::Mutex::new(std::collections::VecDeque::new()),
        }
    }

    /// The next read of `identity`'s `identity.json` takes `delay_ms`, then fails or not.
    pub fn then(&self, identity: [u8; 32], delay_ms: u64, fails: bool) {
        self.steps
            .lock()
            .unwrap()
            .push_back((identity, delay_ms, fails));
    }
}

impl pubky_dispatch_client::app::HomeserverReader for ScriptedIdentityReads {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, pubky_dispatch_client::error::TransportError>,
    > {
        let step = {
            let mut steps = self.steps.lock().unwrap();
            let due = path == pubky_dispatch_core::records::IDENTITY_PATH
                && steps.front().is_some_and(|(who, _, _)| *who == identity);
            if due {
                steps.pop_front()
            } else {
                None
            }
        };
        if let Some((_, delay_ms, fails)) = step {
            self.clock.advance_ms(delay_ms);
            if fails {
                return Box::pin(async {
                    Err(pubky_dispatch_client::error::TransportError::Connect(
                        "slow, then failed".into(),
                    ))
                });
            }
        }
        self.inner.get(identity, path, limit_ms)
    }
}

impl World {
    /// Load app `app_id` of `signer` from `store`, reading Homeservers through `homeserver`.
    pub async fn load_with_homeserver(
        &self,
        signer: &TestSigner,
        store: Arc<dyn StateStore>,
        app_id: [u8; 16],
        homeserver: Arc<dyn pubky_dispatch_client::app::HomeserverReader>,
    ) -> Paykit {
        let mut env = self.env(signer, store);
        env.homeserver = homeserver;
        Paykit::load(
            env,
            PaykitConfig::default(),
            app_id,
            Arc::clone(&self.rail) as Arc<dyn paykit_sdk::Rail>,
            self.timer(),
        )
        .await
        .unwrap()
    }
}

/// A hook [`ReadHook`] runs once.
type Hook = Box<dyn FnOnce() + Send>;

/// When a hook of [`ReadHook`] runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Around {
    Before,
    After,
}

/// A transport that runs a hook once, around the answer to the next `GET` whose path holds a
/// part it was given: before the server answers, so that read shows what the hook writes, or
/// once it has, before the app gets the answer, so what the hook writes lands after that read.
/// Every request goes through the world's router.
pub struct ReadHook {
    pub inner: Arc<Router>,
    hook: std::sync::Mutex<Option<(String, Around, Hook)>>,
    fired: std::sync::atomic::AtomicBool,
}

impl ReadHook {
    pub fn new(inner: Arc<Router>) -> Self {
        Self {
            inner,
            hook: std::sync::Mutex::new(None),
            fired: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Run `hook` once, right after the next `GET` whose path holds `part` is answered.
    pub fn after_read(&self, part: &str, hook: impl FnOnce() + Send + 'static) {
        *self.hook.lock().unwrap() = Some((part.to_owned(), Around::After, Box::new(hook)));
    }

    /// Run `hook` once, right before the next `GET` whose path holds `part` is answered.
    pub fn before_read(&self, part: &str, hook: impl FnOnce() + Send + 'static) {
        *self.hook.lock().unwrap() = Some((part.to_owned(), Around::Before, Box::new(hook)));
    }

    /// Whether the hook ran.
    pub fn fired(&self) -> bool {
        self.fired.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether a hook still waits for its read, one that another armed included.
    pub fn waits(&self) -> bool {
        self.hook.lock().unwrap().is_some()
    }
}

impl Transport for ReadHook {
    fn sleep(&self, ms: u64) -> pubky_dispatch_client::transport::BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        let hook = {
            let mut armed = self.hook.lock().unwrap();
            let due = request.method == "GET"
                && armed
                    .as_ref()
                    .is_some_and(|(part, ..)| request.path_and_query.contains(part.as_str()));
            if due {
                armed.take().map(|(_, around, hook)| (around, hook))
            } else {
                None
            }
        };
        let run = |hook: Hook| {
            hook();
            self.fired.store(true, std::sync::atomic::Ordering::SeqCst);
        };
        Box::pin(async move {
            let after = match hook {
                Some((Around::Before, hook)) => {
                    run(hook);
                    None
                }
                Some((Around::After, hook)) => Some(hook),
                None => None,
            };
            let answer = self.inner.send(request).await;
            if let Some(hook) = after {
                run(hook);
            }
            answer
        })
    }
}

/// A transport whose public reads of one Dispatch's `identity.json` hang while held: a slow
/// dispatch. Every other request goes through the world's router.
pub struct SlowDispatch {
    pub inner: Arc<Router>,
    pub origin: String,
    held: std::sync::atomic::AtomicBool,
    wakers: std::sync::Mutex<Vec<std::task::Waker>>,
    /// Once released, the next held read takes this long on this clock to answer.
    answer_delay: std::sync::Mutex<Option<(Arc<TestClock>, u64)>>,
}

impl SlowDispatch {
    pub fn new(inner: Arc<Router>, origin: &str) -> Self {
        Self {
            inner,
            origin: origin.to_owned(),
            held: std::sync::atomic::AtomicBool::new(true),
            wakers: std::sync::Mutex::new(Vec::new()),
            answer_delay: std::sync::Mutex::new(None),
        }
    }

    /// Whether a public identity read is waiting on this dispatch.
    pub fn has_waiter(&self) -> bool {
        !self.wakers.lock().unwrap().is_empty()
    }

    /// The next held read, once released, takes `ms` on `clock` to answer.
    pub fn delay_answer(&self, clock: Arc<TestClock>, ms: u64) {
        *self.answer_delay.lock().unwrap() = Some((clock, ms));
    }

    /// The Dispatch answers from now on, the reads held included.
    pub fn release(&self) {
        self.held.store(false, std::sync::atomic::Ordering::SeqCst);
        for waker in self.wakers.lock().unwrap().drain(..) {
            waker.wake();
        }
    }
}

impl Transport for SlowDispatch {
    fn sleep(&self, ms: u64) -> pubky_dispatch_client::transport::BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        let slow = request.origin == self.origin
            && request.method == "GET"
            && request.path_and_query.ends_with("/identity");
        Box::pin(async move {
            if slow {
                std::future::poll_fn(|cx| {
                    if self.held.load(std::sync::atomic::Ordering::SeqCst) {
                        self.wakers.lock().unwrap().push(cx.waker().clone());
                        std::task::Poll::Pending
                    } else {
                        std::task::Poll::Ready(())
                    }
                })
                .await;
                if let Some((clock, ms)) = self.answer_delay.lock().unwrap().take() {
                    clock.advance_ms(ms);
                }
            }
            self.inner.send(request).await
        })
    }
}

/// The world's Dispatch services, where the next answer to an operation batch (`/ops`), once armed,
/// takes `ms` on the clock: the call returns after the batch was applied, the clock moved on.
pub struct SlowOps {
    pub inner: Arc<Router>,
    delay: std::sync::Mutex<Option<(Arc<TestClock>, u64)>>,
}

impl SlowOps {
    pub fn new(inner: Arc<Router>) -> Self {
        Self {
            inner,
            delay: std::sync::Mutex::new(None),
        }
    }

    /// The next batch's answer takes `ms` on `clock`.
    pub fn delay_next(&self, clock: Arc<TestClock>, ms: u64) {
        *self.delay.lock().unwrap() = Some((clock, ms));
    }
}

impl Transport for SlowOps {
    fn sleep(&self, ms: u64) -> pubky_dispatch_client::transport::BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(
        &self,
        request: pubky_dispatch_client::transport::Request,
    ) -> pubky_dispatch_client::transport::BoxFuture<
        '_,
        Result<
            pubky_dispatch_client::transport::Response,
            pubky_dispatch_client::error::TransportError,
        >,
    > {
        let ops = request.method == "POST" && request.path_and_query.ends_with("/ops");
        Box::pin(async move {
            let answer = self.inner.send(request).await;
            if ops {
                if let Some((clock, ms)) = self.delay.lock().unwrap().take() {
                    clock.advance_ms(ms);
                }
            }
            answer
        })
    }
}

impl World {
    /// Load app `app_id` of `signer` from `store`, its requests going through `transport`.
    pub async fn load_with_transport(
        &self,
        signer: &TestSigner,
        store: Arc<dyn StateStore>,
        app_id: [u8; 16],
        transport: Arc<dyn Transport>,
    ) -> Paykit {
        let mut env = self.env(signer, store);
        env.transport = transport;
        Paykit::load(
            env,
            PaykitConfig::default(),
            app_id,
            Arc::clone(&self.rail) as Arc<dyn paykit_sdk::Rail>,
            self.timer(),
        )
        .await
        .unwrap()
    }
}

/// An original message reported for reconciliation without a new local delivery.
pub async fn possibly_delivered(app: &Paykit, msg_id: &str) -> bool {
    app.message_delivery(msg_id).await.unwrap().is_none()
        && app.notices().await.unwrap().iter().any(|notice| {
            notice.kind == paykit_sdk::NoticeKind::PossiblyDelivered
                && notice.msg_id.as_deref() == Some(msg_id)
                && notice.message_hash.is_some()
        })
}

/// The re-send requests `app` delivered to `to`, as their `accepted_from` and
/// `accepted_until`, in the order delivered.
pub async fn asked(app: &Paykit, to: &[u8; 32]) -> Vec<(Option<u64>, Option<u64>)> {
    let mut sent = app.app().sent_to(to, 0, u64::MAX).await.unwrap();
    sent.sort_by_key(|m| m.accepted_at_ms);
    sent.iter()
        .filter(|m| m.kind == "paykit.resend_request")
        .map(|m| {
            let message = pubky_dispatch_core::message::Message::parse(
                m.plaintext.json(),
                paykit_lib::kinds::OPAQUE_MEMBERS,
            )
            .unwrap();
            let body = paykit_lib::bodies::ResendRequest::from_body(&message.body).unwrap();
            (body.accepted_from, body.accepted_until)
        })
        .collect()
}

/// Marks of messages dropped before they were taken, under `prefix` (`pd/` or `ud/`), for
/// `n` made-up senders `[i + 100; 32]`, the `i`-th with both times `latest + i`, not yet due.
/// Returns the senders, in that order.
pub async fn seed_marks(app: &mut Paykit, prefix: &str, n: usize, latest: u64) -> Vec<[u8; 32]> {
    let marks: Vec<_> = (0..n)
        .map(|i| {
            (
                [u8::try_from(i + 100).unwrap(); 32],
                latest + u64::try_from(i).unwrap(),
            )
        })
        .collect();
    seed_marks_of(app, prefix, &marks).await;
    marks.into_iter().map(|(sender, _)| sender).collect()
}

/// [`seed_marks`] for `marks`, each a sender and both its mark's times.
pub async fn seed_marks_of(app: &mut Paykit, prefix: &str, marks: &[([u8; 32], u64)]) {
    let mut writes = Vec::new();
    for (sender, at) in marks {
        let value = serde_json::json!({
            "v": 11,
            "d": {
                "sender": pubky_dispatch_core::enc::b64(sender),
                "earliest_ms": at,
                "latest_ms": at,
                "due": false,
                "asked_at_ms": null,
                "queued": null,
            }
        });
        writes.push(pubky_dispatch_client::app::LocalWrite::Put {
            key: format!("{prefix}{}", pubky_dispatch_core::enc::b64(sender)).into_bytes(),
            value: serde_json::to_vec(&value).unwrap(),
        });
    }
    app.app_mut()
        .protocol_commit("paykit", &writes)
        .await
        .unwrap();
}

/// The senders holding a mark under `prefix`.
pub async fn mark_senders(app: &Paykit, prefix: &str) -> Vec<[u8; 32]> {
    app.app()
        .protocol_scan("paykit", prefix.as_bytes())
        .await
        .unwrap()
        .into_iter()
        .map(|(key, _)| {
            let rest = std::str::from_utf8(&key[prefix.len()..]).unwrap();
            pubky_dispatch_core::enc::unb64_array::<32>(rest).unwrap()
        })
        .collect()
}

/// The next `n` batches at `signer`'s Dispatch are refused for good, `403 permission_missing`,
/// as an effect the Dispatch refuses whatever is sent again.
pub fn refuse_writes(signer: &TestSigner, n: usize) {
    for _ in 0..n {
        signer
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
                current: serde_json::Value::Null,
            });
    }
}

/// Whether `error` is Paykit's corrupt-store error: state read back that doesn't verify.
pub fn is_corrupt(error: &paykit_sdk::PaykitError) -> bool {
    matches!(
        error,
        paykit_sdk::PaykitError::Client(pubky_dispatch_client::app::AppError::Store(
            pubky_dispatch_client::error::StoreError::Corrupt
        ))
    )
}

/// Bob's shop sends `request` again, as a re-send does.
pub async fn send_request_again(w: &World, shop: &mut Paykit, request: &RequestRef) {
    let sent = shop
        .app()
        .sent_to(&w.alice_id(), 0, u64::MAX)
        .await
        .unwrap();
    let msg_id = sent
        .iter()
        .find(|s| s.plaintext.hash() == request.request_hash)
        .unwrap()
        .msg_id
        .clone();
    shop.app_mut().resend(&msg_id).await.unwrap();
}

/// Give the restore an unknown verdict (Dispatch spec 12.4, "The held cursor"): before its
/// `identity.json` is confirmed, `app` reads past the backup's position, which the
/// registration of the restore's own key is after, and moves its cursor there.
pub async fn restore_with_unknown_cursor(app: &mut Paykit) {
    // A wallet with many records lists them in its first reads, before it gets to the feed.
    for _ in 0..8 {
        app.app_mut().receive_and_look_up(None).await.unwrap();
        app.app_mut().flush_cursor().await.unwrap();
        if app.app().restore_held_cursor().is_some() {
            break;
        }
    }
    assert_eq!(
        app.app().restore_held_cursor(),
        Some(pubky_dispatch_client::app::HeldCursor::Unknown)
    );
}

/// `app`'s view of `request` read by itself, which is its entry in the list, field by field.
pub async fn as_listed(app: &Paykit, request: &RequestRef) -> paykit_sdk::RequestView {
    let view = app.request(request).await.unwrap();
    let listed = app.requests().await.unwrap();
    let listed: Vec<_> = listed.iter().filter(|v| v.request == *request).collect();
    assert_eq!(listed, [&view]);
    view
}

/// The current hold of a readable request, as shown to the user.
pub async fn held(app: &Paykit, request: &paykit_sdk::RequestRef) -> paykit_sdk::HeldRequest {
    app.request(request)
        .await
        .unwrap()
        .held
        .expect("the request is held")
}

/// Whether `refusal` leaves a request to the user, no hold covering it: it may be an old one
/// sent again after a restore or a `missed` item (Paykit spec 7.2).
pub fn may_be_sent_again(refusal: &paykit_sdk::Refusal) -> bool {
    matches!(refusal, paykit_sdk::Refusal::NotAutomatic(why) if why.contains("Paykit spec 7.2"))
}

/// Options confirming the current hold when this request can be shown as held.
pub async fn over_hold(app: &Paykit, request: &paykit_sdk::RequestRef) -> paykit_sdk::PayOptions {
    match app.request(request).await.ok().and_then(|view| view.held) {
        Some(held) => paykit_sdk::PayOptions::default().with_possibly_cancelled_confirmed(held),
        None => paykit_sdk::PayOptions::default(),
    }
}

/// The Private Payment List version `(generation, counter)` (Paykit wire 4.13).
pub fn list_version(generation: u64, counter: u64) -> paykit_lib::ListVersion {
    paykit_lib::ListVersion::new(generation, counter).unwrap()
}

/// The key a shop keeps what `version` of its list offered `recipient` at.
pub fn offer_key(recipient: &[u8; 32], version: paykit_lib::ListVersion) -> String {
    format!(
        "lof/{}/{:020}/{:020}",
        pubky_dispatch_core::enc::b64(recipient),
        version.generation(),
        version.counter()
    )
}

/// The single-use on-chain payload of [`World::list_to_alice`]'s list of `version`.
pub fn single_use_payload(version: paykit_lib::ListVersion) -> String {
    format!("bc1qsingle{}x{}", version.generation(), version.counter())
}

/// A store that, once armed, fails the client's next commit that keeps a batch
/// (`opq/<batch_id>`), once, applying nothing.
#[derive(Default)]
pub struct FailNextKeep {
    inner: pubky_dispatch_client::store::MemoryStore,
    before: std::sync::atomic::AtomicBool,
    after: std::sync::atomic::AtomicBool,
    unread: std::sync::atomic::AtomicBool,
    read: std::sync::atomic::AtomicBool,
    settled: std::sync::atomic::AtomicBool,
    outbox_unread: std::sync::atomic::AtomicBool,
    outbox_down: std::sync::atomic::AtomicBool,
    outbox_read: std::sync::atomic::AtomicBool,
    sent_read: std::sync::atomic::AtomicBool,
    pending_unread: std::sync::atomic::AtomicBool,
    pending_down: std::sync::atomic::AtomicBool,
    keep_after_settle: std::sync::atomic::AtomicBool,
    outbox_after_confirmation: std::sync::atomic::AtomicBool,
}

impl pubky_dispatch_client::store::StateStore for FailNextKeep {
    fn get(
        &self,
        ns: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, pubky_dispatch_client::error::StoreError> {
        self.fail_pending_read(key)?;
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
        self.fail_pending_read(prefix)?;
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
impl FailNextKeep {
    pub fn fail_before_keep(&self) {
        self.before.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn lose_keep_answer(&self) {
        self.after.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// With the lost answer, fail the client's next read of a kept batch (`opq/`) after it,
    /// once: the client can't tell whether its batch is kept.
    pub fn fail_next_pending_read(&self) {
        self.unread.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Lose the answer of the client's next commit that removes a kept batch, once: the
    /// commit applied, and the client can't tell.
    pub fn lose_settle_answer(&self) {
        self.settled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Once the client's next commit that removes a kept batch applied, fail its next commit
    /// that keeps one, once: the batch that takes the removed one's place is never kept.
    pub fn fail_keep_after_settle(&self) {
        self.keep_after_settle
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// With the lost answer, fail every read of a kept batch after it, until
    /// [`FailNextKeep::heal_pending`]: nothing can say whether the batch is kept.
    pub fn fail_pending_reads(&self) {
        self.pending_unread
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn heal_pending(&self) {
        self.pending_down
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    /// Fail the client's next read of the outbox, once.
    pub fn fail_next_outbox_read(&self) {
        self.outbox_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Fail the client's next read of a message it sent, once.
    pub fn fail_next_sent_read(&self) {
        self.sent_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Once the client's next commit that queues a message applied, fail every read of
    /// its outbox until [`FailNextKeep::heal_outbox`].
    pub fn fail_outbox_after_queue(&self) {
        self.outbox_unread
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Once a commit that keeps the user's confirmation of a list applied, fail the client's
    /// next read of the outbox, once.
    pub fn fail_next_outbox_read_after_confirmation(&self) {
        self.outbox_after_confirmation
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn heal_outbox(&self) {
        self.outbox_down
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    fn fail_pending_read(
        &self,
        key: &[u8],
    ) -> Result<(), pubky_dispatch_client::error::StoreError> {
        if key.starts_with(b"opq/")
            && (self.read.swap(false, std::sync::atomic::Ordering::SeqCst)
                || self.pending_down.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        if key.starts_with(b"out/")
            && self
                .outbox_read
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        if key.starts_with(b"sent/")
            && self
                .sent_read
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        if key.starts_with(b"out/") && self.outbox_down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        Ok(())
    }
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
        use pubky_dispatch_client::store::Write;
        use std::sync::atomic::Ordering;
        let settles = batch
            .writes()
            .iter()
            .any(|write| matches!(write, Write::Delete { key, .. } if key.starts_with(b"opq/")));
        let keeps = batch
            .writes()
            .iter()
            .any(|write| matches!(write, Write::Put { key, .. } if key.starts_with(b"opq/")));
        let queues = batch
            .writes()
            .iter()
            .any(|write| matches!(write, Write::Put { key, .. } if key.starts_with(b"out/")));
        let confirms = batch.writes().iter().any(|write| {
            matches!(write, Write::Put { value, .. }
                if value.windows(16).any(|part| part == br#""confirmed":true"#))
        });
        if keeps && self.before.swap(false, Ordering::SeqCst) {
            return Err(pubky_dispatch_client::error::StoreError::Unavailable);
        }
        let outcome = apply(batch)?;
        if keeps && self.after.swap(false, Ordering::SeqCst) {
            if self.unread.swap(false, Ordering::SeqCst) {
                self.read.store(true, Ordering::SeqCst);
            }
            if self.pending_unread.swap(false, Ordering::SeqCst) {
                self.pending_down.store(true, Ordering::SeqCst);
            }
            return Err(pubky_dispatch_client::error::StoreError::Unknown);
        }
        if queues && self.outbox_unread.swap(false, Ordering::SeqCst) {
            self.outbox_down.store(true, Ordering::SeqCst);
        }
        if confirms && self.outbox_after_confirmation.swap(false, Ordering::SeqCst) {
            self.outbox_read.store(true, Ordering::SeqCst);
        }
        if settles && self.keep_after_settle.swap(false, Ordering::SeqCst) {
            self.before.store(true, Ordering::SeqCst);
        }
        if settles && self.settled.swap(false, Ordering::SeqCst) {
            return Err(pubky_dispatch_client::error::StoreError::Unknown);
        }
        Ok(outcome)
    }
}

/// A batch `app` makes that the client keeps, its send rate-limited at `signer`'s Dispatch,
/// named at the marker of the later write of the message kept at `kept`, a `pr/` or `dw/`
/// key, as the client names it: that write is held, as a later write kept on a full account
/// is (Paykit spec 8.1, Stored entries, Kept batch).
pub async fn hold_kept_write(signer: &TestSigner, app: &mut Paykit, kept: &[u8]) -> [u8; 16] {
    let key = std::str::from_utf8(kept).unwrap();
    let parts: Vec<&str> = key.split('/').collect();
    let (sender, msg_id) = match parts[0] {
        "pr" => (parts[1], parts[3]),
        "dw" => (parts[3], parts[4]),
        _ => panic!("not a kept copy: {key}"),
    };
    signer
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::RateLimited,
            current: Value::Null,
        });
    let error = app
        .app_mut()
        .submit_batch(
            pubky_dispatch_client::app::OpBatch::new().op(OpKind::DenyPut { pubky: [9; 32] }),
        )
        .await
        .unwrap_err();
    let batch_id = error.kept_batch().expect("kept");
    app.app_mut()
        .protocol_commit(
            "paykit",
            &[pubky_dispatch_client::app::LocalWrite::Put {
                key: format!("hw/{sender}/{msg_id}").into_bytes(),
                value: batch_id.to_vec(),
            }],
        )
        .await
        .unwrap();
    batch_id
}

/// Past its paced resend, the batch the client keeps at `signer`'s Dispatch is sent again and
/// answered `code`: `permission_missing` drops it. Until then, the client keeps it.
pub fn resend_kept_batch(
    w: &World,
    signer: &TestSigner,
    code: pubky_dispatch_core::http::ErrorCode,
) {
    w.clock.advance_ms(11 * 60_000);
    signer
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code,
            current: Value::Null,
        });
}

/// The keys `app` keeps under `prefix`.
pub async fn kept_keys(app: &Paykit, prefix: &str) -> Vec<Vec<u8>> {
    app.app()
        .protocol_scan("paykit", prefix.as_bytes())
        .await
        .unwrap()
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

/// The key `app` keeps under `prefix` of the message `msg_id`.
pub async fn kept_key_of(app: &Paykit, prefix: &str, msg_id: &str) -> Vec<u8> {
    let tail = format!("/{msg_id}");
    kept_keys(app, prefix)
        .await
        .into_iter()
        .find(|key| key.ends_with(tail.as_bytes()))
        .expect("kept")
}

/// The enrolled-restore flow's stack budget: the stack its regression runs on, whatever
/// `RUST_MIN_STACK` says, below the 2 MiB it ran on at v0.2.
///
/// Measured in a debug build on macOS arm64, the flow needs 1,648 KiB under rustc 1.98.1 and
/// 1,536 KiB under rustc 1.100.0, a margin of 272 and 384 KiB under this budget. Before Paykit
/// built its larger futures on the heap it needed 2,016 KiB under rustc 1.98.1, at least
/// 80 KiB more than this budget, so the regression fails on that code; under rustc 1.100.0 it
/// needed 1,776 KiB, which this budget doesn't catch. The Pubky Dispatch client's send path is
/// part of the stack measured. A flow that overflows here means a frame on its path grew:
/// find the frame that grew rather than raise this.
pub const ENROLLED_RESTORE_STACK_BYTES: usize = 1_920 * 1024;

/// Run `flow` on a thread of `stack_bytes`, on a current-thread runtime and a local set as
/// `#[tokio::test]` gives the other flows. An overflow aborts the test binary.
pub fn on_stack<F, Fut>(stack_bytes: usize, flow: F) -> Result<(), Box<dyn std::error::Error>>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>> + 'static,
{
    let thread = std::thread::Builder::new()
        .stack_size(stack_bytes)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            tokio::task::LocalSet::new()
                .block_on(&runtime, flow())
                .map_err(|error| error.to_string())
        })?;
    match thread.join() {
        Ok(result) => result.map_err(Into::into),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
