//! What the native tests of several modules share.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::{env, fs};

use futures_channel::oneshot;
use paykit_sdk::rail::ProofCheck;
use paykit_sdk::{
    AppEnv, AttemptId, EndpointSelection, Paykit, PaykitConfig, PaymentAmount,
    PaymentEndpointCandidate, PaymentEndpointIdentifier, PaymentEndpointPayload, RailDeclaration,
    RailError, RailOutcome, RailPaid, RailPayment, Timer,
};
use pubky_dispatch_client::app::HomeserverReader;
use pubky_dispatch_client::clock::{Clock, TestClock};
use pubky_dispatch_client::testing::{Router, TestSigner, START_MS};
use pubky_dispatch_client::transport::{BoxFuture, Request, Response, Transport, TransportError};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::driver::Driver;
use crate::flights::{Answer, AppId, Flights};
use crate::method::{EndpointSupport, HostRail, PaymentMethod};
use crate::own_dispatch::OwnDispatch;
use crate::runtime::{within, Runtime};
use crate::test_world::BOLT11;

/// The text of a TypeScript file with lists of samples, which compiles only if each sample has the
/// type of its list.
#[derive(Default)]
pub(crate) struct SampleFile {
    lists: String,
    /// The type of each list.
    types: String,
    /// The names of the package's types.
    imports: BTreeSet<String>,
}

impl SampleFile {
    /// Add `samples` as the list `name`, whose entries have the `type_name` of the package.
    pub(crate) fn list(&mut self, name: &str, type_name: &str, samples: Vec<impl Serialize>) {
        writeln!(self.lists, "\nexport const {name} = [").unwrap();
        for sample in samples {
            writeln!(self.lists, "  {},", serde_json::to_string(&sample).unwrap()).unwrap();
        }
        writeln!(self.lists, "] as const satisfies readonly {type_name}[];").unwrap();
        writeln!(self.types, "  {name}: {type_name};").unwrap();
        let words = type_name.split(|c: char| !c.is_ascii_alphanumeric());
        let types = words.filter(|word| !word.is_empty());
        self.imports.extend(types.map(str::to_owned));
    }

    pub(crate) fn text(&self) -> String {
        let imports = self.imports.iter();
        let imports: String = imports.map(|name| format!("  {name},\n")).collect();
        format!(
            "import type {{\n{imports}}} from \"../src/index.js\";\n{}\n\
             /** The type of the entries of each list. */\n\
             export interface SampleTypes {{\n{}}}\n",
            self.lists, self.types
        )
    }
}

/// Check that `text` is the file at `path` in `paykit-browser-npm`. With
/// `PAYKIT_BROWSER_WRITE_SHAPES=1` in the environment it is written instead.
pub(crate) fn assert_written(path: &str, text: &str) {
    let package = Path::new(env!("CARGO_MANIFEST_DIR")).join("../paykit-browser-npm");
    let asked = env::var("PAYKIT_BROWSER_WRITE_SHAPES").ok();
    write_or_check(&package.join(path), text, asked.as_deref());
}

fn write_or_check(file: &Path, text: &str, asked: Option<&str>) {
    let text =
        format!("// Written by the tests of paykit-browser-js. Never edit it by hand.\n{text}");
    if asked == Some("1") {
        return fs::write(file, text).unwrap();
    }
    // Not `assert_eq!`, which would print both files.
    assert!(
        fs::read_to_string(file).is_ok_and(|written| written == text),
        "{} isn't what this crate gives. Write it again, and fix the types of the package: \
         PAYKIT_BROWSER_WRITE_SHAPES=1 cargo test --locked -p paykit-browser-js --lib",
        file.display()
    );
}

/// Each struct and enum that the module `name` of this crate and the files in its folder declare, after
/// the name of its file. Those in folders further down are for tests.
pub(crate) fn declared_types(name: &str) -> Vec<(String, String)> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let in_folder = fs::read_dir(source.join(name)).unwrap();
    let in_folder = in_folder.map(|entry| entry.unwrap().path());
    let files = in_folder.filter(|path| path.is_file());
    let mut declared = Vec::new();
    for file in files.chain([source.join(name).with_extension("rs")]) {
        let module = file.file_stem().unwrap().to_str().unwrap();
        for line in fs::read_to_string(&file).unwrap().lines() {
            let mut words = line.split(' ').skip_while(|word| word.starts_with("pub"));
            if let (Some("struct" | "enum"), Some(rest)) = (words.next(), words.next()) {
                let name = rest.split(|c: char| !c.is_ascii_alphanumeric()).next();
                declared.push((module.to_owned(), name.unwrap().to_owned()));
            }
        }
    }
    declared
}

