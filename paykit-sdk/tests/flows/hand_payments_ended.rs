//! The host ends the wait of a payment by hand while the user's own Dispatch doesn't answer
//! ([`Paykit::calls_give_way_to`]): until the attempt is journaled the call ends with nothing
//! paid, then or later. From there it runs until the method has answered, and what is still to be
//! written of that answer it leaves to a resume (Paykit spec 7.2).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use paykit_sdk::rail::Behaviour;
use paykit_sdk::{
    CommitOutcome, NotNowReason, PayOptions, PayOutcome, PayeeLookUp, PayeeTurn, Paykit,
    PaykitConfig, PaykitError, Refusal, RequestRef, Stage, WaitingCall, WaitingCalls,
};
use pubky_dispatch_client::app::{AppError, AppEvent, HomeserverReader};
use pubky_dispatch_client::error::TransportError;
use pubky_dispatch_client::store::StateStore;
use pubky_dispatch_client::testing::{Fault, TestHomeserver};
use pubky_dispatch_client::transport::{BoxFuture, FirstSend, Request, Response, Transport};
use pubky_dispatch_core::http::ErrorCode;

use crate::common::{day_window, store, World};
use crate::offline_public::{payment, shop_with_endpoint};
use crate::period_payments::{by_user, january};
use crate::unjudged::{Pays, Setup};

/// Ends the wait of the call under way at the answer of one of its requests, the user's own
/// Dispatch and the Homeservers counted together.
#[derive(Default)]
struct Stop {
    calls: WaitingCalls,
    at: Mutex<Option<usize>>,
    silent_at: Mutex<Option<String>>,
    waiting: Mutex<Option<WaitingCall>>,
    log: Mutex<Vec<String>>,
}

impl Stop {
    /// Count from here on, and end the wait at the answer of request `at`, from 0.
    fn begin(&self, at: usize) {
        self.log.lock().unwrap().clear();
        *self.at.lock().unwrap() = Some(at);
    }

    /// Count no longer and end no wait: what was asked since [`Self::begin`].
    fn end(&self) -> Vec<String> {
        *self.at.lock().unwrap() = None;
        *self.waiting.lock().unwrap() = None;
        *self.silent_at.lock().unwrap() = None;
        std::mem::take(&mut *self.log.lock().unwrap())
    }

    /// End the wait while the user's own Dispatch leaves the request at `path` unanswered.
    fn silent_at(&self, path: &str) {
        self.log.lock().unwrap().clear();
        *self.silent_at.lock().unwrap() = Some(path.into());
    }

    /// Whether `what` gets no answer, and the host ends the wait for it.
    fn is_silent(&self, what: &str) -> bool {
        let silent = self.silent_at.lock().unwrap();
        if !silent.as_ref().is_some_and(|path| what.contains(path)) {
            return false;
        }
        *self.waiting.lock().unwrap() = Some(self.calls.add());
        self.log.lock().unwrap().push(what.into());
        true
    }

    fn answered(&self, what: String) {
        let mut log = self.log.lock().unwrap();
        if *self.at.lock().unwrap() == Some(log.len()) {
            *self.waiting.lock().unwrap() = Some(self.calls.add());
        }
        log.push(what);
    }
}

/// The user's own Dispatch, or nothing at its address while it is `gone`.
struct Own {
    inner: Arc<dyn Transport>,
    stop: Arc<Stop>,
    gone: Arc<AtomicBool>,
}

impl Own {
    async fn told(
        &self,
        what: String,
        answer: impl std::future::Future<Output = Result<Response, TransportError>> + Send,
    ) -> Result<Response, TransportError> {
        if self.stop.is_silent(&what) {
            std::future::pending::<()>().await;
        }
        let answer = if self.gone.load(Ordering::SeqCst) {
            Err(TransportError::Connect("the Dispatch is gone".into()))
        } else {
            answer.await
        };
        self.stop.answered(what);
        answer
    }
}

