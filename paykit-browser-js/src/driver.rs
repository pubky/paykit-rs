//! The one owner of a wallet in its worker ([`Driver`]).
//!
//! The SDK's `Paykit` takes one call at a time. The driver holds it, and runs the page's calls in
//! the order they were made. A read of the feed ends early when another call waits, and so does
//! the wait for the payment method's `pay`. When that answers after the wallet stopped waiting for
//! it, the answer is recorded through the same queue, in its turn (Paykit spec 7.2).
//!
//! What a call leaves to ask of other people's servers is asked by tasks beside the calls
//! (`peer_work`). They take their turns in the wallet while no call waits, and
//! before a read of the feed.
//!
//! A preview or a payment gives the wallet back while it asks its payee's servers
//! ([`Driver::preview`], [`Driver::pay`]).
//!
//! [`Driver::follow_feed`] waits on the feed without the wallet, and reads it as it shows something
//! ([`feed`](crate::feed)).
//!
//! Once the identity's signer removed the app, a call that needs its approval answers
//! `app_removed`, and the wallet can still be read ([`Driver::read`], [`Driver::tidy`]).

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};

use futures_channel::oneshot;
use paykit_sdk::{
    AttemptId, MessageDelivery, PayOutcome, PayeeLookUp, PayeeTurn, Paykit, Rail, RailOutcome,
    ReceiveSummary, Stage, WaitingCall, WaitingCalls, WasPaid,
};
use pubky_dispatch_client::transport::BoxFuture;

use crate::error::WalletError;
use crate::feed::dispatch_answers;
use crate::flights::{Answer, AppId, Flights, StillPaying, Wake};
use crate::method::HostRail;
use crate::own_dispatch::OwnDispatch;
use crate::payment::PaymentResult;
use crate::peer_work::{Peers, Tasks};
use crate::runtime::{before, refuse_reentry};

mod payee;
mod payments;
mod peers;
mod requests;

pub use peers::PeerOutcome;

/// The first wait before a late answer that couldn't be recorded is tried again, in
/// milliseconds, and the longest the wait grows to.
const SETTLE_RETRY_MS: u64 = 2_000;
const SETTLE_RETRY_CAP_MS: u64 = 60_000;

/// What the driver itself needs of the wallet it owns, which is a [`Paykit`] outside this
/// crate's tests.
pub trait Wallet: Send + 'static {
    /// The wallet's App ID.
    fn app_id(&self) -> [u8; 16];

    /// The identity of the wallet's user.
    fn identity(&self) -> [u8; 32];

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

    /// What became of the payment of an attempt ([`Paykit::payment_outcome`]), `None` when nothing
    /// is kept of it.
    fn payment_outcome(
        &self,
        attempt: AttemptId,
    ) -> BoxFuture<'_, Result<Option<PayOutcome>, WalletError>>;

    /// Run `call` up to what it has to ask of a payee's servers, or to its end
    /// ([`Paykit::payee_turn`]).
    fn payee_turn<T, F>(
        &mut self,
        look_up: PayeeLookUp,
        call: F,
    ) -> BoxFuture<'_, PayeeTurn<Result<T, WalletError>>>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Self) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static;

    /// Start a task for each request to other people's servers that is due and has none, and tell
    /// whoever waits for a message that was tried. It makes no request itself.
    fn start_peer_work<'a>(&'a mut self, peers: &'a Peers<Self>) -> BoxFuture<'a, ()>
    where
        Self: Sized;

    /// Whether a call saved a write that [`Self::send_kept`] can send now
    /// ([`Paykit::kept_to_send`]).
    fn kept_to_send(&self) -> bool;

    /// Send some of what calls saved ([`Paykit::send_kept`]). It can be dropped at any point.
    fn send_kept(&mut self) -> BoxFuture<'_, ()>;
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

    fn identity(&self) -> [u8; 32] {
        Paykit::identity(self)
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

    fn payment_outcome(
        &self,
        attempt: AttemptId,
    ) -> BoxFuture<'_, Result<Option<PayOutcome>, WalletError>> {
        Box::pin(async move { Ok(Paykit::payment_outcome(self, &attempt).await?) })
    }

    fn payee_turn<T, F>(
        &mut self,
        look_up: PayeeLookUp,
        call: F,
    ) -> BoxFuture<'_, PayeeTurn<Result<T, WalletError>>>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Self) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        Box::pin(Paykit::payee_turn(self, look_up, call))
    }

    fn start_peer_work<'a>(&'a mut self, peers: &'a Peers<Self>) -> BoxFuture<'a, ()> {
        Box::pin(peers.start(self))
    }

    fn kept_to_send(&self) -> bool {
        Paykit::kept_to_send(self)
    }

    fn send_kept(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // A failure is no call's: what stops the wallet is the next call's answer, and the
            // rest goes with a receive.
            let _ = Paykit::send_kept(self).await;
        })
    }
}

