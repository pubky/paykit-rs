//! The bindings' runtime: time limits on host calls, the refused method and re-entrant calls.
use super::storage::DeviceStore;
use crate::*;
use paykit_lib::AttemptId;
use paykit_sdk::{Rail, RailError};
use pubky_dispatch_client::{
    app::{HistoryHomeserver, HomeserverReader, HomeserverWriter},
    testing::TestHomeserver,
    transport::TransportError,
};
use pubky_dispatch_core::{records::app_record_path, sig::SignedDoc};
use pubky_dispatch_harness::{Backend, World};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll, Waker},
};
use tokio::{sync::Semaphore, time::Instant};

mod handoff_cases;

/// A host whose asynchronous calls never answer.
struct Stalled;

/// What the stalled host declares for its method.
fn declared(history: bool) -> MethodDeclaration {
    MethodDeclaration {
        idempotent: true,
        idempotency_retention_ms: None,
        history,
        history_retention_ms: None,
        history_survives_restore: true,
        longest_completion_ms: 1000,
        payment_time_tolerance_ms: 0,
    }
}

/// A rail over the stalled host.
fn stalled_rail() -> HostRail {
    HostRail::new(Arc::new(Stalled), declared(true), Vec::new())
}

#[async_trait::async_trait]
impl PaymentMethod for Stalled {
    fn select_endpoints(
        &self,
        _: Vec<EndpointCandidate>,
        _: Option<Amount>,
    ) -> Result<SelectedEndpoints, MethodError> {
        Ok(SelectedEndpoints {
            payable: Vec::new(),
            undecided: Vec::new(),
        })
    }
    fn transfer(
        &self,
        _: String,
        _: String,
        amount: Amount,
    ) -> Result<Arc<MethodTransfer>, MethodError> {
        Ok(MethodTransfer::new(Some(amount)).unwrap())
    }
    async fn pay(&self, _: MethodPayment) -> Result<MethodOutcome, MethodError> {
        std::future::pending().await
    }
    async fn payment(&self, _: String) -> Result<Option<MethodOutcome>, MethodError> {
        std::future::pending().await
    }
    async fn allowance_history(
        &self,
        _: Vec<u8>,
    ) -> Result<Option<Vec<MethodHandoff>>, MethodError> {
        std::future::pending().await
    }
    async fn verify(&self, _: MethodProof) -> Result<Option<u64>, MethodError> {
        std::future::pending().await
    }
    async fn paid_by(&self, _: MethodProof, _: Vec<u8>) -> Result<bool, MethodError> {
        std::future::pending().await
    }
    fn settlement_id(&self, _: String, _: Vec<u8>) -> Result<Option<Vec<u8>>, MethodError> {
        Ok(None)
    }
}

#[async_trait::async_trait]
impl WalletHomeserver for Stalled {
    async fn get(&self, _: Vec<u8>, _: String, _: u64) -> Result<Option<Vec<u8>>, HomeserverError> {
        std::future::pending().await
    }
    async fn put(&self, _: Vec<u8>, _: String, _: Vec<u8>) -> Result<(), HomeserverError> {
        std::future::pending().await
    }
    async fn delete(&self, _: Vec<u8>, _: String) -> Result<(), HomeserverError> {
        std::future::pending().await
    }
    async fn list(&self, _: Vec<u8>, _: String) -> Result<Vec<String>, HomeserverError> {
        std::future::pending().await
    }
    async fn session_is_current(&self, _: Vec<u8>) -> Result<bool, HomeserverError> {
        std::future::pending().await
    }
}

fn stalled_host(root: &std::path::Path, history: bool) -> Arc<WalletHost> {
    WalletHost::new(
        Arc::new(DeviceStore::open(root)),
        Arc::new(Stalled),
        Arc::new(Stalled),
        declared(history),
        Vec::new(),
        None,
    )
    .unwrap()
}

/// Poll `call` once, as a host thread would when it starts a wallet call.
pub(super) fn first_poll<T>(call: impl Future<Output = T>) -> Poll<T> {
    let mut call = std::pin::pin!(call);
    call.as_mut().poll(&mut Context::from_waker(Waker::noop()))
}

