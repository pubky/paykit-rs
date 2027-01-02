//! The loop that waits on the feed beside the wallet's calls ([`Driver::follow_feed`]).
//!
//! It takes a wait in a short turn of the wallet (`App::feed_wait`) and waits without it, so the
//! calls and the peer tasks go on while the Dispatch holds the wait. Once there is something to
//! read, it reads once, in the wallet's queue, and hands the host what the read gave. The Dispatch
//! client's [`WaitPace`] says how long it pauses, so no answer of the Dispatch makes it spin.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use paykit_sdk::{Paykit, ReceiveSummary};
use pubky_dispatch_client::app::{WaitPace, Woken, MAX_WAIT_SECONDS};
use pubky_dispatch_client::transport::BoxFuture;

use crate::driver::{Driver, Shared};
use crate::error::WalletError;
use crate::runtime::{before, is_over, refuse_reentry, Runtime};

/// What one read of the feed gave.
pub type FeedRead = Result<ReceiveSummary, WalletError>;

/// Why [`Driver::follow_feed`] ended, in a wallet that is still open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedEnd {
    /// The host's stop signal came.
    Stopped,
    /// The host didn't take what a read gave.
    NotTaken,
    /// Another loop follows the feed already, and this one read nothing. Each read goes to one loop
    /// only, and an acknowledgement covers every event before it, so with two the one could
    /// acknowledge what the other hasn't kept yet.
    AlreadyFollowed,
}

impl Driver<Paykit> {
    /// Read the feed now and then each time it shows something, and give what each read gave to
    /// `hand_over`, until `stop` ends. The other calls go on between the reads. One such loop runs
    /// at a time ([`FeedEnd::AlreadyFollowed`]), until its future has ended or is dropped.
    ///
    /// Each read is one [`Driver::receive`]. The next begins once the host took that one, which it
    /// says with `true`. A failed read is handed over too, and is tried again after a pause that
    /// grows from a second to a minute. The loop acknowledges nothing: the host does, as
    /// [`Paykit::receive`] says under "Acknowledging duty events", and until then
    /// [`Paykit::unacknowledged_events`] lists the events. That is also how the host finds those of a
    /// read that failed or that it didn't take, which it acknowledges only after a later read that
    /// succeeded.
    ///
    /// `stop` ends a wait or a pause at once, and so does closing the wallet. A read under way ends
    /// first, and is still handed over, but the loop then no longer waits for the host to take it: it
    /// calls `hand_over`, and drops the future it returns.
    /// Dropping the future ends a wait too, but loses the report of a read under way.
    ///
    /// # Errors
    ///
    /// [`WalletError::Closed`] once the wallet closes, and `app_removed` once the identity's signer
    /// removed the app. Neither is handed over. [`WalletError::Reentrant`] from inside a host
    /// callback, for a loop that then reads nothing.
    pub fn follow_feed<S, H, T>(
        &self,
        stop: S,
        hand_over: H,
    ) -> impl Future<Output = Result<FeedEnd, WalletError>> + Send
    where
        S: Future<Output = ()> + Send + 'static,
        H: FnMut(FeedRead) -> T + Send + 'static,
        T: Future<Output = bool> + Send + 'static,
    {
        let following =
            refuse_reentry().map(|()| follow(Arc::clone(&self.shared), stop, hand_over));
        async move { following?.await }
    }
}

async fn follow<S, H, T>(
    shared: Arc<Shared<Paykit>>,
    stop: S,
    mut hand_over: H,
) -> Result<FeedEnd, WalletError>
where
    S: Future<Output = ()> + Send + 'static,
    H: FnMut(FeedRead) -> T + Send + 'static,
    T: Future<Output = bool> + Send + 'static,
{
    let tasks = &shared.tasks;
    let Some(_following) = tasks.follow() else {
        return Ok(FeedEnd::AlreadyFollowed);
    };
    let mut closed = tasks.until_closed();
    let mut over: BoxFuture<'static, ()> = Box::pin(async move {
        before(&mut closed, stop).await;
    });
    let mut pace = WaitPace::new();
    while !is_over(&mut over).await {
        let read = shared.receive().await;
        if let Some(error) = read.as_ref().err().filter(|error| is_final(error)) {
            return Err(error.clone());
        }
        let failed = read.is_err();
        match before(&mut over, hand_over(read)).await {
            Some(true) => {}
            Some(false) => return Ok(FeedEnd::NotTaken),
            None => break,
        }
        let next = async {
            if failed {
                sleep(&*tasks.runtime, pace.after_failed_read()).await;
                return Ok(());
            }
            until_read_is_due(&shared, &mut pace).await
        };
        match before(&mut over, next).await {
            Some(due) => due?,
            None => break,
        }
    }
    if tasks.closed() {
        return Err(WalletError::Closed);
    }
    Ok(FeedEnd::Stopped)
}

/// Whether no later read can give anything else.
fn is_final(error: &WalletError) -> bool {
    error.is_app_removed() || matches!(error, WalletError::Closed)
}

/// Wait on the feed until the wallet should read it, and sleep the pause owed before that.
async fn until_read_is_due(
    shared: &Shared<Paykit>,
    pace: &mut WaitPace,
) -> Result<(), WalletError> {
    let runtime = &*shared.tasks.runtime;
    loop {
        // Taken as a read, which no other read ends for, and behind the peer turns that wait.
        let wait = shared.read_feed(|wallet, _| {
            Box::pin(async move {
                let wait = wallet.app().feed_wait(MAX_WAIT_SECONDS);
                Ok((wait, wallet.reads_on()))
            })
        });
        let (wait, reads_on) = wait.await?;
        let asked = wait.seconds();
        // One that asks the Dispatch nothing says itself what is next: a call made since the read
        // may have stopped the app.
        if reads_on && asked > 0 {
            return Ok(());
        }
        let since = runtime.monotonic_ms();
        let woken = wait.wait().await;
        let took = runtime.monotonic_ms().saturating_sub(since);
        if let Some(pause) = pace.after_wait(woken, asked, Duration::from_millis(took)) {
            sleep(runtime, pause).await;
        }
        if woken != Woken::Quiet {
            return Ok(());
        }
    }
}

async fn sleep(runtime: &dyn Runtime, pause: Duration) {
    let ms = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX);
    runtime.sleep(ms).await;
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