/// A call as the worker runs it. What it gives answers the caller.
type Job<W> = Box<dyn for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Tell> + Send>;

type Tell = Box<dyn FnOnce() + Send>;

enum Command<W> {
    Call(Job<W>),
    /// A read of the feed, which ends once anything but another read waits.
    ReadFeed(Job<W>),
    /// A turn of a task that asks other people's servers.
    PeerTurn(Job<W>),
    /// Record the late answers of the payment method.
    Settle,
}

/// A command in the queue. The count ends the feed read under way, and goes as the worker takes
/// the command. A feed read has none, so that one never ends another.
type Queued<W> = (Command<W>, Option<WaitingCall>);

struct State<W> {
    queue: VecDeque<Queued<W>>,
    /// The peer turns, which have a queue of their own: any call goes before them.
    turns: VecDeque<Queued<W>>,
    /// Wakes the worker, which waits for a command.
    worker: Option<Waker>,
    /// Set as the wallet closes: ends the feed read under way.
    closing: Option<WaitingCall>,
    /// Whoever waits until the wallet has closed, `None` once it has.
    closed: Option<Vec<oneshot::Sender<()>>>,
}

impl<W> State<W> {
    /// The next command but a peer turn that no feed read waits for. Before such a read go the
    /// turns that wait as its own comes: it would end for them, and the host's next read could
    /// come before them each time. One that comes later stays behind the calls after the read.
    fn next(&mut self) -> Option<Command<W>> {
        let (command, _) = match self.queue.pop_front()? {
            // They go first in the queue now, and the read behind them as any call.
            (Command::ReadFeed(read), waiting) if !self.turns.is_empty() => {
                self.turns.push_back((Command::Call(read), waiting));
                self.turns.append(&mut self.queue);
                std::mem::swap(&mut self.queue, &mut self.turns);
                self.queue.pop_front()?
            }
            first => first,
        };
        Some(command)
    }

    fn next_turn(&mut self) -> Option<Command<W>> {
        self.turns.pop_front().map(|(turn, _)| turn)
    }
}

/// What the driver, its worker and the peer tasks share.
pub(crate) struct Shared<W> {
    state: Mutex<State<W>>,
    /// The calls and the peer turns that wait for the wallet, but no read of the feed.
    waiting: WaitingCalls,
    rail: Arc<HostRail>,
    pub(crate) own_dispatch: Arc<OwnDispatch>,
    pub(crate) tasks: Arc<Tasks>,
}

impl<W> Shared<W> {
    fn state(&self) -> MutexGuard<'_, State<W>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue `command`, or leave it out if it is a settle and one is queued. One that isn't queued
    /// is dropped after the lock is released: what a job holds may close a wallet as it goes.
    fn push(&self, command: Command<W>) -> Result<(), WalletError> {
        let counts = !matches!(command, Command::ReadFeed(_));
        let waiting = counts.then(|| self.waiting.add());
        let settles = |command: &Command<W>| matches!(command, Command::Settle);
        let mut state = self.state();
        if state.closing.is_some() {
            return Err(WalletError::Closed);
        }
        if settles(&command) && state.queue.iter().any(|(queued, _)| settles(queued)) {
            return Ok(());
        }
        let queue = match command {
            Command::PeerTurn(_) => &mut state.turns,
            _ => &mut state.queue,
        };
        queue.push_back((command, waiting));
        self.rail.set_called(true);
        if let Some(worker) = state.worker.take() {
            worker.wake();
        }
        Ok(())
    }

