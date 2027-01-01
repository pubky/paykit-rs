//! The host's `pay` calls in progress in this process, and the answers that came after the
//! wallet stopped waiting (Paykit spec 7.2: the attempt ID is the idempotency key of one
//! handoff). Attempt IDs are random, so one record serves every wallet and every
//! `WalletHost` in the process.
//!
//! A wallet command waits for the host's `pay` at most its limit, and only while no other
//! command waits for the wallet: from then on the attempt is as one past the limit, and the
//! call that pays waits for the answer outside the wallet ([`StillPaying`]). The host's `pay`
//! runs as a task of its own, so it always runs to its end. While it runs, the attempt is never
//! handed off again, the handoff's own answer is "pending", and the host's lookup is not
//! asked: the SDK reads that as no word of the history, never as an empty one. When the
//! host's `pay` answers after that wait, the wallet open for that App ID resumes its payments.
//! A paid or failed outcome the SDK can read is kept under its attempt ID for that App ID, as
//! the method's answer to that handoff, given to whoever judges the attempt without asking the
//! host. So is the refusal of a first handoff. It stays kept, and the resume is retried, until
//! the journal of a wallet open for that App ID holds what it says, for a paid one its proof,
//! or lets the payment go past its time. An answer for a payment that journal lacks, as after a
//! restore, waits for the wallet's next reconciliation, with no resume retried. A new handoff of
//! the attempt by that App ID is answered with a kept `Paid`, and the attempt is not paid again;
//! any other is dropped, and the new call's own answer comes back or is kept in its place. A
//! `pay` that never answers stops counting as in flight after [`STALE_AFTER`] times its limit:
//! the host's lookup is then asked, and an outcome it gives decides, unless the call answered
//! during the lookup. A lookup that knows nothing of the attempt decides nothing while the call
//! runs: the system may have frozen the app before the host saved the attempt, and the call goes
//! on and sends once the app runs again. So a `pay` that never returns, for an attempt the host
//! doesn't know, keeps that attempt open until the process ends. An account history that lacks
//! an attempt whose call runs, or that a `Paid` is kept for, or shows it failed, decides nothing
//! either. That history covers every wallet of the payer, so
//! the calls and kept answers it is held against are found by the payer, whichever app made
//! them. What a lookup or that history says is held against those there were when the host was
//! asked too, not only those there are once it has answered: a wallet may have recorded a `Paid`
//! meanwhile that the host's word is older than. Everything here is in memory: a kept answer,
//! with its proof, stays until a wallet of that app records it or the user signs out, and the
//! entry of a `pay` that never answers until the process ends. After a restart the host's lookup
//! alone answers.
use crate::{MethodError, MethodOutcome};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};

/// What the host's `pay` answered.
pub(crate) type Answer = Result<MethodOutcome, MethodError>;

/// An App ID: the wallet, and the store namespace, an attempt belongs to.
pub(crate) type AppId = [u8; 16];

/// The identity a payment is made for.
pub(crate) type Payer = [u8; 32];

/// A running `pay` counts as in flight for this many times its limit.
pub(crate) const STALE_AFTER: u32 = 4;

/// A way to ask an open wallet to resume its payments.
pub(crate) type Wake = Arc<dyn Fn() + Send + Sync>;

struct Running {
    app: Option<AppId>,
    payer: Payer,
    stale_at: Instant,
    /// The command waiting for the answer, while it still waits.
    waiting: Option<oneshot::Sender<Answer>>,
    /// The call waiting for the answer since the wallet went on ([`StillPaying::ended`]).
    outside: Option<oneshot::Sender<bool>>,
    /// Whether this is the attempt's first handoff ([`Flights::handoff`]).
    first: bool,
}

/// An answer kept until the journal of its wallet holds it.
struct Late {
    app: Option<AppId>,
    payer: Payer,
    /// `Paid`, `Failed`, or the refusal of the attempt's first handoff.
    answer: Answer,
}

#[derive(Default)]
struct State {
    running: HashMap<String, Running>,
    /// Answers that came after their command stopped waiting, until the journal records them.
    late: HashMap<String, Late>,
    /// The wallets open in this process, by App ID.
    open: HashMap<AppId, Wake>,
}

#[derive(Clone, Default)]
pub(crate) struct Flights(Arc<Mutex<State>>);

/// The result of waiting for one handoff.
pub(crate) enum Waited {
    Answered(Answer),
    /// The limit passed: the payment may have been sent, and its answer will be kept.
    StillRunning,
    /// As [`Self::StillRunning`], before the limit: another command waits for the wallet.
    Called(StillPaying),
    /// The same attempt's `pay` is already running.
    AlreadyRunning,
}

