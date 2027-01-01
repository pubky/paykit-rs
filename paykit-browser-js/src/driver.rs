//! The one owner of a wallet in its worker ([`Driver`]).
//!
//! The SDK's `Paykit` takes one call at a time. The driver holds it, and runs the page's calls in
//! the order they were made. A read of the feed ends early when another call waits, and so does
//! the wait for the payment method's `pay`. When that answers after the wallet stopped waiting for
//! it, the answer is recorded through the same queue, in its turn (Paykit spec 7.2).
//!
//! Once the identity's signer removed the app, a call that needs its approval answers
//! `app_removed`, and the wallet can still be read ([`Driver::read`], [`Driver::tidy`]).

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};

use futures_channel::oneshot;
use paykit_sdk::{
    AttemptId, Paykit, Rail, RailOutcome, ReceiveSummary, Stage, WaitingCall, WaitingCalls,
};
use pubky_dispatch_client::transport::BoxFuture;

use crate::error::WalletError;
use crate::flights::{Answer, AppId, Flights, Wake};
use crate::method::HostRail;
use crate::runtime::refuse_reentry;

/// The first wait before a late answer that couldn't be recorded is tried again, in
/// milliseconds, and the longest the wait grows to.
const SETTLE_RETRY_MS: u64 = 2_000;
const SETTLE_RETRY_CAP_MS: u64 = 60_000;

/// What the driver itself needs of the wallet it owns, which is a [`Paykit`] outside this
/// crate's tests.
pub trait Wallet: Send + 'static {
    /// The wallet's App ID.
    fn app_id(&self) -> [u8; 16];

    /// Whether the wallet records no answer any more: its app was removed, or another copy of it
    /// took over.
    fn records_no_more(&self) -> bool;

    /// Refuse an app that is known to be removed ([`Paykit::refuse_removed`]).
    ///
    /// # Errors
    ///
    /// The refusal, with the code `app_removed`.
    fn refuse_removed(&self) -> Result<(), WalletError>;

    /// Find out whether the signer removed the app, after the Dispatch or its client no longer
    /// took it ([`Paykit::confirm_removed`]). [`Self::refuse_removed`] tells from then on.
    fn confirm_removed(&mut self) -> BoxFuture<'_, ()>;

    /// Bring every open payment up to date with the payment method.
    fn resume_payments(&mut self) -> BoxFuture<'_, Result<(), WalletError>>;

    /// What the journal holds of an attempt, `None` when it doesn't hold the attempt.
    fn journaled(&self, attempt: AttemptId) -> BoxFuture<'_, Result<Option<Entry>, WalletError>>;
}

/// What the journal says of an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The payment method reported the payment made, and its proof is kept.
    pub paid_by_method: bool,
    /// The attempt may still pay.
    pub open: bool,
}

impl Entry {
    /// Whether the journal holds what the method's late `answer` says.
    fn holds(&self, answer: &Answer) -> bool {
        match answer {
            Ok(RailOutcome::Paid(_)) => self.paid_by_method,
            _ => !self.open,
        }
    }
}

impl Wallet for Paykit {
    fn app_id(&self) -> [u8; 16] {
        Paykit::app_id(self)
    }

    fn records_no_more(&self) -> bool {
        self.app_removed() || self.paused().is_some()
    }

    fn refuse_removed(&self) -> Result<(), WalletError> {
        Ok(Paykit::refuse_removed(self)?)
    }

    fn confirm_removed(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // A mark that couldn't be kept stays owed: each refused call tries again.
            let _ = Paykit::confirm_removed(self).await;
        })
    }

    fn resume_payments(&mut self) -> BoxFuture<'_, Result<(), WalletError>> {
        Box::pin(async move {
            Paykit::resume_payments(self).await?;
            Ok(())
        })
    }

    fn journaled(&self, attempt: AttemptId) -> BoxFuture<'_, Result<Option<Entry>, WalletError>> {
        Box::pin(async move {
            let payment = self.payment(&attempt).await?;
            Ok(payment.map(|payment| Entry {
                paid_by_method: payment.paid_by_method,
                open: matches!(
                    payment.stage,
                    Stage::Recorded | Stage::Attempted | Stage::Paying
                ),
            }))
        })
    }
}