    /// Queue a settle, unless one is queued.
    fn settle(&self) {
        // A wallet that has closed settles when it is opened again.
        let _ = self.push(Command::Settle);
    }

    /// Take no further call, answer those that wait, and end the tasks and whoever waits for
    /// them. The call under way goes on.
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
            (
                std::mem::take(&mut state.queue),
                std::mem::take(&mut state.turns),
            )
        };
        // A caller whose job is dropped finds the wallet closed.
        drop(refused);
        self.tasks.close();
        self.rail.closed();
    }

    /// The next command: one of the queue, a settle once `retry` is over, or else a peer turn.
    /// `None` once the wallet closes.
    async fn next(&self, retry: &mut Option<Retry>) -> Option<Command<W>> {
        let take = |state: &mut State<W>, next: fn(&mut State<W>) -> Option<Command<W>>| {
            let command = next(state)?;
            let called = !state.queue.is_empty() || !state.turns.is_empty();
            self.rail.set_called(called);
            Some(command)
        };
        poll_fn(|cx| {
            {
                let mut state = self.state();
                if state.closing.is_some() {
                    return Poll::Ready(None);
                }
                if let Some(command) = take(&mut state, State::next) {
                    return Poll::Ready(Some(command));
                }
                state.worker = Some(cx.waker().clone());
            }
            if let Some(retry) = retry {
                if retry.over.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Some(Command::Settle));
                }
            }
            match take(&mut self.state(), State::next_turn) {
                Some(turn) => Poll::Ready(Some(turn)),
                None => Poll::Pending,
            }
        })
        .await
    }
}

impl<W: Wallet> Shared<W> {
    /// Queue `call`, and give its answer.
    fn queue<T, F>(
        &self,
        call: F,
        command: fn(Job<W>) -> Command<W>,
    ) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let (answer, answered) = oneshot::channel();
        let job: Job<W> = Box::new(|wallet| {
            Box::pin(async move {
                let told = call(wallet).await;
                let tell: Tell = Box::new(|| {
                    // The caller may have gone.
                    let _ = answer.send(told);
                });
                tell
            })
        });
        let queued = refuse_reentry().and_then(|()| self.push(command(job)));
        async move {
            queued?;
            answered.await.map_err(|_| WalletError::Closed)?
        }
    }

    /// Run `call` in a turn of a peer task, and give its answer. It goes behind every call that
    /// waits, but before a read of the feed, and ends a read under way.
    pub(crate) fn turn<T, F>(&self, call: F) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.queue(
            |wallet| Box::pin(told_if_removed(wallet, call)),
            Command::PeerTurn,
        )
    }

    /// One turn of `call` ([`Wallet::payee_turn`]).
    fn payee_turn<T, F>(
        &self,
        look_up: PayeeLookUp,
        call: F,
    ) -> impl Future<Output = Result<PayeeTurn<T>, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.queue(
            |wallet| {
                Box::pin(if_approved(wallet, |wallet| {
                    Box::pin(async move {
                        Ok(match wallet.payee_turn(look_up, call).await {
                            PayeeTurn::Ask(ask) => PayeeTurn::Ask(ask),
                            PayeeTurn::Done(told) => PayeeTurn::Done(told?),
                        })
                    })
                }))
            },
            Command::Call,
        )
    }

    /// The turns of `call`, each queued as a call of its own, the first before this returns.
    /// Between two of them the payee's servers are asked, without the wallet.
    fn payee_turns<T, F>(
        self: &Arc<Self>,
        call: F,
    ) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        let shared = Arc::clone(self);
        let mut turn = shared.payee_turn(PayeeLookUp::default(), call.clone());
        async move {
            loop {
                match turn.await? {
                    PayeeTurn::Ask(ask) => {
                        let look_up = shared.tasks.unless_closed(ask.ask()).await?;
                        turn = shared.payee_turn(look_up, call.clone());
                    }
                    PayeeTurn::Done(told) => return Ok(told),
                }
            }
        }
    }

    /// What became of a payment the wallet `left` when it went on, in place of what its call told
    /// then. `None` while that stands: the method hasn't answered within the limit, or the wallet
    /// closed before it did.
    async fn later_outcome(&self, left: StillPaying) -> Option<PayOutcome> {
        let attempt = left.attempt;
        let paid = left.ended().await?;
        // It waits behind the settle that records the answer.
        let read = self.queue(move |wallet| wallet.payment_outcome(attempt), Command::Call);
        let recorded = read.await.ok().flatten();
        // The wallet may have closed, or not have recorded the answer yet. Neither takes back that
        // the method paid.
        let told_paid = |told: &PayOutcome| told.was_paid() == WasPaid::Yes;
        if paid && !recorded.as_ref().is_some_and(told_paid) {
            return Some(PayOutcome::paid_unreported(attempt));
        }
        recorded
    }

    /// As [`Driver::call`], for a read of the feed, which has to end soon once one of the calls it
    /// is given waits. It answers a removal found behind an error itself, as the SDK's receive does.
    pub(crate) fn read_feed<T, F>(
        &self,
        call: F,
    ) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W, WaitingCalls) -> BoxFuture<'a, Result<T, WalletError>>
            + Send
            + 'static,
    {
        let waiting = self.waiting.clone();
        self.queue(
            |wallet| {
                Box::pin(async move {
                    wallet.refuse_removed()?;
                    call(wallet, waiting).await
                })
            },
            Command::ReadFeed,
        )
    }
}