fn own(request: &Request) -> String {
    format!("own {} {}", request.method, request.path_and_query)
}

impl Transport for Own {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(self.told(own(&request), self.inner.send(request)))
    }

    fn send_before<'a>(
        &'a self,
        request: Request,
        first: &'a FirstSend,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(self.told(own(&request), self.inner.send_before(request, first)))
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        self.inner.sleep(ms)
    }
}

struct Homes {
    inner: Arc<TestHomeserver>,
    stop: Arc<Stop>,
}

impl HomeserverReader for Homes {
    fn get(
        &self,
        identity: [u8; 32],
        path: String,
        limit_ms: Option<u64>,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async move {
            let what = format!("home {path}");
            let answer = self.inner.get(identity, path, limit_ms).await;
            self.stop.answered(what);
            answer
        })
    }
}

/// A payment the user makes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ByHand {
    Request,
    /// The same while the seller's cancellation of another request waits: the payment judges and
    /// writes that first.
    Judging,
    Period,
    /// To a public endpoint, without a request.
    Unrequested,
    /// The same with the user's own Dispatch gone: paid offline.
    Offline,
}

/// Alice's wallet with a payment to make, its requests counted by [`Stop`].
struct Paying {
    w: World,
    wallet: Paykit,
    shop: Paykit,
    request: Option<(RequestRef, [u8; 32])>,
    stop: Arc<Stop>,
    gone: Arc<AtomicBool>,
}

impl Paying {
    /// With none of what the wallet read before still counting as fresh.
    async fn new(what: ByHand) -> Self {
        let made = Box::pin(Self::fresh(what)).await;
        if what == ByHand::Judging {
            return made;
        }
        // Offline, the copy of the deny list must be of the last 10 minutes.
        let offline = what == ByHand::Offline;
        let minutes = if offline { 2 } else { 11 };
        made.w.clock.advance_ms(minutes * 60_000);
        made.gone.store(offline, Ordering::SeqCst);
        made
    }

    async fn fresh(what: ByHand) -> Self {
        let pays = match what {
            ByHand::Request => Pays::RequestByHand,
            ByHand::Judging => {
                let mut s = Setup::new().await;
                let (_, other) = s.one_time("1").await;
                let request = s.one_time("2").await;
                s.receive().await;
                let made = Self::counted(s.w, s.wallet, s.shop, s.store, Some(request));
                let mut made = Box::pin(made).await;
                Box::pin(made.shop.cancel_sent_request(&other, None))
                    .await
                    .unwrap();
                // Read while the seller can't be looked up.
                made.w.clock.advance_ms(11 * 60_000);
                made.w.homeserver.set_down(true);
                Box::pin(made.wallet.receive(None)).await.unwrap();
                made.w.homeserver.set_down(false);
                return made;
            }
            ByHand::Period => Pays::PeriodByHand,
            ByHand::Unrequested | ByHand::Offline => {
                let w = World::new();
                let store = store();
                let mut wallet = w.wallet_on("wallet", store.clone()).await;
                let shop = Box::pin(shop_with_endpoint(&w)).await;
                Box::pin(wallet.receive(None)).await.unwrap();
                return Self::counted(w, wallet, shop, store, None).await;
            }
        };
        let mut s = Setup::new().await;
        let request = pays.request(&mut s).await;
        s.receive().await;
        Self::counted(s.w, s.wallet, s.shop, s.store, Some(request)).await
    }

