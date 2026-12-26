//! Recording decorators: each implements one of the traits an app takes its collaborators
//! through ([`AppEnv`]'s transport, store and Homeservers, and the SDK's [`Rail`] and
//! [`Timer`]), or a signer its own ([`SignerEnv`]'s transport, store and Homeserver), records
//! every call in [`Calls`] and forwards it unchanged. Requests take
//! [`LATENCY_MS`] on the virtual clock: the request reaches its callee at once, and its
//! answer comes back one round later.

use std::future::Future;
use std::sync::Arc;

use paykit_lib::{AttemptId, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload};
use paykit_sdk::rail::{
    AllowanceHandoff, EndpointSelection, PaymentEndpointCandidate, ProofCheck, Rail,
    RailDeclaration, RailError, RailOutcome, RailPayment, Transfer,
};
use paykit_sdk::Timer;
use pubky_dispatch_client::app::{AppEnv, HomeserverReader, HomeserverWriter};
use pubky_dispatch_client::store::{
    AcquireOutcome, CommitOutcome, KeyValue, StateStore, StoreError, StoreHandle, StoreOwner,
    WriteBatch,
};
use pubky_dispatch_client::transport::{
    BoxFuture, FirstSend, Request, Response, TimeoutClass, Transport, TransportError,
};
use pubky_dispatch_core::enc::zbase32_encode;
use pubky_dispatch_core::http::header;
use pubky_dispatch_signer::{Homeserver as SignerHomeserver, SignerEnv};

use crate::calls::{
    key_family, CallId, CallKind, Callee, Calls, NetAnswer, NetCall, StoreCall, StoreMethod,
};
use crate::virtual_time::{held_until, InFlight, VirtualClock, LATENCY_MS};

/// What every decorator of one app shares: the record, the clock, the app's name and its
/// identity's Pubky ID.
#[derive(Clone)]
pub struct Recording {
    pub calls: Arc<Calls>,
    pub clock: Arc<VirtualClock>,
    /// The app's name in the scenario, such as `wallet`.
    pub caller: String,
    /// The Pubky ID of the app's identity, as it appears in a Dispatch path.
    pub own_id: String,
}

impl Recording {
    /// `env` with every collaborator wrapped in a recording decorator.
    pub fn wrap(&self, env: AppEnv) -> AppEnv {
        AppEnv {
            store: StoreHandle::inline(Arc::new(RecordingStore {
                inner: env.store.store().clone(),
                recording: self.clone(),
            })),
            transport: Arc::new(RecordingTransport {
                inner: env.transport,
                recording: self.clone(),
            }),
            clock: env.clock,
            homeserver: Arc::new(RecordingReader {
                inner: env.homeserver,
                recording: self.clone(),
            }),
            homeserver_writer: env.homeserver_writer.map(|inner| {
                Arc::new(RecordingWriter {
                    inner,
                    recording: self.clone(),
                }) as Arc<dyn HomeserverWriter>
            }),
        }
    }

    /// A signer's `env` with its store, its transport and its own Homeserver wrapped in
    /// recording decorators, for an action that counts the signer's calls too.
    pub fn wrap_signer(&self, env: SignerEnv) -> SignerEnv {
        SignerEnv {
            store: StoreHandle::inline(Arc::new(RecordingStore {
                inner: env.store.store().clone(),
                recording: self.clone(),
            })),
            transport: Arc::new(RecordingTransport {
                inner: env.transport,
                recording: self.clone(),
            }),
            homeserver: Arc::new(RecordingOwnFiles {
                inner: env.homeserver,
                recording: self.clone(),
            }),
            ..env
        }
    }

    fn record(&self, kind: CallKind) -> CallId {
        self.calls.record(self.clock.now_ms(), kind)
    }

