//! The reads of a handoff made at the same time (Paykit spec 14, "Payment checks"), and of an
//! Allowance and its ledger before its attempt (8.3): each is asked once, after the attempt's
//! batch, and any one that fails or withholds the payment holds it, whichever is answered first.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};

use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    AppScopes, AttemptId, PayOptions, PayOutcome, Paykit, PaykitError, RequestRef, ResendSelection,
    Stage,
};
use pubky_dispatch_client::app::{AppError, Collection as DispatchCollection, RecordTarget};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::Fault;
use pubky_dispatch_client::transport::{BoxFuture, Header, Request, Response, Transport};
use pubky_dispatch_core::enc::b64;
use pubky_dispatch_core::http::{header, ErrorCode};

use crate::allowance_executor::repeat_without_method_history;
use crate::common::{day_window, sign_again, World};
use crate::final_check::executor_on;
use crate::handoff_reads::{aside, records_path};
use crate::period_payments::{
    by_policy, by_user, january, natural_target, period_natural, subscribed, write_payer_record,
    StageStore,
};
use crate::protected_records::inject_proved_delete;

/// How often a request looks whether its turn has come. Past that it ends as a transport ends
/// one, so reads made one after the other fail instead of waiting forever.
const LOOKS: usize = 20_000;

/// What runs between two answers.
type Between = Box<dyn FnOnce() + Send>;

/// The world's servers, which answer the reads of one pass in a chosen order.
struct InOrder {
    inner: Arc<dyn Transport>,
    /// A part of each read's path, in the order they are answered: none before each was asked.
    /// Every other request goes through at once, as one of them asked again does.
    order: Mutex<Vec<String>>,
    asked: Mutex<Vec<usize>>,
    answered: Mutex<usize>,
    /// How many are answered; the rest never are.
    until: Mutex<usize>,
    /// Runs once the first is answered, before any other is.
    after_first: Mutex<Option<Between>>,
    /// The key alice's Dispatch signs with.
    service_secret: [u8; 32],
    /// A part of the path of the read answered with a service time long past.
    long_past: Mutex<Option<String>>,
}

impl InOrder {
    fn over(w: &World) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::clone(&w.router) as Arc<dyn Transport>,
            order: Mutex::default(),
            asked: Mutex::default(),
            answered: Mutex::default(),
            until: Mutex::new(usize::MAX),
            after_first: Mutex::default(),
            service_secret: w.alice.identity().service_secret(),
            long_past: Mutex::default(),
        })
    }

    fn arm(&self, order: Vec<String>) {
        self.asked.lock().unwrap().clear();
        *self.answered.lock().unwrap() = 0;
        *self.order.lock().unwrap() = order;
    }

    /// The places in the order of the reads asked, sorted.
    fn asked(&self) -> Vec<usize> {
        let mut asked = self.asked.lock().unwrap().clone();
        asked.sort_unstable();
        asked
    }

    fn turn_of(&self, place: usize) -> bool {
        let answered = *self.answered.lock().unwrap();
        self.asked.lock().unwrap().len() >= self.order.lock().unwrap().len()
            && answered == place
            && answered < *self.until.lock().unwrap()
    }

    /// Whether each was asked, and as many answered as ever are.
    fn stalled(&self) -> bool {
        let order = self.order.lock().unwrap().len();
        order > 0
            && self.asked.lock().unwrap().len() == order
            && *self.answered.lock().unwrap() == *self.until.lock().unwrap()
    }
}

impl Transport for InOrder {
    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }

    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let place = {
                let order = self.order.lock().unwrap();
                let read = |part: &String| request.path_and_query.contains(part.as_str());
                order.iter().position(read)
            };
            let Some(place) = place.filter(|_| request.method == "GET") else {
                return self.inner.send(request).await;
            };
            let again = {
                let mut asked = self.asked.lock().unwrap();
                asked.push(place);
                asked.iter().filter(|other| **other == place).count() > 1
            };
            if again {
                return self.inner.send(request).await;
            }
            let mut looks = 0;
            while !self.turn_of(place) {
                if looks == LOOKS {
                    return Err(TransportError::Timeout);
                }
                looks += 1;
                tokio::task::yield_now().await;
            }
            let mut answer = self.inner.send(request.clone()).await;
            if place == 0 {
                let between = self.after_first.lock().unwrap().take();
                between.into_iter().for_each(|run| run());
            }
            *self.answered.lock().unwrap() += 1;
            let long_past = self.long_past.lock().unwrap().clone();
            if let Ok(answer) = &mut answer {
                if long_past.is_some_and(|path| request.path_and_query.contains(&path)) {
                    let time = |h: &&mut Header| h.name.eq_ignore_ascii_case(header::SERVER_TIME);
                    let time = answer.headers.iter_mut().find(time).unwrap();
                    time.value = "2020-01-01T00:00:00.000Z".into();
                    sign_again(self.service_secret, &request, answer);
                }
            }
            answer
        })
    }
}

