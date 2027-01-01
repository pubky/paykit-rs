//! What the wallet runs on, and the rules of a call into the host: its time limit, and the
//! refusal of a wallet call made from inside it.

use std::cell::Cell;
use std::future::{poll_fn, ready, Future};
use std::pin::pin;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use paykit_sdk::Timer;
use pubky_dispatch_client::transport::BoxFuture;

use crate::error::WalletError;

/// How long a call that pays waits for the payment method's `pay`, in milliseconds: in the
/// wallet while no other call waits for it, and then outside. The `pay` itself goes on, and its
/// answer is recorded when it comes.
pub const PAY_LIMIT_MS: u64 = 30_000;

/// How long the wallet waits for any other asynchronous call to the host, in milliseconds.
pub const HOST_CALL_LIMIT_MS: u64 = 10_000;

/// The worker's timer, its background tasks and a clock to measure a wait by.
pub trait Runtime: Timer {
    /// The milliseconds since some fixed moment. Unlike the wall clock it never goes back, also when
    /// the user or the system changes the time.
    fn monotonic_ms(&self) -> u64;

    /// Run `task` to its end, apart from whoever started it.
    fn spawn(&self, task: BoxFuture<'static, ()>);
}

/// The output of `call`, or `None` when it has none after `limit_ms`. An answer that is there at
/// the limit counts.
pub(crate) async fn within<T>(
    timer: &(impl Timer + ?Sized),
    limit_ms: u64,
    call: impl Future<Output = T>,
) -> Option<T> {
    before(&mut timer.sleep(limit_ms), call).await
}

/// As [`within`], for a `limit` that runs already.
pub(crate) async fn before<T>(
    limit: &mut BoxFuture<'static, ()>,
    call: impl Future<Output = T>,
) -> Option<T> {
    let mut call = pin!(call);
    poll_fn(|cx| {
        if let Poll::Ready(output) = call.as_mut().poll(cx) {
            return Poll::Ready(Some(output));
        }
        limit.as_mut().poll(cx).map(|()| None)
    })
    .await
}

/// A limit for [`before`] that counts from now. A timer may count from its first poll, as that of
/// the browser does, and [`before`] polls the limit only while the call has no output.
pub(crate) async fn started(
    timer: &(impl Timer + ?Sized),
    limit_ms: u64,
) -> BoxFuture<'static, ()> {
    let mut limit = timer.sleep(limit_ms);
    match poll_fn(|cx| Poll::Ready(limit.as_mut().poll(cx))).await {
        // A future that has ended must not be polled again.
        Poll::Ready(()) => Box::pin(ready(())),
        Poll::Pending => limit,
    }
}

/// Whether `limit` is over, without a wait for it. One that is must not be polled again.
pub(crate) async fn is_over(limit: &mut BoxFuture<'static, ()>) -> bool {
    poll_fn(|cx| Poll::Ready(limit.as_mut().poll(cx).is_ready())).await
}

/// Tells the wallet's call under way of something, for as long as it is set. One task waits for
/// it at a time, that of the call.
#[derive(Default)]
pub(crate) struct Signal(Mutex<(bool, Option<Waker>)>);

impl Signal {
    pub(crate) fn set(&self, set: bool) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = set;
        if let Some(waiting) = state.1.take_if(|_| set) {
            waiting.wake();
        }
    }

    /// Ready while it is set.
    pub(crate) fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 {
            return Poll::Ready(());
        }
        state.1 = Some(cx.waker().clone());
        Poll::Pending
    }
}

thread_local! {
    /// How many host callbacks this thread is inside.
    static CALLBACKS: Cell<u32> = const { Cell::new(0) };
}

/// Run `call`, which runs the host's code, so that a wallet call from inside it is refused
/// ([`refuse_reentry`]). It covers what the host does before it returns. What an asynchronous
/// callback does later is an ordinary call, which waits for its turn.
pub(crate) fn in_callback<T>(call: impl FnOnce() -> T) -> T {
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            CALLBACKS.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }
    CALLBACKS.with(|depth| depth.set(depth.get().saturating_add(1)));
    let _leave = Leave;
    call()
}

/// Refuse a wallet call made from inside a host callback.
///
/// # Errors
///
/// [`WalletError::Reentrant`].
pub(crate) fn refuse_reentry() -> Result<(), WalletError> {
    if CALLBACKS.with(Cell::get) > 0 {
        return Err(WalletError::Reentrant);
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