    /// Record the request `call`, wait for `answer` and for the round's latency, and record
    /// the answer `outcome` gives. `answer` is the request sent ([`Recording::on_own_task`]):
    /// its latency counts from now, so that an answer the caller takes late still came one
    /// round after the request. A feed read the Dispatch may hold waits as long as it asks
    /// first, and its latency counts from its answer.
    async fn request<T>(
        &self,
        call: NetCall,
        answer: impl Future<Output = T>,
        outcome: impl FnOnce(&T) -> (String, usize),
    ) -> T {
        let long_poll_s = call.long_poll_s;
        let id = self.record(CallKind::Net(call));
        let answer = match long_poll_s {
            Some(seconds) => {
                let deadline = self.clock.sleep(u64::from(seconds) * 1_000);
                let answer = held_until(deadline, answer).await;
                self.clock.sleep(LATENCY_MS).await;
                answer
            }
            None => {
                let latency = self.clock.sleep(LATENCY_MS);
                let answer = answer.await;
                latency.await;
                answer
            }
        };
        let (text, down) = outcome(&answer);
        self.calls.update(
            id,
            |kind, at| {
                if let CallKind::Net(call) = kind {
                    call.answer = Some(NetAnswer {
                        at,
                        outcome: text,
                        down,
                    });
                }
            },
            self.clock.now_ms(),
        );
        answer
    }

    /// Send `answer`, a request, on a task of its own, in flight on the clock until the task
    /// has its answer ([`VirtualClock::in_flight`]). The Dispatch then answers whether or not
    /// the caller polls the request, as over a network: the SDK keeps the payee's Dispatch
    /// lookup and looks at it only later (Dispatch spec 4.3, "No added latency"), and the
    /// clock waits for the answer, not for that look.
    ///
    /// A request is always delivered, even when the caller drops the future this returns:
    /// the task is detached, not aborted. That is the intended model. The request is recorded
    /// and its task spawned in the same poll, so a request in the record has been sent, and
    /// over a network a request sent arrives whether or not its sender still waits. Aborting
    /// it would let the record hold a request the callee may never see, and the check against
    /// the harness's own record ([`crate::lab::Lab::measure`]) would then fail at random.
    /// The task runs only once the caller yields, so each action waits for every such
    /// request's answer ([`VirtualClock::detached_answered`]) before it starts and before
    /// that check: a caller that returns without waiting for its request still has it reach
    /// the callee within its action, and a step before an action has its request reach the
    /// callee before that action starts.
    fn on_own_task<T: Send + 'static>(
        &self,
        answer: impl Future<Output = T> + Send + 'static,
    ) -> BoxFuture<'static, T> {
        let task = tokio::spawn(answered(self.clock.in_flight_detached(), answer));
        Box::pin(async move {
            task.await
                .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
        })
    }

    /// The callee of a request to `identity`'s Dispatch or Homeserver.
    fn callee(&self, identity: &str, dispatch: bool) -> Callee {
        match (identity == self.own_id, dispatch) {
            (true, true) => Callee::OwnDispatch,
            (false, true) => Callee::PeerDispatch,
            (true, false) => Callee::OwnHomeserver,
            (false, false) => Callee::PeerHomeserver,
        }
    }

    fn store_call(&self, method: StoreMethod, family: String, bytes: u64, entries: usize) {
        self.record(CallKind::Store(StoreCall {
            method,
            family,
            bytes,
            entries: entries as u64,
        }));
    }
}

/// `answer`, with `in_flight` ended as soon as it resolves.
async fn answered<T>(in_flight: InFlight, answer: impl Future<Output = T>) -> T {
    let answer = answer.await;
    drop(in_flight);
    answer
}

/// The identity a Dispatch path names: the account segment of `/v1/<Pubky ID>/...`
/// (Dispatch wire 7), or none for a path outside `/v1/`.
pub fn path_identity(path: &str) -> &str {
    let mut segments = path.split('/');
    match (segments.next(), segments.next(), segments.next()) {
        (Some(""), Some("v1"), Some(id)) => id,
        _ => "",
    }
}

