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

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use pubky_dispatch_client::clock::{Clock as _, TestClock};
use pubky_dispatch_harness::World;

/// How long every request takes on the virtual clock, from the moment it is sent to its
/// answer: one round. 80 ms is the round trip of the mobile profile in Paykit spec 18.
pub const LATENCY_MS: u64 = 80;

/// The longest a run may move the clock in one go before it is taken for a loop that never
/// settles: a day.
const MAX_JUMP_MS: u64 = 24 * 60 * 60 * 1000;

/// The world's clock, with the timers waiting on it.
pub struct VirtualClock {
    clock: Arc<TestClock>,
    timers: Mutex<Timers>,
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
        })
    }

    /// The time now, in Unix milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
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

    /// Run `future` to its end. Whenever a poll leaves it waiting and nothing woke it during
    /// that poll, the world's clock moves to the earliest timer due ([`World::advance_ms`],
    /// which also lets the Dispatch answer the feed reads it holds), the timers due wake, and
    /// it is polled again. With no timer waiting it waits for an outside wake, as a future on
    /// the runtime does: the scripted backend makes none, so the caller bounds the run in
    /// wall time.
    pub async fn run<F: Future>(&self, world: &World, future: F) -> F::Output {
        let mut future = pin!(future);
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
            let Some(due_ms) = self.next_due_ms() else {
                return Poll::Pending;
            };
            let jump = due_ms.saturating_sub(self.now_ms());
            assert!(
                jump <= MAX_JUMP_MS,
                "the run waits {jump} ms for its next timer: it does not settle"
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
        self.timers.lock().unwrap_or_else(PoisonError::into_inner)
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
}