impl Shared<Paykit> {
    /// One read of the feed, which asks nothing first ([`Driver::receive`]).
    pub(crate) fn receive(
        &self,
    ) -> impl Future<Output = Result<ReceiveSummary, WalletError>> + Send {
        self.read_feed(|wallet, waiting| {
            Box::pin(async move { Ok(wallet.receive_until_called(&waiting).await?) })
        })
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
    pub(crate) shared: Arc<Shared<W>>,
}

impl<W: Wallet> Driver<W> {
    /// Own `wallet`, whose payment method is `rail` and whose transport is `own_dispatch`. Late
    /// answers kept from an earlier opening in this worker are recorded before the first call.
    ///
    /// `rail` must serve no other driver until this one has closed ([`HostRail`] says what goes
    /// wrong otherwise). With an `own_dispatch` that isn't the wallet's transport, the reads of the
    /// feed never learn that the Dispatch doesn't answer. Nothing here checks either.
    pub fn start(wallet: W, rail: Arc<HostRail>, own_dispatch: Arc<OwnDispatch>) -> Self {
        own_dispatch.belongs_to(&wallet.identity());
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                turns: VecDeque::new(),
                worker: None,
                closing: None,
                closed: Some(Vec::new()),
            }),
            waiting: WaitingCalls::default(),
            rail: Arc::clone(&rail),
            own_dispatch,
            tasks: Arc::new(Tasks::new(Arc::clone(rail.runtime()))),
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
        self.shared
            .queue(|wallet| Box::pin(if_approved(wallet, call)), Command::Call)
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
    /// Dispatch: listing the events that wait for an acknowledgement, and acknowledging them when
    /// [`Paykit::receive`] allows it. A removed app still stores and acknowledges its events.
    ///
    /// # Errors
    ///
    /// As [`Self::read`].
    pub fn tidy<T, F>(&self, call: F) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.shared.queue(
            |wallet| Box::pin(told_if_removed(wallet, call)),
            Command::Call,
        )
    }

    /// As [`Self::call`], for a call that may need something of a payee: the other calls go on while
    /// the payee's servers are asked. `call` runs anew after each time they were, in a turn of its
    /// own, and only its last turn writes ([`Paykit::payee_turn`]). So it must do the same each time,
    /// and call the wallet once. A preview goes through [`Self::preview`], and a payment through
    /// [`Self::pay`].
    ///
    /// A caller that drops the future while the payee is asked ends the call, with nothing written.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and [`WalletError::Closed`] also when the wallet closes while the payee is
    /// asked.
    pub fn with_payee<T, F>(&self, call: F) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        self.shared.payee_turns(call)
    }

    /// As [`Self::with_payee`], for a call that shows the user where a payment can be made to.
    ///
    /// # Errors
    ///
    /// As [`Self::with_payee`], and [`WalletError::PaymentMethodWithoutLookup`] as [`Self::pay`],
    /// so that the user approves no payment that is refused then.
    pub fn preview<T, F>(&self, call: F) -> impl Future<Output = Result<T, WalletError>> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<T, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        let shown = self
            .refuse_without_history()
            .map(|()| self.with_payee(call));
        async move { shown?.await }
    }

    /// As [`Self::with_payee`], for a call that makes a payment: it is refused for a method with no
    /// history, and waits for the method outside the queue too. `call` makes one payment, and gives
    /// what the SDK said of it. The SDK says which handoff is the attempt's first, whichever call
    /// makes it ([`RailPayment::first_handoff`](paykit_sdk::RailPayment::first_handoff)).
    ///
    /// The wallet waits for the method's `pay` only while no other call waits for the wallet. Then
    /// it goes on, `call` answers as for a `pay` past its limit, and this waits outside the wallet
    /// for the rest of the 30 seconds. If `pay` ends in that time, the outcome is the one the wallet
    /// has of the attempt once it had its turn to record the answer. A method that answered `Paid`
    /// is never told as pending or failed: what the wallet couldn't record yet is
    /// [`PayOutcome::PaidUnreported`]. The answer of `call` stands when `pay` takes longer, when the
    /// wallet closes first, and when `call` handed nothing off. Once the payment was handed off, a
    /// caller that drops the future cancels neither it nor its record.
    ///
    /// The refusal of a removed app is the payment's answer, as every refusal of the SDK is, and no
    /// error of this.
    ///
    /// # Errors
    ///
    /// As [`Self::with_payee`], but for `app_removed`, and
    /// [`WalletError::PaymentMethodWithoutLookup`].
    pub fn pay<F>(&self, call: F) -> impl Future<Output = Result<PaymentResult, WalletError>> + Send
    where
        F: for<'a> FnOnce(&'a mut W) -> BoxFuture<'a, Result<PaymentResult, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        let shared = Arc::clone(&self.shared);
        let rail = Arc::clone(&shared.rail);
        let told = self.refuse_without_history().map(|()| {
            shared.payee_turns(|wallet| {
                Box::pin(async move {
                    let told = call(wallet).await?;
                    Ok((told, rail.left_paying()))
                })
            })
        });
        async move {
            let (mut told, left) = match told?.await {
                Err(error) if error.is_app_removed() => return Ok(PaymentResult::refused(error)),
                told => told?,
            };
            if let Some(left) = left {
                if let Some(outcome) = shared.later_outcome(left).await {
                    told.outcome = Ok(outcome);
                }
            }
            Ok(told)
        }
    }

    /// Refuse a payment method that has no history: whether it made a payment couldn't be found out
    /// after a `pay` without an answer.
    fn refuse_without_history(&self) -> Result<(), WalletError> {
        if self.shared.rail.declaration().history {
            Ok(())
        } else {
            Err(WalletError::PaymentMethodWithoutLookup)
        }
    }

    /// Close the wallet: every call that waits answers [`WalletError::Closed`], and the call under
    /// way ends first, without waiting for the payment method or for more of the feed. The
    /// wallet and its store are released when the future ends. The requests to other people's
    /// servers end too: a message they didn't deliver stays queued, for the first
    /// [`Driver::flush`] after the next opening. A `pay` of the method runs on; its answer is kept
    /// for the wallet's next opening in this worker.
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
    /// After a request to the user's own Dispatch got no answer, it first asks whether the Dispatch
    /// answers again, and the other calls go on meanwhile. The read is queued only once it does, or to
    /// follow an account that was started again at another Dispatch or learn that the app was removed
    /// ([`Self::follow_feed`]). A caller that drops the future before that ends the call, with nothing
    /// read.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and [`WalletError::Closed`] also when the wallet closes while the Dispatch
    /// is asked. While that gives no answer, the error is that of a read without one.
    pub fn receive(&self) -> impl Future<Output = Result<ReceiveSummary, WalletError>> + Send {
        let shared = Arc::clone(&self.shared);
        let queued = refuse_reentry().map(|()| {
            let answers = shared.own_dispatch.unanswered().is_none();
            answers.then(|| shared.receive())
        });
        async move {
            if let Some(read) = queued? {
                return read.await;
            }
            let answers = shared.tasks.unless_closed(dispatch_answers(&shared));
            answers.await??;
            shared.receive().await
        }
    }

    /// Have every queued message tried once ([`Paykit::flush`]), and wait until each was, every
    /// send under way has ended, and so has every look-up of a sender whose message waits. After
    /// 20 seconds it waits for no further look-up, only for those under way. It doesn't wait for
    /// the message that asks a newly added contact to send again ([`Paykit::asks_new_contact`]).
    /// The other calls go on meanwhile, and the sends also when the caller drops the future.
    ///
    /// A message that couldn't be delivered is no error: it stays queued, and
    /// [`Paykit::message_delivery`] says so. "When to call `flush`" in the README says when.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and [`WalletError::Closed`] when the wallet closes meanwhile.
    pub fn flush(&self) -> impl Future<Output = Result<(), WalletError>> + Send {
        let tasks = Arc::clone(&self.shared.tasks);
        let waits = Arc::clone(&tasks);
        let flushed = self.call(|wallet| {
            Box::pin(async move {
                wallet.flush().await?;
                Ok(waits.tried(wallet.messages_to_send()))
            })
        });
        async move {
            let tried = flushed.await?;
            let sent = async {
                // It is dropped once they were tried.
                let _ = tried.await;
                tasks.finish().await;
            };
            tasks.unless_closed(sent).await
        }
    }

    /// Where the message `msg_id` stands ([`Paykit::message_delivery`]) once its try has ended, or
    /// at once if none is due or under way. It has no time limit of its own. The message goes also
    /// when the caller drops the future.
    ///
    /// # Errors
    ///
    /// As [`Self::read`], and [`WalletError::Closed`] when the wallet closes meanwhile.
    pub fn message_delivery_after_try(
        &self,
        msg_id: String,
    ) -> impl Future<Output = Result<Option<MessageDelivery>, WalletError>> + Send {
        let tasks = Arc::clone(&self.shared.tasks);
        let told = self.read(move |_| Box::pin(async move { Ok(tasks.delivery(msg_id)) }));
        async move { told.await?.await.map_err(|_| WalletError::Closed)? }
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

/// The next command ([`Shared::next`]). While there is none, the wallet sends what its calls
/// saved. Whatever comes ends that where it is, so nothing waits for a Dispatch that doesn't
/// answer, and it begins again after that.
async fn next<W: Wallet>(
    peers: &Peers<W>,
    wallet: &mut W,
    retry: &mut Option<Retry>,
) -> Option<Command<W>> {
    let mut next = pin!(peers.0.next(retry));
    while wallet.kept_to_send() {
        if let Some(command) = before(&mut wallet.send_kept(), next.as_mut()).await {
            return command;
        }
        wallet.start_peer_work(peers).await;
    }
    next.await
}

/// Run the wallet's commands in their order until it closes. The last parameter is dropped first,
/// so the wallet has released its store when `end` tells of it.
async fn work<W: Wallet>(end: End<W>, mut wallet: W) {
    let End { shared, app, .. } = &end;
    let rail = &shared.rail;
    let peers = Peers(Arc::clone(shared));
    let mut retry = None;
    // For the senders whom the load found a message of.
    wallet.start_peer_work(&peers).await;
    while let Some(command) = next(&peers, &mut wallet, &mut retry).await {
        let mut tell = None;
        match command {
            Command::Call(job) | Command::ReadFeed(job) | Command::PeerTurn(job) => {
                tell = Some(job(&mut wallet).await);
            }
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
        // A `pay` the turn left running is told only by a `Driver::pay`, which has taken it by
        // now. Otherwise nobody waits for it, so its limit ends here. Its answer is still recorded.
        drop(rail.left_paying());
        // After a command that failed too. Before its answer, so that a caller who then waits for
        // what it left to send finds the tasks.
        wallet.start_peer_work(&peers).await;
        if let Some(tell) = tell {
            tell();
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