/// A call as the worker runs it. It answers its caller itself.
type Job<W> = Box<dyn for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, ()> + Send>;

enum Command<W> {
    Call(Job<W>),
    /// Record the late answers of the payment method.
    Settle,
}

/// A command in the queue. The count ends the feed read under way, and goes as the worker takes
/// the command. A feed read has none, so that one never ends another.
type Queued<W> = (Command<W>, Option<WaitingCall>);

struct State<W> {
    queue: VecDeque<Queued<W>>,
    /// Wakes the worker, which waits for a command.
    worker: Option<Waker>,
    /// Set as the wallet closes: ends the feed read under way.
    closing: Option<WaitingCall>,
    /// Whoever waits until the wallet has closed, `None` once it has.
    closed: Option<Vec<oneshot::Sender<()>>>,
}

struct Shared<W> {
    state: Mutex<State<W>>,
    /// The calls that wait for the wallet, except the reads of the feed.
    waiting: WaitingCalls,
    rail: Arc<HostRail>,
}

impl<W> Shared<W> {
    fn state(&self) -> MutexGuard<'_, State<W>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue `command`, or leave it out if it is a settle and one is queued. One that isn't queued
    /// is dropped after the lock is released: what a job holds may close a wallet as it goes.
    fn push(&self, command: Command<W>, waiting: Option<WaitingCall>) -> Result<(), WalletError> {
        let settles = |command: &Command<W>| matches!(command, Command::Settle);
        let mut state = self.state();
        if state.closing.is_some() {
            return Err(WalletError::Closed);
        }
        if settles(&command) && state.queue.iter().any(|(queued, _)| settles(queued)) {
            return Ok(());
        }
        state.queue.push_back((command, waiting));
        self.rail.set_called(true);
        if let Some(worker) = state.worker.take() {
            worker.wake();
        }
        Ok(())
    }

    /// Queue a settle, unless one is queued.
    fn settle(&self) {
        // A wallet that has closed settles when it is opened again.
        let _ = self.push(Command::Settle, Some(self.waiting.add()));
    }

    /// Take no further call, and answer those that wait. The call under way goes on.
    fn close(&self) {
        let refused = {
            let mut state = self.state();
            if state.closing.is_some() {
                return;
            }
            state.closing = Some(self.waiting.add());
            if let Some(worker) = state.worker.take() {
                worker.wake();
            }
            std::mem::take(&mut state.queue)
        };
        // A caller whose job is dropped finds the wallet closed.
        drop(refused);
        self.rail.closed();
    }

    /// The next command, a settle once `retry` is over, or `None` once the wallet closes.
    async fn next(&self, retry: &mut Option<Retry>) -> Option<Command<W>> {
        poll_fn(|cx| {
            {
                let mut state = self.state();
                if state.closing.is_some() {
                    return Poll::Ready(None);
                }
                if let Some((command, _)) = state.queue.pop_front() {
                    self.rail.set_called(!state.queue.is_empty());
                    return Poll::Ready(Some(command));
                }
                state.worker = Some(cx.waker().clone());
            }
            match retry {
                Some(retry) => retry.over.as_mut().poll(cx).map(|()| Some(Command::Settle)),
                None => Poll::Pending,
            }
        })
        .await
    }
}

