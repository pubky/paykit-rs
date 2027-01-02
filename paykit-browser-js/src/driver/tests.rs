//! The driver with a stand-in wallet: the order of its calls, its closing, and when a late
//! answer is let go. Its modules have the SDK's own wallet.

use super::*;
use crate::runtime::PAY_LIMIT_MS;
use crate::test_world;
use crate::testing::{self, no_dispatch, paid, TestHost, TestMethod, TestRuntime};
use paykit_sdk::app_records::PublicAppFailure;
use paykit_sdk::{PaykitError, RailError, Refusal};
use std::collections::HashMap;
use tokio::task::JoinHandle;

mod payee;
mod payee_turns;
mod payments;
mod peers;
mod removed_app;
mod requests;

const APP: AppId = [1; 16];
const ATTEMPT: [u8; 16] = [7; 16];
const OPEN: Entry = Entry {
    paid_by_method: false,
    open: true,
};
const PAID: Entry = Entry {
    paid_by_method: true,
    open: false,
};
const FAILED: Entry = Entry {
    paid_by_method: false,
    open: false,
};

/// What the test and the wallet share.
#[derive(Default)]
struct Books {
    journal: HashMap<AttemptId, Entry>,
    /// What a resume makes of the journal, `None` for a resume that fails.
    resumed: Option<HashMap<AttemptId, Entry>>,
    resumes: usize,
    log: Vec<&'static str>,
    records_no_more: bool,
    /// Whether the signer removed the app, and whether the wallet knows.
    removed: bool,
    removal_known: bool,
    /// How many writes its calls saved, each of which takes a `send_kept`, and whether the
    /// Dispatch answers none.
    kept: usize,
    unanswered: bool,
    /// The payee's apps a payment names as failed.
    public_failures: Vec<PublicAppFailure>,
    /// How often it was told to start the peer tasks.
    peer_work: usize,
}

struct TestWallet(Arc<Mutex<Books>>);

impl Drop for TestWallet {
    fn drop(&mut self) {
        self.0.lock().unwrap().log.push("dropped");
    }
}

impl Wallet for TestWallet {
    fn app_id(&self) -> [u8; 16] {
        APP
    }

    fn identity(&self) -> [u8; 32] {
        [2; 32]
    }

    fn records_no_more(&self) -> bool {
        self.0.lock().unwrap().records_no_more
    }

    fn refuse_removed(&self) -> Result<(), WalletError> {
        if self.0.lock().unwrap().removal_known {
            return Err(PaykitError::from(Refusal::AppRemoved).into());
        }
        Ok(())
    }

    fn confirm_removed(&mut self) -> BoxFuture<'_, ()> {
        let mut books = self.0.lock().unwrap();
        books.log.push("confirm");
        books.removal_known = books.removed;
        Box::pin(async {})
    }

    fn resume_payments(&mut self) -> BoxFuture<'_, Result<(), WalletError>> {
        let mut books = self.0.lock().unwrap();
        books.resumes += 1;
        books.log.push("settle");
        let resumed = books.resumed.clone();
        let result = match resumed {
            Some(journal) => {
                books.journal = journal;
                Ok(())
            }
            None => Err(WalletError::NotJoined),
        };
        Box::pin(async { result })
    }

    fn journaled(&self, attempt: AttemptId) -> BoxFuture<'_, Result<Option<Entry>, WalletError>> {
        let entry = self.0.lock().unwrap().journal.get(&attempt).copied();
        Box::pin(async move { Ok(entry) })
    }

    fn payment_outcome(
        &self,
        attempt: AttemptId,
    ) -> BoxFuture<'_, Result<Option<PayOutcome>, WalletError>> {
        let mut books = self.0.lock().unwrap();
        books.log.push("outcome");
        let outcome = books.journal.get(&attempt).map(|entry| match *entry {
            PAID => PayOutcome::paid(attempt, None),
            FAILED => PayOutcome::failed(attempt, "not sent".into()),
            _ => PayOutcome::pending(attempt),
        });
        Box::pin(async move { Ok(outcome) })
    }

    /// It asks no payee. `payee_turns` has the SDK's wallet.
    fn payee_turn<T, F>(
        &mut self,
        _: PayeeLookUp,
        call: F,
    ) -> BoxFuture<'_, PayeeTurn<Result<T, WalletError>>>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Self) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        Box::pin(async move { PayeeTurn::Done(call(self).await) })
    }

    /// It has nobody to ask, and only counts. `peer_work` tests the tasks with the SDK's wallet.
    fn start_peer_work<'a>(&'a mut self, _: &'a Peers<Self>) -> BoxFuture<'a, ()> {
        Box::pin(async {
            // Whoever was answered already goes on here.
            tokio::task::yield_now().await;
            self.0.lock().unwrap().peer_work += 1;
        })
    }

    fn kept_to_send(&self) -> bool {
        self.0.lock().unwrap().kept > 0
    }

    fn send_kept(&mut self) -> BoxFuture<'_, ()> {
        let books = Arc::clone(&self.0);
        books.lock().unwrap().log.push("send kept");
        Box::pin(async move {
            if books.lock().unwrap().unanswered {
                std::future::pending::<()>().await;
            }
            let mut books = books.lock().unwrap();
            books.kept -= 1;
            books.log.push("sent");
        })
    }
}