/// What a payment goes by, one record or list each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Read {
    Allowance,
    DenyList,
    /// The request's record: a one-time request's, or a subscription's.
    Request,
    Floor,
    Period,
}

/// How alice's wallet pays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// A one-time request under an Allowance.
    Allowance,
    /// A Billing Period by the host's own rule.
    Period,
    /// A Billing Period by hand, with a deny list read lately.
    PeriodByHand,
}

/// A fault of the request with this path.
type Fails = fn(String) -> Fault;

/// The request gets no answer.
fn no_answer(path: String) -> Fault {
    Fault::Unreachable { path, after: 0 }
}

/// The Dispatch refuses the request.
fn refused(path: String) -> Fault {
    Fault::Error {
        path,
        code: ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    }
}

const FAULTS: [Fails; 2] = [no_answer, refused];

const EACH: [How; 3] = [How::Allowance, How::Period, How::PeriodByHand];

impl How {
    /// What its handoff reads.
    fn reads(self) -> Vec<Read> {
        match self {
            Self::Allowance => vec![Read::Allowance, Read::DenyList, Read::Request, Read::Floor],
            Self::Period => vec![Read::DenyList, Read::Request, Read::Period],
            Self::PeriodByHand => vec![Read::Request, Read::Period],
        }
    }

    /// What it reads with `one` answered first, and with it answered last.
    fn with_first_and_last(self, one: Read) -> [Vec<Read>; 2] {
        let others: Vec<_> = self.reads().into_iter().filter(|r| *r != one).collect();
        let first = [vec![one], others.clone()].concat();
        let last = [others, vec![one]].concat();
        [first, last]
    }
}

/// Alice's wallet about to pay bob, and her phone, which writes what the wallet reads.
struct Paying {
    w: Arc<World>,
    how: How,
    stages: Arc<StageStore>,
    /// The wallet's store: over `stages`, with a read that fails where a test says so.
    disk: Arc<FaultStore>,
    reads: Arc<InOrder>,
    wallet: Paykit,
    phone: Option<Paykit>,
    request: RequestRef,
    /// The Allowance's record key.
    allowance: Option<[u8; 32]>,
}

impl Paying {
    async fn new(how: How) -> Self {
        let w = Arc::new(World::new());
        let stages = Arc::new(StageStore::default());
        let over = Arc::clone(&stages) as Arc<dyn StateStore>;
        let disk = Arc::new(FaultStore::new(over, StoreFault::None));
        let reads = InOrder::over(&w);
        let transport = Arc::clone(&reads) as Arc<dyn Transport>;
        let (wallet, request, allowance) = if how == How::Allowance {
            let (wallet, request, key) = Box::pin(executor_on(&w, &disk, transport, None)).await;
            (wallet, request, Some(key))
        } else {
            let scopes = AppScopes::new().pay().build().unwrap();
            let store = disk.clone();
            let mut wallet = w
                .join_through(&w.alice, "wallet", scopes, day_window(), store, transport)
                .await;
            wallet.app_mut().invite(&w.bob_id()).await.unwrap();
            let mut shop = w.shop().await;
            let (request, _) = Box::pin(subscribed(&w, &mut shop, &mut wallet)).await;
            wallet.allow_list().await.unwrap();
            (wallet, request, None)
        };
        let scopes = AppScopes::new().pay().allowance().manage_contacts();
        let mut phone = w.join(&w.alice, "phone", scopes.build().unwrap()).await;
        Box::pin(phone.receive(None)).await.unwrap();
        Self {
            w,
            how,
            stages,
            disk,
            reads,
            wallet,
            phone: Some(phone),
            request,
            allowance,
        }
    }

    fn path(&self, read: Read) -> String {
        let key = |target: &RecordTarget| self.wallet.app().record_key(target).unwrap();
        let (payee, hash) = (&self.request.payee, &self.request.request_hash);
        records_path(&match read {
            Read::DenyList => return "/allow".into(),
            Read::Allowance => self.allowance.unwrap(),
            Read::Request => key(&natural_target(&natural_key::request_record(payee, hash))),
            Read::Period => key(&natural_target(&period_natural(&self.request, january()))),
            Read::Floor => {
                let floor = paykit_lib::Collection::BlockFloor;
                let collection = DispatchCollection::new(floor.name(), floor.policy(None));
                let natural = natural_key::block_floor(&self.w.alice_id());
                key(&RecordTarget::new(collection, &natural))
            }
        })
    }