/// A `pay` that runs on after its wallet went on to another command.
pub(crate) struct StillPaying {
    pub(crate) attempt: String,
    /// When the wallet itself would have stopped waiting.
    until: Instant,
    ended: oneshot::Receiver<bool>,
}

impl StillPaying {
    /// Wait for the `pay` to end, as long as its wallet would have waited: `None` when it still
    /// runs then. Otherwise whether it paid, with a proof the wallet can record. The settle
    /// that records the answer is in the wallet's queue by then.
    pub(crate) async fn ended(self) -> Option<bool> {
        let ended = tokio::time::timeout_at(self.until, self.ended).await.ok()?;
        // A `pay` that ended without an answer says nothing.
        Some(ended.unwrap_or(false))
    }
}

/// What this process knows of one attempt's `pay`.
pub(crate) struct Standing {
    /// It hasn't returned yet, however long it has been running.
    pub(crate) running: bool,
    /// It answered `Paid` late, and the answer is still kept.
    pub(crate) paid: bool,
}

impl Late {
    fn paid(&self) -> bool {
        matches!(self.answer, Ok(MethodOutcome::Paid { .. }))
    }
}

impl Flights {
    /// The record every `WalletHost` in this process shares.
    pub(crate) fn process() -> Self {
        static PROCESS: LazyLock<Flights> = LazyLock::new(Flights::default);
        PROCESS.clone()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `pay` for `app`'s attempt, which pays for `payer`, as its own task and wait for it at
    /// most `limit`, and only until another command waits for the wallet
    /// ([`crate::wallet::called`]). A `Paid` kept for `app`'s attempt already answers it: then
    /// `pay` is not run. `first` says that nothing was handed off for the attempt before
    /// ([`paykit_sdk::RailPayment::first_handoff`]): only then is a late refusal kept, since one of
    /// a repeat says nothing of the handoff before it (Paykit spec 7.2).
    pub(crate) async fn handoff<F>(
        &self,
        attempt: String,
        app: Option<AppId>,
        payer: Payer,
        pay: F,
        limit: Duration,
        first: bool,
    ) -> Waited
    where
        F: std::future::Future<Output = Answer> + Send + 'static,
    {
        let (waiter, mut answered) = oneshot::channel();
        let began = Instant::now();
        let until = began + limit;
        {
            let mut state = self.state();
            if state.running.contains_key(&attempt) {
                return Waited::AlreadyRunning;
            }
            // A new handoff of the attempt by the app that made it. A verified `Paid` kept
            // from an earlier one is the method's answer: the attempt is not paid again, and
            // the answer stays kept until that app's journal records it. Any other kept one no
            // longer answers: this call's own answer comes back or is kept in its place. An
            // answer kept for another app, or for none, is neither given here nor dropped
            // (Paykit spec 7.1, No new attempt once paid; 7.2).
            match state.late.get(&attempt) {
                Some(late) if late.app.is_some() && late.app == app => {
                    if late.paid() {
                        return Waited::Answered(late.answer.clone());
                    }
                    state.late.remove(&attempt);
                }
                _ => {}
            }
            let running = Running {
                app,
                payer,
                stale_at: began + limit.saturating_mul(STALE_AFTER),
                waiting: Some(waiter),
                outside: None,
                first,
            };
            state.running.insert(attempt.clone(), running);
        }
        let call = Answering {
            flights: self.clone(),
            attempt: attempt.clone(),
            done: false,
        };
        // The wallet worker runs on the bindings' runtime, so the task does too.
        tokio::spawn(async move { call.finish(pay.await) });
        let called = tokio::select! {
            biased;
            answer = &mut answered => {
                return answer.map_or(Waited::StillRunning, Waited::Answered);
            }
            () = tokio::time::sleep_until(until) => false,
            () = crate::wallet::called() => true,
        };
        let mut state = self.state();
        let Some(running) = state.running.get_mut(&attempt) else {
            // It answered meanwhile.
            let answer = answered.try_recv();
            return answer.map_or(Waited::StillRunning, Waited::Answered);
        };
        // Still running: stop waiting, so its answer is kept when it comes.
        running.waiting = None;
        if !called {
            return Waited::StillRunning;
        }
        let (outside, ended) = oneshot::channel();
        running.outside = Some(outside);
        Waited::Called(StillPaying {
            attempt,
            until,
            ended,
        })
    }

    /// Whether this attempt's `pay` is running and still counts as in flight.
    pub(crate) fn in_flight(&self, attempt: &str) -> bool {
        self.state()
            .running
            .get(attempt)
            .is_some_and(|running| Instant::now() < running.stale_at)
    }

    /// Where this attempt's `pay` stands, read under one lock: an answer that comes meanwhile
    /// shows as the one or the other, never as neither.
    pub(crate) fn standing(&self, attempt: &str) -> Standing {
        let state = self.state();
        Standing {
            paid: state.late.get(attempt).is_some_and(Late::paid),
            running: state.running.contains_key(attempt),
        }
    }

    /// Set whether this attempt's running `pay` still counts as in flight, so a test decides
    /// which side of the in-flight window a lookup falls on instead of the wall clock.
    #[cfg(test)]
    pub(crate) fn set_in_flight(&self, attempt: &str, in_flight: bool) {
        if let Some(running) = self.state().running.get_mut(attempt) {
            running.stale_at = if in_flight {
                Instant::now() + Duration::from_secs(600)
            } else {
                Instant::now()
            };
        }
    }

    /// The attempts of `payer`, by whichever app, that its account history has to list, and not
    /// as failed: those whose `pay` hasn't returned yet, however long it has been running, and
    /// those a late `Paid` is kept for.
    pub(crate) fn owed_by_history(&self, payer: &Payer) -> Vec<String> {
        let state = self.state();
        let running = state.running.iter();
        let running = running.filter(|(_, running)| running.payer == *payer);
        let late = state.late.iter();
        let paid = late.filter(|(_, late)| late.payer == *payer && late.paid());
        let running = running.map(|(attempt, _)| attempt);
        running
            .chain(paid.map(|(attempt, _)| attempt))
            .cloned()
            .collect()
    }

    /// What a late `pay` answered for this attempt, kept until it is recorded.
    #[cfg(test)]
    pub(crate) fn late(&self, attempt: &str) -> Option<Answer> {
        self.state()
            .late
            .get(attempt)
            .map(|late| late.answer.clone())
    }

    /// What a late `pay` of `app` answered for this attempt, while no `pay` of it runs: the
    /// method's own answer to that handoff, read under one lock.
    pub(crate) fn own_late(&self, attempt: &str, app: &AppId) -> Option<Answer> {
        let state = self.state();
        let running = state
            .running
            .get(attempt)
            .is_some_and(|running| Instant::now() < running.stale_at);
        if running {
            return None;
        }
        let late = state.late.get(attempt)?;
        (late.app.as_ref() == Some(app)).then(|| late.answer.clone())
    }

    /// The attempts of `app` whose late answer is kept.
    pub(crate) fn late_of(&self, app: &AppId) -> Vec<String> {
        let state = self.state();
        let late = state.late.iter();
        late.filter(|(_, late)| late.app.as_ref() == Some(app))
            .map(|(attempt, _)| attempt.clone())
            .collect()
    }

    /// Have `app`'s open wallet settle again if an answer is still kept for it: its journal may
    /// hold the payment now.
    pub(crate) fn settle_kept(&self, app: AppId) {
        if !self.late_of(&app).is_empty() {
            self.wake(Some(app));
        }
    }

    /// The journal has recorded this attempt's outcome: its late answer is no longer needed.
    pub(crate) fn recorded(&self, attempt: &str) {
        self.state().late.remove(attempt);
    }

    /// Register the open wallet for `app`, so a late answer of its attempts wakes it.
    pub(crate) fn open(&self, app: AppId, wake: Wake) {
        self.state().open.insert(app, wake);
    }

    /// The wallet for `app` that registered `wake` has closed.
    pub(crate) fn close(&self, app: &AppId, wake: &Wake) {
        let mut state = self.state();
        if state
            .open
            .get(app)
            .is_some_and(|open| Arc::ptr_eq(open, wake))
        {
            state.open.remove(app);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self, app: &AppId) -> bool {
        self.state().open.contains_key(app)
    }

    fn wake(&self, app: Option<AppId>) {
        let wake = app.and_then(|app| self.state().open.get(&app).cloned());
        if let Some(wake) = wake {
            wake();
        }
    }
}

/// The running `pay` of one attempt. Its answer goes to the waiting command, or one that
/// decides is kept and the attempt's wallet asked to resume. Dropped without an answer,
/// it frees the attempt and asks too.
struct Answering {
    flights: Flights,
    attempt: String,
    done: bool,
}

impl Answering {
    fn finish(mut self, answer: Answer) {
        self.done = true;
        let mut state = self.flights.state();
        let Some(running) = state.running.remove(&self.attempt) else {
            return;
        };
        let app = running.app;
        let unsent = match running.waiting {
            Some(waiter) => waiter.send(answer).err(),
            None => Some(answer),
        };
        let Some(answer) = unsent else {
            return;
        };
        // Only a definitive answer the SDK can read, for a wallet that can record it, is kept:
        // otherwise the host's lookup decides, as for any open attempt. The wallet resumes its
        // payments either way.
        let decides = match &answer {
            Ok(MethodOutcome::Pending) => false,
            Ok(outcome) => outcome.clone().into_rail().is_ok(),
            Err(error) => running.first && matches!(error, MethodError::NotSubmitted { .. }),
        };
        let mut paid = false;
        if decides && app.is_some() {
            let late = Late {
                app,
                payer: running.payer,
                answer,
            };
            paid = late.paid();
            state.late.insert(self.attempt.clone(), late);
        }
        drop(state);
        self.flights.wake(app);
        // Only now: the call outside goes behind the settle just asked for.
        if let Some(outside) = running.outside {
            let _ = outside.send(paid);
        }
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // The host's call ended without an answer: it panicked, or its runtime stopped. A
        // waiting command sees no answer; the wallet's resume asks the host's lookup.
        // One outside it is told, as in [`Self::finish`], once the resume is asked for: that is
        // when `running` goes.
        let running = self.flights.state().running.remove(&self.attempt);
        self.flights
            .wake(running.as_ref().and_then(|running| running.app));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flights_own_late_only_for_its_app_and_while_no_pay_runs() {
        let flights = Flights::default();
        let (mine, other, payer) = ([1; 16], [2; 16], [3; 32]);
        let late = Late {
            app: Some(mine),
            payer,
            answer: Ok(MethodOutcome::Failed),
        };
        flights.state().late.insert("a".into(), late);
        assert!(matches!(
            flights.own_late("a", &mine),
            Some(Ok(MethodOutcome::Failed))
        ));
        assert!(flights.own_late("a", &other).is_none());
        assert!(flights.own_late("b", &mine).is_none());
        // The same attempt's `pay` runs again: its earlier answer is not the method's answer
        // to this handoff.
        flights.state().running.insert(
            "a".into(),
            Running {
                app: Some(mine),
                payer,
                stale_at: Instant::now() + Duration::from_secs(60),
                waiting: None,
                outside: None,
                first: true,
            },
        );
        assert!(flights.own_late("a", &mine).is_none());
    }

    /// What a call outside the wallet learns of a `pay` that ended as `answer` says, `None` for
    /// one that ended without an answer.
    async fn told_outside(answer: Option<Answer>) -> Option<bool> {
        let flights = Flights::default();
        let (outside, ended) = oneshot::channel();
        flights.state().running.insert(
            "a".into(),
            Running {
                app: Some([1; 16]),
                payer: [3; 32],
                stale_at: Instant::now(),
                waiting: None,
                outside: Some(outside),
                first: true,
            },
        );
        let call = Answering {
            flights: flights.clone(),
            attempt: "a".into(),
            done: false,
        };
        match answer {
            Some(answer) => call.finish(answer),
            None => drop(call),
        }
        let paying = StillPaying {
            attempt: "a".into(),
            until: Instant::now() + Duration::from_secs(60),
            ended,
        };
        paying.ended().await
    }

    #[tokio::test]
    async fn test_flights_tell_a_call_outside_only_a_readable_payment_as_paid() {
        let paid = |proof: &str| {
            Ok(MethodOutcome::Paid {
                proof_json: proof.into(),
                paid_at_ms: None,
            })
        };
        assert_eq!(told_outside(Some(paid("{}"))).await, Some(true));
        assert_eq!(told_outside(Some(paid("no proof"))).await, Some(false));
        let failed = Ok(MethodOutcome::Failed);
        assert_eq!(told_outside(Some(failed)).await, Some(false));
        assert_eq!(told_outside(None).await, Some(false));
    }

    #[tokio::test]
    async fn test_flights_tell_a_call_outside_nothing_at_its_limit() {
        let (_running, ended) = oneshot::channel();
        let paying = StillPaying {
            attempt: "a".into(),
            until: Instant::now(),
            ended,
        };
        assert_eq!(paying.ended().await, None);
    }

    /// An answer that comes while the attempt is looked at is never missed.
    #[test]
    fn test_flights_standing_shows_an_answer_that_comes_meanwhile() {
        let flights = Flights::default();
        for attempt in (0..200).map(|n| n.to_string()) {
            let running = Running {
                app: Some([1; 16]),
                payer: [3; 32],
                stale_at: Instant::now() + Duration::from_secs(60),
                waiting: None,
                outside: None,
                first: true,
            };
            flights.state().running.insert(attempt.clone(), running);
            let call = Answering {
                flights: flights.clone(),
                attempt: attempt.clone(),
                done: false,
            };
            let paid = MethodOutcome::Paid {
                proof_json: b"{}".to_vec(),
                paid_at_ms: None,
            };
            let answering = std::thread::spawn(move || call.finish(Ok(paid)));
            loop {
                let Standing { running, paid } = flights.standing(&attempt);
                assert!(running != paid, "neither, or both");
                if paid {
                    break;
                }
            }
            answering.join().unwrap();
        }
    }
}