type Paying = JoinHandle<Result<PaymentResult, WalletError>>;

/// What became of `ATTEMPT`, as the call that pays it told.
async fn told(paying: Paying) -> PayOutcome {
    paying.await.unwrap().unwrap().outcome.unwrap()
}

/// The outcomes of `ATTEMPT`.
fn made() -> PayOutcome {
    PayOutcome::paid(AttemptId::from_bytes(ATTEMPT), None)
}

fn made_unreported() -> PayOutcome {
    PayOutcome::paid_unreported(AttemptId::from_bytes(ATTEMPT))
}

fn pending() -> PayOutcome {
    PayOutcome::pending(AttemptId::from_bytes(ATTEMPT))
}

fn failed() -> PayOutcome {
    PayOutcome::failed(AttemptId::from_bytes(ATTEMPT), "not sent".into())
}

/// What a call that pays answers once it learned `outcome`.
fn answer_of(outcome: PayOutcome) -> PaymentResult {
    PaymentResult {
        outcome: Ok(outcome),
        public_failures: Vec::new(),
    }
}

/// A payment that hands nothing off.
fn no_handoff<W>(_: &mut W) -> BoxFuture<'_, Result<PaymentResult, WalletError>> {
    Box::pin(async { Ok(PaymentResult::refused(WalletError::NotJoined)) })
}

struct World {
    host: TestHost,
    rail: Arc<HostRail>,
    books: Arc<Mutex<Books>>,
    driver: Arc<Driver<TestWallet>>,
}

impl World {
    fn new() -> Self {
        let host = TestHost::default();
        let books = Arc::new(Mutex::new(Books::default()));
        let rail = host.rail();
        let wallet = TestWallet(Arc::clone(&books));
        let driver = Driver::start(wallet, Arc::clone(&rail), no_dispatch());
        Self {
            host,
            rail,
            books,
            driver: Arc::new(driver),
        }
    }

    /// Open the wallet again in the same worker, after it closed.
    fn reopen(&mut self) {
        self.rail = self.host.rail();
        let wallet = TestWallet(Arc::clone(&self.books));
        self.driver = Arc::new(Driver::start(wallet, Arc::clone(&self.rail), no_dispatch()));
    }

    /// A call that notes its turn.
    fn note(&self, name: &'static str) -> JoinHandle<Result<(), WalletError>> {
        let call = self.driver.call(move |wallet| {
            wallet.0.lock().unwrap().log.push(name);
            Box::pin(async { Ok(()) })
        });
        tokio::spawn(call)
    }

    /// A call that holds the wallet until the sender is used.
    fn hold(&self) -> (oneshot::Sender<()>, JoinHandle<Result<(), WalletError>>) {
        let (release, held) = oneshot::channel();
        let call = self.driver.call(|_| {
            Box::pin(async {
                let _ = held.await;
                Ok(())
            })
        });
        (release, tokio::spawn(call))
    }

    /// A turn of a peer task, which notes that it ran.
    fn turn(&self, name: &'static str) -> JoinHandle<Result<(), WalletError>> {
        let turn = self.driver.shared.turn(move |wallet| {
            wallet.0.lock().unwrap().log.push(name);
            Box::pin(async { Ok(()) })
        });
        tokio::spawn(turn)
    }

    /// A read of the feed that ends only as a call waits.
    fn read(&self) -> JoinHandle<Result<(), WalletError>> {
        let read = self.driver.shared.read_feed(|wallet, waiting| {
            Box::pin(async move {
                while !waiting.any() {
                    tokio::task::yield_now().await;
                }
                wallet.0.lock().unwrap().log.push("read");
                Ok(())
            })
        });
        tokio::spawn(read)
    }

    /// A payment of `ATTEMPT`, which the journal has as open.
    async fn pay(&self) -> Paying {
        let method = Arc::clone(&self.host.method);
        let call = self.pay_with(true, move || method.start(AttemptId::from_bytes(ATTEMPT)));
        let call = tokio::spawn(call);
        self.host.runtime.settled().await;
        call
    }

    /// As [`Self::pay`], with the method's `pay`, and whether it is the attempt's first.
    fn pay_with(
        &self,
        first: bool,
        pay: impl FnOnce() -> BoxFuture<'static, Answer> + Clone + Send + 'static,
    ) -> impl Future<Output = Result<PaymentResult, WalletError>> + Send {
        let attempt = AttemptId::from_bytes(ATTEMPT);
        self.books.lock().unwrap().journal.insert(attempt, OPEN);
        let rail = Arc::clone(&self.rail);
        self.driver.pay(move |wallet| {
            Box::pin(async move {
                let outcome = match rail.hand_off(attempt, first, pay).await {
                    Ok(RailOutcome::Paid(_)) => made(),
                    Err(RailError::Unavailable(_)) => pending(),
                    _ => failed(),
                };
                Ok(PaymentResult {
                    outcome: Ok(outcome),
                    public_failures: wallet.0.lock().unwrap().public_failures.clone(),
                })
            })
        })
    }