/// Await `call`, failing the test instead of hanging if its own limit never answers.
async fn within<T>(call: impl Future<Output = T>) -> T {
    tokio::time::timeout(runtime::HOST_CALL_LIMIT * 3, call)
        .await
        .expect("the call answered within its limit")
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_lookup_past_its_limit_is_not_now() {
    let rail = stalled_rail();
    let attempt = AttemptId::from_bytes([3; 16]);
    assert!(matches!(
        within(rail.payment(attempt)).await,
        Err(RailError::Unavailable(_))
    ));
    assert!(matches!(
        within(rail.allowance_history([4; 32])).await,
        Err(RailError::Unavailable(_))
    ));
    // `verify` and `paid_by` go through the same bound in the wallet journeys, where a payee
    // checks a proof.
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_homeserver_past_its_limit_times_out() {
    let root = tempfile::tempdir().unwrap();
    let host = stalled_host(root.path(), true);
    assert!(matches!(
        within(host.home.get([5; 32], "/pub/example".into(), None)).await,
        Err(TransportError::Timeout)
    ));
    // A write past its limit has an unknown outcome, as for any transport timeout.
    assert!(matches!(
        within(host.writer.put([5; 32], "/pub/example".into(), vec![1])).await,
        Err(TransportError::Timeout)
    ));
    assert!(matches!(
        within(host.writer.delete([5; 32], "/pub/example".into())).await,
        Err(TransportError::Timeout)
    ));
}

/// Notes how long each read may take, and answers none.
#[derive(Default)]
struct NotedLimits(std::sync::Mutex<Vec<u64>>);

#[async_trait::async_trait]
impl WalletHomeserver for NotedLimits {
    async fn get(
        &self,
        _: Vec<u8>,
        _: String,
        limit_ms: u64,
    ) -> Result<Option<Vec<u8>>, HomeserverError> {
        self.0.lock().unwrap().push(limit_ms);
        std::future::pending().await
    }
    async fn put(&self, _: Vec<u8>, _: String, _: Vec<u8>) -> Result<(), HomeserverError> {
        std::future::pending().await
    }
    async fn delete(&self, _: Vec<u8>, _: String) -> Result<(), HomeserverError> {
        std::future::pending().await
    }
    async fn list(&self, _: Vec<u8>, _: String) -> Result<Vec<String>, HomeserverError> {
        std::future::pending().await
    }
    async fn session_is_current(&self, _: Vec<u8>) -> Result<bool, HomeserverError> {
        std::future::pending().await
    }
}

/// The app hears how long its read may take. One that doesn't end it is waited for as long as
/// for any other call, so what counts the reads still running counts this one.
#[tokio::test(start_paused = true)]
async fn test_host_calls_homeserver_read_has_its_limit() {
    let root = tempfile::tempdir().unwrap();
    let home = Arc::new(NotedLimits::default());
    let host = WalletHost::new(
        Arc::new(DeviceStore::open(root.path())),
        home.clone(),
        Arc::new(Stalled),
        declared(true),
        Vec::new(),
        None,
    )
    .unwrap();
    for limit_ms in [Some(2_000), None, Some(60_000)] {
        let began = Instant::now();
        let read = host.home.get([5; 32], "/pub/example".into(), limit_ms);
        assert!(matches!(within(read).await, Err(TransportError::Timeout)));
        assert!(began.elapsed() >= runtime::HOST_CALL_LIMIT);
    }
    assert_eq!(*home.0.lock().unwrap(), [2_000, 10_000, 10_000]);
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_running_pay_stops_counting_as_in_flight() {
    use crate::flights::{Waited, STALE_AFTER};
    let limit = std::time::Duration::from_secs(1);
    let rail = stalled_rail().with_own_flights();
    let id = AttemptId::from_bytes([8; 16]);
    // The rail's `pay` hands the host's call to its flights as this does; the SDK's payment
    // record can't be built outside it. The host's `pay` never answers: past its limit the
    // wallet stops waiting, possibly sent.
    let never = std::future::pending::<Result<MethodOutcome, MethodError>>();
    let waited = within(
        rail.flights()
            .handoff(id.to_text(), None, PAYER, never, limit, false),
    )
    .await;
    assert!(matches!(waited, Waited::StillRunning));
    // Until its bound, the running attempt's own answer is pending, and its history lookup
    // can't answer now, without asking the host, whose lookup would never answer here: never
    // "the history lists nothing", which would read as the payment never made.
    let bound = limit * STALE_AFTER;
    tokio::time::sleep(bound - limit - std::time::Duration::from_millis(1)).await;
    assert!(rail.flights().in_flight(&id.to_text()));
    // The SDK asks no history while the call runs: the bindings say so themselves.
    assert!(rail.handoff_running(id));
    assert!(matches!(
        within(rail.payment(id)).await,
        Err(paykit_sdk::rail::RailError::Unavailable(_))
    ));
    assert!(matches!(
        rail.handoff_answer(id, [0; 16]),
        Some(Ok(paykit_sdk::RailOutcome::Pending))
    ));
    // At its bound the host's lookup decides, as the method contract makes it authoritative:
    // the host is asked, and this one doesn't answer within the lookup's own limit.
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    assert!(!rail.flights().in_flight(&id.to_text()));
    assert!(!rail.handoff_running(id));
    assert!(matches!(
        within(rail.payment(id)).await,
        Err(RailError::Unavailable(_))
    ));
}

/// Holds a host's asynchronous calls until the test lets them go, in the order they came, and
/// counts those that started and those that ran to their end.
struct Gate {
    go: Semaphore,
    started: AtomicUsize,
    ended: AtomicUsize,
}

impl Gate {
    fn closed() -> Self {
        Self {
            go: Semaphore::new(0),
            started: AtomicUsize::new(0),
            ended: AtomicUsize::new(0),
        }
    }

    async fn pass(&self) {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.go.acquire().await.unwrap().forget();
        self.ended.fetch_add(1, Ordering::SeqCst);
    }

    fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    fn ended(&self) -> usize {
        self.ended.load(Ordering::SeqCst)
    }

    /// Let `calls` held calls go and wait until `ended` have ended in all.
    async fn let_go(&self, calls: usize, ended: usize) {
        self.go.add_permits(calls);
        within(async {
            while self.ended() < ended {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await;
    }
}

/// A Homeserver that keeps files, whose calls wait at a gate before they do anything.
struct Slow {
    files: Arc<TestHomeserver>,
    gate: Arc<Gate>,
    /// Reads wait at the gate too.
    hold_reads: bool,
}

fn answered<T>(answer: Result<T, TransportError>) -> Result<T, HomeserverError> {
    answer.map_err(|_| HomeserverError::Unavailable)
}

#[async_trait::async_trait]
impl WalletHomeserver for Slow {
    async fn get(
        &self,
        id: Vec<u8>,
        path: String,
        limit_ms: u64,
    ) -> Result<Option<Vec<u8>>, HomeserverError> {
        if self.hold_reads {
            self.gate.pass().await;
        }
        answered(
            HomeserverReader::get(
                self.files.as_ref(),
                id.try_into().unwrap(),
                path,
                Some(limit_ms),
            )
            .await,
        )
    }
    async fn put(&self, id: Vec<u8>, path: String, bytes: Vec<u8>) -> Result<(), HomeserverError> {
        self.gate.pass().await;
        let id = id.try_into().unwrap();
        answered(HomeserverWriter::put(self.files.as_ref(), id, path, bytes).await)
    }
    async fn delete(&self, id: Vec<u8>, path: String) -> Result<(), HomeserverError> {
        self.gate.pass().await;
        answered(HomeserverWriter::delete(self.files.as_ref(), id.try_into().unwrap(), path).await)
    }
    async fn list(&self, id: Vec<u8>, folder: String) -> Result<Vec<String>, HomeserverError> {
        answered(self.files.list(id.try_into().unwrap(), folder).await)
    }
    async fn session_is_current(&self, id: Vec<u8>) -> Result<bool, HomeserverError> {
        answered(self.files.is_current(id.try_into().unwrap()).await)
    }
}

/// A host over `files`, whose Homeserver calls wait at the gate returned.
fn slow_host(
    root: &std::path::Path,
    files: Arc<TestHomeserver>,
    hold_reads: bool,
) -> (Arc<WalletHost>, Arc<Gate>) {
    let gate = Arc::new(Gate::closed());
    let home = Slow {
        files,
        gate: gate.clone(),
        hold_reads,
    };
    let store = Arc::new(DeviceStore::open(root));
    let method = Arc::new(Stalled);
    let host = WalletHost::new(
        store,
        Arc::new(home),
        method,
        declared(true),
        Vec::new(),
        None,
    );
    (host.unwrap(), gate)
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_homeserver_call_past_its_limit_runs_to_its_end() {
    let root = tempfile::tempdir().unwrap();
    let files = Arc::new(TestHomeserver::new());
    let (host, gate) = slow_host(root.path(), files.clone(), true);
    let id = [21; 32];
    files.put(id, "/pub/deleted", vec![1]);
    let asked = Instant::now();
    let (read, put, deleted) = within(async {
        tokio::join!(
            host.home.get(id, "/pub/read".into(), None),
            host.writer.put(id, "/pub/put".into(), vec![2]),
            host.writer.delete(id, "/pub/deleted".into()),
        )
    })
    .await;
    // Paykit answers at the limit, and each call is still at the host.
    assert_eq!(asked.elapsed(), runtime::HOST_CALL_LIMIT);
    assert!(matches!(read, Err(TransportError::Timeout)));
    assert!(matches!(put, Err(TransportError::Timeout)));
    assert!(matches!(deleted, Err(TransportError::Timeout)));
    assert_eq!((gate.started(), gate.ended()), (3, 0));
    // None was dropped: let go, each runs to its end, and the writes land.
    gate.let_go(3, 3).await;
    assert_eq!(files.file(id, "/pub/put"), Some(vec![2]));
    assert_eq!(files.file(id, "/pub/deleted"), None);
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_dropped_wait_leaves_the_call_running() {
    let root = tempfile::tempdir().unwrap();
    let files = Arc::new(TestHomeserver::new());
    let (host, gate) = slow_host(root.path(), files.clone(), false);
    let id = [22; 32];
    let early = std::time::Duration::from_secs(1);
    let put = host.writer.put(id, "/pub/put".into(), vec![1]);
    assert!(tokio::time::timeout(early, put).await.is_err());
    assert_eq!((gate.started(), gate.ended()), (1, 0));
    gate.let_go(1, 1).await;
    assert_eq!(files.file(id, "/pub/put"), Some(vec![1]));
}

/// A write the wallet stopped waiting for never lands over a later one of the same file, also
/// one made through another host of the process: the later one starts once it has ended.
#[tokio::test(start_paused = true)]
async fn test_host_calls_homeserver_write_waits_for_the_earlier_one_of_its_file() {
    let root = tempfile::tempdir().unwrap();
    let files = Arc::new(TestHomeserver::new());
    let (host, gate) = slow_host(root.path(), files.clone(), false);
    let (other, other_gate) = slow_host(root.path(), files.clone(), false);
    let (id, path) = ([23; 32], "/pub/record");
    for last in [Some(vec![2]), None] {
        let before = gate.ended();
        let first = within(host.writer.put(id, path.into(), vec![1])).await;
        assert!(matches!(first, Err(TransportError::Timeout)));
        let started = other_gate.started();
        let mut later = match last.clone() {
            Some(bytes) => other.writer.put(id, path.into(), bytes),
            None => other.writer.delete(id, path.into()),
        };
        // Its own gate is open, and still it isn't made while the earlier write runs.
        other_gate.go.add_permits(1);
        let early = std::time::Duration::from_secs(1);
        assert!(tokio::time::timeout(early, &mut later).await.is_err());
        assert_eq!(other_gate.started(), started);
        // Another file, and the same path of another identity, wait for nothing.
        other_gate.go.add_permits(2);
        within(other.writer.put(id, "/pub/other".into(), vec![3]))
            .await
            .unwrap();
        within(other.writer.put([24; 32], path.into(), vec![3]))
            .await
            .unwrap();
        gate.let_go(1, before + 1).await;
        within(later).await.unwrap();
        assert_eq!(files.file(id, path), last);
    }
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_homeserver_write_without_its_turn_is_never_made() {
    let root = tempfile::tempdir().unwrap();
    let files = Arc::new(TestHomeserver::new());
    let (host, gate) = slow_host(root.path(), files.clone(), false);
    let (id, path) = ([25; 32], "/pub/record");
    let asked = Instant::now();
    for bytes in [vec![1], vec![2]] {
        assert!(matches!(
            within(host.writer.put(id, path.into(), bytes)).await,
            Err(TransportError::Timeout)
        ));
    }
    assert_eq!(asked.elapsed(), runtime::HOST_CALL_LIMIT * 2);
    assert_eq!(gate.started(), 1);
    // The first one ends; the second was given up before its turn and never runs.
    gate.let_go(2, 1).await;
    tokio::time::sleep(runtime::HOST_CALL_LIMIT).await;
    assert_eq!((gate.started(), gate.ended()), (1, 1));
    assert_eq!(files.file(id, path), Some(vec![1]));
    // The file can be written again.
    within(host.writer.put(id, path.into(), vec![3]))
        .await
        .unwrap();
    assert_eq!(files.file(id, path), Some(vec![3]));
}

/// A write whose turn comes exactly at its deadline is answered as timed out, so it isn't made.
#[tokio::test(start_paused = true)]
async fn test_host_calls_homeserver_write_with_its_turn_at_the_deadline_is_never_made() {
    let root = tempfile::tempdir().unwrap();
    let files = Arc::new(TestHomeserver::new());
    let (host, gate) = slow_host(root.path(), files.clone(), false);
    let (id, path) = ([26; 32], "/pub/record");
    let first = within(host.writer.put(id, path.into(), vec![1])).await;
    assert!(matches!(first, Err(TransportError::Timeout)));
    let asked = Instant::now();
    let mut second = host.writer.put(id, path.into(), vec![2]);
    let early = std::time::Duration::from_secs(1);
    assert!(tokio::time::timeout(early, &mut second).await.is_err());
    // The first one ends at the second's deadline, before the second looks at the clock.
    tokio::time::sleep_until(asked + runtime::HOST_CALL_LIMIT).await;
    gate.go.add_permits(1);
    while gate.ended() < 1 {
        tokio::task::yield_now().await;
    }
    assert!(matches!(second.await, Err(TransportError::Timeout)));
    assert_eq!(asked.elapsed(), runtime::HOST_CALL_LIMIT);
    // It gave its turn back: the third is made, and the second never was.
    gate.go.add_permits(2);
    within(host.writer.put(id, path.into(), vec![3]))
        .await
        .unwrap();
    assert_eq!((gate.started(), gate.ended()), (2, 2));
    assert_eq!(files.file(id, path), Some(vec![3]));
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_lookup_past_its_limit_runs_on_and_its_answer_is_thrown_away() {
    let attempt = AttemptId::from_bytes([26; 16]);
    let host = Arc::new(Scripted {
        gate: Some(Gate::closed()),
        ..Default::default()
    });
    *host.lookup.lock().unwrap() = Some(paid_answer(&attempt.to_text()));
    let gate = host.gate.as_ref().unwrap();
    let rail = HostRail::new(host.clone(), declared(true), Vec::new()).with_own_flights();
    let asked = Instant::now();
    assert!(matches!(
        within(rail.payment(attempt)).await,
        Err(RailError::Unavailable(_))
    ));
    assert_eq!(asked.elapsed(), runtime::HOST_CALL_LIMIT);
    assert!(matches!(
        within(rail.allowance_history([4; 32])).await,
        Err(RailError::Unavailable(_))
    ));
    assert_eq!((gate.started(), gate.ended()), (2, 0));
    gate.let_go(2, 2).await;
    // The late "paid" is kept nowhere: the next lookup asks the host, and its answer counts.
    assert!(rail.handoff_answer(attempt, WALLET).is_none());
    assert!(rail.flights().late(&attempt.to_text()).is_none());
    *host.lookup.lock().unwrap() = Some(MethodOutcome::Pending);
    gate.go.add_permits(1);
    assert!(matches!(
        within(rail.payment(attempt)).await,
        Ok(Some(paykit_sdk::RailOutcome::Pending))
    ));
}

/// A wallet closes, releases its store and opens again while a write it stopped waiting for
/// still runs at the host. The write lands before the reopened wallet's next one, never over
/// it (Dispatch spec 4.2).
async fn reopened_beside_a_running_write(world: &World) -> super::TestResult {
    let root = tempfile::tempdir()?;
    let account = Arc::new(super::method::Account::open(
        root.path(),
        world.clock().clone(),
    ));
    let scopes = WalletScopes {
        request: true,
        ..Default::default()
    };
    let config = WalletConfig {
        publishes_record: Some(true),
        ..Default::default()
    };
    let (host, wallet, app, _) = Box::pin(super::wallet::enrolled_wallet(
        world,
        root.path(),
        account,
        scopes,
        Some(config),
    ))
    .await?;
    let identity: [u8; 32] = wallet.identity().await?.try_into().unwrap();
    wallet.shutdown().await?;
    let elsewhere = tempfile::tempdir()?;
    let (slow, gate) = slow_host(elsewhere.path(), world.files().clone(), false);
    let mut held = (*host).clone();
    held.home = slow.home.clone();
    held.writer = slow.writer.clone();
    let offer = |wallet: Arc<NativeWallet>, payload: &'static str| async move {
        wallet
            .set_public_endpoint("btc-lightning-bolt11".into(), payload.into())
            .await
    };
    let wallet = held.load(app.clone()).await?;
    let first = offer(wallet.clone(), "lnbc1first").await?;
    assert!(matches!(first, PublicationState::Owed { .. }));
    wallet.shutdown().await?;
    assert_eq!((gate.started(), gate.ended()), (1, 0));

    let wallet = host.load(app.clone()).await?;
    let (second, ()) = tokio::join!(offer(wallet.clone(), "lnbc1second"), async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        gate.go.add_permits(1);
    });
    assert_eq!(second?, PublicationState::Published);
    assert_eq!(gate.ended(), 1);
    let app: [u8; 16] = app.try_into().unwrap();
    let record = world
        .files()
        .file(identity, &app_record_path(&app))
        .ok_or("no record was published")?;
    let record: SignedDoc = serde_json::from_slice(&record)?;
    assert!(String::from_utf8(record.body_bytes()?)?.contains("lnbc1second"));
    wallet.shutdown().await?;
    Ok(())
}

#[test]
fn test_host_calls_wallet_reopens_beside_a_write_still_running() {
    super::wallet::run(Backend::Scripted, reopened_beside_a_running_write);
}

/// What a `pay` answering after its limit leaves kept for the wallet to record.
async fn kept_after_limit(
    app: Option<[u8; 16]>,
    answer: Result<MethodOutcome, MethodError>,
    first: bool,
) -> Option<Result<MethodOutcome, MethodError>> {
    use crate::flights::{Flights, Waited};
    let flights = Flights::default();
    let limit = std::time::Duration::from_secs(1);
    let (answered, pay) = tokio::sync::oneshot::channel();
    let pay = async move {
        pay.await.unwrap_or_else(|_| {
            Err(MethodError::Unknown {
                reason: "gone".into(),
            })
        })
    };
    let waited =
        within(flights.handoff("late-attempt".into(), app, PAYER, pay, limit, first)).await;
    assert!(matches!(waited, Waited::StillRunning));
    let _ = answered.send(answer);
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    flights.late("late-attempt")
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_late_answer_kept_only_when_definitive_and_readable() {
    let wallet = Some([1; 16]);
    let paid = || MethodOutcome::Paid {
        proof_json: br#"{"payment":"late-attempt"}"#.to_vec(),
        paid_at_ms: None,
    };
    let refused = || {
        Err(MethodError::NotSubmitted {
            reason: "refused".into(),
        })
    };
    let unknown = Err(MethodError::Unknown {
        reason: "gone".into(),
    });
    let kept = async |answer, first| kept_after_limit(wallet, answer, first).await.is_some();
    assert!(kept(Ok(paid()), true).await);
    assert!(kept(Ok(MethodOutcome::Failed), true).await);
    assert!(kept(refused(), true).await);
    // A repeat's refusal says nothing of the handoff before it. The host's lookup decides
    // after it, as after anything else.
    assert!(!kept(refused(), false).await);
    assert!(!kept(unknown, true).await);
    assert!(!kept(Ok(MethodOutcome::Pending), true).await);
    let unreadable = MethodOutcome::Paid {
        proof_json: b"not json".to_vec(),
        paid_at_ms: None,
    };
    assert!(!kept(Ok(unreadable), true).await);
    assert!(kept_after_limit(None, Ok(paid()), true).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn test_host_calls_payments_in_flight_are_shared_by_every_host() {
    let first = stalled_rail();
    let second = stalled_rail();
    let attempt = AttemptId::from_bytes([6; 16]).to_text();
    let never = std::future::pending::<Result<MethodOutcome, MethodError>>();
    let limit = std::time::Duration::from_secs(1);
    within(
        first
            .flights()
            .handoff(attempt.clone(), None, PAYER, never, limit, false),
    )
    .await;
    // Another host in the same process sees the attempt in flight and never asks its method:
    // the handoff's own answer is pending, and nothing is answered in its history's name.
    assert!(second.flights().in_flight(&attempt));
    let id = AttemptId::parse(&attempt).unwrap();
    assert!(matches!(
        within(second.payment(id)).await,
        Err(paykit_sdk::rail::RailError::Unavailable(_))
    ));
    assert!(matches!(
        second.handoff_answer(id, [0; 16]),
        Some(Ok(paykit_sdk::RailOutcome::Pending))
    ));
}

#[test]
fn test_host_calls_open_a_wallet_with_a_method_without_history() {
    let root = tempfile::tempdir().unwrap();
    // Opening, reading, receiving and backing up work with any declaration; paying is
    // refused (the wallet journey covers both).
    let host = stalled_host(root.path(), false);
    assert!(!host.rail.has_lookup());
    assert!(stalled_host(root.path(), true).rail.has_lookup());
}

#[test]
fn test_reentrant_call_from_a_host_callback_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let enrollment = WalletEnrollment::new(Arc::new(DeviceStore::open(root.path())));
    // From inside a synchronous callback the call is refused before it is sent.
    let refused = runtime::in_callback(|| {
        first_poll(enrollment.begin_enrollment(vec![1; 16], super::paying()))
    });
    assert!(matches!(refused, Poll::Ready(Err(WalletError::Reentrant))));
    // The same call from an ordinary host thread starts and waits for its answer.
    let mut started = std::pin::pin!(enrollment.begin_enrollment(vec![1; 16], super::paying()));
    assert!(first_poll(started.as_mut()).is_pending());
    // A started call runs on the wallet runtime to its end even when nobody waits. Finish it
    // before `root` is removed: a write after that panics inside the test store, and every
    // later open of the same reference in this process retries that writer's release and
    // fails with an unknown storage outcome.
    let answer = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(started);
    assert!(answer.is_ok());
}

/// A host whose lookup answers what the test set, counting each call, and whose `pay` answers when
/// the test says ([`Scripted::answer`]).
#[derive(Default)]
struct Scripted {
    /// Every `pay` called, and how to answer it while it runs.
    pays: std::sync::Mutex<Vec<Option<tokio::sync::oneshot::Sender<crate::flights::Answer>>>>,
    lookup: std::sync::Mutex<Option<MethodOutcome>>,
    lookups: std::sync::atomic::AtomicUsize,
    /// The lookup fails, as a host whose history can't be read now.
    failing: std::sync::atomic::AtomicBool,
    /// The attempts the account history lists, or no complete history for `None`.
    history: std::sync::Mutex<Option<Vec<(AttemptId, MethodOutcome)>>>,
    /// Holds each lookup, which reads its answer first.
    gate: Option<Gate>,
}

impl Scripted {
    /// How often `pay` was called.
    fn pays(&self) -> usize {
        self.pays.lock().unwrap().len()
    }

    /// Have the latest `pay` answer, which still runs.
    fn answer(&self, answer: crate::flights::Answer) {
        let mut pays = self.pays.lock().unwrap();
        let running = pays.last_mut().expect("no `pay` was called").take();
        let running = running.expect("the `pay` has answered");
        assert!(running.send(answer).is_ok(), "the `pay` was cancelled");
    }
}

#[async_trait::async_trait]
impl PaymentMethod for Scripted {
    fn select_endpoints(
        &self,
        _: Vec<EndpointCandidate>,
        _: Option<Amount>,
    ) -> Result<SelectedEndpoints, MethodError> {
        Ok(SelectedEndpoints {
            payable: Vec::new(),
            undecided: Vec::new(),
        })
    }
    fn transfer(
        &self,
        _: String,
        _: String,
        amount: Amount,
    ) -> Result<Arc<MethodTransfer>, MethodError> {
        Ok(MethodTransfer::new(Some(amount)).unwrap())
    }
    async fn pay(&self, _: MethodPayment) -> Result<MethodOutcome, MethodError> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        self.pays.lock().unwrap().push(Some(answer));
        answered.await.expect("the test ended")
    }
    async fn payment(&self, _: String) -> Result<Option<MethodOutcome>, MethodError> {
        self.lookups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(MethodError::Unknown {
                reason: "history unreadable".into(),
            });
        }
        let answer = self.lookup.lock().unwrap().clone();
        if let Some(gate) = &self.gate {
            gate.pass().await;
        }
        Ok(answer)
    }
    async fn allowance_history(
        &self,
        _: Vec<u8>,
    ) -> Result<Option<Vec<MethodHandoff>>, MethodError> {
        if let Some(gate) = &self.gate {
            gate.pass().await;
        }
        let history = self.history.lock().unwrap().clone();
        Ok(history.map(|attempts| {
            let handoffs = attempts
                .into_iter()
                .map(|(attempt, outcome)| MethodHandoff {
                    attempt_id: attempt.to_text(),
                    amount: Amount {
                        asset: "btc".into(),
                        value: "1".into(),
                    },
                    outcome,
                });
            handoffs.collect()
        }))
    }
    async fn verify(&self, _: MethodProof) -> Result<Option<u64>, MethodError> {
        Ok(None)
    }
    async fn paid_by(&self, _: MethodProof, _: Vec<u8>) -> Result<bool, MethodError> {
        Ok(false)
    }
    fn settlement_id(&self, _: String, _: Vec<u8>) -> Result<Option<Vec<u8>>, MethodError> {
        Ok(None)
    }
}

/// The wallet the late answers below are kept for.
const WALLET: [u8; 16] = [1; 16];
/// The identity the payments below are made for.
const PAYER: [u8; 32] = [4; 32];

fn paid_answer(attempt: &str) -> MethodOutcome {
    MethodOutcome::Paid {
        proof_json: format!(r#"{{"payment":"{attempt}"}}"#).into_bytes(),
        paid_at_ms: None,
    }
}

/// A rail over a scripted host with its own flights, where `attempt`'s `pay` for `WALLET`
/// answered `answer` after the wallet stopped waiting.
async fn rail_with_kept(attempt: AttemptId, answer: MethodOutcome) -> (Arc<Scripted>, HostRail) {
    use crate::flights::Waited;
    let host = Arc::new(Scripted::default());
    let rail = HostRail::new(host.clone(), declared(true), Vec::new()).with_own_flights();
    let limit = std::time::Duration::from_secs(1);
    let (answered, pay) = tokio::sync::oneshot::channel::<MethodOutcome>();
    let pay = async move {
        pay.await.map_err(|_| MethodError::Unknown {
            reason: "gone".into(),
        })
    };
    let waited =
        within(
            rail.flights()
                .handoff(attempt.to_text(), Some(WALLET), PAYER, pay, limit, false),
        )
        .await;
    assert!(matches!(waited, Waited::StillRunning));
    let _ = answered.send(answer);
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert!(rail.flights().late(&attempt.to_text()).is_some());
    (host, rail)
}

/// A rail over a scripted host with its own flights, where the `pay` of `attempt` still runs
/// past the time it counts as in flight. The sender ends that `pay`.
async fn rail_with_overdue(
    attempt: AttemptId,
) -> (Arc<Scripted>, HostRail, tokio::sync::oneshot::Sender<()>) {
    let host = Arc::new(Scripted::default());
    let rail = HostRail::new(host.clone(), declared(true), Vec::new()).with_own_flights();
    let (end, ended) = tokio::sync::oneshot::channel::<()>();
    let pay = async move {
        let _ = ended.await;
        Err(MethodError::Unknown {
            reason: "ended".into(),
        })
    };
    let limit = std::time::Duration::from_secs(1);
    let flights = rail.flights();
    let waited =
        within(flights.handoff(attempt.to_text(), Some(WALLET), PAYER, pay, limit, false)).await;
    assert!(matches!(waited, crate::flights::Waited::StillRunning));
    flights.set_in_flight(&attempt.to_text(), false);
    (host, rail, end)
}

/// While the host's `pay` hasn't returned, however long it runs, a lookup that doesn't know the
/// attempt is no word that it was never made: the call may still submit it. An outcome counts,
/// and once the call has returned an empty lookup counts too (Paykit spec 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_empty_lookup_is_no_answer_until_the_pay_returns() {
    use paykit_sdk::RailOutcome;
    let attempt = AttemptId::from_bytes([31; 16]);
    let (host, rail, end) = rail_with_overdue(attempt).await;
    let unavailable = within(rail.payment(attempt)).await;
    assert!(matches!(unavailable, Err(RailError::Unavailable(_))));
    assert_eq!(host.lookups.load(Ordering::SeqCst), 1);
    for (answer, read) in [
        (MethodOutcome::Pending, RailOutcome::Pending),
        (MethodOutcome::Failed, RailOutcome::Failed),
    ] {
        *host.lookup.lock().unwrap() = Some(answer);
        assert_eq!(within(rail.payment(attempt)).await.unwrap(), Some(read));
    }
    *host.lookup.lock().unwrap() = Some(paid_answer(&attempt.to_text()));
    assert!(matches!(
        within(rail.payment(attempt)).await,
        Ok(Some(RailOutcome::Paid(_)))
    ));

    *host.lookup.lock().unwrap() = None;
    end.send(()).unwrap();
    while rail.flights().standing(&attempt.to_text()).running {
        tokio::task::yield_now().await;
    }
    assert_eq!(within(rail.payment(attempt)).await.unwrap(), None);
}

/// The same for the account's history: one that lacks a payment whose `pay` hasn't returned, or
/// shows it failed, is no answer, whichever wallet of the payer asks: the call is `WALLET`'s,
/// and the history is read outside it. A payment of another payer isn't missed in it (Paykit
/// spec 8.3).
#[tokio::test(start_paused = true)]
async fn test_host_calls_history_without_a_running_pay_is_no_answer() {
    let attempt = AttemptId::from_bytes([32; 16]);
    let (host, rail, end) = rail_with_overdue(attempt).await;
    let history = async || within(rail.allowance_history(PAYER)).await;
    let failed = || Some(vec![(attempt, MethodOutcome::Failed)]);
    for listed in [Some(Vec::new()), failed()] {
        *host.history.lock().unwrap() = listed;
        assert!(matches!(history().await, Err(RailError::Unavailable(_))));
    }
    *host.history.lock().unwrap() = Some(vec![(attempt, MethodOutcome::Pending)]);
    assert_eq!(history().await.unwrap().unwrap().len(), 1);

    let other = AttemptId::from_bytes([33; 16]).to_text();
    let never = std::future::pending::<Result<MethodOutcome, MethodError>>();
    let limit = std::time::Duration::from_secs(1);
    let flights = rail.flights();
    within(flights.handoff(other, Some(WALLET), [5; 32], never, limit, false)).await;
    assert_eq!(history().await.unwrap().unwrap().len(), 1);

    end.send(()).unwrap();
    while rail.flights().standing(&attempt.to_text()).running {
        tokio::task::yield_now().await;
    }
    *host.history.lock().unwrap() = failed();
    assert_eq!(history().await.unwrap().unwrap().len(), 1);
    *host.history.lock().unwrap() = Some(Vec::new());
    assert_eq!(history().await.unwrap(), Some(Vec::new()));
}

/// A `pay` answered `Paid` after its wallet stopped waiting: until that wallet has recorded it,
/// an account history that lacks the payment or shows it failed is older than that answer, so
/// it is none, whichever wallet of the payer asks: the answer is kept for `WALLET`, and the
/// history is read outside it. For another payer nothing is missing (Paykit spec 8.3).
#[tokio::test(start_paused = true)]
async fn test_host_calls_history_older_than_a_kept_paid_is_no_answer() {
    let attempt = AttemptId::from_bytes([34; 16]);
    let paid = paid_answer(&attempt.to_text());
    let (host, rail) = rail_with_kept(attempt, paid.clone()).await;
    let read = async |payer, listed: Vec<(AttemptId, MethodOutcome)>| {
        *host.history.lock().unwrap() = Some(listed);
        within(rail.allowance_history(payer)).await
    };
    let failed = || vec![(attempt, MethodOutcome::Failed)];
    for older in [Vec::new(), failed()] {
        let answer = read(PAYER, older).await;
        assert!(matches!(answer, Err(RailError::Unavailable(_))));
    }
    for outcome in [MethodOutcome::Pending, paid] {
        let answer = read(PAYER, vec![(attempt, outcome)]).await;
        assert_eq!(answer.unwrap().unwrap().len(), 1);
    }
    assert_eq!(read([5; 32], Vec::new()).await.unwrap(), Some(Vec::new()));

    rail.flights().recorded(&attempt.to_text());
    assert_eq!(read(PAYER, Vec::new()).await.unwrap(), Some(Vec::new()));
    assert_eq!(read(PAYER, failed()).await.unwrap().unwrap().len(), 1);
}

/// How far a `pay` that answers `Paid`, after its wallet stopped waiting, gets while another
/// wallet of the payer asks the host.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile {
    /// It answers, and the answer is kept.
    Answers,
    /// It answers, and its wallet records that, or leaves: nothing is kept any more.
    AnswersAndIsRecorded,
    /// It had answered before, and its wallet records that, or leaves.
    IsRecorded,
}

const MEANWHILE: [Meanwhile; 3] = [
    Meanwhile::Answers,
    Meanwhile::AnswersAndIsRecorded,
    Meanwhile::IsRecorded,
];

/// What `read` makes of a host that lists `attempt` as `listed`, from before its `pay` answered,
/// or lacks it.
async fn read_beside<T>(
    meanwhile: Meanwhile,
    attempt: AttemptId,
    listed: Option<MethodOutcome>,
    read: impl AsyncFnOnce(&HostRail) -> T,
) -> T {
    let host = Arc::new(Scripted {
        lookup: std::sync::Mutex::new(listed.clone()),
        history: std::sync::Mutex::new(Some(
            listed.map(|as_is| (attempt, as_is)).into_iter().collect(),
        )),
        gate: Some(Gate::closed()),
        ..Default::default()
    });
    let gate = host.gate.as_ref().unwrap();
    let rail = HostRail::new(host.clone(), declared(true), Vec::new()).with_own_flights();
    let (answered, pay) = tokio::sync::oneshot::channel::<MethodOutcome>();
    let pay = async move {
        pay.await.map_err(|_| MethodError::Unknown {
            reason: "gone".into(),
        })
    };
    let (id, limit) = (attempt.to_text(), std::time::Duration::from_secs(1));
    let flights = rail.flights();
    within(flights.handoff(id.clone(), Some(WALLET), PAYER, pay, limit, false)).await;
    flights.set_in_flight(&id, false);
    let mut answer = Some(async {
        assert!(answered.send(paid_answer(&id)).is_ok());
        while flights.standing(&id).running {
            tokio::task::yield_now().await;
        }
        assert!(flights.standing(&id).paid);
    });
    if meanwhile == Meanwhile::IsRecorded {
        answer.take().unwrap().await;
    }
    let goes_on = async {
        while gate.started() == 0 {
            tokio::task::yield_now().await;
        }
        if let Some(answer) = answer {
            answer.await;
        }
        if meanwhile != Meanwhile::Answers {
            flights.recorded(&id);
        }
        gate.go.add_permits(1);
    };
    tokio::join!(within(read(&rail)), goes_on).0
}

/// The `pay` answers `Paid`, or its wallet records that answer, while another wallet asks the
/// host about the payment: a lookup that knows nothing of it, or says it failed, is older than
/// that answer and is none, also with nothing kept once it is in. `Pending` counts (Paykit spec
/// 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_lookup_older_than_the_answer_is_no_answer() {
    let attempt = AttemptId::from_bytes([36; 16]);
    for meanwhile in MEANWHILE {
        let read = async |listed| {
            read_beside(meanwhile, attempt, listed, async |rail: &HostRail| {
                rail.payment(attempt).await
            })
            .await
        };
        for older in [None, Some(MethodOutcome::Failed)] {
            let answer = read(older).await;
            assert!(
                matches!(answer, Err(RailError::Unavailable(_))),
                "{meanwhile:?}: {answer:?}"
            );
        }
        let pending = read(Some(MethodOutcome::Pending)).await;
        assert_eq!(pending.unwrap(), Some(paykit_sdk::RailOutcome::Pending));
    }
}

/// The same for a first `pay` refused meanwhile: the refusal is the method's answer to the
/// handoff, for the next step (Paykit spec 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_lookup_older_than_a_refusal_is_no_answer() {
    let attempt = AttemptId::from_bytes([38; 16]);
    for older in [None, Some(MethodOutcome::Failed)] {
        let host = Arc::new(Scripted {
            lookup: std::sync::Mutex::new(older),
            gate: Some(Gate::closed()),
            ..Default::default()
        });
        let gate = host.gate.as_ref().unwrap();
        let rail = HostRail::new(host.clone(), declared(true), Vec::new()).with_own_flights();
        let (refuse, refused) = tokio::sync::oneshot::channel::<()>();
        let pay = async move {
            let _ = refused.await;
            Err(MethodError::NotSubmitted {
                reason: "no route".into(),
            })
        };
        let (id, limit) = (attempt.to_text(), std::time::Duration::from_secs(1));
        let flights = rail.flights();
        within(flights.handoff(id.clone(), Some(WALLET), PAYER, pay, limit, true)).await;
        flights.set_in_flight(&id, false);
        assert_eq!(rail.handoff_answer(attempt, WALLET), None);
        let refuses = async {
            while gate.started() == 0 {
                tokio::task::yield_now().await;
            }
            refuse.send(()).unwrap();
            while flights.standing(&id).running {
                tokio::task::yield_now().await;
            }
            gate.go.add_permits(1);
        };
        let (read, ()) = tokio::join!(within(rail.payment(attempt)), refuses);
        assert!(matches!(read, Err(RailError::Unavailable(_))), "{read:?}");
        let own = rail.handoff_answer(attempt, WALLET);
        assert!(matches!(own, Some(Err(RailError::Refused(_)))), "{own:?}");
    }
}

/// The same for the account's history, which could free what the payment took of an Allowance
/// (Paykit spec 8.3).
#[tokio::test(start_paused = true)]
async fn test_host_calls_history_older_than_the_answer_is_no_answer() {
    let attempt = AttemptId::from_bytes([35; 16]);
    for meanwhile in MEANWHILE {
        let read = async |listed| {
            read_beside(meanwhile, attempt, listed, async |rail: &HostRail| {
                rail.allowance_history(PAYER).await
            })
            .await
        };
        for older in [None, Some(MethodOutcome::Failed)] {
            let answer = read(older).await;
            assert!(
                matches!(answer, Err(RailError::Unavailable(_))),
                "{meanwhile:?}: {answer:?}"
            );
        }
        let pending = read(Some(MethodOutcome::Pending)).await;
        assert_eq!(pending.unwrap().unwrap().len(), 1, "{meanwhile:?}");
    }
}

/// The same where another wallet's `pay` begins while the host is asked: what the host doesn't
/// know yet isn't one never made.
#[tokio::test(start_paused = true)]
async fn test_host_calls_empty_reads_are_no_answer_once_a_pay_began() {
    let attempt = AttemptId::from_bytes([37; 16]);
    let host = Arc::new(Scripted {
        history: std::sync::Mutex::new(Some(Vec::new())),
        gate: Some(Gate::closed()),
        ..Default::default()
    });
    let gate = host.gate.as_ref().unwrap();
    let rail = HostRail::new(host.clone(), declared(true), Vec::new()).with_own_flights();
    let begins = async {
        while gate.started() < 2 {
            tokio::task::yield_now().await;
        }
        let never = std::future::pending::<Result<MethodOutcome, MethodError>>();
        let (id, limit) = (attempt.to_text(), std::time::Duration::from_secs(1));
        let flights = rail.flights();
        within(flights.handoff(id, Some(WALLET), PAYER, never, limit, false)).await;
        gate.go.add_permits(2);
    };
    let (lookup, history, ()) = tokio::join!(
        within(rail.payment(attempt)),
        within(rail.allowance_history(PAYER)),
        begins
    );
    assert!(matches!(lookup, Err(RailError::Unavailable(_))));
    assert!(matches!(history, Err(RailError::Unavailable(_))));
}

/// A payment reported failed may still complete: a kept `Failed` is the method's answer to the
/// handoff, and the lookup that asks whether the attempt was paid since is the host's, which
/// here says it was (Paykit spec 7.1, No new attempt once paid; 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_kept_failed_answer_leaves_the_lookup_to_the_host() {
    let attempt = AttemptId::from_bytes([11; 16]);
    let (host, rail) = rail_with_kept(attempt, MethodOutcome::Failed).await;
    *host.lookup.lock().unwrap() = Some(paid_answer(&attempt.to_text()));
    let own = rail.handoff_answer(attempt, WALLET);
    assert_eq!(own, Some(Ok(paykit_sdk::RailOutcome::Failed)));
    assert!(matches!(
        within(rail.payment_by(attempt, WALLET)).await,
        Ok(Some(paykit_sdk::RailOutcome::Paid(_)))
    ));
    assert!(matches!(
        within(rail.payment(attempt)).await,
        Ok(Some(paykit_sdk::RailOutcome::Paid(_)))
    ));
    assert_eq!(host.lookups.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// A host lookup that fails is no answer, with a kept `Failed` or without: the bindings return
/// the failure, never the kept answer, nothing and no failure in its place, so the payment
/// stays open (Paykit spec 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_failing_lookup_is_no_answer_beside_a_kept_failure() {
    let attempt = AttemptId::from_bytes([15; 16]);
    let (host, rail) = rail_with_kept(attempt, MethodOutcome::Failed).await;
    host.failing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        within(rail.payment_by(attempt, WALLET)).await,
        Err(paykit_sdk::RailError::Unavailable(_))
    ));
    assert!(matches!(
        within(rail.payment(attempt)).await,
        Err(paykit_sdk::RailError::Unavailable(_))
    ));
    assert_eq!(host.lookups.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// A kept `Paid` is the method's own answer: it ends the question without asking the host.
#[tokio::test(start_paused = true)]
async fn test_host_calls_kept_paid_answer_needs_no_host_lookup() {
    let attempt = AttemptId::from_bytes([12; 16]);
    let (host, rail) = rail_with_kept(attempt, paid_answer(&attempt.to_text())).await;
    let own = rail.handoff_answer(attempt, WALLET);
    assert!(matches!(own, Some(Ok(paykit_sdk::RailOutcome::Paid(_)))));
    assert_eq!(host.lookups.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// A kept answer answers only for its own handoff: not for another attempt, not for an
/// attempt another wallet made, and not once the attempt is handed off again.
#[tokio::test(start_paused = true)]
async fn test_host_calls_kept_answer_answers_only_its_own_handoff() {
    use crate::flights::Waited;
    let attempt = AttemptId::from_bytes([13; 16]);
    let other = AttemptId::from_bytes([14; 16]);
    let (_, rail) = rail_with_kept(attempt, MethodOutcome::Failed).await;
    let rail = &rail;
    let asked = |id: AttemptId, maker: [u8; 16]| rail.handoff_answer(id, maker);
    assert_eq!(
        asked(attempt, WALLET),
        Some(Ok(paykit_sdk::RailOutcome::Failed))
    );
    assert_eq!(asked(other, WALLET), None);
    assert_eq!(asked(attempt, [2; 16]), None);
    // Handed off again, and answered at once: the earlier late answer is gone.
    let answer = paid_answer(&attempt.to_text());
    let again = async move { Ok(answer) };
    let limit = std::time::Duration::from_secs(1);
    let waited =
        within(
            rail.flights()
                .handoff(attempt.to_text(), Some(WALLET), PAYER, again, limit, false),
        )
        .await;
    assert!(matches!(
        waited,
        Waited::Answered(Ok(MethodOutcome::Paid { .. }))
    ));
    assert_eq!(asked(attempt, WALLET), None);
}

/// Hand `attempt` off again for `app`, with a `pay` that answers `answer` at once, and say
/// whether that `pay` ran.
async fn handed_off_again(
    rail: &HostRail,
    attempt: AttemptId,
    app: Option<[u8; 16]>,
    answer: Result<MethodOutcome, MethodError>,
) -> (crate::flights::Waited, bool) {
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let marked = ran.clone();
    let again = async move {
        marked.store(true, std::sync::atomic::Ordering::SeqCst);
        answer
    };
    let limit = std::time::Duration::from_secs(1);
    let waited = within(
        rail.flights()
            .handoff(attempt.to_text(), app, PAYER, again, limit, false),
    )
    .await;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    (waited, ran.load(std::sync::atomic::Ordering::SeqCst))
}

/// A `Paid` naming `payment`, verified at `at`.
fn paid_at(payment: &str, at: u64) -> MethodOutcome {
    MethodOutcome::Paid {
        proof_json: format!(r#"{{"payment":"{payment}"}}"#).into_bytes(),
        paid_at_ms: Some(at),
    }
}

/// The proof and the verified time of a `Paid`.
fn proof_and_time(outcome: &MethodOutcome) -> (&[u8], Option<u64>) {
    let MethodOutcome::Paid {
        proof_json,
        paid_at_ms,
    } = outcome
    else {
        panic!("not a paid answer");
    };
    (proof_json, *paid_at_ms)
}

/// A verified `Paid` kept for the attempt is the method's answer to it: handed off again by
/// the wallet that made it, the attempt is not paid a second time, the kept `Paid` is the
/// answer, with its own proof and time, and it stays kept for the settle that records it
/// (Paykit spec 7.1, No new attempt once paid; 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_repeat_handoff_answers_with_a_kept_paid() {
    use crate::flights::Waited;
    let attempt = AttemptId::from_bytes([16; 16]);
    let first = paid_at(&attempt.to_text(), 1_000);
    let (host, rail) = rail_with_kept(attempt, first.clone()).await;
    let later = Ok(paid_at("a later answer", 2_000));
    let (waited, ran) = handed_off_again(&rail, attempt, Some(WALLET), later).await;
    let Waited::Answered(Ok(answer)) = waited else {
        panic!("the kept answer was not given");
    };
    assert!(!ran);
    assert_eq!(proof_and_time(&answer), proof_and_time(&first));
    let kept = rail.flights().late(&attempt.to_text()).unwrap().unwrap();
    assert_eq!(proof_and_time(&kept), proof_and_time(&first));
    let Some(Ok(paykit_sdk::RailOutcome::Paid(own))) = rail.handoff_answer(attempt, WALLET) else {
        panic!("the kept answer is not the method's answer to the handoff");
    };
    let proof = serde_json::to_vec(&own.proof).unwrap();
    assert_eq!((&proof[..], own.paid_at_ms), proof_and_time(&first));
    assert_eq!(host.lookups.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// An attempt never has one answer kept and another still to come, so the answer a settle
/// judges and drops is the only one there is. Handing it off again drops a kept `Failed`
/// before the new call runs, and while that call runs, even past its in-flight window, no
/// other is started (Paykit spec 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_attempt_never_holds_two_answers() {
    use crate::flights::Waited;
    let attempt = AttemptId::from_bytes([20; 16]);
    let (_, rail) = rail_with_kept(attempt, MethodOutcome::Failed).await;
    let text = attempt.to_text();
    let (answered, pay) = tokio::sync::oneshot::channel::<MethodOutcome>();
    let pay = async move {
        pay.await.map_err(|_| MethodError::Unknown {
            reason: "gone".into(),
        })
    };
    let limit = std::time::Duration::from_secs(1);
    let again = rail
        .flights()
        .handoff(text.clone(), Some(WALLET), PAYER, pay, limit, false);
    assert!(matches!(within(again).await, Waited::StillRunning));
    rail.flights().set_in_flight(&text, false);
    assert!(rail.flights().own_late(&text, &WALLET).is_none());

    let other = Ok(paid_at("another call", 2_000));
    let (waited, ran) = handed_off_again(&rail, attempt, Some(WALLET), other).await;
    assert!(matches!(waited, Waited::AlreadyRunning));
    assert!(!ran);
    assert!(rail.flights().own_late(&text, &WALLET).is_none());

    let second = paid_at(&text, 1_000);
    assert!(answered.send(second.clone()).is_ok());
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let kept = rail.flights().own_late(&text, &WALLET).unwrap().unwrap();
    assert_eq!(proof_and_time(&kept), proof_and_time(&second));
}

/// A kept `Failed` answers only for the handoff it came from: handed off again, the earlier
/// `Failed` no longer answers once the new `pay` says it can't tell (Paykit spec 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_repeat_handoff_answering_unknown_drops_a_kept_failed() {
    use crate::flights::Waited;
    let attempt = AttemptId::from_bytes([17; 16]);
    let (_, rail) = rail_with_kept(attempt, MethodOutcome::Failed).await;
    let unknown = Err(MethodError::Unknown {
        reason: "repeat".into(),
    });
    let (waited, ran) = handed_off_again(&rail, attempt, Some(WALLET), unknown).await;
    assert!(matches!(
        waited,
        Waited::Answered(Err(MethodError::Unknown { .. }))
    ));
    assert!(ran);
    assert!(rail.flights().late(&attempt.to_text()).is_none());
    assert_eq!(rail.handoff_answer(attempt, WALLET), None);
}

/// A kept `Failed` no longer answers once the attempt's new `pay` answers pending either
/// (Paykit spec 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_repeat_handoff_answering_pending_drops_a_kept_failed() {
    use crate::flights::Waited;
    let attempt = AttemptId::from_bytes([18; 16]);
    let (_, rail) = rail_with_kept(attempt, MethodOutcome::Failed).await;
    let pending = Ok(MethodOutcome::Pending);
    let (waited, ran) = handed_off_again(&rail, attempt, Some(WALLET), pending).await;
    assert!(matches!(
        waited,
        Waited::Answered(Ok(MethodOutcome::Pending))
    ));
    assert!(ran);
    assert!(rail.flights().late(&attempt.to_text()).is_none());
    assert_eq!(rail.handoff_answer(attempt, WALLET), None);
}

/// An answer kept for the wallet that made the attempt is neither given to nor dropped by a
/// handoff of the same attempt ID for another wallet, or for none: that handoff's `pay` runs,
/// and the maker still reads its own answer (Paykit spec 7.2).
#[tokio::test(start_paused = true)]
async fn test_host_calls_repeat_handoff_of_another_wallet_leaves_the_kept_answer() {
    use crate::flights::Waited;
    let attempt = AttemptId::from_bytes([19; 16]);
    let (_, rail) = rail_with_kept(attempt, paid_answer(&attempt.to_text())).await;
    for app in [Some([2; 16]), None] {
        let pending = Ok(MethodOutcome::Pending);
        let (waited, ran) = handed_off_again(&rail, attempt, app, pending).await;
        assert!(matches!(
            waited,
            Waited::Answered(Ok(MethodOutcome::Pending))
        ));
        assert!(ran);
        assert!(matches!(
            rail.handoff_answer(attempt, WALLET),
            Some(Ok(paykit_sdk::RailOutcome::Paid(_)))
        ));
    }
}