/// The account a Dispatch request at `path` is for, as the harness routes it: the one the
/// path names ([`path_identity`]), or, for an enrollment, `POST /v1/enroll`, whose path names
/// none, the identity it is signed for, in its `dispatch-identity` header (Dispatch wire 7.1).
fn request_account<'a>(request: &'a Request, path: &'a str) -> &'a str {
    if path == "/v1/enroll" {
        return request.header(header::IDENTITY).unwrap_or_default();
    }
    path_identity(path)
}

fn dispatch_outcome(answer: &Result<Response, TransportError>) -> (String, usize) {
    match answer {
        Ok(response) => (response.status.to_string(), response.body.len()),
        Err(_) => ("failed".to_owned(), 0),
    }
}

/// Records each Dispatch request. It forwards [`Transport::send_before`] too: the trait's
/// default refuses it with `FirstSendUnavailable` instead of forwarding, and the offline
/// payment of a public endpoint depends on it.
struct RecordingTransport {
    inner: Arc<dyn Transport>,
    recording: Recording,
}

impl RecordingTransport {
    fn call(&self, request: &Request, first_send: bool) -> NetCall {
        let (path, query) = request
            .path_and_query
            .split_once('?')
            .unwrap_or((&request.path_and_query, ""));
        NetCall {
            caller: self.recording.caller.clone(),
            callee: self.recording.callee(request_account(request, path), true),
            method: request.method.clone(),
            path: path.to_owned(),
            query: query.to_owned(),
            long_poll_s: match request.timeout {
                TimeoutClass::LongPoll { wait_s } => Some(wait_s),
                _ => None,
            },
            first_send,
            up: request.body.len(),
            answer: None,
        }
    }
}

impl Transport for RecordingTransport {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let call = self.call(&request, false);
            let answer = if call.long_poll_s.is_some() {
                // A feed read the scripted Dispatch holds stays on the caller's task: it
                // looks at the clock again in the poll right after the clock moves.
                let in_flight = self.recording.clock.in_flight(true);
                Box::pin(answered(in_flight, self.inner.send(request)))
            } else {
                let inner = self.inner.clone();
                self.recording
                    .on_own_task(async move { inner.send(request).await })
            };
            self.recording.request(call, answer, dispatch_outcome).await
        })
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            let call = self.call(&request, true);
            // `first` is borrowed, so this request can't go to a task of its own: it is in
            // flight until its caller takes the answer, and a caller that kept it unpolled
            // would hold the clock until the scenario's wall-time limit fails it.
            let in_flight = self.recording.clock.in_flight(false);
            let answer = answered(in_flight, self.inner.send_before(request, first));
            self.recording.request(call, answer, dispatch_outcome).await
        })
    }
}

/// A Homeserver request: its path starts with the identity whose Homeserver it is.
fn homeserver_call(
    recording: &Recording,
    method: &str,
    identity: &[u8; 32],
    path: &str,
    up: usize,
) -> NetCall {
    let id = zbase32_encode(identity);
    NetCall {
        caller: recording.caller.clone(),
        callee: recording.callee(&id, false),
        method: method.to_owned(),
        path: format!("/{id}{path}"),
        query: String::new(),
        long_poll_s: None,
        first_send: false,
        up,
        answer: None,
    }
}

/// Records each read of a Homeserver file.
struct RecordingReader {
    inner: Arc<dyn HomeserverReader>,
    recording: Recording,
}

impl HomeserverReader for RecordingReader {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async move {
            let call = homeserver_call(&self.recording, "GET", &identity, &path, 0);
            let inner = self.inner.clone();
            let answer = self
                .recording
                .on_own_task(async move { inner.get(identity, path, limit_ms).await });
            self.recording.request(call, answer, found).await
        })
    }
}

fn found(answer: &Result<Option<Vec<u8>>, TransportError>) -> (String, usize) {
    match answer {
        Ok(Some(bytes)) => ("found".to_owned(), bytes.len()),
        Ok(None) => ("missing".to_owned(), 0),
        Err(_) => ("failed".to_owned(), 0),
    }
}

/// Records each write and deletion of a file on the app's own Homeserver.
struct RecordingWriter {
    inner: Arc<dyn HomeserverWriter>,
    recording: Recording,
}