    /// The wallet loaded again, its requests counted.
    async fn counted(
        w: World,
        wallet: Paykit,
        shop: Paykit,
        store: Arc<dyn StateStore>,
        request: Option<(RequestRef, [u8; 32])>,
    ) -> Self {
        let app_id = wallet.app_id();
        drop(wallet);
        let (stop, gone) = (Arc::new(Stop::default()), Arc::new(AtomicBool::new(false)));
        let transport = Own {
            inner: w.alice.dispatch().transport(),
            stop: Arc::clone(&stop),
            gone: Arc::clone(&gone),
        };
        w.router.add(w.alice.origin(), Arc::new(transport));
        let mut env = w.env(&w.alice, store);
        env.homeserver = Arc::new(Homes {
            inner: Arc::clone(&w.homeserver),
            stop: Arc::clone(&stop),
        });
        let config = if request.is_some() {
            day_window()
        } else {
            PaykitConfig::default()
        };
        let rail = Arc::clone(&w.rail) as Arc<dyn paykit_sdk::Rail>;
        let loading = Paykit::load(env, config, app_id, rail, w.timer());
        let mut wallet = Box::pin(loading).await.unwrap();
        Box::pin(wallet.receive(None)).await.unwrap();
        wallet.calls_give_way_to(&stop.calls);
        Self {
            w,
            wallet,
            shop,
            request,
            stop,
            gone,
        }
    }

    async fn pay(&mut self, what: ByHand) -> paykit_sdk::Result<PayOutcome> {
        let options = PayOptions::default();
        match (what, &self.request) {
            (ByHand::Request | ByHand::Judging, Some((request, _))) => {
                Box::pin(self.wallet.pay_request(request, options))
                    .await
                    .outcome
            }
            (ByHand::Period, Some((request, _))) => {
                by_user(&mut self.wallet, request, january(), options).await
            }
            _ => {
                Box::pin(self.wallet.pay_without_request(payment(&self.w)))
                    .await
                    .outcome
            }
        }
    }

    /// The own Dispatch answers again: the one payment is recorded, with nothing paid again and
    /// one proof for the shop.
    async fn recorded_once(&mut self, case: &str) {
        self.gone.store(false, Ordering::SeqCst);
        for _ in 0..2 {
            Box::pin(self.wallet.resume_payments()).await.unwrap();
        }
        self.wallet.flush().await.unwrap();
        let payments = self.wallet.payments().await.unwrap();
        assert_eq!(payments.len(), 1, "{case}");
        assert_eq!(payments[0].stage, Stage::Finished, "{case}");
        assert_eq!(self.w.rail.all_pay_calls().len(), 1, "{case}");
        let mut proofs = 0;
        for _ in 0..2 {
            let read = Box::pin(self.shop.receive(None)).await.unwrap().report;
            let kinds = read.events.iter().filter_map(|event| match event {
                AppEvent::MessageReceived { kind, .. } => Some(kind.as_str()),
                _ => None,
            });
            proofs += kinds.filter(|kind| *kind == "paykit.payment_proof").count();
        }
        assert_eq!(proofs, 1, "{case}");
    }

    async fn nothing_paid(&self) -> bool {
        self.w.rail.all_pay_calls().is_empty() && self.wallet.payments().await.unwrap().is_empty()
    }
}

fn was_ended(error: &PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::NotNow(NotNowReason::WaitEnded))
    )
}

fn is_paid(outcome: &PayOutcome) -> bool {
    matches!(outcome, PayOutcome::Paid { .. })
}

/// Paid, with the outcome still to be written: told at once.
fn is_unwritten(outcome: &PayOutcome) -> bool {
    matches!(outcome, PayOutcome::PaidOutcomeUnwritten { .. })
}