#[test]
fn test_testing_file_that_is_old_or_missing_is_refused_and_written_only_if_asked() {
    let file = env::temp_dir().join(format!("paykit-browser-js-{}.ts", std::process::id()));
    let refused = |text: &str, asked: Option<&str>| {
        let check = std::panic::catch_unwind(|| write_or_check(&file, text, asked));
        let message = *check.unwrap_err().downcast::<String>().unwrap();
        assert!(message.contains("PAYKIT_BROWSER_WRITE_SHAPES=1 cargo test"));
    };
    refused("old", None);
    refused("old", Some("0"));
    assert!(!file.exists());
    write_or_check(&file, "old", Some("1"));
    refused("new", None);
    write_or_check(&file, "old", None);
    fs::remove_file(&file).unwrap();
}

/// A timer whose waits are over at once.
pub(crate) struct NoWait;

impl Timer for NoWait {
    fn sleep(&self, _: u64) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// The test's own time, which passes only as [`TestRuntime::pass`] says, with tasks on the
/// test's `tokio` runtime.
#[derive(Clone)]
pub(crate) struct TestRuntime(Arc<TestClock>);

impl Default for TestRuntime {
    fn default() -> Self {
        Self(Arc::new(TestClock::new(START_MS)))
    }
}

impl Timer for TestRuntime {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        Box::pin(Arc::clone(&self.0).sleep(ms))
    }
}

impl Runtime for TestRuntime {
    fn monotonic_ms(&self) -> u64 {
        self.0.now_ms()
    }

    fn spawn(&self, task: BoxFuture<'static, ()>) {
        tokio::spawn(task);
    }
}

impl TestRuntime {
    /// Let `ms` pass, and everything that waited for it run as far as it gets.
    pub(crate) async fn pass(&self, ms: u64) {
        self.settled().await;
        self.0.advance_ms(ms);
        self.settled().await;
    }

    /// Let every task run until all of them wait. They share the test's one thread.
    pub(crate) async fn settled(&self) {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    }
}

/// A payment method whose `pay` answers when the test says ([`TestMethod::answer`]).
#[derive(Default)]
pub(crate) struct TestMethod {
    /// Every `pay` called, and how to answer it while it runs.
    pays: Mutex<Vec<(AttemptId, Option<oneshot::Sender<Answer>>)>>,
    /// What `payment` answers.
    pub(crate) history: Mutex<Option<RailOutcome>>,
    /// How often `payment` was called.
    pub(crate) lookups: AtomicUsize,
    /// What a call of `payment` waits for after it read the history.
    pub(crate) lookup_gate: Mutex<Option<oneshot::Receiver<()>>>,
    /// Called from inside each synchronous callback.
    pub(crate) inside: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl TestMethod {
    /// The attempts `pay` was called for.
    pub(crate) fn paid_for(&self) -> Vec<AttemptId> {
        let pays = self.pays.lock().unwrap();
        pays.iter().map(|(attempt, _)| *attempt).collect()
    }

    /// Have the latest `pay` that still runs answer.
    pub(crate) fn answer(&self, answer: Answer) {
        let mut pays = self.pays.lock().unwrap();
        let running = pays
            .iter_mut()
            .rev()
            .find_map(|(_, running)| running.take());
        let running = running.expect("no `pay` runs");
        assert!(running.send(answer).is_ok(), "the `pay` was cancelled");
    }

    /// A call of `pay` for `attempt`.
    pub(crate) fn start(&self, attempt: AttemptId) -> BoxFuture<'static, Answer> {
        self.inside();
        let (answer, answered) = oneshot::channel();
        self.pays.lock().unwrap().push((attempt, Some(answer)));
        Box::pin(async move {
            match answered.await {
                Ok(answer) => answer,
                // The test is done with this method.
                Err(_) => std::future::pending().await,
            }
        })
    }