    /// Where the wallet's store holds the request's record.
    fn held_request_key(&self) -> Vec<u8> {
        let request = natural_key::request_record(&self.request.payee, &self.request.request_hash);
        let key = self.wallet.app().record_key(&natural_target(&request));
        format!("rec/{}", b64(&key.unwrap())).into_bytes()
    }

    fn paths(&self, reads: &[Read]) -> Vec<String> {
        reads.iter().map(|read| self.path(*read)).collect()
    }

    /// Once the attempt's batch is in, do `also`, and have the handoff's reads answered in this
    /// order, `failing` with this fault.
    fn arm_at_attempted(
        &self,
        order: &[Read],
        failing: Option<(Read, Fails)>,
        also: impl FnOnce() + Send + 'static,
    ) {
        let (reads, order) = (Arc::clone(&self.reads), self.paths(order));
        let dispatch = self.w.alice.dispatch().clone();
        let failing = failing.map(|(read, fault)| fault(self.path(read)));
        self.stages.on_stage("attempted", move || {
            also();
            if let Some(fault) = failing {
                dispatch.fail_next(fault);
            }
            reads.arm(order);
        });
    }

    async fn pays(&mut self) -> paykit_sdk::Result<PayOutcome> {
        match self.how {
            How::Allowance => {
                let key = self.allowance.unwrap();
                Box::pin(self.wallet.pay_under_allowance(&self.request, &key))
                    .await
                    .outcome
            }
            How::Period => by_policy(&mut self.wallet, &self.request, january()).await,
            How::PeriodByHand => {
                let options = PayOptions::default();
                by_user(&mut self.wallet, &self.request, january(), options).await
            }
        }
    }

    /// The payment is on its way at an idempotent method that keeps no history: the next resume
    /// repeats it.
    async fn in_flight(&mut self) -> AttemptId {
        self.w.rail.next(Behaviour::Hang);
        let attempt = self.pays().await.unwrap().attempt_id();
        assert_eq!(self.w.rail.pay_calls(&attempt), 1);
        self.w.rail.forget_history(&attempt);
        repeat_without_method_history(&self.w);
        attempt
    }

    /// Resume the one payment there is, which isn't repeated: its attempt stays open.
    async fn resumed_without_a_repeat(&mut self, attempt: AttemptId, case: &str) -> PayOutcome {
        let mut resumed = Box::pin(self.wallet.resume_payments()).await.unwrap();
        assert_eq!(resumed.len(), 1, "{case}: {resumed:?}");
        assert_eq!(self.w.rail.pay_calls(&attempt), 1, "{case}: {resumed:?}");
        let payments = self.wallet.payments().await.unwrap();
        assert_eq!(payments[0].stage, Stage::Paying, "{case}");
        resumed.remove(0)
    }

    /// Each was asked once, all of them together.
    fn assert_asked_once(&self, case: &str) {
        let each: Vec<_> = (0..self.how.reads().len()).collect();
        assert_eq!(self.reads.asked(), each, "{case}");
    }

    /// Nothing was paid, and the attempt is known not started: it waits, or by hand has ended.
    async fn assert_held(&self, stage: Stage, case: &str) {
        assert!(self.w.rail.all_pay_calls().is_empty(), "{case}");
        let payments = self.wallet.payments().await.unwrap();
        assert_eq!(payments.len(), 1, "{case}");
        assert_eq!(payments[0].stage, stage, "{case}");
    }

    /// A resume ends the attempt held, which was known not started, and a new one pays once.
    async fn assert_paid_after_a_resume(&mut self, case: &str) {
        self.reads.arm(Vec::new());
        Box::pin(self.wallet.resume_payments()).await.unwrap();
        assert!(self.w.rail.all_pay_calls().is_empty(), "{case}");
        let paid = self.pays().await;
        assert!(
            matches!(paid, Ok(PayOutcome::Paid { .. })),
            "{case}: {paid:?}"
        );
        assert_eq!(self.w.rail.all_executions().len(), 1, "{case}");
    }
}

#[tokio::test]
async fn test_handoff_at_once_pays_once_whichever_is_answered_first() {
    for how in EACH {
        for read in how.reads() {
            for order in how.with_first_and_last(read) {
                let mut s = Paying::new(how).await;
                s.arm_at_attempted(&order, None, || {});
                let paid = s.pays().await;
                let case = format!("{how:?}, {order:?}: {paid:?}");
                assert!(matches!(paid, Ok(PayOutcome::Paid { .. })), "{case}");
                assert_eq!(s.w.rail.all_executions().len(), 1, "{case}");
                s.assert_asked_once(&case);
            }
        }
    }
}

