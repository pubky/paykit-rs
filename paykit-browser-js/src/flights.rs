//! The payment method's `pay` calls in progress in this worker, and the answers that came after
//! the wallet stopped waiting (Paykit spec 7.2: the attempt ID is the idempotency key of one
//! handoff).
//!
//! A `pay` runs as a task of its own, so it always runs to its end. While it runs, its attempt
//! is never handed off again. Its late answer is kept, as the method's own answer to that
//! handoff, until the journal of the wallet that made it holds what it says. Attempt IDs are
//! random, so one record serves every wallet of the worker, also one closed and opened again
//! while a `pay` runs.
//!
//! The wallet waits for a `pay` only while no other call waits for the wallet. From then on the
//! attempt is as one past the limit, and the call that pays waits outside ([`StillPaying`]).
//!
//! Everything here is in memory. After the worker ends, the method's history alone answers.

use std::collections::HashMap;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::task::Poll;

use futures_channel::oneshot;
use paykit_sdk::{AttemptId, RailError, RailOutcome};
use pubky_dispatch_client::transport::BoxFuture;

use crate::runtime::{before, started, within, Runtime, Signal, PAY_LIMIT_MS};

/// What the method's `pay` answered.
pub(crate) type Answer = Result<RailOutcome, RailError>;

/// The App ID of the wallet an attempt belongs to.
pub(crate) type AppId = [u8; 16];

/// A way to ask an open wallet to settle its late answers.
pub(crate) type Wake = Arc<dyn Fn() + Send + Sync>;

/// How long a running `pay` counts as in flight, in milliseconds. After that the method's
/// history is asked, though what it lacks still decides nothing while the call runs.
pub(crate) const IN_FLIGHT_MS: u64 = 4 * PAY_LIMIT_MS;

/// One handoff to make.
#[derive(Clone, Copy)]
pub(crate) struct Handoff {
    pub(crate) attempt: AttemptId,
    /// The wallet that makes it.
    pub(crate) app: AppId,
    /// Whether nothing was handed off for the attempt before
    /// ([`paykit_sdk::RailPayment::first_handoff`]). Only then is a late refusal kept: one of a
    /// repeat says nothing of the handoff before it (Paykit spec 7.2).
    pub(crate) first: bool,
}

struct Running {
    handoff: Handoff,
    in_flight: bool,
    /// The wallet, while it still waits for the answer.
    waiting: Option<oneshot::Sender<Answer>>,
    /// The call that pays, while it waits outside the wallet ([`StillPaying::ended`]).
    outside: Option<oneshot::Sender<bool>>,
}

/// An answer kept until the journal of its wallet holds it: `Paid`, `Failed`, or the refusal of
/// a first handoff.
struct Late {
    app: AppId,
    answer: Answer,
}

impl Late {
    fn paid(&self) -> bool {
        matches!(self.answer, Ok(RailOutcome::Paid(_)))
    }
}

#[derive(Default)]
struct State {
    running: HashMap<AttemptId, Running>,
    late: HashMap<AttemptId, Late>,
    /// The open wallets.
    open: HashMap<AppId, Wake>,
}

impl State {
    fn in_flight(&self, attempt: &AttemptId) -> bool {
        let running = self.running.get(attempt);
        running.is_some_and(|running| running.in_flight)
    }
}

/// The record of the worker's `pay` calls.
#[derive(Clone, Default)]
pub(crate) struct Flights(Arc<Mutex<State>>);

/// The result of waiting for one handoff.
pub(crate) enum Waited {
    Answered(Answer),
    /// The payment may have been sent. A late answer will be kept.
    StillRunning,
    /// As [`Self::StillRunning`], before the limit: another call waits for the wallet.
    Called(StillPaying),
    /// The attempt's `pay` runs already, and wasn't called again.
    AlreadyRunning,
}

/// A `pay` that runs on after its wallet went on to another call.
pub(crate) struct StillPaying {
    pub(crate) attempt: AttemptId,
    /// The wallet's own limit for it, which goes on.
    limit: BoxFuture<'static, ()>,
    ended: oneshot::Receiver<bool>,
}