    fn inside(&self) {
        if let Some(inside) = &*self.inside.lock().unwrap() {
            inside();
        }
    }
}

impl PaymentMethod for TestMethod {
    fn select_endpoints(
        &self,
        candidates: &[PaymentEndpointCandidate],
        _: Option<&PaymentAmount>,
    ) -> Result<EndpointSelection, RailError> {
        self.inside();
        Ok(EndpointSelection::new(
            candidates.iter().map(|candidate| candidate.id).collect(),
        ))
    }

    fn transfer(
        &self,
        _: &PaymentEndpointIdentifier,
        _: &PaymentEndpointPayload,
        amount: &PaymentAmount,
    ) -> Result<Option<PaymentAmount>, RailError> {
        self.inside();
        Ok(Some(amount.clone()))
    }

    fn pay(&self, payment: RailPayment) -> BoxFuture<'static, Answer> {
        self.start(payment.idempotency_key)
    }

    fn payment(&self, _: AttemptId) -> BoxFuture<'static, Result<Option<RailOutcome>, RailError>> {
        self.inside();
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let listed = self.history.lock().unwrap().clone();
        let gate = self.lookup_gate.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            Ok(listed)
        })
    }

    fn verify(&self, _: ProofCheck) -> BoxFuture<'static, Result<Option<u64>, RailError>> {
        Box::pin(std::future::pending())
    }

    fn paid_by(&self, _: ProofCheck, _: [u8; 32]) -> BoxFuture<'static, Result<bool, RailError>> {
        Box::pin(std::future::pending())
    }

    fn settlement_id(
        &self,
        _: &PaymentEndpointIdentifier,
        proof: &Map<String, Value>,
    ) -> Result<Option<Vec<u8>>, RailError> {
        self.inside();
        match proof.get("settlement") {
            Some(Value::String(id)) => Ok(Some(id.clone().into_bytes())),
            Some(_) => Err(RailError::Unavailable("not now".into())),
            None => Ok(None),
        }
    }
}

/// The host's side of a wallet, in a worker that just started.
#[derive(Default)]
pub(crate) struct TestHost {
    pub(crate) method: Arc<TestMethod>,
    pub(crate) runtime: TestRuntime,
    pub(crate) flights: Flights,
    /// How long the method's history keeps a payment, `None` for good.
    pub(crate) history_retention_ms: Option<u64>,
    /// Whether the method has no history.
    pub(crate) no_history: bool,
}

impl TestHost {
    /// A rail for the next wallet of this worker.
    pub(crate) fn rail(&self) -> Arc<HostRail> {
        let mut declaration = RailDeclaration::new(86_400_000, 7_200_000)
            .with_idempotent(true)
            .with_history(!self.no_history)
            .with_history_survives_restore(true);
        if let Some(ms) = self.history_retention_ms {
            declaration = declaration.with_history_retention_ms(ms);
        }
        let endpoints = vec![
            EndpointSupport::new(BOLT11, Some(11), false).unwrap(),
            EndpointSupport::new(ONCHAIN, None, true).unwrap(),
        ];
        let method = Arc::clone(&self.method) as Arc<_>;
        let runtime = Arc::new(self.runtime.clone());
        let rail = HostRail::new(method, declaration, endpoints, runtime).unwrap();
        Arc::new(rail.with_flights(self.flights.clone()))
    }

    /// Load the wallet of `app` from the store of `env`, and give it a driver.
    pub(crate) async fn load(&self, mut env: AppEnv, app: AppId) -> Driver {
        let rail = self.rail();
        let own_dispatch = OwnDispatch::before(&mut env);
        let loaded = Paykit::load(
            env,
            PaykitConfig::default(),
            app,
            Arc::clone(&rail) as Arc<_>,
            Arc::new(self.runtime.clone()),
        );
        Driver::start(Box::pin(loaded).await.unwrap(), rail, own_dispatch)
    }

    /// Have the latest `pay` answer, and let the wallet act on it.
    pub(crate) async fn answer(&self, answer: Answer) {
        self.method.answer(answer);
        self.runtime.settled().await;
    }
}