fn written(answer: &Result<(), TransportError>) -> (String, usize) {
    match answer {
        Ok(()) => ("written".to_owned(), 0),
        Err(_) => ("failed".to_owned(), 0),
    }
}

impl HomeserverWriter for RecordingWriter {
    fn put(
        &self,
        identity: [u8; 32],
        path: String,
        bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        Box::pin(async move {
            let call = homeserver_call(&self.recording, "PUT", &identity, &path, bytes.len());
            let inner = self.inner.clone();
            let answer = self
                .recording
                .on_own_task(async move { inner.put(identity, path, bytes).await });
            self.recording.request(call, answer, written).await
        })
    }

    fn delete(
        &self,
        identity: [u8; 32],
        path: String,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        Box::pin(async move {
            let call = homeserver_call(&self.recording, "DELETE", &identity, &path, 0);
            let inner = self.inner.clone();
            let answer = self
                .recording
                .on_own_task(async move { inner.delete(identity, path).await });
            self.recording.request(call, answer, written).await
        })
    }
}

/// Records each call of a signer to its identity's own Homeserver.
struct RecordingOwnFiles {
    inner: Arc<dyn SignerHomeserver>,
    recording: Recording,
}

impl RecordingOwnFiles {
    fn call(&self, method: &str, path: &str, up: usize) -> NetCall {
        NetCall {
            caller: self.recording.caller.clone(),
            callee: Callee::OwnHomeserver,
            method: method.to_owned(),
            path: format!("/{}{path}", self.recording.own_id),
            query: String::new(),
            long_poll_s: None,
            first_send: false,
            up,
            answer: None,
        }
    }
}

impl SignerHomeserver for RecordingOwnFiles {
    fn get(&self, path: &str) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        let call = self.call("GET", path, 0);
        let (inner, path) = (self.inner.clone(), path.to_owned());
        Box::pin(async move {
            let answer = self
                .recording
                .on_own_task(async move { inner.get(&path).await });
            self.recording.request(call, answer, found).await
        })
    }

    fn put(&self, path: &str, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), TransportError>> {
        let call = self.call("PUT", path, bytes.len());
        let (inner, path) = (self.inner.clone(), path.to_owned());
        Box::pin(async move {
            let answer = self
                .recording
                .on_own_task(async move { inner.put(&path, bytes).await });
            self.recording.request(call, answer, written).await
        })
    }

    fn delete(&self, path: &str) -> BoxFuture<'_, Result<(), TransportError>> {
        let call = self.call("DELETE", path, 0);
        let (inner, path) = (self.inner.clone(), path.to_owned());
        Box::pin(async move {
            let answer = self
                .recording
                .on_own_task(async move { inner.delete(&path).await });
            self.recording.request(call, answer, written).await
        })
    }
}

/// Records every store call, with the key family it reads and the bytes it moves. Store
/// calls take no virtual time: the store is local.
struct RecordingStore {
    inner: Arc<dyn StateStore>,
    recording: Recording,
}

impl StateStore for RecordingStore {
    fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let answer = self.inner.get(ns, key);
        let (bytes, entries) = match &answer {
            Ok(Some(value)) => (value.len() as u64, 1),
            _ => (0, 0),
        };
        self.recording
            .store_call(StoreMethod::Get, key_family(key), bytes, entries);
        answer
    }

    fn scan(
        &self,
        ns: &str,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: u32,
    ) -> Result<Vec<KeyValue>, StoreError> {
        let answer = self.inner.scan(ns, prefix, after, limit);
        let (bytes, entries) = answer.as_ref().map_or((0, 0), |rows| {
            let bytes = rows
                .iter()
                .map(|(key, value)| (key.len() + value.len()) as u64)
                .sum();
            (bytes, rows.len())
        });
        self.recording
            .store_call(StoreMethod::Scan, key_family(prefix), bytes, entries);
        answer
    }

    /// A refused or failed commit counts as a call, with no bytes written: the store applied
    /// none. The inner store is local and calls nothing recorded, so recording the call after
    /// it keeps its place in the order.
    fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        let size = batch.size();
        let answer = self.inner.commit(batch);
        let written = if answer.is_ok() { size } else { 0 };
        self.recording
            .store_call(StoreMethod::Commit, String::new(), written, 0);
        answer
    }

    fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
        self.recording
            .store_call(StoreMethod::Acquire, String::new(), 0, 0);
        self.inner.acquire(ns, owner)
    }

    fn commit_if(
        &self,
        ns: &str,
        owner: StoreOwner,
        batch: WriteBatch,
    ) -> Result<CommitOutcome, StoreError> {
        let size = batch.size();
        let answer = self.inner.commit_if(ns, owner, batch);
        let written = match answer {
            Ok(CommitOutcome::Applied) => size,
            Ok(CommitOutcome::NotOwner) | Err(_) => 0,
        };
        self.recording
            .store_call(StoreMethod::CommitIf, String::new(), written, 0);
        answer
    }
}