    /// A payment whose `pay` the wallet stopped waiting for.
    async fn left_paying(&self) {
        let call = self.pay().await;
        self.host.runtime.pass(PAY_LIMIT_MS).await;
        told(call).await;
    }

    /// What the next resumes make of the journal.
    fn resumes_to(&self, entry: Option<Entry>) {
        let attempt = AttemptId::from_bytes(ATTEMPT);
        let journal = entry.into_iter().map(|entry| (attempt, entry)).collect();
        self.books.lock().unwrap().resumed = Some(journal);
    }

    fn resumes(&self) -> usize {
        self.books.lock().unwrap().resumes
    }

    fn log(&self) -> Vec<&'static str> {
        self.books.lock().unwrap().log.clone()
    }

    fn kept(&self) -> usize {
        self.host.flights.late_of(&APP).len()
    }
}

#[track_caller]
fn refused<T: std::fmt::Debug>(result: Result<T, WalletError>) -> &'static str {
    result.unwrap_err().case()
}

#[tokio::test]
async fn test_driver_runs_calls_one_at_a_time_in_their_order() {
    let w = World::new();
    let (release, held) = w.hold();
    let calls = [w.note("first"), w.note("second"), w.note("third")];
    w.host.runtime.settled().await;
    assert!(w.log().is_empty());
    release.send(()).unwrap();
    for call in calls {
        call.await.unwrap().unwrap();
    }
    held.await.unwrap().unwrap();
    assert_eq!(w.log(), ["first", "second", "third"]);
}

#[tokio::test]
async fn test_driver_call_runs_on_when_its_caller_stops_waiting() {
    let w = World::new();
    drop(w.driver.call(|wallet| {
        wallet.0.lock().unwrap().log.push("ran");
        Box::pin(async { Ok(()) })
    }));
    w.host.runtime.settled().await;
    assert_eq!(w.log(), ["ran"]);
}

#[tokio::test]
async fn test_driver_call_is_answered_once_the_peer_work_it_left_has_started() {
    let w = World::new();
    w.host.runtime.settled().await;
    for started in 2..4 {
        let call = w.driver.call(|_| Box::pin(async { Ok(()) }));
        call.await.unwrap();
        assert_eq!(w.books.lock().unwrap().peer_work, started);
    }
}