/// Pay `what` with the wait ended at each of its requests in turn. Returns the requests at which
/// that ended the payment, and those at which it no longer did.
async fn ended_at_each(what: ByHand) -> (Vec<String>, Vec<String>) {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    for at in 0.. {
        assert!(at < 200, "{what:?}: the payment never ends");
        let mut p = Box::pin(Paying::new(what)).await;
        p.stop.begin(at);
        let told = p.pay(what).await;
        let mut log = p.stop.end();
        let case = format!("{what:?}, {at}: {log:#?}");
        let offline = what == ByHand::Offline;
        let error = match told {
            Ok(outcome) => {
                let written = is_paid(&outcome);
                assert!(written || is_unwritten(&outcome), "{outcome:?}, {case}");
                assert_eq!(p.w.rail.all_executions().len(), 1, "{case}");
                if at >= log.len() {
                    assert_eq!(written, !offline, "{case}");
                    break;
                }
                // The host ended it before the method answered: nothing of the answer is written.
                assert!(!after.is_empty() || !written, "{case}");
                p.recorded_once(&case).await;
                after.push(log.swap_remove(at));
                continue;
            }
            Err(error) => error,
        };
        assert!(was_ended(&error), "{error:?}, {case}");
        assert!(after.is_empty(), "{case}");
        assert!(p.nothing_paid().await, "{case}");
        // The own Dispatch is asked for nothing more. What a read brought is still written.
        let mut rest = log[at + 1..].iter();
        let more = if what == ByHand::Judging {
            "own GET"
        } else {
            "own "
        };
        assert!(!rest.any(|asked| asked.starts_with(more)), "{case}");
        // Nothing of it is made up for later, and the same payment goes through at once.
        if !offline {
            Box::pin(p.wallet.receive(None)).await.unwrap();
            let resumed = Box::pin(p.wallet.resume_payments()).await.unwrap();
            assert!(resumed.is_empty(), "{resumed:?}, {case}");
            assert!(p.nothing_paid().await, "{case}");
        }
        let outcome = p.pay(what).await.unwrap();
        assert_eq!(is_paid(&outcome), !offline, "{outcome:?}, {case}");
        assert_eq!(p.w.rail.all_executions().len(), 1, "{case}");
        before.push(log.swap_remove(at));
    }
    (before, after)
}

fn asked(log: &[String], method: &str, path: &str) -> bool {
    let own = format!("own {method}");
    log.iter()
        .any(|asked| asked.starts_with(&own) && asked.contains(path))
}

/// Ended before its attempt is journaled, a payment is no payment. Ended at any later answer it is
/// made, once, and told as made. A resume writes what is missing.
#[tokio::test]
async fn test_hand_payment_ends_until_its_attempt_is_journaled() {
    for what in [ByHand::Request, ByHand::Period, ByHand::Unrequested] {
        let (before, after) = ended_at_each(what).await;
        assert!(asked(&before, "GET", "/claims"), "{what:?}: {before:#?}");
        // The first answer after the journal is that of the attempt's own batch.
        assert!(asked(&after[..1], "POST", "/ops"), "{what:?}: {after:#?}");
        assert!(!asked(&before, "POST", "/ops"), "{what:?}: {before:#?}");
    }
}

/// So does one to a public endpoint with the user's own Dispatch gone. An ended read of the claim
/// is no reason to pay offline; without a stop the offline payment goes through.
#[tokio::test]
async fn test_hand_payment_offline_ends_until_it_is_journaled() {
    let (before, _) = ended_at_each(ByHand::Offline).await;
    assert!(asked(&before, "GET", "/claims"), "{before:#?}");
    let on_claim = before.iter().position(|asked| asked.contains("/claims"));
    let later = &before[on_claim.unwrap() + 1..];
    assert!(
        later.iter().any(|asked| asked.starts_with("home ")),
        "{before:#?}"
    );
}

/// The host ends the read of the claim while the own Dispatch is silent. That says nothing of the
/// Dispatch, so the call ends there: it doesn't begin to pay offline.
#[tokio::test]
async fn test_hand_payment_ended_at_its_claim_asks_nobody_more() {
    let mut p = Box::pin(Paying::new(ByHand::Unrequested)).await;
    p.stop.silent_at("/claims");
    let error = p.pay(ByHand::Unrequested).await.unwrap_err();
    let log = p.stop.end();
    assert!(was_ended(&error), "{error:?}, {log:#?}");
    assert!(log.last().unwrap().contains("/claims"), "{log:#?}");
    assert!(p.nothing_paid().await, "{log:#?}");
    let outcome = p.pay(ByHand::Unrequested).await.unwrap();
    assert!(is_paid(&outcome), "{outcome:?}");
}