/// Records the calls to the payment method that do something: selecting, pricing, paying,
/// reading a payment, its history and proofs. The declaration and the pure lookups of the
/// method's identifiers and precision are forwarded unrecorded.
pub struct RecordingRail {
    inner: Arc<dyn Rail>,
    calls: Arc<Calls>,
    clock: Arc<VirtualClock>,
}

impl RecordingRail {
    /// `inner`, its calls recorded in `calls` at the times of `clock`.
    pub fn new(inner: Arc<dyn Rail>, calls: Arc<Calls>, clock: Arc<VirtualClock>) -> Self {
        Self {
            inner,
            calls,
            clock,
        }
    }

    fn record(&self, method: &'static str) -> CallId {
        self.calls.record(
            self.clock.now_ms(),
            CallKind::Rail {
                method,
                returned: None,
            },
        )
    }

    /// Record `method`, run it, and record when it returned.
    async fn timed<T>(&self, method: &'static str, call: BoxFuture<'_, T>) -> T {
        let id = self.record(method);
        let answer = call.await;
        self.calls.update(
            id,
            |kind, at| {
                if let CallKind::Rail { returned, .. } = kind {
                    *returned = Some(at);
                }
            },
            self.clock.now_ms(),
        );
        answer
    }
}

impl Rail for RecordingRail {
    fn declaration(&self) -> RailDeclaration {
        self.inner.declaration()
    }

    fn select_endpoints(
        &self,
        candidates: &[PaymentEndpointCandidate],
        amount: Option<&PaymentAmount>,
    ) -> Result<EndpointSelection, RailError> {
        self.record("select_endpoints");
        self.inner.select_endpoints(candidates, amount)
    }

    fn endpoint_identifiers(&self) -> Vec<PaymentEndpointIdentifier> {
        self.inner.endpoint_identifiers()
    }

    fn transfer(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        payload: &PaymentEndpointPayload,
        amount: &PaymentAmount,
    ) -> Transfer {
        self.record("transfer");
        self.inner.transfer(endpoint_id, payload, amount)
    }

    fn fraction_digits(&self, endpoint_id: &PaymentEndpointIdentifier) -> Option<u32> {
        self.inner.fraction_digits(endpoint_id)
    }