impl<W: Wallet> Shared<W> {
    /// Queue `call`, and give its answer. One that `pays` needs a method with a history.
    fn queue<T, F>(
        &self,
        call: F,
        pays: bool,
        waiting: Option<WaitingCall>,
    ) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let (answer, answered) = oneshot::channel();
        let job: Job<W> = Box::new(|wallet| {
            Box::pin(async move {
                // The caller may have gone.
                let _ = answer.send(call(wallet).await);
            })
        });
        let admitted = if pays && !self.rail.declaration().history {
            Err(WalletError::PaymentMethodWithoutLookup)
        } else {
            refuse_reentry()
        };
        let queued = admitted.and_then(|()| self.push(Command::Call(job), waiting));
        async move {
            queued?;
            answered.await.map_err(|_| WalletError::Closed)?
        }
    }
}

/// Run `call`, which needs the signer's approval of the app: in an app known to be removed it
/// doesn't run, and answers the removal.
async fn if_approved<W, T, F>(wallet: &mut W, call: F) -> Result<T, WalletError>
where
    W: Wallet,
    F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>>,
{
    wallet.refuse_removed()?;
    told_if_removed(wallet, call).await
}

/// Run `call`, and answer the removal in place of an error by which the Dispatch or its client no
/// longer takes the app, if the signer removed it.
async fn told_if_removed<W, T, F>(wallet: &mut W, call: F) -> Result<T, WalletError>
where
    W: Wallet,
    F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>>,
{
    let told = call(wallet).await;
    if told.as_ref().is_err_and(WalletError::refuses_app) {
        wallet.confirm_removed().await;
        wallet.refuse_removed()?;
    }
    told
}

/// The wait before a settle is tried again.
struct Retry {
    over: BoxFuture<'static, ()>,
    wait_ms: u64,
}

/// The one owner of a wallet. Dropping it closes the wallet.
pub struct Driver<W: Wallet = Paykit> {
    shared: Arc<Shared<W>>,
}