#[tokio::test]
async fn test_handoff_at_once_asks_nothing_before_the_attempt_is_in() {
    // The attempt's batch doesn't reach the Dispatch: no read of the handoff follows it, and
    // nothing is paid. Before it, only the Allowance's record, reserved under, and the period's,
    // which the attempt creates, are read.
    for how in EACH {
        let mut s = Paying::new(how).await;
        let paths = s.paths(&how.reads());
        let from = s.w.router.log().len();
        s.w.alice.dispatch().fail_next(Fault::Unreachable {
            path: "/ops".into(),
            after: 0,
        });
        let outcome = s.pays().await;
        let log = s.w.router.log();
        let sent = log[from..].iter().position(|line| line.contains("/ops"));
        let (before, after) = log[from..].split_at(sent.expect("the attempt's batch"));
        let read_in = |lines: &[String]| -> Vec<Read> {
            let read = |path: &String| {
                let get = |line: &String| line.starts_with("GET") && line.contains(path.as_str());
                lines.iter().any(get)
            };
            let reads = how.reads().into_iter().zip(&paths);
            reads
                .filter(|(_, path)| read(path))
                .map(|(one, _)| one)
                .collect()
        };
        let reserved = match how {
            How::Allowance => Read::Allowance,
            How::Period | How::PeriodByHand => Read::Period,
        };
        assert_eq!(read_in(before), [reserved], "{how:?}: {before:?}");
        assert_eq!(read_in(after), [], "{how:?}: {after:?}");
        assert!(s.w.rail.all_pay_calls().is_empty(), "{how:?}: {outcome:?}");
    }
}

#[tokio::test]
async fn test_handoff_at_once_any_one_that_fails_holds_the_payment() {
    for how in EACH {
        for failing in how.reads() {
            for (order, fault) in how.with_first_and_last(failing).into_iter().zip(FAULTS) {
                let mut s = Paying::new(how).await;
                s.arm_at_attempted(&order, Some((failing, fault)), || {});
                let outcome = s.pays().await;
                let case = format!("{how:?}, {failing:?} fails, {order:?}: {outcome:?}");
                let stage = if how == How::PeriodByHand {
                    assert!(outcome.is_err(), "{case}");
                    Stage::Finished
                } else {
                    assert!(matches!(outcome, Ok(PayOutcome::Pending { .. })), "{case}");
                    Stage::Attempted
                };
                s.assert_asked_once(&case);
                s.assert_held(stage, &case).await;
                s.assert_paid_after_a_resume(&case).await;
            }
        }
    }
}

#[tokio::test]
async fn test_handoff_at_once_by_hand_the_first_of_two_failures_is_told() {
    // The deny list's copy grows old while the attempt is sent, so it is read with the
    // subscription's and the period's records. Where two of them fail, the user is told of the
    // first in that order, and of the deny list last.
    let reads = [Read::Request, Read::Period, Read::DenyList];
    let outcome_with = async |failing: &[(Read, Fails)]| {
        let mut s = Paying::new(How::PeriodByHand).await;
        let faults: Vec<_> = failing.iter().map(|(r, fault)| fault(s.path(*r))).collect();
        let (dispatch, clock) = (s.w.alice.dispatch().clone(), Arc::clone(&s.w.clock));
        s.stages.on_stage("attempted", move || {
            clock.advance_ms(11 * 60_000);
            faults
                .into_iter()
                .for_each(|fault| dispatch.fail_next(fault));
        });
        let outcome = s.pays().await;
        let case = format!("{outcome:?}");
        s.assert_held(Stage::Finished, &case).await;
        format!("{:?}", outcome.unwrap_err())
    };
    for (first, second) in [(0, 1), (0, 2), (1, 2)] {
        for (one, other) in [(FAULTS[0], FAULTS[1]), (FAULTS[1], FAULTS[0])] {
            let alone = outcome_with(&[(reads[first], one)]).await;
            let of_second = outcome_with(&[(reads[second], other)]).await;
            assert_ne!(alone, of_second);
            let both = outcome_with(&[(reads[first], one), (reads[second], other)]).await;
            assert_eq!(both, alone, "{:?} and {:?}", reads[first], reads[second]);
        }
    }
}

/// Whether this app's own store failed the call.
fn is_store_failure<T>(outcome: &paykit_sdk::Result<T>) -> bool {
    let failed = outcome.as_ref().err();
    matches!(failed, Some(PaykitError::Client(AppError::Store(_))))
}

/// A Billing Period's reads, the deny list first. Where that gets no answer, it alone holds the
/// payment, and a resume goes on to the next.
const UNANSWERED_FIRST: [Read; 3] = [Read::DenyList, Read::Request, Read::Period];