/// The seller's cancellation that an earlier read couldn't write is written by the payment, which
/// that leaves one that only reads: ended there, or at any other answer, it asks for no more.
#[tokio::test]
async fn test_hand_payment_ends_after_it_wrote_a_kept_cancellation() {
    for what in [ByHand::Request, ByHand::Period] {
        let mut wrote = false;
        for at in 0.. {
            assert!(at < 200, "{what:?}: the payment never ends");
            let mut p = Box::pin(Paying::fresh(what)).await;
            let sale = p.request.as_ref().unwrap().1;
            Box::pin(p.shop.cancel_sent_request(&sale, None))
                .await
                .unwrap();
            let dispatch = p.w.alice.dispatch();
            dispatch.fail_next(Fault::Error {
                path: "/ops".into(),
                code: ErrorCode::PermissionMissing,
                current: serde_json::Value::Null,
            });
            Box::pin(p.wallet.receive(None)).await.unwrap();
            p.w.clock.advance_ms(11 * 60_000);
            dispatch.fail_next(Fault::Error {
                path: "/ops".into(),
                code: ErrorCode::Conflict,
                current: serde_json::Value::Null,
            });
            p.stop.begin(at);
            let error = p.pay(what).await.unwrap_err();
            let log = p.stop.end();
            let case = format!("{what:?}, {at}: {error:?}, {log:#?}");
            assert!(p.nothing_paid().await, "{case}");
            if at >= log.len() {
                assert_eq!(error.refusal(), Some(&Refusal::Cancelled), "{case}");
                break;
            }
            wrote |= log[at].contains("/ops");
            let mut rest = log[at + 1..].iter();
            assert!(!rest.any(|asked| asked.starts_with("own GET")), "{case}");
        }
        assert!(wrote, "{what:?}");
    }
}

/// The payment writes the seller's cancellation of another request, which waited to be judged. That
/// batch isn't the payment's own: it still ends at any answer until its attempt is journaled.
#[tokio::test]
async fn test_hand_payment_ends_after_it_judged_another_cancellation() {
    let (before, after) = ended_at_each(ByHand::Judging).await;
    let wrote = before.iter().position(|asked| asked.contains("/ops"));
    let since = &before[wrote.expect("the payment writes the cancellation") + 1..];
    assert!(asked(since, "GET", "/claims"), "{before:#?}");
    assert!(asked(&after[..1], "POST", "/ops"), "{after:#?}");
}

/// A payment made in turns ([`Paykit::payee_turn`]) that the host has ended begins to pay in none of
/// them.
#[tokio::test]
async fn test_hand_payment_ended_pays_in_none_of_its_turns() {
    for what in [ByHand::Request, ByHand::Unrequested] {
        let mut p = Box::pin(Paying::new(what)).await;
        let (request, unrequested) = (p.request.as_ref().map(|(of, _)| *of), payment(&p.w));
        let _waiting = p.stop.calls.add();
        let mut look_up = PayeeLookUp::default();
        let paid = loop {
            let payment = unrequested.clone();
            let turn = p.wallet.payee_turn(look_up, move |app| {
                Box::pin(async move {
                    match request {
                        Some(request) => app.pay_request(&request, PayOptions::default()).await,
                        None => app.pay_without_request(payment).await,
                    }
                })
            });
            look_up = match Box::pin(turn).await {
                PayeeTurn::Ask(ask) => ask.ask().await,
                PayeeTurn::Done(paid) => break paid,
            };
        };
        let error = paid.outcome.unwrap_err();
        assert!(was_ended(&error), "{what:?}: {error:?}");
        assert!(p.nothing_paid().await, "{what:?}");
    }
}