    fn pay(&self, payment: RailPayment) -> BoxFuture<'_, Result<RailOutcome, RailError>> {
        Box::pin(self.timed("pay", self.inner.pay(payment)))
    }

    fn payment(
        &self,
        idempotency_key: AttemptId,
    ) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>> {
        Box::pin(self.timed("payment", self.inner.payment(idempotency_key)))
    }

    fn payment_by(
        &self,
        idempotency_key: AttemptId,
        maker: [u8; 16],
    ) -> BoxFuture<'_, Result<Option<RailOutcome>, RailError>> {
        Box::pin(self.timed("payment", self.inner.payment_by(idempotency_key, maker)))
    }

    fn handoff_answer(
        &self,
        idempotency_key: AttemptId,
        maker: [u8; 16],
    ) -> Option<Result<RailOutcome, RailError>> {
        self.inner.handoff_answer(idempotency_key, maker)
    }

    fn handoff_running(&self, idempotency_key: AttemptId) -> bool {
        self.inner.handoff_running(idempotency_key)
    }

    fn allowance_history(
        &self,
        payer: [u8; 32],
    ) -> BoxFuture<'_, Result<Option<Vec<AllowanceHandoff>>, RailError>> {
        Box::pin(self.timed("allowance_history", self.inner.allowance_history(payer)))
    }

    fn verify(&self, check: ProofCheck) -> BoxFuture<'_, Result<Option<u64>, RailError>> {
        Box::pin(self.timed("verify", self.inner.verify(check)))
    }

    fn states_payer(&self, endpoint_id: &PaymentEndpointIdentifier) -> bool {
        self.inner.states_payer(endpoint_id)
    }

    fn paid_by(
        &self,
        check: ProofCheck,
        sender: [u8; 32],
    ) -> BoxFuture<'_, Result<bool, RailError>> {
        Box::pin(self.timed("paid_by", self.inner.paid_by(check, sender)))
    }

    fn settlement_id(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        proof: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<Vec<u8>> {
        self.record("settlement_id");
        self.inner.settlement_id(endpoint_id, proof)
    }

    /// Forwarded as it is, so a method's "not now" reaches the wallet as "not now"; counted
    /// as the one lookup it is, under the same name.
    fn settlement_answer(
        &self,
        endpoint_id: &PaymentEndpointIdentifier,
        proof: &serde_json::Map<String, serde_json::Value>,
    ) -> paykit_sdk::SettlementAnswer {
        self.record("settlement_id");
        self.inner.settlement_answer(endpoint_id, proof)
    }
}

/// The host's timer, on the virtual clock: records each timer armed, and when it fires.
pub struct RecordingTimer {
    pub calls: Arc<Calls>,
    pub clock: Arc<VirtualClock>,
}