#[tokio::test]
async fn test_handoff_at_once_store_failure_goes_before_a_failed_deny_list() {
    // Whichever read of the record this app holds fails, also one before the deny list is asked
    // for.
    for passed in 0.. {
        let mut s = Paying::new(How::Period).await;
        let (disk, held) = (Arc::clone(&s.disk), s.held_request_key());
        let store_fails = move || disk.fail_get(&held, passed);
        let unanswered = Some((Read::DenyList, no_answer as Fails));
        s.arm_at_attempted(&UNANSWERED_FIRST, unanswered, store_fails);
        let outcome = s.pays().await;
        let case = format!("after {passed}: {outcome:?}");
        if s.disk.withdraw_failing_get() {
            // Every read passed.
            assert!(matches!(outcome, Ok(PayOutcome::Pending { .. })), "{case}");
            assert!(passed > 2, "{case}");
            break;
        }
        assert!(is_store_failure(&outcome), "{case}");
        // One met before the reads is told with none of them asked for.
        let asked = s.reads.asked();
        assert!(
            asked.is_empty() || asked == [0, 1, 2],
            "{case}: {asked:?} asked"
        );
        assert!(passed > 1 || asked.is_empty(), "{case}: {asked:?} asked");
        // Nor is the copy of the lists left as one to read again, which would hold stored requests.
        let behind = crate::local_state::held(&s.wallet, "lf").await;
        assert!(!asked.is_empty() || behind.is_none(), "{case}");
        s.assert_held(Stage::Attempted, &case).await;
    }
}

#[tokio::test]
async fn test_handoff_at_once_store_failure_beside_a_failed_deny_list_ends_the_resume() {
    let mut s = Paying::new(How::Period).await;
    let attempt = s.in_flight().await;
    let unanswered = no_answer(s.path(Read::DenyList));
    s.w.alice.dispatch().fail_next(unanswered);
    // It fails as the record's answer is taken.
    let (disk, held) = (Arc::clone(&s.disk), s.held_request_key());
    let store_fails = move || disk.fail_get(&held, 0);
    *s.reads.after_first.lock().unwrap() = Some(Box::new(store_fails));
    s.reads.arm(s.paths(&UNANSWERED_FIRST));
    let resumed = Box::pin(s.wallet.resume_payments()).await;
    assert!(is_store_failure(&resumed), "{resumed:?}");
    assert!(!s.disk.withdraw_failing_get());
    assert_eq!(s.w.rail.pay_calls(&attempt), 1);
}

#[tokio::test]
async fn test_handoff_at_once_a_failed_floor_has_the_deny_list_read_again() {
    // The store fails as the floor's answer is taken, which ends the check without keeping the
    // deny list that came too. If that shows that the phone blocked bob, the next message to him
    // is refused though the copy from before is young (Paykit spec 8.1).
    for blocks in [true, false] {
        let mut s = Paying::new(How::Allowance).await;
        let bob = s.w.bob_id();
        let (w, request, disk) = (Arc::clone(&s.w), s.request, Arc::clone(&s.disk));
        let mut phone = s.phone.take().unwrap();
        let store_fails = move || disk.fail_get(b"p/paykit/fk", 0);
        *s.reads.after_first.lock().unwrap() = Some(Box::new(store_fails));
        s.arm_at_attempted(&s.how.reads(), None, move || {
            if blocks {
                let block = Writes::Blocks;
                aside(move || async move { block.run(&mut phone, &w, &request, None).await });
            }
        });
        let outcome = s.pays().await;
        let case = format!("blocks {blocks}: {outcome:?}");
        assert!(is_store_failure(&outcome), "{case}");
        s.assert_asked_once(&case);
        s.reads.arm(Vec::new());
        let selection = ResendSelection::default().with_accepted_from_ms(0);
        let asked = s.wallet.request_resend(bob, selection).await;
        assert_eq!(asked.is_err(), blocks, "{case}: {asked:?}");
    }
}

#[tokio::test]
async fn test_handoff_at_once_by_hand_a_copy_that_gets_too_old_meanwhile_is_read_alone() {
    // The deny list's copy is young enough when the records are asked for, and too old once they
    // are there (Paykit spec 8.1). It is read then, and the records aren't read again.
    let mut s = Paying::new(How::PeriodByHand).await;
    let clock = Arc::clone(&s.w.clock);
    clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS - 1);
    let grows_old = move || clock.advance_ms(1);
    *s.reads.after_first.lock().unwrap() = Some(Box::new(grows_old));
    s.arm_at_attempted(&s.how.reads(), None, || {});
    let from = s.w.router.log().len();
    let outcome = s.pays().await;
    assert!(
        matches!(outcome, Ok(PayOutcome::Paid { .. })),
        "{outcome:?}"
    );
    s.assert_asked_once("the records");
    let log = s.w.router.log();
    let lists = log[from..].iter().filter(|line| line.contains("/allow"));
    assert_eq!(lists.count(), 1, "{:?}", &log[from..]);
    assert_eq!(s.w.rail.all_executions().len(), 1);
}