/// Homeservers that answer no read of one identity's files while they are held.
pub(crate) struct SlowHomeserver {
    inner: Arc<dyn HomeserverReader>,
    identity: [u8; 32],
    held: AtomicBool,
    asked: AtomicUsize,
}

impl SlowHomeserver {
    /// One before that of `env`, which holds the reads of `identity`, and what a wallet that
    /// reads there runs on.
    pub(crate) fn before(env: AppEnv, identity: [u8; 32]) -> (Arc<Self>, AppEnv) {
        let slow = Arc::new(Self {
            inner: Arc::clone(&env.homeserver),
            identity,
            held: AtomicBool::new(true),
            asked: AtomicUsize::new(0),
        });
        let homeserver = Arc::clone(&slow) as Arc<_>;
        (slow, AppEnv { homeserver, ..env })
    }

    pub(crate) fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    pub(crate) fn answer(&self) {
        self.held.store(false, Ordering::SeqCst);
    }
}

impl HomeserverReader for SlowHomeserver {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async move {
            if identity == self.identity {
                self.asked.fetch_add(1, Ordering::SeqCst);
                while self.held.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            }
            self.inner.get(identity, path, limit_ms).await
        })
    }
}

/// For a wallet whose feed no loop follows: it is no wallet's transport.
pub(crate) fn no_dispatch() -> Arc<OwnDispatch> {
    OwnDispatch::over(Arc::new(Router::new()))
}

/// A Dispatch that answers nothing while it is held.
pub(crate) struct SlowDispatch {
    inner: Arc<dyn Transport>,
    pub(crate) held: AtomicBool,
    /// Whether a request panics, as one of the host's code may.
    pub(crate) panics: AtomicBool,
    pub(crate) asked: AtomicUsize,
    pub(crate) under_way: AtomicUsize,
    /// The time limit of a request, none by default.
    limit: Mutex<Option<(TestRuntime, u64)>>,
}

impl SlowDispatch {
    /// One before that of `signer`, not held yet.
    pub(crate) fn before(signer: &TestSigner, router: &Router) -> Arc<Self> {
        Self::over(signer.dispatch().transport(), signer, router)
    }

    /// As [`Self::before`], where `inner` leads to the Dispatch of `signer`.
    pub(crate) fn over(
        inner: Arc<dyn Transport>,
        signer: &TestSigner,
        router: &Router,
    ) -> Arc<Self> {
        let slow = Arc::new(Self {
            inner,
            held: AtomicBool::new(false),
            panics: AtomicBool::new(false),
            asked: AtomicUsize::new(0),
            under_way: AtomicUsize::new(0),
            limit: Mutex::default(),
        });
        router.add(signer.origin(), Arc::clone(&slow) as Arc<_>);
        slow
    }

    /// Have each request without an answer after `ms` of the test's time end as timed out.
    pub(crate) fn times_out_after(&self, runtime: &TestRuntime, ms: u64) {
        *self.limit.lock().unwrap() = Some((runtime.clone(), ms));
    }
}

/// Notes the end of a request, also of one that is dropped.
struct UnderWay<'a>(&'a AtomicUsize);

impl Drop for UnderWay<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Transport for SlowDispatch {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.under_way.fetch_add(1, Ordering::SeqCst);
            let _under_way = UnderWay(&self.under_way);
            assert!(!self.panics.load(Ordering::SeqCst), "the host panics");
            let answer = async {
                while self.held.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
                self.inner.send(request).await
            };
            let limit = self.limit.lock().unwrap().clone();
            let Some((runtime, ms)) = limit else {
                return answer.await;
            };
            let answer = within(&runtime, ms, answer).await;
            answer.unwrap_or(Err(TransportError::Timeout))
        })
    }
}

pub(crate) const ONCHAIN: &str = "btc-onchain";

/// The method's answer that the payment was made.
pub(crate) fn paid() -> RailOutcome {
    let proof = Map::from_iter([("preimage".to_owned(), "00".into())]);
    RailOutcome::Paid(RailPaid::new(proof).with_paid_at_ms(START_MS))
}

/// The method's answer that it sent nothing and never will.
pub(crate) fn refused() -> RailError {
    RailError::Refused("not sent".into())
}
