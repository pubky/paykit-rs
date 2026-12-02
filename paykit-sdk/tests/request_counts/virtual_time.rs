//! One virtual clock for the network, the host's timer and the world.
//!
//! The scripted Dispatch answers every request at once, so in wall time two requests sent
//! one after the other and two sent together look the same. Here every request takes
//! [`LATENCY_MS`] on the world's own clock instead, and the host's timer sleeps on that same
//! clock. [`VirtualClock::run`] moves the clock: whenever the future it runs waits with
//! nothing else to do, the clock jumps to the next timer due, and the timers due then wake.
//! Requests sent together then end together, and an action's virtual time divided by
//! [`LATENCY_MS`] is the number of sequential rounds it took.
//!
//! The timer must run on this clock too. The SDK races the payee's Dispatch lookup against a
//! 2 s timer (Paykit spec 7.2; Dispatch spec 4.3, "No added latency"): a timer that fires at
//! once, or a real sleep against a clock that stands still, changes which side wins, and so
//! changes the outcome being counted.
//!
//! # Requests in flight
//!
//! The scripted Dispatch answers at once, but the Dispatch service answers after real work in
//! PostgreSQL, on tasks of its own: a future can wait on it with no timer due. So each request
//! runs on a task of its own (`decorators.rs`), and the clock moves only when no request is in
//! flight ([`VirtualClock::in_flight`]): every request sent has its answer, whether or not its
//! caller is polling it, and what is left to wait for is the virtual clock alone. A request's
//! latency counts from when it was sent, so requests sent together end together on either
//! backend, whatever order the service answers them in, and the rounds are the same.
//!
//! A feed read the Dispatch holds (Dispatch wire 7.4.4) is the one request the clock must move
//! for: it is answered once its wait passes. The scripted Dispatch looks at the virtual clock
//! for that, so such a read doesn't hold the clock. The service waits on the runtime's real
//! timer instead, which the virtual clock can't move: a run on the service fails at once if a
//! held read is in flight rather than count a wait that is only sometimes right.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use pubky_dispatch_client::clock::{Clock as _, TestClock};
use pubky_dispatch_harness::{Backend, World};

/// How long every request takes on the virtual clock, from the moment it is sent to its
/// answer: one round. 80 ms is the round trip of the mobile profile in Paykit spec 18.
pub const LATENCY_MS: u64 = 80;

/// The most virtual time one [`VirtualClock::run`] may take, counted from its start, before
/// it is taken for a loop that never settles: two hours. The longest scenario takes about
/// 22 minutes (`stale_peer_identity` in `cache_states.rs`: two 11 minute steps of the world's
/// clock and the requests around them), and the 10 minute idle window about 11. A future that
/// keeps arming timers with no request in flight moves the clock in one poll and never
/// yields, so no wall-time limit can stop it: this one fails it the same way on every run.
const MAX_RUN_MS: u64 = 2 * 60 * 60 * 1000;

/// The world's clock, with the timers waiting on it.
pub struct VirtualClock {
    clock: Arc<TestClock>,
    timers: Mutex<Timers>,
    /// The requests sent and not answered yet, held feed reads apart.
    answering: AtomicUsize,
    /// The feed reads sent that asked the Dispatch to hold them, not answered yet.
    held: AtomicUsize,
    /// The requests sent on tasks of their own, not answered yet: a part of `answering`.
    detached: AtomicUsize,
    /// The run waiting for a request's answer before it moves the clock.
    idle: Mutex<Option<Waker>>,
    /// The futures waiting for every request on a task of its own to be answered.
    settling: Mutex<Vec<Waker>>,
}