/// What another app of alice's writes once the attempt is in.
#[derive(Clone, Copy, Debug)]
enum Writes {
    EndsTheAllowance,
    Blocks,
    /// Marks the request for payment by hand only.
    Marks,
    /// Blocks and unblocks carol, which raises the floor past bob's request.
    RaisesTheFloor,
    /// Cancels the subscription.
    Cancels,
    /// Deletes the request's record.
    Deletes,
}

impl Writes {
    /// Whose answer shows it.
    fn shown_by(self) -> Read {
        match self {
            Self::EndsTheAllowance => Read::Allowance,
            Self::Blocks => Read::DenyList,
            Self::Marks | Self::Cancels | Self::Deletes => Read::Request,
            Self::RaisesTheFloor => Read::Floor,
        }
    }

    async fn run(self, phone: &mut Paykit, w: &World, request: &RequestRef, key: Option<[u8; 32]>) {
        Box::pin(phone.receive(None)).await.unwrap();
        match self {
            Self::EndsTheAllowance => {
                Box::pin(phone.end_allowance(&key.unwrap())).await.unwrap();
            }
            Self::Blocks => phone.block(&w.bob_id()).await.unwrap(),
            Self::RaisesTheFloor => {
                phone.block(&w.carol_id()).await.unwrap();
                phone.unblock(&w.carol_id()).await.unwrap();
            }
            Self::Cancels => {
                Box::pin(phone.cancel_request(request, None)).await.unwrap();
            }
            Self::Deletes => {
                let natural = natural_key::request_record(&request.payee, &request.request_hash);
                let target = natural_target(&natural);
                inject_proved_delete(&w.alice, phone, &target, &natural, "pruner").await;
            }
            Self::Marks => {
                let natural = natural_key::request_record(&request.payee, &request.request_hash);
                let app = phone.app();
                let key = app.record_key(&natural_target(&natural)).unwrap();
                let held = app.shared_record(&key).await.unwrap().unwrap();
                let value = held.content.value().unwrap();
                let (own, side) = (app.identity(), ActivitySide::Payer);
                let mut record =
                    ActivityRecord::bind(value, &own, side, app.naming_key(), &key, None).unwrap();
                record.manual_only = true;
                write_payer_record(phone, &natural, &record).await;
            }
        }
    }
}

#[tokio::test]
async fn test_handoff_at_once_what_is_there_when_they_are_read_stops_it() {
    for (how, writes) in [
        (How::Allowance, Writes::EndsTheAllowance),
        (How::Allowance, Writes::Blocks),
        (How::Allowance, Writes::Marks),
        (How::Allowance, Writes::RaisesTheFloor),
        (How::Period, Writes::Blocks),
        (How::Period, Writes::Marks),
        (How::Period, Writes::Cancels),
        (How::PeriodByHand, Writes::Cancels),
    ] {
        for order in how.with_first_and_last(writes.shown_by()) {
            let mut s = Paying::new(how).await;
            let (w, request, key) = (Arc::clone(&s.w), s.request, s.allowance);
            let mut phone = s.phone.take().unwrap();
            s.arm_at_attempted(&order, None, move || {
                aside(move || async move { writes.run(&mut phone, &w, &request, key).await });
            });
            let outcome = s.pays().await;
            let case = format!("{how:?}, {writes:?}, {order:?}: {outcome:?}");
            assert!(matches!(outcome, Ok(PayOutcome::Pending { .. })), "{case}");
            s.assert_asked_once(&case);
            s.assert_held(Stage::Attempted, &case).await;
        }
    }
}