impl<W: Wallet> Driver<W> {
    /// Own `wallet`, whose payment method is `rail`. Late answers kept from an earlier opening in
    /// this worker are recorded before the first call.
    ///
    /// `rail` must serve no other driver until this one has closed ([`HostRail`] says what goes
    /// wrong otherwise). Nothing here checks it.
    pub fn start(wallet: W, rail: Arc<HostRail>) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                worker: None,
                closing: None,
                closed: Some(Vec::new()),
            }),
            waiting: WaitingCalls::default(),
            rail: Arc::clone(&rail),
        });
        let app = wallet.app_id();
        let weak = Arc::downgrade(&shared);
        let wake: Wake = Arc::new(move || {
            if let Some(shared) = weak.upgrade() {
                shared.settle();
            }
        });
        rail.opened(app);
        rail.flights().open(app, Arc::clone(&wake));
        if !rail.flights().late_of(&app).is_empty() {
            shared.settle();
        }
        let end = End {
            shared: Arc::clone(&shared),
            app,
            wake,
        };
        rail.runtime().spawn(Box::pin(work(end, wallet)));
        Self { shared }
    }

    /// Run `call` on the wallet in its turn, and give its answer. The call is queued before this
    /// returns, and runs to its end also when the caller drops the future.
    ///
    /// This is for a call that needs the signer's approval of the app, as every call does that
    /// signs, sends or writes shared state. In a removed app it doesn't run. A call that makes a
    /// payment is a [`Self::pay`], and one that a removed app still makes is a [`Self::read`] or a
    /// [`Self::tidy`].
    ///
    /// # Errors
    ///
    /// The call's own; `app_removed` once the signer removed the app, also for the call that
    /// finds it out; [`WalletError::Reentrant`] from inside a host callback; and
    /// [`WalletError::Closed`] when the wallet closed before the call's turn.
    pub fn call<T, F>(&self, call: F) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let waiting = self.shared.waiting.add();
        self.shared.queue(
            |wallet| Box::pin(if_approved(wallet, call)),
            false,
            Some(waiting),
        )
    }

    /// As [`Self::call`], for a call that only reads what the wallet holds: it runs in a removed
    /// app too. It gets the wallet by a shared reference, so a call that changes the wallet doesn't
    /// compile here.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], but a removal only in place of an error by which the Dispatch or its
    /// client no longer takes the app.
    pub fn read<T, F>(&self, call: F) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.tidy(|wallet| call(wallet))
    }

    /// As [`Self::read`], for a call that changes only what this device holds, and nothing at the
    /// Dispatch: listing the events that wait for an acknowledgement, and acknowledging them. A
    /// removed app still stores and acknowledges its events.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn tidy<T, F>(&self, call: F) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let waiting = self.shared.waiting.add();
        self.shared.queue(
            |wallet| Box::pin(told_if_removed(wallet, call)),
            false,
            Some(waiting),
        )
    }

    /// As [`Self::call`], for a call that makes a payment: it is refused for a method with no
    /// history, and waits for the method outside the queue too. It doesn't decide what the method's
    /// answer means. The SDK says which handoff is the attempt's first, whichever call makes it
    /// ([`RailPayment::first_handoff`](paykit_sdk::RailPayment::first_handoff)).
    ///
    /// The wallet waits for the method's `pay` only while no other call waits for the wallet. Then
    /// it goes on, `call` answers as for a `pay` past its limit, and this waits outside the wallet
    /// for the rest of the 30 seconds. If `pay` ends in that time, `outcome` reads in its turn what
    /// became of the attempt it is given, after the wallet had its turn to record it, and what it
    /// gives is the answer in place of that of `call`. Its last argument says whether the method
    /// answered `Paid`: the journal may not show that yet, and the payment must not be told as
    /// failed then. The answer of `call` stands when `pay` takes longer, when the wallet closes
    /// first, when `outcome` gives `None`, and when `call` handed nothing off. A caller that drops
    /// the future cancels neither the payment nor its record.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and [`WalletError::PaymentMethodWithoutLookup`].
    pub fn pay<T, F, O>(
        &self,
        call: F,
        outcome: O,
    ) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
        O: for<'a> FnOnce(&'a mut W, AttemptId, bool) -> BoxFuture<'a, Option<T>> + Send + 'static,
    {
        let shared = Arc::clone(&self.shared);
        let rail = Arc::clone(&shared.rail);
        let told = shared.queue(
            |wallet| {
                Box::pin(async move {
                    // One that an earlier command left isn't this call's to tell.
                    drop(rail.left_paying());
                    let told = if_approved(wallet, call).await;
                    Ok((told, rail.left_paying()))
                })
            },
            true,
            Some(shared.waiting.add()),
        );
        async move {
            let (told, left) = told.await?;
            let Some(left) = left else {
                return told;
            };
            let attempt = left.attempt;
            let Some(paid) = left.ended().await else {
                return told;
            };
            let read = shared.queue(
                move |wallet| Box::pin(async move { Ok(outcome(wallet, attempt, paid).await) }),
                false,
                Some(shared.waiting.add()),
            );
            match read.await {
                Ok(Some(outcome)) => Ok(outcome),
                _ => told,
            }
        }
    }

    /// As [`Self::call`], for a read of the feed, which has to end soon once one of the calls it
    /// is given waits.
    fn read_feed<T, F>(&self, call: F) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W, WaitingCalls) -> BoxFuture<'a, Result<T, WalletError>>
            + Send
            + 'static,
    {
        let waiting = self.shared.waiting.clone();
        self.shared.queue(
            |wallet| Box::pin(if_approved(wallet, |wallet| call(wallet, waiting))),
            false,
            None,
        )
    }

    /// Close the wallet: every call that waits answers [`WalletError::Closed`], and the call under
    /// way ends first, without waiting for the payment method or for more of the feed. The
    /// wallet and its store are released when the future ends. A `pay` of the method runs on;
    /// its answer is kept for the wallet's next opening in this worker.
    ///
    /// # Errors
    ///
    /// [`WalletError::Reentrant`] from inside a host callback, which closes nothing.
    pub fn close(&self) -> impl Future<Output = Result<(), WalletError>> + Send {
        let closing = refuse_reentry().map(|()| {
            self.shared.close();
            let mut state = self.shared.state();
            state.closed.as_mut().map(|waiting| {
                let (told, closed) = oneshot::channel();
                waiting.push(told);
                closed
            })
        });
        async move {
            if let Some(closed) = closing? {
                let _ = closed.await;
            }
            Ok(())
        }
    }
}