/// A request in flight ([`VirtualClock::in_flight`]), until it is dropped.
pub struct InFlight {
    clock: Arc<VirtualClock>,
    held: bool,
    detached: bool,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.clock.counter(self.held).fetch_sub(1, Ordering::SeqCst);
        if self.detached {
            self.clock.detached.fetch_sub(1, Ordering::SeqCst);
            for waiting in std::mem::take(&mut *lock(&self.clock.settling)) {
                waiting.wake();
            }
        }
        if let Some(run) = lock(&self.clock.idle).take() {
            run.wake();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Timers {
    next_id: u64,
    /// The timers not due yet, by ID: when each is due, and the waker of its last poll.
    waiting: BTreeMap<u64, (u64, Option<Waker>)>,
}

impl VirtualClock {
    /// The timers of `clock`, the world's clock.
    pub fn new(clock: Arc<TestClock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            timers: Mutex::new(Timers::default()),
            answering: AtomicUsize::new(0),
            held: AtomicUsize::new(0),
            detached: AtomicUsize::new(0),
            idle: Mutex::new(None),
            settling: Mutex::new(Vec::new()),
        })
    }

    /// The time now, in Unix milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Note a request sent, until the returned guard is dropped with its answer: a feed read
    /// the Dispatch may hold when `held`, any other request otherwise. While one that isn't
    /// held is in flight, the clock doesn't move.
    pub fn in_flight(self: &Arc<Self>, held: bool) -> InFlight {
        self.counter(held).fetch_add(1, Ordering::SeqCst);
        InFlight {
            clock: self.clone(),
            held,
            detached: false,
        }
    }

    /// Note a request sent on a task of its own, as [`VirtualClock::in_flight`] notes one
    /// that isn't held. Its task runs to the answer whether or not the caller still waits,
    /// so [`VirtualClock::detached_answered`] can wait for it.
    pub fn in_flight_detached(self: &Arc<Self>) -> InFlight {
        self.detached.fetch_add(1, Ordering::SeqCst);
        let mut in_flight = self.in_flight(false);
        in_flight.detached = true;
        in_flight
    }

    /// A future that resolves once every request sent on a task of its own has its answer,
    /// and so has reached its callee. Such a request needs no one to poll it, so the wait
    /// ends. It takes no virtual time: while such a request is being answered, the clock
    /// doesn't move ([`VirtualClock::run`]). Held feed reads and requests on their caller's
    /// task are not waited for: a held read may stay open on purpose, and a request on its
    /// caller's task moves only while the caller polls it.
    pub fn detached_answered(&self) -> impl Future<Output = ()> + '_ {
        std::future::poll_fn(move |cx| {
            if self.detached.load(Ordering::SeqCst) == 0 {
                return Poll::Ready(());
            }
            lock(&self.settling).push(cx.waker().clone());
            // Look again: an answer may have come before the waker was kept.
            if self.detached.load(Ordering::SeqCst) == 0 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
    }

    fn counter(&self, held: bool) -> &AtomicUsize {
        if held {
            &self.held
        } else {
            &self.answering
        }
    }

    /// A future that resolves once `ms` milliseconds have passed on the clock, counted from
    /// now. It waits as a timer from now, polled or not, until it resolves or is dropped.
    pub fn sleep(self: &Arc<Self>, ms: u64) -> Sleep {
        let due_ms = self.now_ms().saturating_add(ms);
        let mut timers = self.lock();
        let id = timers.next_id;
        timers.next_id += 1;
        timers.waiting.insert(id, (due_ms, None));
        Sleep {
            clock: self.clone(),
            id,
            due_ms,
        }
    }

    /// Run `future` to its end. Whenever a poll leaves it waiting, nothing woke it during
    /// that poll and no request is in flight but held feed reads, the world's clock moves to
    /// the earliest timer due ([`World::advance_ms`], which also lets the Dispatch answer the
    /// feed reads it holds), the timers due wake, and it is polled again. Otherwise it waits
    /// for an outside wake, as a future on the runtime does: the service's answer gives one,
    /// and the caller bounds the run in wall time for a future that gets none.
    ///
    /// # Panics
    ///
    /// On the service backend, when a feed read the Dispatch may hold is in flight: the
    /// service holds it on a real timer, which this clock can't move (see the module docs).
    /// And when moving the clock to the next timer would take the run past [`MAX_RUN_MS`]
    /// of virtual time since it started.
    pub async fn run<F: Future>(&self, world: &World, future: F) -> F::Output {
        let mut future = pin!(future);
        let started_ms = self.now_ms();
        std::future::poll_fn(|cx| loop {
            let woken = Arc::new(WokenFlag {
                outer: cx.waker().clone(),
                woken: AtomicBool::new(false),
            });
            let waker = Waker::from(woken.clone());
            if let Poll::Ready(output) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
                return Poll::Ready(output);
            }
            // Woken during its own poll, as a yield does: the runtime polls it again, and
            // other tasks run first.
            if woken.woken.load(Ordering::SeqCst) {
                return Poll::Pending;
            }
            assert!(
                world.backend() == Backend::Scripted || self.held.load(Ordering::SeqCst) == 0,
                "a feed read the service holds waits on a real timer, which the virtual clock \
                 can't move: such an action is counted on the scripted backend only"
            );
            // A request still being answered wakes the run when its answer comes, whether or
            // not the future is polling that request.
            *lock(&self.idle) = Some(cx.waker().clone());
            if self.answering.load(Ordering::SeqCst) > 0 {
                return Poll::Pending;
            }
            let Some(due_ms) = self.next_due_ms() else {
                return Poll::Pending;
            };
            let jump = due_ms.saturating_sub(self.now_ms());
            let ran_ms = due_ms.max(self.now_ms()).saturating_sub(started_ms);
            assert!(
                ran_ms <= MAX_RUN_MS,
                "the run would take {ran_ms} ms of virtual time, over the {MAX_RUN_MS} ms \
                 limit: it keeps arming timers and does not settle"
            );
            world.advance_ms(jump);
            self.wake_due();
        })
        .await
    }