impl StillPaying {
    /// Wait for the `pay` to end, until the limit: `None` when it still runs then. Otherwise
    /// whether it paid. The settle that records its answer is in the wallet's queue by then. A
    /// wallet that closes ends the wait as a `pay` without an answer does.
    pub(crate) async fn ended(mut self) -> Option<bool> {
        let ended = before(&mut self.limit, self.ended).await?;
        Some(ended.unwrap_or(false))
    }
}

/// What this worker knows of one attempt's `pay`.
pub(crate) struct Standing {
    /// It hasn't returned yet, however long it has been running.
    pub(crate) running: bool,
    /// It answered `Paid` late, and the answer is still kept.
    pub(crate) paid: bool,
}

impl Flights {
    /// The record every wallet of this worker shares.
    pub(crate) fn of_worker() -> Self {
        static WORKER: LazyLock<Flights> = LazyLock::new(Flights::default);
        WORKER.clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make `handoff` with `pay`, as its own task, and wait for it at most [`PAY_LIMIT_MS`], or
    /// until `called` is set or [`Self::stop_waiting`]. A `Paid` kept for the same wallet's
    /// attempt already answers it, and `pay` isn't called (Paykit spec 7.1, No new attempt once
    /// paid).
    pub(crate) async fn handoff(
        &self,
        runtime: &Arc<dyn Runtime>,
        handoff: Handoff,
        called: &Signal,
        pay: impl FnOnce() -> BoxFuture<'static, Answer>,
    ) -> Waited {
        let attempt = handoff.attempt;
        let (waiting, mut answered) = oneshot::channel();
        {
            let mut state = self.state();
            if state.running.contains_key(&attempt) {
                return Waited::AlreadyRunning;
            }
            // Any other answer kept for this wallet no longer stands: this call's own answer
            // comes back or is kept in its place. One kept for another wallet is neither given
            // here nor dropped.
            if let Some(late) = state.late.get(&attempt) {
                if late.app == handoff.app {
                    if late.paid() {
                        return Waited::Answered(late.answer.clone());
                    }
                    state.late.remove(&attempt);
                }
            }
            let running = Running {
                handoff,
                in_flight: true,
                waiting: Some(waiting),
                outside: None,
            };
            state.running.insert(attempt, running);
        }
        let mut flight = Flight {
            flights: self.clone(),
            attempt,
            answer: None,
        };
        let mut pay = pay();
        let clock = Arc::clone(runtime);
        runtime.spawn(Box::pin(async move {
            let answer = match within(&*clock, IN_FLIGHT_MS, &mut pay).await {
                Some(answer) => answer,
                None => {
                    flight.no_longer_in_flight();
                    pay.await
                }
            };
            // Told as `flight` is dropped.
            flight.answer.replace(answer);
        }));
        // Started here: a call that waits already ends the wait below before the limit is polled.
        let mut limit = started(&**runtime, PAY_LIMIT_MS).await;
        let answer_or_call = poll_fn(|cx| match Pin::new(&mut answered).poll(cx) {
            Poll::Ready(answer) => Poll::Ready(Some(answer)),
            Poll::Pending => called.poll(cx).map(|()| None),
        });
        let called = match before(&mut limit, answer_or_call).await {
            Some(Some(Ok(answer))) => return Waited::Answered(answer),
            // Nobody answers this wait any more.
            Some(Some(Err(oneshot::Canceled))) => return Waited::StillRunning,
            Some(None) => true,
            None => false,
        };
        let mut state = self.state();
        let Some(running) = state.running.get_mut(&attempt) else {
            // It answered meanwhile.
            return match answered.try_recv() {
                Ok(Some(answer)) => Waited::Answered(answer),
                _ => Waited::StillRunning,
            };
        };
        running.waiting = None;
        if !called {
            return Waited::StillRunning;
        }
        let (outside, ended) = oneshot::channel();
        running.outside = Some(outside);
        Waited::Called(StillPaying {
            attempt,
            limit,
            ended,
        })
    }

    /// End the waits for the running `pay` calls of `app`, also those outside the wallet. The
    /// calls go on.
    pub(crate) fn stop_waiting(&self, app: &AppId) {
        for running in self.state().running.values_mut() {
            if running.handoff.app == *app {
                running.waiting = None;
                running.outside = None;
            }
        }
    }

    /// Whether the attempt's `pay` runs and still counts as in flight.
    pub(crate) fn in_flight(&self, attempt: &AttemptId) -> bool {
        self.state().in_flight(attempt)
    }

    /// Where the attempt's `pay` stands, read at once: an answer that comes meanwhile shows as
    /// the one or the other, never as neither.
    pub(crate) fn standing(&self, attempt: &AttemptId) -> Standing {
        let state = self.state();
        Standing {
            running: state.running.contains_key(attempt),
            paid: state.late.get(attempt).is_some_and(Late::paid),
        }
    }

    /// The late answer to the handoff of `attempt` that `app` made, unless the attempt's `pay`
    /// is in flight again.
    pub(crate) fn late(&self, attempt: &AttemptId, app: &AppId) -> Option<Answer> {
        let state = self.state();
        if state.in_flight(attempt) {
            return None;
        }
        let late = state.late.get(attempt)?;
        (late.app == *app).then(|| late.answer.clone())
    }

    /// The attempts of `app` a late answer is kept for.
    pub(crate) fn late_of(&self, app: &AppId) -> Vec<AttemptId> {
        let state = self.state();
        let late = state.late.iter().filter(|(_, late)| late.app == *app);
        late.map(|(attempt, _)| *attempt).collect()
    }

    /// Let the late answer of `attempt` go: the journal holds what it says.
    pub(crate) fn recorded(&self, attempt: &AttemptId) {
        self.state().late.remove(attempt);
    }

    /// Call `wake` from now on when a `pay` of `app` ends after the wait for it.
    pub(crate) fn open(&self, app: AppId, wake: Wake) {
        self.state().open.insert(app, wake);
    }

    /// The wallet of `app` that registered `wake` has closed.
    pub(crate) fn close(&self, app: &AppId, wake: &Wake) {
        let mut state = self.state();
        if state.open.get(app).is_some_and(|w| Arc::ptr_eq(w, wake)) {
            state.open.remove(app);
        }
    }

    /// The `pay` of `attempt` ended, with no answer when its task was dropped. Its answer goes to
    /// the wallet that waits, or is kept if it decides, and that wallet settles. A call that waits
    /// outside is told last, so what it asks the wallet then goes behind that settle.
    fn ended(&self, attempt: &AttemptId, answer: Option<Answer>) {
        let mut state = self.state();
        let Some(running) = state.running.remove(attempt) else {
            return;
        };
        let Handoff { app, first, .. } = running.handoff;
        let late = match (running.waiting, answer) {
            (Some(waiting), Some(answer)) => match waiting.send(answer) {
                Ok(()) => return,
                Err(answer) => Some(answer),
            },
            (_, answer) => answer,
        };
        // Any other answer leaves the payment to the method's history, as for any open attempt.
        let decides = match &late {
            Some(Ok(RailOutcome::Paid(_) | RailOutcome::Failed)) => true,
            Some(Err(RailError::Refused(_))) => first,
            _ => false,
        };
        let paid = matches!(late, Some(Ok(RailOutcome::Paid(_))));
        if let Some(answer) = late.filter(|_| decides) {
            state.late.insert(*attempt, Late { app, answer });
        }
        let wake = state.open.get(&app).cloned();
        drop(state);
        if let Some(wake) = wake {
            wake();
        }
        if let Some(outside) = running.outside {
            let _ = outside.send(paid);
        }
    }
}

/// The running `pay` of one attempt. It ends as this is dropped, which frees the attempt also
/// when the call gave no answer.
struct Flight {
    flights: Flights,
    attempt: AttemptId,
    answer: Option<Answer>,
}

impl Flight {
    fn no_longer_in_flight(&self) {
        if let Some(running) = self.flights.state().running.get_mut(&self.attempt) {
            running.in_flight = false;
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.flights.ended(&self.attempt, self.answer.take());
    }
}