impl Driver<Paykit> {
    /// Process one bounded read of the feed ([`Paykit::receive_until_called`]). While another
    /// call waits it ends after the message in hand, and the next one goes on from there.
    ///
    /// # Errors
    ///
    /// As [`Self::call`].
    pub fn receive(&self) -> impl Future<Output = Result<ReceiveSummary, WalletError>> + Send {
        self.read_feed(|wallet, waiting| {
            Box::pin(async move { Ok(wallet.receive_until_called(&waiting).await?) })
        })
    }
}

impl<W: Wallet> Drop for Driver<W> {
    fn drop(&mut self) {
        self.shared.close();
    }
}

/// Tells that the wallet has closed, once the worker's task is over, however it ended.
struct End<W> {
    shared: Arc<Shared<W>>,
    app: AppId,
    wake: Wake,
}

impl<W> Drop for End<W> {
    fn drop(&mut self) {
        self.shared.close();
        let flights = self.shared.rail.flights();
        flights.close(&self.app, &self.wake);
        let waiting = self.shared.state().closed.take();
        for closed in waiting.into_iter().flatten() {
            let _ = closed.send(());
        }
    }
}

/// Run the wallet's commands in their order until it closes. The last parameter is dropped first,
/// so the wallet has released its store when `end` tells of it.
async fn work<W: Wallet>(end: End<W>, mut wallet: W) {
    let End { shared, app, .. } = &end;
    let rail = &shared.rail;
    let mut retry = None;
    while let Some(command) = shared.next(&mut retry).await {
        match command {
            Command::Call(job) => job(&mut wallet).await,
            Command::Settle => {
                let wait_ms = retry.map_or(SETTLE_RETRY_MS, |retry: Retry| {
                    (retry.wait_ms * 2).min(SETTLE_RETRY_CAP_MS)
                });
                let settled = settle(&mut wallet, rail.flights(), app).await;
                retry = (!settled).then(|| Retry {
                    over: rail.runtime().sleep(wait_ms),
                    wait_ms,
                });
            }
        }
    }
}

/// Bring the wallet's payments up to date after a `pay` answered late: the SDK takes each kept
/// answer as the method's own ([`Rail::handoff_answer`]), and asks the method's history about the
/// rest. An answer is let go only once the journal holds what it says, or the payment went from
/// the journal. Returns whether there is nothing to try again. One whose payment the journal
/// lacks from the start stays kept with no retry: no resume records it.
async fn settle<W: Wallet>(wallet: &mut W, flights: &Flights, app: &AppId) -> bool {
    if wallet.records_no_more() {
        return true;
    }
    let mut kept = Vec::new();
    for attempt in flights.late_of(app) {
        match wallet.journaled(attempt).await {
            Ok(Some(_)) => kept.push(attempt),
            Ok(None) => {}
            Err(_) => return false,
        }
    }
    if wallet.resume_payments().await.is_err() {
        // The resume may be what found that the app was removed.
        return wallet.records_no_more();
    }
    let mut settled = true;
    for attempt in kept {
        let Some(answer) = flights.late(&attempt, app) else {
            continue;
        };
        match wallet.journaled(attempt).await {
            Ok(Some(entry)) if !entry.holds(&answer) => settled = false,
            Ok(_) => flights.recorded(&attempt),
            Err(_) => settled = false,
        }
    }
    settled
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