    /// When the earliest timer waiting is due.
    fn next_due_ms(&self) -> Option<u64> {
        self.lock()
            .waiting
            .values()
            .map(|(due_ms, _)| *due_ms)
            .min()
    }

    /// Wake every timer due now, and stop tracking it: a timer due resolves at its next poll
    /// whether it is tracked or not, and one never polled again holds no time back.
    fn wake_due(&self) {
        let now = self.now_ms();
        let due: Vec<Option<Waker>> = {
            let mut timers = self.lock();
            let ids: Vec<u64> = timers
                .waiting
                .iter()
                .filter(|(_, (due_ms, _))| *due_ms <= now)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| timers.waiting.remove(&id))
                .map(|(_, waker)| waker)
                .collect()
        };
        for waker in due.into_iter().flatten() {
            waker.wake();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Timers> {
        lock(&self.timers)
    }
}

/// A timer on the [`VirtualClock`] ([`VirtualClock::sleep`]).
pub struct Sleep {
    clock: Arc<VirtualClock>,
    id: u64,
    due_ms: u64,
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.clock.now_ms() >= self.due_ms {
            self.clock.lock().waiting.remove(&self.id);
            return Poll::Ready(());
        }
        if let Some((_, waker)) = self.clock.lock().waiting.get_mut(&self.id) {
            *waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        self.clock.lock().waiting.remove(&self.id);
    }
}

/// A waker that notes it was used before it wakes the runtime's.
struct WokenFlag {
    outer: Waker,
    woken: AtomicBool,
}

impl Wake for WokenFlag {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::SeqCst);
        self.outer.wake_by_ref();
    }
}

