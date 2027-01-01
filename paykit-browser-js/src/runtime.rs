//! What the wallet runs on, and the rules of a call into the host: its time limit, and the
//! refusal of a wallet call made from inside it.

use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::task::Poll;

use paykit_sdk::Timer;
use pubky_dispatch_client::transport::BoxFuture;

use crate::error::WalletError;

/// How long the wallet waits for the payment method's `pay`, in milliseconds. The call itself
/// goes on, and its answer is recorded when it comes.
pub const PAY_LIMIT_MS: u64 = 30_000;

/// How long the wallet waits for any other asynchronous call to the host, in milliseconds.
pub const HOST_CALL_LIMIT_MS: u64 = 10_000;

/// The worker's timer and its background tasks.
pub trait Runtime: Timer {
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
    let mut call = pin!(call);
    let mut limit = timer.sleep(limit_ms);
    poll_fn(|cx| {
        if let Poll::Ready(output) = call.as_mut().poll(cx) {
            return Poll::Ready(Some(output));
        }
        limit.as_mut().poll(cx).map(|()| None)
    })
    .await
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