#[tokio::test]
async fn test_driver_feed_read_ends_for_a_call_but_not_for_another_read() {
    let w = World::new();
    let reads = [w.read(), w.read()];
    w.host.runtime.settled().await;
    assert!(w.log().is_empty());
    let call = w.note("call");
    w.host.runtime.settled().await;
    call.await.unwrap().unwrap();
    // The second read goes before the call, which was made after it.
    assert_eq!(w.log(), ["read", "read", "call"]);
    for read in reads {
        read.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn test_driver_peer_turns_that_wait_go_before_a_feed_read_and_later_ones_after_the_calls() {
    let w = World::new();
    let (release, _held) = w.hold();
    let read = w.read();
    let shared = Arc::clone(&w.driver.shared);
    // While this one runs, another comes.
    let first = w.driver.shared.turn(move |wallet| {
        wallet.0.lock().unwrap().log.push("first");
        let later = shared.turn(|wallet| {
            wallet.0.lock().unwrap().log.push("later");
            Box::pin(async { Ok(()) })
        });
        tokio::spawn(later);
        Box::pin(async { Ok(()) })
    });
    let turns = [tokio::spawn(first), w.turn("second")];
    let call = w.note("call");
    w.host.runtime.settled().await;
    assert!(w.log().is_empty());
    release.send(()).unwrap();
    w.host.runtime.settled().await;
    assert_eq!(w.log(), ["first", "second", "read", "call", "later"]);
    for done in turns.into_iter().chain([read, call]) {
        done.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn test_driver_peer_turn_goes_behind_the_calls_and_ends_a_feed_read() {
    let w = World::new();
    let (release, _held) = w.hold();
    let _turn = w.turn("turn");
    let _calls = [w.note("one"), w.note("two")];
    release.send(()).unwrap();
    w.host.runtime.settled().await;
    assert_eq!(w.log(), ["one", "two", "turn"]);
    let read = w.read();
    w.host.runtime.settled().await;
    assert!(!read.is_finished());
    w.turn("turn").await.unwrap().unwrap();
    read.await.unwrap().unwrap();
    assert_eq!(w.log()[3..], ["read", "turn"]);
}

#[tokio::test]
async fn test_driver_peer_turn_made_while_pay_runs_runs_at_once() {
    let w = World::new();
    w.resumes_to(Some(PAID));
    let paying = w.pay().await;
    // No time passes here.
    w.turn("turn").await.unwrap().unwrap();
    assert!(!paying.is_finished());
    w.host.answer(Ok(paid())).await;
    assert_eq!(told(paying).await, made());
    assert_eq!(w.log(), ["turn", "settle", "outcome"]);
}

#[tokio::test]
async fn test_driver_pay_gives_way_to_a_peer_turn_queued_before_it() {
    let w = World::new();
    w.resumes_to(Some(PAID));
    let (release, _held) = w.hold();
    let turn = w.turn("turn");
    let paying = w.pay().await;
    assert_eq!(w.host.method.paid_for(), []);
    release.send(()).unwrap();
    // No time passes here.
    w.host.runtime.settled().await;
    assert_eq!(w.host.method.paid_for().len(), 1);
    assert!(turn.is_finished() && !paying.is_finished());
    w.host.answer(Ok(paid())).await;
    assert_eq!(told(paying).await, made());
    assert_eq!(w.log(), ["turn", "settle", "outcome"]);
}

#[tokio::test]
async fn test_driver_sends_what_was_saved_until_nothing_is_left() {
    let w = World::new();
    let saves = w.driver.call(|wallet| {
        wallet.0.lock().unwrap().kept = 2;
        Box::pin(async { Ok(()) })
    });
    saves.await.unwrap();
    w.host.runtime.settled().await;
    assert_eq!(w.log(), ["send kept", "sent", "send kept", "sent"]);
}

#[tokio::test]
async fn test_driver_drops_the_sending_of_what_was_saved_for_whatever_comes() {
    let w = World::new();
    w.books.lock().unwrap().kept = 1;
    w.books.lock().unwrap().unanswered = true;
    for (name, queued) in [("call", w.note("call")), ("turn", w.turn("turn"))] {
        // No time passes here.
        queued.await.unwrap().unwrap();
        w.host.runtime.settled().await;
        // It begins again after that.
        let log = w.log();
        assert_eq!(log[log.len() - 1], "send kept", "{name}: {log:?}");
    }
    assert!(!w.log().contains(&"sent"));
    w.books.lock().unwrap().unanswered = false;
    w.note("after").await.unwrap().unwrap();
    w.host.runtime.settled().await;
    assert_eq!(w.log()[w.log().len() - 3..], ["after", "send kept", "sent"]);

    w.books.lock().unwrap().kept = 1;
    w.books.lock().unwrap().unanswered = true;
    w.note("again").await.unwrap().unwrap();
    w.driver.close().await.unwrap();
    assert_eq!(w.log().last(), Some(&"dropped"));
}

#[tokio::test]
async fn test_driver_retry_of_a_settle_drops_the_sending_of_what_was_saved() {
    let w = World::new();
    w.left_paying().await;
    // The resume fails.
    w.host.answer(Ok(paid())).await;
    assert_eq!((w.resumes(), w.kept()), (1, 1));
    w.resumes_to(Some(PAID));
    w.books.lock().unwrap().kept = 1;
    w.books.lock().unwrap().unanswered = true;
    w.note("call").await.unwrap().unwrap();
    w.host.runtime.pass(SETTLE_RETRY_MS).await;
    assert_eq!((w.resumes(), w.kept()), (2, 0));
    assert_eq!(
        w.log(),
        ["settle", "call", "send kept", "settle", "send kept"]
    );
}

#[tokio::test]
async fn test_driver_refuses_calls_from_inside_a_callback() {
    let w = World::new();
    let answers = Arc::new(Mutex::new(Vec::new()));
    let (driver, told) = (Arc::downgrade(&w.driver), Arc::clone(&answers));
    *w.host.method.inside.lock().unwrap() = Some(Box::new(move || {
        let driver = driver.upgrade().unwrap();
        let call = driver.call(|_| Box::pin(async { Ok(()) }));
        let pay = driver.pay(no_handoff);
        let preview = driver.with_payee(|_| Box::pin(async { Ok(()) }));
        let read = driver.shared.read_feed(|_, _| Box::pin(async { Ok(()) }));
        let close = driver.close();
        let told = Arc::clone(&told);
        tokio::spawn(async move {
            let pay = pay.await.map(drop);
            let refusals = [call.await, pay, preview.await, read.await, close.await].map(refused);
            told.lock().unwrap().extend(refusals);
        });
    }));
    // The wallet waits for the callback, which would wait for the wallet.
    let call = w.pay().await;
    assert_eq!(*answers.lock().unwrap(), ["Reentrant"; 5]);
    // Once it has returned, calls take their turn again, and the wallet is still open.
    w.host.answer(Ok(paid())).await;
    assert!(call.await.unwrap().is_ok());
    w.note("after").await.unwrap().unwrap();
}

#[tokio::test]
async fn test_driver_close_answers_every_waiting_call() {
    let w = World::new();
    let (release, held) = w.hold();
    let waiting = [w.note("one"), w.note("two"), w.read(), w.turn("turn")];
    w.host.runtime.settled().await;
    let closed = tokio::spawn(w.driver.close());
    w.host.runtime.settled().await;
    // At once, also while the call under way goes on.
    for call in waiting {
        assert_eq!(refused(call.await.unwrap()), "Closed");
    }
    assert_eq!(refused(w.note("late").await.unwrap()), "Closed");
    assert!(!closed.is_finished());
    release.send(()).unwrap();
    held.await.unwrap().unwrap();
    closed.await.unwrap().unwrap();
    // The wallet is gone by then, and with it the hold on its store.
    assert_eq!(w.log(), ["dropped"]);
    w.driver.close().await.unwrap();
}

#[tokio::test]
async fn test_driver_close_ends_a_feed_read_and_the_wait_for_pay() {
    let w = World::new();
    let read = w.read();
    w.host.runtime.settled().await;
    w.driver.close().await.unwrap();
    read.await.unwrap().unwrap();

    let w = World::new();
    let call = w.pay().await;
    // No time passes here.
    w.driver.close().await.unwrap();
    told(call).await;
}

#[tokio::test]
async fn test_driver_call_made_while_pay_runs_runs_at_once() {
    let public_failures = test_world::pay_unreadable_payee().await.public_failures;
    assert_eq!(public_failures.len(), 1);
    // What the journal can't show yet is told as paid all the same.
    for (entry, outcome) in [
        (PAID, made()),
        (OPEN, made_unreported()),
        (FAILED, made_unreported()),
    ] {
        let w = World::new();
        w.resumes_to(Some(entry));
        w.books.lock().unwrap().public_failures = public_failures.clone();
        let paying = w.pay().await;
        // A read of the feed that waits counts too.
        let read = w.driver.shared.read_feed(|_, _| Box::pin(async { Ok(()) }));
        read.await.unwrap();
        w.note("call").await.unwrap().unwrap();
        assert!(!paying.is_finished());
        // No time passes here. The outcome is read behind the settle.
        w.host.answer(Ok(paid())).await;
        let told = paying.await.unwrap().unwrap();
        assert_eq!(told.outcome.unwrap(), outcome);
        assert_eq!(told.public_failures, public_failures);
        assert_eq!(w.log(), ["call", "settle", "outcome"]);
        assert_eq!(w.host.method.paid_for().len(), 1);
    }
}

#[tokio::test]
async fn test_driver_pay_reads_its_outcome_before_the_calls_made_after_the_answer() {
    let w = World::new();
    w.resumes_to(Some(PAID));
    let paying = w.pay().await;
    let (release, _held) = w.hold();
    w.host.runtime.settled().await;
    w.host.answer(Ok(paid())).await;
    let after = w.note("after");
    release.send(()).unwrap();
    after.await.unwrap().unwrap();
    assert_eq!(w.log(), ["settle", "outcome", "after"]);
    assert_eq!(told(paying).await, made());
}

#[tokio::test]
async fn test_driver_pay_tells_a_late_answer_that_is_no_payment_as_none() {
    let lost = Err(RailError::Unavailable("timed out".into()));
    for (answer, entry, outcome) in [
        (Ok(RailOutcome::Failed), FAILED, failed()),
        (Ok(RailOutcome::Failed), OPEN, pending()),
        (lost, OPEN, pending()),
    ] {
        let w = World::new();
        w.resumes_to(Some(entry));
        let paying = w.pay().await;
        w.note("call").await.unwrap().unwrap();
        w.host.answer(answer).await;
        assert_eq!(told(paying).await, outcome);
        assert_eq!(w.log(), ["call", "settle", "outcome"]);
    }
}

#[tokio::test]
async fn test_driver_pay_tells_a_payment_made_as_paid_in_a_wallet_that_closes_before_its_record() {
    let w = World::new();
    w.resumes_to(Some(PAID));
    let paying = w.pay().await;
    let (release, held) = w.hold();
    w.host.runtime.settled().await;
    w.host.answer(Ok(paid())).await;
    assert!(!paying.is_finished());
    let closed = tokio::spawn(w.driver.close());
    assert_eq!(told(paying).await, made_unreported());
    release.send(()).unwrap();
    held.await.unwrap().unwrap();
    closed.await.unwrap().unwrap();
    assert_eq!((w.resumes(), w.kept()), (0, 1));
}

#[tokio::test]
async fn test_driver_pay_that_awaits_a_wallet_call_is_not_held_up() {
    let w = World::new();
    w.resumes_to(Some(PAID));
    let driver = Arc::clone(&w.driver);
    let paying = w.pay_with(true, move || {
        Box::pin(async move {
            let call = driver.call(|wallet| {
                wallet.0.lock().unwrap().log.push("call");
                Box::pin(async { Ok(()) })
            });
            call.await.unwrap();
            Ok(paid())
        })
    });
    // No time passes here.
    assert_eq!(paying.await.unwrap().outcome.unwrap(), made());
    assert_eq!(w.log(), ["call", "settle", "outcome"]);
}

#[tokio::test]
async fn test_driver_resume_that_hands_off_gives_way_to_a_waiting_call() {
    let w = World::new();
    let attempt = AttemptId::from_bytes(ATTEMPT);
    let (rail, method) = (Arc::clone(&w.rail), Arc::clone(&w.host.method));
    let resume = w.driver.call(move |_| {
        let pay = move || method.start(attempt);
        Box::pin(async move { Ok(rail.hand_off(attempt, false, pay).await) })
    });
    let resume = tokio::spawn(resume);
    w.host.runtime.settled().await;
    assert!(!resume.is_finished());
    w.note("call").await.unwrap().unwrap();
    let told = resume.await.unwrap().unwrap();
    assert!(matches!(told, Err(RailError::Unavailable(_))), "{told:?}");
    assert!(w.rail.handoff_running(attempt));
    w.host.answer(Ok(paid())).await;
    assert_eq!((w.resumes(), w.kept()), (1, 1));
}

#[tokio::test]
async fn test_driver_resume_that_gave_way_leaves_no_wait_and_its_late_answer_is_recorded() {
    let w = World::new();
    let attempt = AttemptId::from_bytes(ATTEMPT);
    w.books.lock().unwrap().journal.insert(attempt, OPEN);
    w.resumes_to(Some(PAID));
    let (rail, method) = (Arc::clone(&w.rail), Arc::clone(&w.host.method));
    let resume = w.driver.call(move |_| {
        let pay = move || method.start(attempt);
        Box::pin(async move { Ok(rail.hand_off(attempt, false, pay).await) })
    });
    let resume = tokio::spawn(resume);
    w.host.runtime.settled().await;
    w.note("call").await.unwrap().unwrap();
    let told = resume.await.unwrap().unwrap();
    assert!(matches!(told, Err(RailError::Unavailable(_))), "{told:?}");
    assert!(w.rail.handoff_running(attempt));
    assert!(w.rail.left_paying().is_none());
    w.host.answer(Ok(paid())).await;
    assert_eq!(w.books.lock().unwrap().journal[&attempt], PAID);
    assert_eq!((w.resumes(), w.kept()), (1, 0));
}

#[tokio::test]
async fn test_driver_pay_without_a_handoff_tells_no_other_attempts_outcome() {
    let w = World::new();
    let attempt = AttemptId::from_bytes(ATTEMPT);
    let (rail, method) = (Arc::clone(&w.rail), Arc::clone(&w.host.method));
    // The first handoff of an attempt, by a call that doesn't wait outside the wallet.
    let call = w.driver.call(move |_| {
        let pay = move || method.start(attempt);
        Box::pin(async move { Ok(rail.hand_off(attempt, true, pay).await) })
    });
    let call = tokio::spawn(call);
    w.host.runtime.settled().await;
    let paying = tokio::spawn(w.driver.pay(no_handoff));
    w.host.runtime.settled().await;
    assert!(call.is_finished());
    assert!(w.rail.handoff_running(attempt));
    // At once, and with its own answer.
    assert!(paying.is_finished());
    assert_eq!(refused(paying.await.unwrap().unwrap().outcome), "NotJoined");
    // The refusal of a first handoff is kept, whichever call made it.
    w.host.answer(Err(testing::refused())).await;
    assert_eq!(w.kept(), 1);
}

#[tokio::test]
async fn test_driver_pay_that_repeats_a_handoff_waits_outside_the_wallet_too() {
    let w = World::new();
    w.resumes_to(Some(OPEN));
    let method = Arc::clone(&w.host.method);
    let pay = move || method.start(AttemptId::from_bytes(ATTEMPT));
    let paying = tokio::spawn(w.pay_with(false, pay));
    w.host.runtime.settled().await;
    assert!(!paying.is_finished());
    w.note("call").await.unwrap().unwrap();
    w.host.runtime.settled().await;
    assert!(!paying.is_finished());
    w.host.answer(Err(testing::refused())).await;
    assert_eq!(told(paying).await, pending());
    assert_eq!(w.log(), ["call", "settle", "outcome"]);
    // The refusal says nothing of the handoff before it (Paykit spec 7.2).
    assert_eq!(w.kept(), 0);
}

#[tokio::test]
async fn test_driver_pay_limit_counts_from_a_handoff_that_finds_a_call_waiting() {
    let w = World::new();
    let attempt = AttemptId::from_bytes(ATTEMPT);
    let (rail, method) = (Arc::clone(&w.rail), Arc::clone(&w.host.method));
    let (finish, finished) = oneshot::channel();
    let finished = Arc::new(Mutex::new(Some(finished)));
    let paying = w.driver.pay(move |_| {
        Box::pin(async move {
            let handed_off = rail.hand_off(attempt, true, || method.start(attempt)).await;
            // What the paying call still does in the wallet after the handoff.
            let finished = finished.lock().unwrap().take();
            let _ = finished.unwrap().await;
            assert!(matches!(handed_off, Err(RailError::Unavailable(_))));
            Ok(answer_of(pending()))
        })
    });
    let paying = tokio::spawn(paying);
    // Queued before the wallet takes the payment.
    let call = w.note("call");
    w.host.runtime.pass(10_000).await;
    assert_eq!(w.host.method.paid_for(), [attempt]);
    assert!(w.log().is_empty());
    finish.send(()).unwrap();
    call.await.unwrap().unwrap();
    // The test's timer counts from its first poll, as that of the browser does.
    w.host.runtime.pass(PAY_LIMIT_MS - 10_000 - 1).await;
    assert!(!paying.is_finished());
    w.host.runtime.pass(1).await;
    assert!(paying.is_finished());
    assert_eq!(told(paying).await, pending());
    assert!(w.rail.handoff_running(attempt));
}

#[tokio::test]
async fn test_driver_pay_waits_outside_the_wallet_for_the_rest_of_its_limit() {
    let w = World::new();
    let paying = w.pay().await;
    w.host.runtime.pass(10_000).await;
    w.note("call").await.unwrap().unwrap();
    w.host.runtime.pass(PAY_LIMIT_MS - 10_000 - 1).await;
    assert!(!paying.is_finished());
    w.host.runtime.pass(1).await;
    assert!(paying.is_finished());
    assert_eq!(told(paying).await, pending());
    // The answer is recorded all the same.
    w.resumes_to(Some(PAID));
    w.host.answer(Ok(paid())).await;
    assert_eq!(w.log(), ["call", "settle"]);
    assert_eq!(w.kept(), 0);
}

#[tokio::test]
async fn test_driver_close_ends_the_wait_for_pay_outside_the_wallet() {
    let w = World::new();
    let paying = w.pay().await;
    w.note("call").await.unwrap().unwrap();
    assert!(!paying.is_finished());
    // No time passes here.
    w.driver.close().await.unwrap();
    assert_eq!(told(paying).await, pending());
    w.host.answer(Ok(paid())).await;
    assert_eq!(w.kept(), 1);
}

#[tokio::test]
async fn test_driver_pay_goes_on_when_its_caller_stops_waiting() {
    let w = World::new();
    w.resumes_to(Some(PAID));
    // Before the wallet goes on, and while the call waits outside it.
    for outside in [false, true] {
        let paying = w.pay().await;
        if outside {
            w.note("call").await.unwrap().unwrap();
        }
        paying.abort();
        w.note("call").await.unwrap().unwrap();
        w.host.answer(Ok(paid())).await;
        assert_eq!(w.kept(), 0);
    }
    assert_eq!(w.log(), ["call", "settle", "call", "call", "settle"]);
    assert_eq!(w.host.method.paid_for().len(), 2);
}

#[tokio::test]
async fn test_driver_dropped_closes_the_wallet() {
    let World {
        host,
        books,
        driver,
        ..
    } = World::new();
    drop(driver);
    host.runtime.settled().await;
    assert_eq!(books.lock().unwrap().log, ["dropped"]);
}

#[tokio::test]
async fn test_driver_pay_needs_a_method_that_looks_payments_up() {
    let runtime = TestRuntime::default();
    let declaration = paykit_sdk::RailDeclaration::new(1, 1);
    let rail = HostRail::new(
        Arc::new(TestMethod::default()),
        declaration,
        vec![],
        Arc::new(runtime.clone()),
    );
    let books = Arc::new(Mutex::new(Books::default()));
    let wallet = TestWallet(Arc::clone(&books));
    let driver = Driver::start(wallet, Arc::new(rail.unwrap()), no_dispatch());
    let paid = driver.pay(no_handoff).await;
    assert_eq!(refused(paid), "PaymentMethodWithoutLookup");
    driver.call(|_| Box::pin(async { Ok(()) })).await.unwrap();
}

#[tokio::test]
async fn test_driver_records_a_late_answer_in_its_turn() {
    for (answer, entry) in [(Ok(paid()), PAID), (Ok(RailOutcome::Failed), FAILED)] {
        let w = World::new();
        w.left_paying().await;
        w.resumes_to(Some(entry));
        let (release, _held) = w.hold();
        let before = w.note("before");
        w.host.runtime.settled().await;
        w.host.answer(answer).await;
        let after = w.note("after");
        w.host.runtime.settled().await;
        assert_eq!((w.log().len(), w.kept()), (0, 1));
        release.send(()).unwrap();
        before.await.unwrap().unwrap();
        after.await.unwrap().unwrap();
        assert_eq!(w.log(), ["before", "settle", "after"]);
        assert_eq!(w.kept(), 0);
    }
}

#[tokio::test]
async fn test_driver_late_answer_ends_a_feed_read() {
    let w = World::new();
    w.left_paying().await;
    w.resumes_to(Some(PAID));
    let read = w.read();
    w.host.runtime.settled().await;
    assert!(!read.is_finished());
    w.host.answer(Ok(paid())).await;
    assert_eq!(w.log(), ["read", "settle"]);
    assert_eq!(w.kept(), 0);
}

#[tokio::test]
async fn test_driver_records_late_answers_that_wait_together_in_one_settle() {
    let w = World::new();
    let attempts = [ATTEMPT, [8; 16]].map(AttemptId::from_bytes);
    for attempt in attempts {
        w.books.lock().unwrap().journal.insert(attempt, OPEN);
        let (rail, method) = (Arc::clone(&w.rail), Arc::clone(&w.host.method));
        let call = w.driver.call(move |_| {
            let pay = move || method.start(attempt);
            Box::pin(async move { Ok(rail.hand_off(attempt, true, pay).await) })
        });
        let call = tokio::spawn(call);
        w.host.runtime.pass(PAY_LIMIT_MS).await;
        let told = call.await.unwrap().unwrap();
        assert!(matches!(told, Err(RailError::Unavailable(_))), "{told:?}");
    }
    w.books.lock().unwrap().resumed = Some(attempts.map(|attempt| (attempt, PAID)).into());
    let (release, held) = w.hold();
    w.host.runtime.settled().await;
    for _ in attempts {
        w.host.answer(Ok(paid())).await;
    }
    assert_eq!((w.resumes(), w.kept()), (0, 2));
    release.send(()).unwrap();
    held.await.unwrap().unwrap();
    w.host.runtime.settled().await;
    assert_eq!((w.resumes(), w.kept()), (1, 0));
}

#[tokio::test]
async fn test_driver_keeps_a_late_answer_until_the_journal_holds_it() {
    let w = World::new();
    w.left_paying().await;
    // The resume fails, and then goes through but leaves the payment open.
    w.host.answer(Ok(paid())).await;
    assert_eq!((w.resumes(), w.kept()), (1, 1));
    w.host.runtime.pass(SETTLE_RETRY_MS - 1).await;
    assert_eq!(w.resumes(), 1);
    w.resumes_to(Some(OPEN));
    w.host.runtime.pass(1).await;
    assert_eq!((w.resumes(), w.kept()), (2, 1));
    // One finished by the user's word has no proof yet.
    w.resumes_to(Some(FAILED));
    w.host.runtime.pass(2 * SETTLE_RETRY_MS).await;
    assert_eq!((w.resumes(), w.kept()), (3, 1));
    w.resumes_to(Some(PAID));
    w.host.runtime.pass(4 * SETTLE_RETRY_MS).await;
    assert_eq!((w.resumes(), w.kept()), (4, 0));
    w.host.runtime.pass(SETTLE_RETRY_CAP_MS).await;
    assert_eq!(w.resumes(), 4);
}

#[tokio::test]
async fn test_driver_retry_of_a_settle_goes_behind_the_calls_and_before_the_peer_turns() {
    let w = World::new();
    w.left_paying().await;
    // The resume fails.
    w.host.answer(Ok(paid())).await;
    w.resumes_to(Some(PAID));
    let (release, _held) = w.hold();
    let _waiting = [w.turn("first"), w.turn("second"), w.note("call")];
    w.host.runtime.pass(SETTLE_RETRY_MS).await;
    release.send(()).unwrap();
    w.host.runtime.settled().await;
    assert_eq!(w.log(), ["settle", "call", "settle", "first", "second"]);
}

#[tokio::test]
async fn test_driver_lets_a_late_answer_go_with_its_payment() {
    let w = World::new();
    w.left_paying().await;
    w.resumes_to(None);
    w.host.answer(Ok(paid())).await;
    assert_eq!((w.resumes(), w.kept()), (1, 0));
}

#[tokio::test]
async fn test_driver_keeps_a_late_answer_the_journal_never_had() {
    let w = World::new();
    w.left_paying().await;
    w.books.lock().unwrap().journal.clear();
    w.resumes_to(None);
    w.host.answer(Ok(paid())).await;
    w.host.runtime.pass(SETTLE_RETRY_CAP_MS).await;
    // As after a restore: no resume records it, so none is tried again.
    assert_eq!((w.resumes(), w.kept()), (1, 1));
}

#[tokio::test]
async fn test_driver_settles_also_after_a_late_answer_that_says_nothing() {
    let w = World::new();
    w.left_paying().await;
    w.resumes_to(Some(OPEN));
    w.host
        .answer(Err(RailError::Unavailable("timed out".into())))
        .await;
    assert_eq!((w.resumes(), w.kept()), (1, 0));
}

#[tokio::test]
async fn test_driver_of_a_removed_app_records_nothing() {
    let w = World::new();
    w.left_paying().await;
    w.books.lock().unwrap().records_no_more = true;
    w.host.answer(Ok(paid())).await;
    w.host.runtime.pass(SETTLE_RETRY_CAP_MS).await;
    assert_eq!((w.resumes(), w.kept()), (0, 1));
}

#[tokio::test]
async fn test_driver_opened_again_settles_what_came_meanwhile_first() {
    let mut w = World::new();
    let call = w.pay().await;
    w.driver.close().await.unwrap();
    told(call).await;
    w.host.answer(Ok(paid())).await;
    assert_eq!((w.resumes(), w.kept()), (0, 1));
    w.resumes_to(Some(PAID));
    w.reopen();
    w.note("first").await.unwrap().unwrap();
    assert_eq!(w.log(), ["dropped", "settle", "first"]);
    assert_eq!(w.kept(), 0);
}

#[tokio::test]
async fn test_driver_opened_again_while_pay_runs_records_its_answer() {
    let mut w = World::new();
    let call = w.pay().await;
    w.driver.close().await.unwrap();
    told(call).await;
    w.reopen();
    w.host.runtime.settled().await;
    let attempt = AttemptId::from_bytes(ATTEMPT);
    assert!(w.rail.handoff_running(attempt));
    w.resumes_to(Some(PAID));
    w.host.answer(Ok(paid())).await;
    assert_eq!((w.resumes(), w.kept()), (1, 0));
}