/// Wait for `answer`, while `deadline` gives the clock a time to move to: a feed read the
/// Dispatch holds (Dispatch wire 7.4.4) waits on no timer of this clock, and is answered once
/// the clock passes its wait. Once `deadline` resolves, `answer` alone is polled.
pub async fn held_until<T>(deadline: Sleep, answer: impl Future<Output = T>) -> T {
    let mut answer = pin!(answer);
    let mut deadline = Some(deadline);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(output) = answer.as_mut().poll(cx) {
            return Poll::Ready(output);
        }
        if let Some(sleep) = deadline.as_mut() {
            if Pin::new(sleep).poll(cx).is_ready() {
                deadline = None;
            }
        }
        Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TestResult;

    fn scripted_world() -> TestResult<World> {
        Ok(World::start(pubky_dispatch_harness::Backend::Scripted)?
            .ok_or("the scripted world always starts")?)
    }

    #[tokio::test]
    async fn test_request_counts_clock_ends_sleeps_together_and_in_order() -> TestResult {
        let world = scripted_world()?;
        let clock = VirtualClock::new(world.clock().clone());
        let start = clock.now_ms();
        let ended = clock
            .run(&world, async {
                let (a, b) = (clock.sleep(LATENCY_MS), clock.sleep(LATENCY_MS));
                a.await;
                b.await;
                let together = clock.now_ms() - start;
                clock.sleep(LATENCY_MS).await;
                (together, clock.now_ms() - start)
            })
            .await;
        // Two sleeps armed together end together; the next starts after them.
        assert_eq!(ended, (LATENCY_MS, 2 * LATENCY_MS));
        Ok(())
    }

    #[tokio::test]
    async fn test_request_counts_clock_waits_for_a_request_in_flight() -> TestResult {
        let world = scripted_world()?;
        let clock = VirtualClock::new(world.clock().clone());
        let start = clock.now_ms();
        let in_flight = clock.in_flight(false);
        let answered_at = {
            let clock = clock.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let at = clock.now_ms();
                drop(in_flight);
                at
            })
        };
        // A timer is due, but the clock waits for the answer, which wakes the run.
        let run = clock.run(&world, clock.sleep(LATENCY_MS));
        tokio::time::timeout(std::time::Duration::from_secs(10), run).await?;
        assert_eq!(answered_at.await?, start);
        assert_eq!(clock.now_ms() - start, LATENCY_MS);
        Ok(())
    }

    #[tokio::test]
    async fn test_request_counts_clock_moves_past_a_held_feed_read() -> TestResult {
        let world = scripted_world()?;
        let clock = VirtualClock::new(world.clock().clone());
        let start = clock.now_ms();
        let held = clock.in_flight(true);
        clock.run(&world, clock.sleep(LATENCY_MS)).await;
        // The scripted Dispatch answers a held read once the clock passes its wait.
        assert_eq!(clock.now_ms() - start, LATENCY_MS);
        drop(held);
        Ok(())
    }

    #[tokio::test]
    async fn test_request_counts_clock_ignores_a_dropped_sleep() -> TestResult {
        let world = scripted_world()?;
        let clock = VirtualClock::new(world.clock().clone());
        let start = clock.now_ms();
        let passed = clock
            .run(&world, async {
                drop(clock.sleep(10 * LATENCY_MS));
                clock.sleep(LATENCY_MS).await;
                clock.now_ms() - start
            })
            .await;
        // A dropped timer holds no time: the clock moved to the one awaited only.
        assert_eq!(passed, LATENCY_MS);
        Ok(())
    }

    /// A run of a future that arms one timer after another forever never yields, so this
    /// test runs it on a thread of its own and waits for it in real time: a run the limit
    /// does not stop fails the test instead of hanging it.
    #[test]
    fn test_request_counts_clock_stops_a_run_that_never_settles() -> TestResult {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(|| -> TestResult {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    let world = scripted_world()?;
                    let clock = VirtualClock::new(world.clock().clone());
                    clock
                        .run(&world, async {
                            loop {
                                clock.sleep(LATENCY_MS).await;
                            }
                        })
                        .await;
                    Ok(())
                })
            });
            let message = match outcome {
                Ok(Ok(())) => "the run ended".to_owned(),
                Ok(Err(error)) => error.to_string(),
                Err(panic) => panic
                    .downcast_ref::<String>()
                    .cloned()
                    .unwrap_or_else(|| "a panic without a message".to_owned()),
            };
            let _ = sender.send(message);
        });
        let message = receiver.recv_timeout(std::time::Duration::from_secs(60))?;
        assert!(
            message.contains("ms limit: it keeps arming timers and does not settle"),
            "{message}"
        );
        Ok(())
    }
}