/// A payment nobody waits for on a screen, and a staged one, run to their outcome.
#[tokio::test]
async fn test_only_a_payment_by_hand_ends() {
    let automatic = [
        Pays::RequestUnderAllowance,
        Pays::PeriodByPolicy,
        Pays::PeriodUnderAllowance,
    ];
    for pays in automatic {
        let mut s = Setup::new().await;
        let (request, _) = pays.request(&mut s).await;
        let calls = WaitingCalls::default();
        s.wallet.calls_give_way_to(&calls);
        let _waiting = calls.add();
        let outcome = pays.pay(&mut s, &request).await.unwrap();
        assert!(is_paid(&outcome), "{pays:?}: {outcome:?}");
    }
    for what in [ByHand::Request, ByHand::Period, ByHand::Unrequested] {
        let mut p = Box::pin(Paying::new(what)).await;
        let _waiting = p.stop.calls.add();
        let commit = |_| async { CommitOutcome::Proceed };
        let options = PayOptions::default();
        let staged = match &p.request {
            Some((request, _)) if what == ByHand::Request => {
                Box::pin(p.wallet.pay_request_staged(request, options, commit)).await
            }
            Some((request, _)) => {
                let january = january();
                let paying = p
                    .wallet
                    .pay_period_staged(request, &january, options, commit);
                Box::pin(paying).await
            }
            None => {
                let paying = p.wallet.pay_without_request_staged(payment(&p.w), commit);
                Box::pin(paying).await
            }
        };
        let outcome = staged.outcome.unwrap();
        assert!(is_paid(&outcome), "{what:?}: {outcome:?}");
    }
}

/// A resume finishes a payment left in flight, also while a payment by hand is to end.
#[tokio::test]
async fn test_resume_of_a_payment_does_not_end() {
    let mut p = Box::pin(Paying::new(ByHand::Request)).await;
    p.w.rail.next(Behaviour::Hang);
    let first = p.pay(ByHand::Request).await.unwrap();
    assert!(matches!(first, PayOutcome::Pending { .. }), "{first:?}");
    p.w.rail.settle(&first.attempt_id(), true);
    let _waiting = p.stop.calls.add();
    let resumed = Box::pin(p.wallet.resume_payments()).await.unwrap();
    assert!(
        matches!(resumed.as_slice(), [outcome] if is_paid(outcome)),
        "{resumed:?}"
    );
}

/// A payment the method didn't make is told so once the host ends the wait to write that, never as
/// one that was ended before it began. It can be made again once a resume wrote it.
#[tokio::test]
async fn test_hand_payment_not_made_is_told_without_its_outcome_written() {
    for what in [ByHand::Request, ByHand::Period, ByHand::Unrequested] {
        for behaviour in [Behaviour::Fail, Behaviour::Refuse] {
            for at in 0.. {
                assert!(at < 200, "{what:?}: the attempt is never written");
                let mut p = Box::pin(Paying::new(what)).await;
                p.w.rail.next(behaviour);
                p.stop.begin(at);
                let error = p.pay(what).await.unwrap_err();
                let log = p.stop.end();
                if was_ended(&error) {
                    continue;
                }
                let case = format!("{what:?}, {behaviour:?}: {error:?}, {log:#?}");
                assert!(asked(&log[at..=at], "POST", "/ops"), "{case}");
                let PaykitError::Client(client) = &error else {
                    panic!("{case}");
                };
                let gave_way = AppError::from(TransportError::GaveWay);
                assert_eq!(client.unkept(), &gave_way, "{case}");
                assert!(!asked(&log[at + 1..], "POST", "/ops"), "{case}");
                Box::pin(p.wallet.resume_payments()).await.unwrap();
                let payments = p.wallet.payments().await.unwrap();
                assert_eq!(payments[0].stage, Stage::Finished, "{case}");
                assert!(p.w.rail.all_executions().is_empty(), "{case}");
                let outcome = p.pay(what).await.unwrap();
                assert!(is_paid(&outcome), "{outcome:?}, {case}");
                assert_eq!(p.w.rail.all_executions().len(), 1, "{case}");
                break;
            }
        }
    }
}