#[tokio::test]
async fn test_handoff_at_once_reads_the_floor_again_after_an_unblock_the_deny_list_shows() {
    // Bob is blocked. The floor is answered, then the phone raises it past his request and unblocks
    // him, then the deny list is answered without him. Neither answer shows the block, so the floor
    // is read again, and the raise holds a first handoff and a repeat.
    let order = [Read::Floor, Read::DenyList, Read::Allowance, Read::Request];
    for repeat in [false, true] {
        let mut s = Paying::new(How::Allowance).await;
        let in_flight = match repeat {
            true => Some(s.in_flight().await),
            false => None,
        };
        let (reads, bob) = (Arc::clone(&s.reads), s.w.bob_id());
        let mut phone = s.phone.take().unwrap();
        let blocks = move || {
            let mut phone = aside(move || async move {
                Box::pin(phone.receive(None)).await.unwrap();
                phone.block(&bob).await.unwrap();
                phone
            });
            *reads.after_first.lock().unwrap() = Some(Box::new(move || {
                aside(move || async move { phone.unblock(&bob).await.unwrap() });
            }));
        };
        let case = format!("repeat {repeat}");
        if let Some(attempt) = in_flight {
            blocks();
            s.reads.arm(s.paths(&order));
            s.resumed_without_a_repeat(attempt, &case).await;
        } else {
            s.arm_at_attempted(&order, None, blocks);
            let outcome = s.pays().await;
            assert!(matches!(outcome, Ok(PayOutcome::Pending { .. })), "{case}");
            s.assert_held(Stage::Attempted, &case).await;
        }
        assert!(s.reads.after_first.lock().unwrap().is_none(), "{case}");
        // The floor twice, each other once.
        assert_eq!(s.reads.asked(), [0, 0, 1, 2, 3], "{case}");
    }
}

#[tokio::test]
async fn test_handoff_at_once_tells_of_a_failed_deny_list_beside_a_record_that_stops_it() {
    // By hand the records are judged first. One that is deleted holds the payment, and the failure
    // isn't told. A cancellation is judged once every answer is in, so the failure is told instead,
    // and ends the attempt.
    for (writes, held) in [(Writes::Deletes, true), (Writes::Cancels, false)] {
        let mut s = Paying::new(How::PeriodByHand).await;
        let (w, request) = (Arc::clone(&s.w), s.request);
        let mut phone = s.phone.take().unwrap();
        let failed = no_answer(s.path(Read::DenyList));
        s.stages.on_stage("attempted", move || {
            w.clock.advance_ms(11 * 60_000);
            let world = Arc::clone(&w);
            aside(move || async move { writes.run(&mut phone, &world, &request, None).await });
            w.alice.dispatch().fail_next(failed);
        });
        let outcome = s.pays().await;
        let case = format!("by hand, {writes:?}: {outcome:?}");
        if held {
            assert!(matches!(outcome, Ok(PayOutcome::Pending { .. })), "{case}");
            s.assert_held(Stage::Attempted, &case).await;
        } else {
            assert!(matches!(outcome, Err(PaykitError::Refused(_))), "{case}");
            s.assert_held(Stage::Finished, &case).await;
        }
    }

    // Automatically the deny list is judged first: a repeat waits for its answer, and is told as
    // one that may be paid only by a record judged after it.
    for writes in [Writes::Deletes, Writes::Cancels] {
        let mut s = Paying::new(How::Period).await;
        let attempt = s.in_flight().await;
        let mut phone = s.phone.take().unwrap();
        writes.run(&mut phone, &s.w, &s.request, None).await;
        let failed = no_answer(s.path(Read::DenyList));
        s.w.alice.dispatch().fail_next(failed);
        let both = s.resumed_without_a_repeat(attempt, "both").await;
        let case = format!("{writes:?}: {both:?}");
        assert!(matches!(both, PayOutcome::Pending { .. }), "{case}");
        let alone = s.resumed_without_a_repeat(attempt, "alone").await;
        let case = format!("{writes:?} alone: {alone:?}");
        assert!(matches!(alone, PayOutcome::Uncertain { .. }), "{case}");
    }
}

fn is_alarm(outcome: &paykit_sdk::Result<PayOutcome>) -> bool {
    matches!(outcome, Err(PaykitError::Client(AppError::Alarm(_))))
}

#[tokio::test]
async fn test_handoff_at_once_alarm_in_one_stops_the_app_beside_one_that_failed() {
    for how in EACH {
        for alarming in how.reads() {
            for failing in how.reads().into_iter().filter(|read| *read != alarming) {
                for order in how.with_first_and_last(alarming) {
                    let mut s = Paying::new(how).await;
                    let (dispatch, path) = (s.w.alice.dispatch().clone(), s.path(alarming));
                    let reads = Arc::clone(&s.reads);
                    s.arm_at_attempted(&order, Some((failing, no_answer)), move || {
                        // The client holds a record's head against the chain, and the lists'
                        // time against the times before.
                        if alarming == Read::DenyList {
                            *reads.long_past.lock().unwrap() = Some(path);
                        } else {
                            let at = Some(dispatch.tip_seq());
                            dispatch.fail_next(Fault::Head {
                                path,
                                at,
                                forked: true,
                            });
                        }
                    });
                    let outcome = s.pays().await;
                    let case =
                        format!("{how:?}, {alarming:?} beside {failing:?}, {order:?}: {outcome:?}");
                    assert!(is_alarm(&outcome), "{case}");
                    assert!(s.wallet.app().alarm().is_some(), "{case}");
                    s.assert_held(Stage::Attempted, &case).await;
                }
            }
        }
    }
}

