//! The loop that waits on the feed beside the wallet's calls ([`Driver::follow_feed`]).
//!
//! It takes a wait in a short turn of the wallet (`App::feed_wait`) and waits without it, so the
//! calls and the peer tasks go on while the Dispatch holds the wait. Once there is something to
//! read, it reads once, in the wallet's queue, and hands the host what the read gave. The Dispatch
//! client's [`WaitPace`] says how long it pauses, so no answer of the Dispatch makes it spin.
//!
//! A read holds the wallet until the Dispatch answers, or until the time limit of each request it
//! makes in turn: it can ask for the deny list before the feed. So after a request without an answer
//! ([`OwnDispatch`](crate::own_dispatch::OwnDispatch)) the loop first asks, without the wallet,
//! whether the Dispatch answers again. So does [`Driver::receive`].

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use paykit_sdk::{Paykit, ReceiveSummary};
use pubky_dispatch_client::app::{AppError, WaitPace, Woken, MAX_WAIT_SECONDS};
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::json::parse_json;
use pubky_dispatch_core::records::{IdentityDoc, IDENTITY_PATH};

use crate::driver::{Driver, Shared};
use crate::error::WalletError;
use crate::own_dispatch::Held;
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
    /// After a request to the user's own Dispatch got no answer, the loop first asks whether it
    /// answers again, which holds up no other call. While it doesn't, the loop hands over the error
    /// that a read would end in, and tries again after the same pauses. If the account was started
    /// again at another Dispatch, or the signer removed the app, the loop finds that out at the
    /// Homeserver, where it looks at most every ten minutes, and goes on there or ends.
    ///
    /// `stop` ends a wait, that question or a pause at once, and so does closing the wallet. A read
    /// under way ends first, and is still handed over, but the loop then no longer waits for the host
    /// to take it: it calls `hand_over`, and drops the future it returns.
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
    while let Some(answers) = before(&mut over, dispatch_answers(&shared)).await {
        // The end may have come with the answer.
        if is_over(&mut over).await {
            break;
        }
        let read = match answers {
            Ok(()) => shared.receive().await,
            Err(error) => Err(error),
        };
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

/// After a request without an answer, ask the wallet's Dispatch for the feed while the wallet is free
/// for other calls: the error of the request when it got no answer either. What an answer says isn't
/// used.
///
/// It keeps no read from what that does without this answer. An app whose reads wait for something
/// else, as a paused one's do, asks nothing. An account that is at a later generation needs no answer
/// of the Dispatch it left (Dispatch spec 12.5, 12.6), and a removed app learns of its removal from
/// the own `identity.json` (Dispatch spec 12.2). So after a question without an answer it looks for
/// that document at the Homeserver, at most every ten minutes, as the Dispatch client does in a read.
///
/// Once it found one of the two, it looks no more, and lets reads go on until the wallet holds that
/// document: two at once, which mostly is what the client needs to take it, and then one every three
/// minutes. Each that doesn't take it holds the wallet until the time limits of its requests. That
/// happens while the client can't read the document, and for up to ten minutes after the client looked
/// for it itself, as it does for a payment.
pub(crate) async fn dispatch_answers(shared: &Shared<Paykit>) -> Result<(), WalletError> {
    let dispatch = &shared.own_dispatch;
    if dispatch.unanswered().is_none() {
        return Ok(());
    }
    // Taken as a read, as the loop's waits are.
    let asked = shared.read_feed(|wallet, _| {
        Box::pin(async move {
            let mut wait = wallet.app().feed_wait(0);
            if wait.seconds() == 0 {
                // A failed call left state to load again, without which there is no wait. While
                // that fails, the read says why.
                let _ = wallet.app_mut().pending_duty_events().await;
                wait = wallet.app().feed_wait(0);
            }
            let held = Held {
                app: wallet.app_id(),
                doc: wallet.app().own_identity().clone(),
            };
            Ok((wait, held, wallet.app().homeserver_reader()))
        })
    });
    let (wait, held, files) = asked.await?;
    if wait.seconds() == 0 {
        return Ok(());
    }
    let woken = wait.wait().await;
    let (Woken::ReadNow, Some(error)) = (woken, dispatch.unanswered()) else {
        return Ok(());
    };
    let runtime = &shared.tasks.runtime;
    if dispatch.look_due(&held, runtime.monotonic_ms()) {
        let identity = held.doc.identity();
        let published = files.get(identity, IDENTITY_PATH.into(), None).await;
        dispatch.found(published.ok().flatten().and_then(|file| {
            let signed = parse_json(&file).ok()?;
            IdentityDoc::verify(&signed, &identity).ok()
        }));
    }
    if dispatch.reads_on(&held, runtime.monotonic_ms()) {
        return Ok(());
    }
    Err(AppError::Transport(error).into())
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