impl Timer for RecordingTimer {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        let id = self
            .calls
            .record(self.clock.now_ms(), CallKind::Timer { ms, fired: None });
        let (calls, clock) = (self.calls.clone(), self.clock.clone());
        let sleep = clock.sleep(ms);
        Box::pin(async move {
            sleep.await;
            calls.update(
                id,
                |kind, at| {
                    if let CallKind::Timer { fired, .. } = kind {
                        *fired = Some(at);
                    }
                },
                clock.now_ms(),
            );
        })
    }
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_client::clock::TestClock;
    use pubky_dispatch_client::store::MemoryStore;

    use super::*;
    use crate::TestResult;

    /// A store that refuses every commit, and grants ownership as the memory store does.
    struct Refusing(MemoryStore);

    impl StateStore for Refusing {
        fn get(&self, ns: &str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            self.0.get(ns, key)
        }

        fn scan(
            &self,
            ns: &str,
            prefix: &[u8],
            after: Option<&[u8]>,
            limit: u32,
        ) -> Result<Vec<KeyValue>, StoreError> {
            self.0.scan(ns, prefix, after, limit)
        }

        fn commit(&self, _batch: WriteBatch) -> Result<(), StoreError> {
            Err(StoreError::Unavailable)
        }

        fn acquire(&self, ns: &str, owner: StoreOwner) -> Result<AcquireOutcome, StoreError> {
            self.0.acquire(ns, owner)
        }

        fn commit_if(
            &self,
            _ns: &str,
            _owner: StoreOwner,
            _batch: WriteBatch,
        ) -> Result<CommitOutcome, StoreError> {
            Ok(CommitOutcome::NotOwner)
        }
    }

    /// `inner` behind the recording store, and the record it writes to, with an action open.
    fn recorded(inner: Arc<dyn StateStore>) -> (StoreHandle, Arc<Calls>, usize) {
        let calls = Arc::new(Calls::default());
        let store = RecordingStore {
            inner,
            recording: Recording {
                calls: calls.clone(),
                clock: VirtualClock::new(Arc::new(TestClock::new(0))),
                caller: "wallet".to_owned(),
                own_id: String::new(),
            },
        };
        let action = calls.start_action(0);
        (StoreHandle::inline(Arc::new(store)), calls, action)
    }

    /// The bytes each commit and conditional commit of `action` wrote, in order.
    fn written(calls: &Calls, action: usize) -> Vec<(StoreMethod, u64)> {
        calls
            .of_action(action)
            .map(|(_, recorded)| recorded)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|call| match call.kind {
                CallKind::Store(store)
                    if matches!(store.method, StoreMethod::Commit | StoreMethod::CommitIf) =>
                {
                    Some((store.method, store.bytes))
                }
                _ => None,
            })
            .collect()
    }

    fn put(ns: &str) -> TestResult<WriteBatch> {
        let mut batch = WriteBatch::new();
        batch.put(ns, b"key".to_vec(), b"value".to_vec())?;
        Ok(batch)
    }

    #[tokio::test]
    async fn test_request_counts_store_counts_the_bytes_of_applied_commits() -> TestResult {
        let (handle, calls, action) = recorded(Arc::new(MemoryStore::new()));
        let (commit, owned) = (put("shared")?, put("owned")?);
        let sizes = (commit.size(), owned.size());
        handle.commit(commit).await?;
        handle.acquire("owned").await?.commit(owned).await?;
        assert_eq!(
            written(&calls, action),
            [
                (StoreMethod::Commit, sizes.0),
                (StoreMethod::CommitIf, sizes.1)
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_request_counts_store_counts_no_bytes_for_refused_commits() -> TestResult {
        let (handle, calls, action) = recorded(Arc::new(Refusing(MemoryStore::new())));
        assert!(handle.commit(put("shared")?).await.is_err());
        let mut owner = handle.acquire("owned").await?;
        assert!(owner.commit(put("owned")?).await.is_err());
        // Each call is still counted, with nothing written.
        assert_eq!(
            written(&calls, action),
            [(StoreMethod::Commit, 0), (StoreMethod::CommitIf, 0)]
        );
        Ok(())
    }

    #[test]
    fn test_request_counts_path_identity_reads_the_dispatch_account() {
        assert_eq!(path_identity("/v1/abc/records/xyz"), "abc");
        assert_eq!(path_identity("/v1/abc"), "abc");
    }

    #[test]
    fn test_request_counts_path_identity_is_empty_without_an_account() {
        assert_eq!(path_identity("/v1"), "");
        assert_eq!(path_identity("/v2/abc/feed"), "");
        assert_eq!(path_identity("v1/abc"), "");
    }

    /// The callee the wallet of the identity `payerid` records for a request at `path`
    /// whose caller is `identity`.
    fn dispatch_callee(method: &str, path: &str, identity: &str) -> Callee {
        let recording = Recording {
            calls: Arc::new(Calls::default()),
            clock: VirtualClock::new(Arc::new(TestClock::new(0))),
            caller: "wallet".to_owned(),
            own_id: "payerid".to_owned(),
        };
        let request = Request {
            method: method.to_owned(),
            origin: "https://payer.counts.test".to_owned(),
            path_and_query: path.to_owned(),
            headers: vec![pubky_dispatch_client::transport::Header::new(
                header::IDENTITY,
                identity,
            )],
            body: Vec::new(),
            timeout: TimeoutClass::Ordinary,
        };
        recording.callee(request_account(&request, path), true)
    }

    #[test]
    fn test_request_counts_callee_of_an_enrollment_is_its_own_dispatch() {
        // The path names no account: the enrollment is for the identity it is signed for.
        assert_eq!(
            dispatch_callee("POST", "/v1/enroll", "payerid"),
            Callee::OwnDispatch
        );
    }

    #[test]
    fn test_request_counts_callee_follows_the_account_the_path_names() {
        assert_eq!(
            dispatch_callee("POST", "/v1/payerid/ops", "payerid"),
            Callee::OwnDispatch
        );
        assert_eq!(
            dispatch_callee("POST", "/v1/sellerid/inbox", "payerid"),
            Callee::PeerDispatch
        );
    }
}