#[tokio::test]
async fn test_handoff_at_once_dropped_leaves_the_attempt_not_started() {
    // The call is dropped with some of the answers there. The attempt is as one that was never
    // handed over: a resume ends it, and the next one pays once.
    for how in EACH {
        for answered in 0..how.reads().len() {
            let mut s = Paying::new(how).await;
            s.arm_at_attempted(&how.reads(), None, || {});
            *s.reads.until.lock().unwrap() = answered;
            let reads = Arc::clone(&s.reads);
            let case = format!("{how:?}, {answered} answered");
            {
                let mut paying = pin!(s.pays());
                for looks in 0.. {
                    assert!(looks < LOOKS, "{case}: not asked together");
                    let ended = std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(paying.as_mut().poll(cx).is_ready())
                    });
                    assert!(!ended.await, "{case}");
                    if reads.stalled() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
            *s.reads.until.lock().unwrap() = usize::MAX;
            s.assert_held(Stage::Attempted, &case).await;
            s.assert_paid_after_a_resume(&case).await;
        }
    }
}

#[tokio::test]
async fn test_handoff_at_once_alarm_before_the_attempt_stops_the_app_beside_one_that_failed() {
    // The Allowance and its ledger are read at the same time before the attempt: an alarm in
    // either answer stops the app though the other failed, and nothing is attempted.
    for alarm_first in [true, false] {
        for alarm_in_ledger in [true, false] {
            let mut s = Paying::new(How::Allowance).await;
            Box::pin(s.wallet.receive(None)).await.unwrap();
            let ledgers = s.wallet.app().records_of("paykit.allowance_ledgers").await;
            let ledger = records_path(&ledgers.unwrap()[0].key);
            let allowance = s.path(Read::Allowance);
            let (forked, failing) = match alarm_in_ledger {
                true => (ledger, allowance),
                false => (allowance, ledger),
            };
            s.reads.arm(match alarm_first {
                true => vec![forked.clone(), failing.clone()],
                false => vec![failing.clone(), forked.clone()],
            });
            let dispatch = s.w.alice.dispatch().clone();
            dispatch.fail_next(Fault::Head {
                path: forked,
                at: Some(dispatch.tip_seq()),
                forked: true,
            });
            dispatch.fail_next(Fault::Unreachable {
                path: failing,
                after: 0,
            });
            let outcome = s.pays().await;
            let case = format!("first {alarm_first}, in ledger {alarm_in_ledger}: {outcome:?}");
            assert!(is_alarm(&outcome), "{case}");
            assert!(s.wallet.app().alarm().is_some(), "{case}");
            assert_eq!(s.reads.asked(), [0, 1], "{case}");
            assert!(s.wallet.payments().await.unwrap().is_empty(), "{case}");
            assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
        }
    }
}

#[tokio::test]
async fn test_handoff_at_once_refused_ledger_goes_before_an_unanswered_allowance() {
    // Before the attempt, only the ledger's answer tells that the Dispatch no longer takes the
    // app: the host isn't told to try again later.
    for refused_first in [true, false] {
        let mut s = Paying::new(How::Allowance).await;
        Box::pin(s.wallet.receive(None)).await.unwrap();
        let ledgers = s.wallet.app().records_of("paykit.allowance_ledgers").await;
        let ledger = records_path(&ledgers.unwrap()[0].key);
        let allowance = s.path(Read::Allowance);
        s.reads.arm(match refused_first {
            true => vec![ledger.clone(), allowance.clone()],
            false => vec![allowance.clone(), ledger.clone()],
        });
        let dispatch = s.w.alice.dispatch().clone();
        dispatch.fail_next(Fault::Error {
            path: ledger,
            code: ErrorCode::NotCurrent,
            current: serde_json::Value::Null,
        });
        dispatch.fail_next(no_answer(allowance));
        let outcome = s.pays().await;
        let case = format!("refused first {refused_first}: {outcome:?}");
        let code = outcome.as_ref().err().and_then(PaykitError::code);
        assert_eq!(code, Some(ErrorCode::NotCurrent), "{case}");
        assert_eq!(s.reads.asked(), [0, 1], "{case}");
        assert!(s.wallet.payments().await.unwrap().is_empty(), "{case}");
        assert!(s.w.rail.all_pay_calls().is_empty(), "{case}");
    }
}
