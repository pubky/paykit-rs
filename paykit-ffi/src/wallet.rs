use crate::flights::{Answer, AppId, Flights, StillPaying, Wake};
use crate::own_dispatch::OwnDispatch;
use crate::runtime::{self, on_heap};
use crate::senders::{Senders, Turns};
use crate::{
    fixed, MethodOutcome, PaymentDecision, PaymentOutcome, PaymentResult, WalletError, WalletHost,
};
use paykit_lib::AttemptId;
use paykit_sdk::{
    AppEnv, HistoryWork, PayeeLookUp, PayeeTurn, Paykit, PaykitError, PaykitProtocol, PaymentView,
    Stage, WaitingCall, WaitingCalls,
};
use pubky_dispatch_client::app::{
    AppError, HistoryHomeserver, LeaveMode, LeaveReport, Protocol, ProtocolSet, Refusal,
    UserConfirmed,
};
use pubky_dispatch_client::store::StoreHandle;
use pubky_dispatch_client::transport::BoxFuture;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch, Mutex, Notify};

/// One wallet command: it runs on the wallet's worker with the SDK value to itself and sends
/// its own answer.
pub(crate) type Job = Box<dyn for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, ()> + Send>;

pub(crate) enum Command {
    Run(Job),
    /// [`Command::Run`] for a call that can wait: the short turns of a send somebody waits for go
    /// before it, unless another command waits too ([`Calls::first`]). Only for a call that
    /// a message sent sooner takes nothing from: one that saves contacts, a flush, or a read. One
    /// that takes back a message, blocks, pays, or changes what the wallet holds is a
    /// [`Command::Run`].
    CanWait(Job),
    /// Resume the payments, to record the late answers kept for this wallet.
    Settle,
    Shutdown(oneshot::Sender<Result<(), WalletError>>),
    /// Leave the identity, then stop.
    Leave,
    /// Read the feed until a call waits. This is the one command that ends no other read.
    Receive(Job),
    /// Hand the SDK value to a test and wait for it to come back.
    #[cfg(test)]
    Lend(oneshot::Sender<Paykit>, oneshot::Receiver<Paykit>),
}

/// The commands sent to the wallet's worker, and which of its calls wait.
struct Commands {
    queue: mpsc::UnboundedSender<Waiting>,
    calls: Calls,
}

/// Who waits for the wallet's worker: whatever is queued for it holds its count until the
/// worker takes it.
#[derive(Clone, Default)]
pub(crate) struct Calls {
    /// The calls and the turns of the sends. While one waits, the read under way ends after the
    /// message in hand ([`Paykit::receive_until_called`]).
    waiting: WaitingCalls,
    /// The reads of the feed. As the others, one that waits ends the wait for a payment method
    /// ([`called`]).
    reads: WaitingCalls,
    /// All but those that can wait ([`Command::CanWait`]). While one waits, such as a payment, no
    /// turn of the sends goes before a call.
    pub(crate) first: WaitingCalls,
    /// Those of the calls that save their own write at once, without an answer of the Dispatch:
    /// the first try of a new request gives way to one ([`Paykit::requests_give_way_to`]).
    pub(crate) saving: WaitingCalls,
    /// Told when the host no longer waits for a new request's first try
    /// ([`NativeWallet::stop_waiting_for_first_try`]).
    first_try: Arc<Notify>,
    /// Who hears that the host no longer waits for the Dispatch
    /// ([`NativeWallet::stop_waiting_for_dispatch`]).
    ends: Arc<Ends>,
    /// Told of each new count.
    added: Arc<Notify>,
}

/// The waits that [`NativeWallet::stop_waiting_for_dispatch`] can end. It ends those of the first
/// kind that anything waits for.
#[derive(Default)]
pub(crate) struct Ends {
    /// For the record of a payment that the method has answered ([`NativeWallet::later_outcome`]).
    recorded: watch::Sender<()>,
    /// Of the call under way in the wallet. Held while one is told and while a wait begins, so a
    /// call that takes its turn just then hears it either way.
    call: std::sync::Mutex<UnderWay>,
    /// Counts that call from the moment the host ends it ([`Paykit::calls_give_way_to`]), so it
    /// writes nothing after that, however busy it was.
    ended: WaitingCalls,
    /// Of the calls between two turns there: they have written nothing. A receiver keeps what it
    /// was told until the call looks.
    between: watch::Sender<()>,
    /// Of those that wait for a server meanwhile ([`Ends::unless_ended`]), told alone while the
    /// wallet only reads what it holds: no server keeps the others from their turn then.
    outside: watch::Sender<()>,
}

/// The call under way in the wallet, as far as it decides what the host ends.
#[derive(Default)]
enum UnderWay {
    /// None, or one the host can't end.
    #[default]
    None,
    /// One that asks no server ([`NativeWallet::tidy_wallet`]).
    Reads,
    /// One the host can end ([`endable`]).
    Waits,
    Ended {
        _counted: WaitingCall,
    },
}

impl Ends {
    /// Listen for `end`, one of these. Never while one is told, so a wait that begins just then
    /// isn't ended in place of one that comes first.
    fn listen(&self, end: &watch::Sender<()>) -> watch::Receiver<()> {
        let _telling = lock(&self.call);
        end.subscribe()
    }

    /// A call the host can end is under way, until what this returns is dropped. `None` for one it
    /// ended at `stop` before: that one never begins, and takes no end meant for another call.
    fn begin(&self, stop: Option<&watch::Receiver<()>>) -> Option<Marked<'_>> {
        let mut call = lock(&self.call);
        if stop.is_some_and(was_told) {
            return None;
        }
        *call = UnderWay::Waits;
        Some(Marked(self))
    }

    /// A call that asks no server is under way, until what this returns is dropped.
    fn read(&self) -> Marked<'_> {
        *lock(&self.call) = UnderWay::Reads;
        Marked(self)
    }

    fn tell(&self) {
        let mut call = lock(&self.call);
        // Sending fails where nothing waits.
        if self.recorded.send(()).is_ok() {
            return;
        }
        match *call {
            UnderWay::None => drop(self.between.send(())),
            UnderWay::Reads => drop(self.outside.send(())),
            UnderWay::Waits => {
                *call = UnderWay::Ended {
                    _counted: self.ended.add(),
                };
            }
            UnderWay::Ended { .. } => {}
        }
    }

    /// The answer of `work`, which waits for a server while the wallet is free and writes nothing,
    /// unless the host ends the call at `stop`. It hears that also while the wallet only reads what
    /// it holds, and also where the answer comes at that moment. From then on the call waits for
    /// its turn alone.
    pub(crate) async fn unless_ended<T>(
        &self,
        stop: Option<&mut watch::Receiver<()>>,
        work: impl Future<Output = Result<T, WalletError>>,
    ) -> Result<T, WalletError> {
        let Some(stop) = stop else {
            return work.await;
        };
        let mut outside = self.listen(&self.outside);
        let answer = tokio::select! {
            // Ended before this, it never begins.
            biased;
            () = told(Some(&mut *stop)) => None,
            () = told(Some(&mut outside)) => None,
            answer = work => Some(answer),
        };
        match answer {
            Some(answer) if !was_told(stop) && !was_told(&outside) => answer,
            _ => Err(WalletError::wait_ended()),
        }
    }
}

/// Held while the call under way is marked as such.
struct Marked<'a>(&'a Ends);

impl Marked<'_> {
    /// Whether the host ended the call, which returned.
    fn ended(self) -> bool {
        matches!(
            std::mem::take(&mut *lock(&self.0.call)),
            UnderWay::Ended { .. }
        )
    }
}

impl Drop for Marked<'_> {
    fn drop(&mut self) {
        *lock(&self.0.call) = UnderWay::None;
    }
}

/// What ends a call between its turns, held over all of them, and whether an answer of it lacks one
/// of the Dispatch's ([`endable`]).
type Stop<T> = (watch::Receiver<()>, fn(&T) -> bool);

impl Calls {
    pub(crate) fn add(&self) -> WaitingCall {
        self.count(&self.waiting)
    }

    fn count(&self, calls: &WaitingCalls) -> WaitingCall {
        let waiting = calls.add();
        self.added.notify_one();
        waiting
    }

    /// Ends once something waits for the worker, which alone waits here.
    async fn any(&self) {
        while !self.waiting.any() && !self.reads.any() {
            self.added.notified().await;
        }
    }
}

/// A command in the queue. The worker drops the counts as it takes the command, and a closed
/// wallet as it drops the queue.
type Waiting = (Command, Vec<WaitingCall>);

impl Commands {
    fn send(&self, command: Command) -> Result<(), WalletError> {
        let calls = &self.calls;
        let mut waiting = Vec::with_capacity(2);
        if !matches!(command, Command::CanWait(_)) {
            waiting.push(calls.first.add());
        }
        waiting.push(match command {
            Command::Receive(_) => calls.count(&calls.reads),
            _ => calls.add(),
        });
        self.queue
            .send((command, waiting))
            .map_err(|_| WalletError::Closed)
    }
}

/// When the newest record read of each app was signed, and the hash of its body, by identity
/// and App ID.
type SeenRecords = HashMap<([u8; 32], [u8; 16]), (u64, [u8; 32])>;

/// One open, exclusively owned Paykit wallet.
///
/// The wallet's worker, a task on the bindings' runtime, owns the SDK value and runs one
/// call at a time in the order the calls arrive. A host thread only waits for the answer.
/// A host that stops waiting (a cancelled coroutine, a dropped future) stops only its wait:
/// the call runs to its end, and its effect is in the store for the next read. Only a call
/// that still waits for a payee's servers, before it wrote anything, ends there, and one for
/// many contacts ([`NativeWallet::keep_peers`]) ends after the turn under way.
///
/// A payment doesn't hold up the other calls while the host's `pay` runs: once one waits, the
/// wallet goes on, and the payment's own call waits for `pay` beside it.
///
/// A call queues its messages, and each contact's go on their own, so a contact that can't be
/// reached holds up neither the call nor a message to another ([`NativeWallet::flush`]). A
/// message the host waits for ([`NativeWallet::message_delivery_after_try`]) goes on between two
/// calls that can wait, such as those that save contacts. A preview or a payment asks the
/// payee's servers while the worker is free for other calls.
#[derive(uniffi::Object)]
pub struct NativeWallet {
    /// Fixed while the wallet is open, so read once, at the opening.
    app_id: AppId,
    pub(crate) identity: [u8; 32],
    commands: Commands,
    /// When the worker stops whatever it is doing, once the user signs out.
    pub(crate) leave_by: watch::Sender<Option<Instant>>,
    /// Set once the wallet was asked to leave or to shut down, or its worker exited: its sends
    /// end then, and what they would have sent stays queued.
    pub(crate) closing: Arc<watch::Sender<bool>>,
    pub(crate) senders: Senders,
    /// How the leave ended, set once the worker has stopped and released the store.
    pub(crate) left: watch::Receiver<Option<LeaveOutcome>>,
    rail: Arc<crate::HostRail>,
    pub(crate) pace: Arc<Mutex<pubky_dispatch_client::app::WaitPace>>,
    /// The transport of the host this wallet was opened with.
    pub(crate) transport: Arc<OwnDispatch>,
    /// The Homeserver of that host.
    pub(crate) home: Arc<dyn HistoryHomeserver>,
    /// What [`NativeWallet::update_history`] goes on with, serialized across concurrent callers.
    pub(crate) history: tokio::sync::Mutex<Option<HistoryWork>>,
    /// The turns of the push calls.
    pub(crate) push_turns: crate::push::PushTurns,
    /// Which addresses that host contacts for another party's URL.
    pub(crate) relays: crate::relay::Relays,
    /// The app records of swap providers read while the wallet is open: one older than those isn't
    /// used (Dispatch spec 4.2).
    pub(crate) swap_records_seen: std::sync::Mutex<SeenRecords>,
    #[cfg(test)]
    worker: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl NativeWallet {
    pub(crate) fn opened(
        mut app: Paykit,
        rail: Arc<crate::HostRail>,
        transport: Arc<OwnDispatch>,
        home: Arc<dyn HistoryHomeserver>,
        relays: crate::relay::Relays,
        ownership: Option<Arc<crate::LeaseOwner>>,
    ) -> Result<Arc<Self>, WalletError> {
        let (commands, queue) = mpsc::unbounded_channel();
        let calls = Calls::default();
        app.requests_give_way_to(&calls.saving);
        app.calls_give_way_to(&calls.ends.ended);
        let (leave_by, cut) = watch::channel(None);
        let (outcome, left) = watch::channel(None);
        let flights = rail.flights().clone();
        let own = (commands.downgrade(), calls.clone());
        let closing = Arc::new(watch::Sender::new(false));
        let (senders, turns) = Senders::new(closing.subscribe(), calls.clone());
        let work_senders = senders.clone();
        let work_closing = Arc::downgrade(&closing);
        let (app_id, identity) = (app.app_id(), app.identity());
        let _ = transport.own.set(identity);
        let current = Current {
            app: app_id,
            calls: calls.clone(),
            closing: closing.subscribe(),
        };
        let worker = runtime::spawn(async move {
            let _close = WorkerClose {
                closing: work_closing.clone(),
                senders: work_senders.clone(),
            };
            let queues = (queue, turns);
            let work = work(
                app,
                flights,
                own,
                queues,
                work_closing,
                work_senders,
                cut,
                ownership,
            );
            if let Some(ended) = CURRENT.scope(current, work).await {
                outcome.send_replace(Some(ended));
            }
        })?;
        #[cfg(not(test))]
        drop(worker);
        Ok(Arc::new(Self {
            app_id,
            identity,
            commands: Commands {
                queue: commands,
                calls,
            },
            leave_by,
            closing,
            senders,
            left,
            rail,
            pace: Arc::default(),
            transport,
            home,
            history: tokio::sync::Mutex::new(None),
            push_turns: Arc::default(),
            relays,
            swap_records_seen: Default::default(),
            #[cfg(test)]
            worker: std::sync::Mutex::new(Some(worker)),
        }))
    }

    /// The rail of the host this wallet was opened with.
    pub(crate) fn rail(&self) -> Arc<crate::HostRail> {
        self.rail.clone()
    }

    /// Run `call` on the wallet's worker and wait for its answer. The call runs to its end
    /// whether or not the caller still waits. In a removed app it doesn't run: it answers
    /// `app_removed` (`Paykit::refuse_removed`), as does a call the Dispatch or its client
    /// refused because the signer removed this app (`Paykit::confirm_removed`), also one made
    /// on the client itself. A call that needs no approval is a [`Self::tidy_wallet`].
    pub(crate) async fn with_wallet<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.run(call, true).await
    }

    /// [`Self::with_wallet`] for a call that can wait ([`Command::CanWait`]).
    pub(crate) async fn with_wallet_behind_sends<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.queue(call, true, Command::CanWait).await
    }

    /// [`Self::with_wallet`] for a call that saves its own write at once: it doesn't wait for the
    /// answer to a new request's first try.
    pub(crate) async fn save_with_wallet<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let waiting = self.commands.calls.saving.add();
        self.with_wallet(move |app| {
            drop(waiting);
            call(app)
        })
        .await
    }

    /// [`Self::with_wallet`] for a call that may need something of a payee: the call runs anew
    /// after each time their servers were asked, which the worker doesn't wait for, and only
    /// its last turn writes ([`Paykit::payee_turn`]).
    pub(crate) async fn with_payee<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        self.with_payee_until(None, call).await
    }

    /// [`Self::with_payee`] for a call that the host can end, as [`endable`] says. What ends it
    /// counts over all its turns: it begins no other one, and asks no server of the payee's.
    pub(crate) async fn endable_with_payee<T, F>(
        &self,
        unanswered: fn(&T) -> bool,
        call: F,
    ) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        let ends = &self.commands.calls.ends;
        let stop = ends.listen(&ends.between);
        self.with_payee_until(Some((stop, unanswered)), call).await
    }

    async fn with_payee_until<T, F>(&self, stop: Option<Stop<T>>, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        let (mut stop, unanswered) = stop.unzip();
        let mut look_up = PayeeLookUp::default();
        loop {
            let (call, stopped) = (call.clone(), stop.clone());
            let own = self.transport.clone();
            let begun = Arc::new(AtomicBool::new(false));
            let begins = begun.clone();
            let mut turn = on_heap(|| {
                self.with_wallet(move |app| {
                    Box::pin(async move {
                        let turn = async {
                            begins.store(true, Ordering::Release);
                            match app.payee_turn(look_up, call).await {
                                PayeeTurn::Ask(ask) => Ok(PayeeTurn::Ask(ask)),
                                PayeeTurn::Done(told) => told.map(PayeeTurn::Done),
                            }
                        };
                        let Some(unanswered) = unanswered else {
                            return turn.await;
                        };
                        let lacks =
                            |turn: &_| matches!(turn, PayeeTurn::Done(told) if unanswered(told));
                        match until_ended(&own, stopped.as_ref(), turn, lacks).await {
                            (Ok(PayeeTurn::Ask(_)), true) => Err(WalletError::wait_ended()),
                            (turn, _) => turn,
                        }
                    })
                })
            });
            let mut stopping = stop.clone();
            let turn = tokio::select! {
                biased;
                turn = &mut turn => turn,
                // This is told only while no call can be ended. So the turn ended and its answer
                // is on its way, or it hasn't begun, and then it never does.
                () = told(stopping.as_mut()) => {
                    if !begun.load(Ordering::Acquire) {
                        return Err(WalletError::wait_ended());
                    }
                    turn.await
                }
            };
            look_up = match turn? {
                PayeeTurn::Ask(ask) => {
                    let asked = on_heap(|| self.senders.ask_payee(ask));
                    self.ends().unless_ended(stop.as_mut(), asked).await?
                }
                PayeeTurn::Done(told) => return Ok(told),
            };
        }
    }

    /// The waits of this wallet's calls that the host can end.
    pub(crate) fn ends(&self) -> &Ends {
        &self.commands.calls.ends
    }

    /// [`Self::with_payee`] for a payment. The refusal of a removed app is the payment's
    /// answer, as every refusal of the SDK is, whether this call found the removal or an
    /// earlier one did.
    pub(crate) async fn pay_with_wallet<F>(&self, call: F) -> Result<PaymentResult, WalletError>
    where
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<PaymentResult, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        self.pay_until(None, call).await
    }

    async fn pay_until<F>(
        &self,
        stop: Option<Stop<PaymentResult>>,
        call: F,
    ) -> Result<PaymentResult, WalletError>
    where
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<PaymentResult, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        let left = LeftPaying::default();
        let slot = left.clone();
        let ends = stop.as_ref().map(|_| &*self.commands.calls.ends);
        let told = on_heap(|| {
            self.with_payee_until(stop, move |app| {
                Box::pin(LEFT_PAYING.scope(slot, call(app)))
            })
        });
        match told.await {
            Err(error) if error.is_app_removed() || error.is_wait_ended() => {
                Ok(PaymentResult::refused(error))
            }
            Ok(mut told) => {
                if let Some(outcome) = on_heap(|| self.later_outcome(&left, ends)).await {
                    told.decision = PaymentDecision::Outcome { outcome };
                }
                Ok(told)
            }
            refused => refused,
        }
    }

    /// [`Self::pay_with_wallet`] for a payment the user starts, once `work` read what the history
    /// files hold of it ([`Self::look_up`]). The host can end it, there too, until its attempt is
    /// saved ([`NativeWallet::stop_waiting_for_dispatch`]).
    pub(crate) async fn pay_by_hand<F>(
        &self,
        work: impl Into<Option<HistoryWork>>,
        call: F,
    ) -> Result<PaymentResult, WalletError>
    where
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<PaymentResult, WalletError>>
            + Clone
            + Send
            + 'static,
    {
        // Held from here on, so that what ends the payment counts until it answers.
        let ends = &self.commands.calls.ends;
        let mut stop = ends.listen(&ends.between);
        if let Some(work) = work.into() {
            match on_heap(|| self.look_up(work, Some(&mut stop))).await {
                Err(error) if error.is_wait_ended() => return Ok(PaymentResult::refused(error)),
                // The payment finds the removal too, and answers it.
                Err(error) if !error.is_app_removed() => return Err(error),
                _ => {}
            }
        }
        let stop: Stop<_> = (stop, PaymentResult::is_unanswered);
        on_heap(|| self.pay_until(Some(stop), call)).await
    }

    /// [`Self::with_wallet`] for a call that has the payment method pay. The wallet waits for
    /// the method only while nothing else waits for the wallet: it then goes on, with the
    /// attempt left open as one past the method's limit. The second value is the payment's
    /// outcome from then on ([`Self::later_outcome`]).
    pub(crate) async fn with_payment<T, F>(
        &self,
        call: F,
    ) -> Result<(T, Option<PaymentOutcome>), WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let left = LeftPaying::default();
        let slot = left.clone();
        let told = self.with_wallet(move |app| Box::pin(LEFT_PAYING.scope(slot, call(app))));
        Ok((told.await?, self.later_outcome(&left, None).await))
    }

    /// The outcome of the payment the wallet left in `left` when it went on, in place of the one
    /// told then. This waits for the method outside the wallet, up to the method's limit, and
    /// then for the settle that records the answer. `None` while the outcome told stands: the
    /// method answered the wallet itself, or hasn't yet. The app's leave ends the wait too, and
    /// for a payment with `ends` so does the host, once the method has answered: a payment made
    /// is told as one then, and any other stays as it was told.
    async fn later_outcome(
        &self,
        left: &LeftPaying,
        ends: Option<&Ends>,
    ) -> Option<PaymentOutcome> {
        let paying = left.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        let attempt_id = paying.attempt.clone();
        let mut leaving = self.leave_by.subscribe();
        let ended = runtime::run_while_waited(move || async move {
            Ok(tokio::select! {
                ended = paying.ended() => ended,
                _ = leaving.wait_for(Option::is_some) => None,
            })
        });
        let paid = ended.await.ok().flatten()?;
        let attempt = AttemptId::parse(&attempt_id).ok()?;
        let mut stop = ends.map(|ends| ends.listen(&ends.recorded));
        // No `read_wallet`: it is the payment's, so no turn of the sends goes before it.
        let recorded = self.tidy_wallet(move |app| {
            Box::pin(async move { Ok(app.payment_outcome(&attempt).await?) })
        });
        // It waits behind the settle that records the answer and whatever else is queued, each of
        // which may wait for the Dispatch.
        let recorded = tokio::select! {
            recorded = recorded => recorded.ok().flatten().map(PaymentOutcome::from),
            () = told(stop.as_mut()) => None,
        };
        // The wallet may have closed, or not have recorded the answer yet. Neither takes back
        // that the method paid.
        if paid && !recorded.as_ref().is_some_and(PaymentOutcome::is_paid) {
            return Some(PaymentOutcome::PaidUnreported { attempt_id });
        }
        recorded
    }

    /// [`Self::with_wallet`] for a call that only reads or tidies what the wallet holds, and
    /// changes nothing at the Dispatch: it runs in a removed app too. While it runs the host doesn't
    /// end a call that waits for its turn ([`NativeWallet::stop_waiting_for_dispatch`]). So a call
    /// that asks a server must not go through this: a stop would be dropped behind it.
    pub(crate) async fn tidy_wallet<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.on_held(Command::Run, call).await
    }

    /// [`Self::tidy_wallet`] for a call that changes nothing. So it can wait
    /// ([`Command::CanWait`]).
    pub(crate) async fn read_wallet<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.on_held(Command::CanWait, |app| call(app)).await
    }

    async fn on_held<T, F>(&self, command: fn(Job) -> Command, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let ends = self.commands.calls.ends.clone();
        self.queue(
            move |app| {
                Box::pin(async move {
                    let _marked = ends.read();
                    call(app).await
                })
            },
            false,
            command,
        )
        .await
    }

    /// Make a call for many entries: `turn`, and again until `call` is done, each time as a call of
    /// its own, so whatever waits for the wallet goes between two of them, and `call` holds what
    /// the turns so far learned. Returns their answers, with the error of a turn that failed,
    /// after which none is made. That turn may have ended in the middle, as when the wallet closes:
    /// the answers it had by then, as `decided` names them, follow in the order of the entries,
    /// `None` for one without. It fails itself if there is no answer before that. Entries that the
    /// caller `refused` before have theirs, which count unless no turn began, as in a closed wallet,
    /// or the first one failed by itself, as in a removed app.
    ///
    /// Once the host stops waiting, no other turn begins. `command` says whether the turns can wait.
    pub(crate) async fn in_turns<C, A>(
        &self,
        refused: bool,
        call: C,
        is_done: fn(&C) -> bool,
        decided: fn(&C) -> Vec<Option<A>>,
        turn: for<'a> fn(&'a mut Paykit, &'a mut C) -> BoxFuture<'a, paykit_sdk::Result<Vec<A>>>,
        command: fn(Job) -> Command,
    ) -> Result<(Vec<Option<A>>, Option<WalletError>), WalletError>
    where
        C: Send + 'static,
        A: Send + 'static,
    {
        // Each turn holds it while it runs, and lets go of it also where it is ended. With it is
        // whether a turn began that didn't fail by itself.
        let call = Arc::new(tokio::sync::Mutex::new((call, false)));
        let mut answers = Vec::new();
        loop {
            let held = Arc::clone(&call);
            let made = self
                .turn(command, move |app| {
                    Box::pin(async move {
                        let mut held = held.lock().await;
                        let (call, begun) = &mut *held;
                        let earlier = std::mem::replace(begun, true);
                        let answers = turn(app, call).await;
                        *begun = earlier || answers.is_ok();
                        Ok((answers?, is_done(call)))
                    })
                })
                .await;
            match made {
                Ok((made, done)) => {
                    answers.extend(made.into_iter().map(Some));
                    if done {
                        return Ok((answers, None));
                    }
                }
                Err(error) => {
                    let held = call.lock().await;
                    let (call, begun) = &*held;
                    answers.extend(decided(call));
                    if !(refused && *begun) && !answers.iter().any(Option::is_some) {
                        return Err(error);
                    }
                    return Ok((answers, Some(error)));
                }
            }
        }
    }

    /// [`Self::with_wallet`] for one turn of a call that makes several: it doesn't begin once
    /// nobody waits for the call.
    pub(crate) async fn turn<T, F>(
        &self,
        command: fn(Job) -> Command,
        call: F,
    ) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let caller = Arc::new(());
        let waited_for = Arc::downgrade(&caller);
        let call = self.queue(
            move |app| {
                Box::pin(async move {
                    if waited_for.strong_count() == 0 {
                        return Err(WalletError::Closed);
                    }
                    call(app).await
                })
            },
            true,
            command,
        );
        let made = call.await;
        drop(caller);
        made
    }

    /// [`Self::with_wallet`] for a read of the feed, which `call` ends while one of the calls it
    /// is given waits.
    pub(crate) async fn read_feed<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit, WaitingCalls) -> BoxFuture<'a, Result<T, WalletError>>
            + Send
            + 'static,
    {
        let calls = self.commands.calls.waiting.clone();
        self.queue(|app| call(app, calls), true, Command::Receive)
            .await
    }

    async fn run<T, F>(&self, call: F, needs_approval: bool) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.queue(call, needs_approval, Command::Run).await
    }

    async fn queue<T, F>(
        &self,
        call: F,
        needs_approval: bool,
        command: fn(Job) -> Command,
    ) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        runtime::refuse_reentry()?;
        let (job, answered) = job(self.senders.clone(), call, needs_approval);
        self.commands.send(command(job))?;
        answered.await.map_err(|_| WalletError::Closed)?
    }

    /// Whether a call or a send's turn waits for the wallet now.
    #[cfg(test)]
    pub(crate) fn call_waits(&self) -> bool {
        self.commands.calls.waiting.any()
    }

    #[cfg(test)]
    pub(crate) fn take_worker(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.worker.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    #[cfg(test)]
    pub(crate) fn is_flight_open(&self) -> bool {
        self.rail.flights().is_open(&self.app_id)
    }

    /// The answer of `work`, or `Closed` once the wallet shuts down, which ends it. For a task
    /// on the bindings' runtime: in the host's own future the work would go on until the host
    /// polls that again.
    pub(crate) async fn until_closed<T>(
        &self,
        work: impl Future<Output = Result<T, WalletError>>,
    ) -> Result<T, WalletError> {
        let mut closing = self.closing.subscribe();
        tokio::select! {
            biased;
            _ = closing.wait_for(|closing| *closing) => Err(WalletError::Closed),
            done = work => done,
        }
    }

    /// Lend the SDK value to a test that needs it with borrowed state of its own.
    #[cfg(test)]
    pub(crate) async fn lend<T>(
        &self,
        call: impl AsyncFnOnce(&mut Paykit) -> T,
    ) -> Result<T, WalletError> {
        let (lent, received) = oneshot::channel();
        let (give_back, back) = oneshot::channel();
        self.commands.send(Command::Lend(lent, back))?;
        let mut app = received.await.map_err(|_| WalletError::Closed)?;
        let result = call(&mut app).await;
        give_back.send(app).map_err(|_| WalletError::Closed)?;
        Ok(result)
    }
}

/// How far the wallet's app is with leaving the identity ([`NativeWallet::leave_dispatch`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum LeaveOutcome {
    /// The app left: its keys and state on this device are deleted, and the Dispatch serves
    /// it no more. Only then has a backup kept for the App ID no more use.
    Left,
    /// Another copy of the app took over on another device and goes on under the App ID: only
    /// the keys and state on this device are deleted. A backup kept for the App ID is that
    /// copy's now, so the host deletes none.
    TakenOver,
    /// Not known to have left: the app may stay listed until the user removes it in the app
    /// that manages the identity. Another copy of the app may have taken over without this
    /// device knowing, so the host deletes no backup kept for the App ID here either.
    Pending,
}

/// Where the payment method's call is left that a command didn't wait for to its end.
type LeftPaying = Arc<std::sync::Mutex<Option<StillPaying>>>;

tokio::task_local! {
    /// The wallet whose worker runs this.
    static CURRENT: Current;
    /// Set in a call that waits on for the payment it makes ([`NativeWallet::later_outcome`]).
    static LEFT_PAYING: LeftPaying;
}

#[derive(Clone)]
struct Current {
    app: AppId,
    calls: Calls,
    /// Set, or left by its sender, once the wallet closes.
    closing: watch::Receiver<bool>,
}

/// Inside a wallet command: the App ID the command's payments belong to.
pub(crate) fn current_app() -> Option<AppId> {
    CURRENT.try_with(|current| current.app).ok()
}

/// Run `call` as a command of the wallet `app`, which nothing else waits for.
#[cfg(test)]
pub(crate) async fn as_command_of<T>(app: AppId, call: impl Future<Output = T>) -> T {
    let closing = watch::Sender::new(false);
    let current = Current {
        app,
        calls: Calls::default(),
        closing: closing.subscribe(),
    };
    CURRENT.scope(current, call).await
}

/// Inside a wallet command: send the new request `request`, whose first try gives way also when
/// the host asks for it ([`NativeWallet::stop_waiting_for_first_try`]). That counts as a call that
/// waits until this request ends, so the next one has its own try again.
pub(crate) async fn first_try<T>(request: impl Future<Output = T>) -> T {
    let Ok(calls) = CURRENT.try_with(|current| current.calls.clone()) else {
        return request.await;
    };
    until_told(&calls.first_try, &calls.saving, request).await
}

/// Inside a wallet command: make `call`, which the host can end
/// ([`NativeWallet::stop_waiting_for_dispatch`]). An answer it ended is noted as missing at
/// `own`; `unanswered` says whether what the call returned lacks it.
pub(crate) async fn endable<T>(
    own: &OwnDispatch,
    call: impl Future<Output = Result<T, WalletError>>,
    unanswered: impl FnOnce(&T) -> bool,
) -> Result<T, WalletError> {
    until_ended(own, None, call, unanswered).await.0
}

/// [`endable`], and whether the host ended the call. One it ended at `stop` before isn't made.
async fn until_ended<T>(
    own: &OwnDispatch,
    stop: Option<&watch::Receiver<()>>,
    call: impl Future<Output = Result<T, WalletError>>,
    unanswered: impl FnOnce(&T) -> bool,
) -> (Result<T, WalletError>, bool) {
    let Ok(calls) = CURRENT.try_with(|current| current.calls.clone()) else {
        return (call.await, false);
    };
    let Some(under_way) = calls.ends.begin(stop) else {
        return (Err(WalletError::wait_ended()), false);
    };
    let answer = call.await;
    let ended = under_way.ended();
    if ended
        && answer
            .as_ref()
            .map_or_else(WalletError::is_no_answer, unanswered)
    {
        own.no_answer();
    }
    (answer, ended)
}

/// `call`, which counts in `counted` from when `told` is told until it ends. One told before or
/// after that is not for this call.
async fn until_told<T>(told: &Notify, counted: &WaitingCalls, call: impl Future<Output = T>) -> T {
    tokio::pin!(call);
    tokio::select! {
        ended = &mut call => ended,
        () = told.notified() => {
            let _asked = counted.add();
            call.await
        }
    }
}

/// Ends once `stop` is told, never without one.
pub(crate) async fn told(stop: Option<&mut watch::Receiver<()>>) {
    let told = match stop {
        Some(stop) => stop.changed().await.is_ok(),
        None => false,
    };
    if !told {
        std::future::pending().await
    }
}

/// Whether `stop` was told what nobody waited for yet.
fn was_told(stop: &watch::Receiver<()>) -> bool {
    stop.has_changed().unwrap_or(false)
}

/// Inside a wallet command: the payment method answered. What the host ended before that was the
/// wait for the method, which doesn't end, so it means nothing for what the payment waits for next.
pub(crate) fn method_answered() {
    let _ = CURRENT.try_with(|current| {
        let mut call = lock(&current.calls.ends.call);
        if let UnderWay::Ended { .. } = *call {
            *call = UnderWay::Waits;
        }
    });
}

fn lock<T>(slot: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// Inside a wallet command: wait until something else waits for the wallet, or the wallet is
/// to close. Elsewhere it never ends.
pub(crate) async fn called() {
    let Ok(mut current) = CURRENT.try_with(Current::clone) else {
        return std::future::pending().await;
    };
    tokio::select! {
        () = current.calls.any() => {}
        _ = current.closing.wait_for(|closing| *closing) => {}
    }
}

/// Inside a wallet command: the wallet goes on while the method still pays. A payment nobody
/// called for, as in a resume, has no call that waits for it.
pub(crate) fn left_paying(paying: StillPaying) {
    let _ = LEFT_PAYING.try_with(|left| {
        *left.lock().unwrap_or_else(|e| e.into_inner()) = Some(paying);
    });
}

/// The first wait before a settle that left a late answer unrecorded runs again, and the
/// longest the wait grows to.
const SETTLE_RETRY: Duration = Duration::from_secs(2);
const SETTLE_RETRY_CAP: Duration = Duration::from_secs(60);

/// Resume this wallet's payments after a host `pay` answered late: the resume takes each
/// answer kept for this wallet as the method's own answer to its handoff
/// ([`paykit_sdk::Rail::handoff_answer`]) and asks the host's lookup about the rest.
/// Any outcome this settle computes stays durably recorded in Paykit's local state until the
/// host reads and acknowledges it (`payment_outcomes` / `acknowledge_payment_outcome`, Paykit
/// spec 7.2). A kept answer is let go only once the journal holds what it says ([`journaled`])
/// or the resume let the payment go, past the time the journal keeps it, and any but a kept
/// `Paid` also when the attempt is handed off again (a kept `Paid` answers that handoff and
/// stays). Until then it stays kept. Returns whether the settle is done. It isn't, and is
/// retried, after a resume that stopped early, on a lookup or a store write, with or without
/// kept answers, and while the wallet can't record an answer, as without `paykit_pay`. It is
/// for a payment the journal lacks, as after a restore from an older backup: no resume records
/// its answer, and the reconciliation that does settles again ([`Flights::settle_kept`]). It is
/// in a removed app too, and in one another copy took over from: every later resume of this
/// handle is refused.
/// What is kept stays for the wallet a restore opens here (Dispatch spec 3.6).
/// A swap whose funding the method refused is recorded unfunded with it.
pub(crate) async fn settle(app: &mut Paykit, flights: &Flights, id: &AppId) -> bool {
    if records_no_more(app) {
        return true;
    }
    let kept = flights.late_of(id);
    let before = payments_of(app, &kept).await;
    if crate::swap_requests::ready_outbox(app).await.is_err()
        || app.resume_payments().await.is_err()
    {
        // The resume may be what found the removal or the other copy.
        return records_no_more(app);
    }
    if kept.is_empty() {
        return true;
    }
    let (Ok(before), Ok(journal)) = (before, payments_of(app, &kept).await) else {
        return false;
    };
    let mut done = true;
    for ((attempt, before), entry) in kept.iter().zip(before).zip(journal) {
        match entry {
            Some(entry) => match flights.own_late(attempt, id) {
                Some(answer) if journaled(&answer, &entry) => {
                    // The call that funded a swap may be gone. Where this fails, the swap's next
                    // call ends it.
                    if entry.never_started {
                        let _ = Box::pin(crate::swap_payment::end_unfunded(app, &entry.attempt_id))
                            .await;
                    }
                    flights.recorded(attempt);
                }
                Some(_) => done = false,
                None => {}
            },
            None if before.is_some() => flights.recorded(attempt),
            None => {}
        }
    }
    done
}

/// The payment of each of `attempts`, in their order, `None` for one the journal doesn't hold.
/// Only these are read, however many payments the journal holds.
async fn payments_of(
    app: &Paykit,
    attempts: &[String],
) -> Result<Vec<Option<PaymentView>>, PaykitError> {
    let mut payments = Vec::with_capacity(attempts.len());
    for attempt in attempts {
        payments.push(match AttemptId::parse(attempt) {
            Ok(attempt) => app.payment(&attempt).await?,
            // The journal names every attempt by its ID.
            Err(_) => None,
        });
    }
    Ok(payments)
}

/// Whether no call on this handle records an answer any more: the app is removed, or paused for
/// good since another copy took over.
fn records_no_more(app: &Paykit) -> bool {
    app.app_removed() || app.paused().is_some()
}

/// Whether `entry` holds what the kept `answer` says of its attempt: for a paid one, its proof,
/// which a payment finished by the user's word lacks; for a failed or refused one, that the
/// attempt no longer pays. An entry before its handoff holds no answer yet: a restore brought
/// it back, and the resume couldn't look at it (Paykit spec 7.2).
pub(crate) fn journaled(answer: &Answer, entry: &PaymentView) -> bool {
    match answer {
        Ok(MethodOutcome::Paid { .. }) => entry.paid_by_method,
        _ => !matches!(
            entry.stage,
            Stage::Recorded | Stage::Attempted | Stage::Paying
        ),
    }
}

/// `call` as a command of the worker, and its answer. The sends it leaves start before the
/// answer goes, so a caller that waits for one finds it ([`Senders::finish_all`]).
pub(crate) fn job<T, F>(
    senders: Senders,
    call: F,
    needs_approval: bool,
) -> (Job, oneshot::Receiver<Result<T, WalletError>>)
where
    T: Send + 'static,
    F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
{
    let (answer, answered) = oneshot::channel();
    let job: Job = Box::new(move |app| {
        Box::pin(async move {
            let mut told = match app.refuse_removed() {
                Err(removed) if needs_approval => Err(removed.into()),
                _ => call(app).await,
            };
            if told.as_ref().is_err_and(WalletError::refuses_app) {
                // A mark that couldn't be kept stays owed: each refused call tries again.
                let _ = app.confirm_removed().await;
                if let Err(removed) = app.refuse_removed() {
                    told = Err(removed.into());
                }
            }
            senders.start(app).await;
            let _ = answer.send(told);
        })
    });
    (job, answered)
}

/// Why the wallet's worker stopped.
enum Stopped {
    /// Every handle is gone.
    Dropped,
    Shutdown(oneshot::Sender<Result<(), WalletError>>),
    Left(LeaveOutcome),
}

/// The calls of a wallet and the turns of its sends, as its worker takes them.
type Queues = (mpsc::UnboundedReceiver<Waiting>, Turns);

/// Close `queue` and drop what waits in it, by which each caller finds the wallet closed. Dropping
/// the queue alone misses what is being sent at that moment. The caller of such a command, holding
/// the other end of the queue itself, would wait for good, and such a turn, which holds that end
/// too, would stay in memory.
pub(crate) async fn refuse_waiting<T>(mut queue: mpsc::UnboundedReceiver<T>) {
    queue.close();
    while queue.recv().await.is_some() {}
}

/// Ensures any worker exit, including an unwind, marks the wallet closed before dropping
/// pending waits so callers waiting on `flush`, `message_delivery_after_try`, or `until_closed`
/// observe `WalletError::Closed` rather than hanging or treating a dropped wait as complete.
/// Holds a `Weak` reference so dropping the last `NativeWallet` still drops `closing` directly.
struct WorkerClose {
    closing: std::sync::Weak<watch::Sender<bool>>,
    senders: Senders,
}

impl Drop for WorkerClose {
    fn drop(&mut self) {
        if let Some(closing) = self.closing.upgrade() {
            closing.send_replace(true);
        }
        self.senders.abort_waits();
    }
}

/// Catches an unwind while polling an inner future so the worker can mark the wallet closed
/// and drain its command and sender-turn queues before resuming the panic.
struct CatchUnwind<F>(std::pin::Pin<Box<F>>);

impl<F: Future> Future for CatchUnwind<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.0.as_mut().poll(cx))) {
            Ok(std::task::Poll::Ready(value)) => std::task::Poll::Ready(Ok(value)),
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Err(payload) => std::task::Poll::Ready(Err(payload)),
        }
    }
}

/// The wallet's worker. It stops after a shutdown or a leave, or once every handle is gone and
/// the calls already sent have run; then it drops the SDK value and releases the store. Once
/// the time of a leave is over it stops where it is, whatever it is doing: the SDK takes a call
/// dropped at any point, and a store call in progress ends before the store is released.
/// Returns how the leave ended, if that is why it stopped.
#[allow(clippy::too_many_arguments)]
async fn work(
    app: Paykit,
    flights: Flights,
    (own, calls): (mpsc::WeakUnboundedSender<Waiting>, Calls),
    (mut queue, mut turns): Queues,
    closing: std::sync::Weak<watch::Sender<bool>>,
    senders: Senders,
    cut: watch::Receiver<Option<Instant>>,
    ownership: Option<Arc<crate::LeaseOwner>>,
) -> Option<LeaveOutcome> {
    let id: AppId = app.app_id();
    let queued = Arc::new(AtomicBool::new(false));
    let wake: Wake = {
        let queued = queued.clone();
        Arc::new(move || {
            if queued.swap(true, Ordering::SeqCst) {
                return;
            }
            if let Some(queue) = own.upgrade() {
                let calls = calls.clone();
                let _ = Commands { queue, calls }.send(Command::Settle);
            }
        })
    };
    flights.open(id, wake.clone());
    let mut serving = Box::pin(serve(
        app, id, &flights, &queued, &mut queue, &mut turns, &senders,
    ));
    let outcome = CatchUnwind(Box::pin(async {
        tokio::select! {
            biased;
            () = passed(cut) => Stopped::Left(LeaveOutcome::Pending),
            stopped = &mut serving => stopped,
        }
    }))
    .await;
    drop(serving);
    if outcome.is_err() {
        // Mark closed and clear send waits before draining queues so concurrent command senders,
        // flush callers, and sender turns observe closure rather than hanging on an orphan job.
        if let Some(closing) = closing.upgrade() {
            closing.send_replace(true);
        }
        senders.abort_waits();
    }
    refuse_waiting(queue).await;
    turns.refuse().await;
    flights.close(&id, &wake);
    let stopped = match outcome {
        Ok(stopped) => stopped,
        Err(payload) => std::panic::resume_unwind(payload),
    };
    let released = match &ownership {
        Some(owner) => owner.finish().await,
        None => Ok(()),
    };
    match stopped {
        Stopped::Dropped => None,
        Stopped::Shutdown(done) => {
            let _ = done.send(released);
            None
        }
        Stopped::Left(outcome) => {
            // No wallet of this App ID opens again to record a late answer.
            let kept = flights.late_of(&id);
            kept.iter().for_each(|attempt| flights.recorded(attempt));
            // The host deletes the store: nobody opens it again to retry its release.
            if let Some(owner) = ownership {
                owner.forget();
            }
            Some(outcome)
        }
    }
}

/// Wait until the time of a leave is over, forever while nobody asked for one.
async fn passed(mut cut: watch::Receiver<Option<Instant>>) {
    let by = cut.wait_for(Option::is_some).await.ok().and_then(|by| *by);
    match by {
        Some(by) => tokio::time::sleep_until(by.into()).await,
        None => std::future::pending().await,
    }
}

/// Run the wallet's commands in their order until one ends the wallet, and a turn of its sends
/// ([`Senders`]) whenever none waits, or before one that can wait ([`Command::CanWait`]). In
/// between, a late answer from the host's `pay` for its App ID wakes it to settle, at most one
/// settle queued at a time, and an unrecorded answer is retried with a growing wait. After a call
/// whose write was only saved, behind earlier ones the Dispatch hadn't answered, it sends them
/// while nothing else waits ([`Paykit::send_kept`]).
async fn serve(
    mut app: Paykit,
    id: AppId,
    flights: &Flights,
    queued: &AtomicBool,
    queue: &mut mpsc::UnboundedReceiver<Waiting>,
    turns: &mut Turns,
    senders: &Senders,
) -> Stopped {
    // Answers that came while no wallet for this App ID was open are settled before the first
    // host call runs.
    let mut retry = None;
    if !flights.late_of(&id).is_empty() && !settle(&mut app, flights, &id).await {
        retry = Some((Instant::now() + SETTLE_RETRY, SETTLE_RETRY * 2));
    }
    loop {
        // What a settle left to send: a call's own sends have started.
        senders.start(&mut app).await;
        // Those that wait now, whatever comes meanwhile. A contact as a rule has one at most, so
        // the next call waits for a short turn of each contact somebody waits for, and no longer.
        let mut waiting = turns.count();
        while let Some(turn) = turns.next_short(&mut waiting) {
            turn.run(&mut app).await;
        }
        let settle_at = async move {
            match retry {
                Some((at, _)) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        let resend = app.kept_to_send();
        let command = tokio::select! {
            biased;
            command = queue.recv() => command,
            () = settle_at => Some((Command::Settle, Vec::new())),
            Some(turn) = turns.next() => {
                turn.run(&mut app).await;
                continue;
            }
            // Whatever comes meanwhile ends it where it is, so nothing waits for a Dispatch
            // that doesn't answer. It begins again after that. A failure is no call's: what
            // stops the wallet is the next call's answer, and the rest goes with a receive.
            _ = Box::pin(app.send_kept()), if resend => continue,
        };
        let Some((command, waiting)) = command else {
            return Stopped::Dropped;
        };
        // What was taken waits no more.
        drop(waiting);
        match command {
            Command::Run(job) | Command::CanWait(job) => job(&mut app).await,
            Command::Receive(job) => {
                // The turns that wait now go first: the read would end for them, and the host's
                // next read could come before them each time. One that comes meanwhile stays
                // behind the calls after this one, such as a block of its contact.
                let mut waiting = turns.count();
                while let Some(turn) = turns.next_of(&mut waiting) {
                    turn.run(&mut app).await;
                }
                job(&mut app).await;
            }
            Command::Settle => {
                queued.store(false, Ordering::SeqCst);
                let done = settle(&mut app, flights, &id).await;
                retry = match (done, retry) {
                    (true, _) => None,
                    (false, Some((_, wait))) => {
                        Some((Instant::now() + wait, (wait * 2).min(SETTLE_RETRY_CAP)))
                    }
                    (false, None) => Some((Instant::now() + SETTLE_RETRY, SETTLE_RETRY * 2)),
                };
            }
            // The calls still in the queue, and later ones, find the wallet closed
            // ([`refuse_waiting`]).
            Command::Shutdown(done) => return Stopped::Shutdown(done),
            Command::Leave => {
                let confirmed = LeaveMode::Immediate(UserConfirmed::new());
                let mut left = app.app_mut().leave(confirmed).await;
                // This leave found that another copy took over, and stopped before it told the
                // Dispatch anything. A paused app's own leave only deletes what this device
                // holds, so the sign-out ends here and the other copy stays.
                if matches!(left, Err(AppError::Refused(Refusal::Paused))) {
                    left = app.app_mut().leave(confirmed).await;
                }
                return Stopped::Left(match left {
                    Ok(LeaveReport::Done) => LeaveOutcome::Left,
                    // Asked only now: a leave after a commit with an unknown outcome reads the
                    // store again, and may find a pause there that the wallet didn't hold.
                    Ok(_) if app.paused().is_some() => LeaveOutcome::TakenOver,
                    // The leave ended on this device alone, or failed.
                    Ok(_) | Err(_) => LeaveOutcome::Pending,
                });
            }
            #[cfg(test)]
            Command::Lend(lent, back) => {
                app = match lent.send(app) {
                    Err(app) => app,
                    Ok(()) => match back.await {
                        Ok(app) => app,
                        // The test kept the value: dropping it there released the store.
                        Err(_) => return Stopped::Dropped,
                    },
                };
            }
        }
    }
}

#[uniffi::export]
impl NativeWallet {
    /// Have the `sendRequest` under way answer without the Dispatch's answer to its first try: it
    /// then returns `Kept`, saved, and goes again by itself, once. It returns at once and doesn't
    /// wait for the wallet. With no `sendRequest` under way, also when one still waits for
    /// another call, it does nothing, and it says nothing about a later request. When to call it
    /// is the host's choice, such as when its user has waited long enough.
    pub fn stop_waiting_for_first_try(&self) {
        self.commands.calls.first_try.notify_waiters();
    }

    /// End the wait of the call under way while the Dispatch doesn't answer it, for the payments
    /// by hand and the Allowance calls: `payRequest`, `payPeriod`, `payWithoutRequest`,
    /// `proposeAllowance`, `proposeExecutableAllowance`, `acceptAllowance`,
    /// `acceptExecutableAllowance`, `rejectAllowance`, `endAllowance` or `confirmAllowanceResume`.
    /// It returns at once and doesn't wait for the wallet; the call then answers by how far it got:
    ///
    /// - While it only reads, it fails at once with `wait_ended` (`RetryLater`): nothing was
    ///   saved, nothing goes out later, and the same call can be made again right away. A
    ///   rejection or a withdrawal may have taken back an approval of automatic payments given for
    ///   that Allowance earlier even so; it surely has only once the call succeeds.
    /// - A payment ends so, as the `error` of its result, only until its attempt is saved, before
    ///   any money moves: nothing is paid then, not later either. From there on until
    ///   the payment method has answered this does nothing: a stop made while the host's own `pay`
    ///   runs is dropped, so count how long the user waits from the return of `pay`.
    /// - A payment the method has answered returns at once with what is known, and never as
    ///   `wait_ended`: one that was made as `PaidOutcomeUnwritten` or `PaidUnreported`, one that
    ///   wasn't with the error of a request without an answer, or as `Pending` if it waits for
    ///   its record behind another call, `Uncertain` if it was made offline. The wallet records a
    ///   payment that waits behind another call by itself after that call. A `resumePayments`
    ///   writes what is still missing.
    ///   The recording of a payment made offline is the one request that goes on once it is being
    ///   sent. So the host always goes by the call's answer.
    /// - A proposal that is saved already returns `Kept` and goes by itself, once.
    /// - The end of an accepted Allowance counts on this device from when it is kept, before it is
    ///   written. `endAllowance` then returns its message ID, or fails as where a read after that
    ///   gets no answer, and the view shows `Ended` with `end_not_recorded` until the end, which goes
    ///   by itself, is recorded.
    /// - An acceptance, a rejection, a withdrawal or a resume after a provider loss that writes
    ///   already goes on and returns its own answer.
    /// - A resume that is kept already stays kept: `confirmAllowanceResume` then fails with
    ///   `dispatch_unavailable`, as where the reads after it get no answer, never with
    ///   `wait_ended`, and the Allowance's view shows what is missing.
    ///
    /// It means a payment that waits for its record, if there is one, and otherwise the call under
    /// way. With neither it ends every payment by hand and every
    /// `proposeAllowance` that waits for the other side's servers or for its turn in the wallet:
    /// those end together and at once, with nothing paid or sent, also while something else, such as
    /// a `receive`, holds the wallet. The exception is a call under way that only reads or
    /// updates what the wallet holds and asks no server, such as `payments`, `requests`,
    /// `allowances` or `acknowledgeEvents`: behind it, one that waits for its turn may go on and
    /// pay or send, as it begins right after. The stop can be dropped then, so call this again,
    /// such as once a second, while the payment or the proposal hasn't answered.
    /// Otherwise it does nothing: it says nothing about a later call, nor about another Allowance
    /// call that still waits for its turn. No automatic payment ends. It doesn't end a
    /// `sendRequest` either, which has [`NativeWallet::stop_waiting_for_first_try`]. When to call
    /// it is the host's choice.
    pub fn stop_waiting_for_dispatch(&self) {
        self.commands.calls.ends.tell();
    }

    /// Finish the call in progress, refuse later calls ([`NativeWallet::app_id`] and
    /// [`NativeWallet::identity`] still answer) and release writer ownership so another handle
    /// can load. The messages still to be sent stay queued, those of the calls just made
    /// included ([`NativeWallet::flush`]). Dropping the last handle does the same without
    /// waiting. It doesn't wait for a payment method that still pays: that payment's call goes on
    /// waiting for the method, and the next wallet opened for this store records the payment.
    /// Beside a [`NativeWallet::leave_dispatch`] or another shutdown it returns once that one has
    /// released the store. It succeeds then: only the first shutdown reports a release that
    /// failed.
    pub async fn shutdown(&self) -> Result<(), WalletError> {
        runtime::refuse_reentry()?;
        self.closing.send_replace(true);
        let (done, stopped) = oneshot::channel();
        if self.commands.send(Command::Shutdown(done)).is_ok() {
            if let Ok(released) = stopped.await {
                return released;
            }
        }
        // Something else stopped the worker: its end of the channel goes once the store is
        // released.
        let mut left = self.left.clone();
        while left.changed().await.is_ok() {}
        Ok(())
    }
    /// Leave the identity, when the user signs out: the Dispatch stops serving this app, and
    /// its keys and state on this device are deleted (Dispatch spec 12.3). The user's tap on
    /// sign-out is the confirmation: ask nothing more.
    ///
    /// Call it once, while the Homeserver session still works, since an app that publishes its
    /// record deletes it first. The leave takes its turn after the calls made before it. This
    /// answers within `limit_ms`, 5 seconds at most, whatever the wallet is doing. `Pending` is
    /// the answer when the time runs out, the Dispatch couldn't be reached or didn't take the
    /// leave, or the leave failed otherwise.
    ///
    /// Whatever it answered, the wallet is closed and does nothing any more: it stopped every
    /// call, a [`NativeWallet::feed_wait`] and the leave included, and released its store.
    /// Only a `Pending` can come a moment before the release: with a limit near 0, from a second
    /// call that asks for less time than the first one still has, or while a call of the host's
    /// own store holds it up. So call [`NativeWallet::shutdown`], which returns once the store
    /// is released, and then delete the store and the keys. A call the host was already given,
    /// such as `pay`, runs to its own end and its answer is not used. Nothing is kept or tried
    /// again later. The App ID is never approved again: signing in again is a new enrollment.
    ///
    /// A wallet that another copy of the app took over from ([`Self::paused`]), also when this
    /// call is what finds it out, leaves on this device alone and answers `TakenOver`: the App
    /// ID is the other copy's too, so nothing is told to the Dispatch or the Homeserver, and the
    /// other device goes on (Dispatch spec 3.6). Under an expired certificate the Dispatch takes
    /// no leave, and a wallet restored from a backup asks for none before its first receive,
    /// since it took nothing over yet: both answer `Pending`.
    pub async fn leave_dispatch(
        self: Arc<Self>,
        limit_ms: u64,
    ) -> Result<LeaveOutcome, WalletError> {
        let limit = Duration::from_millis(limit_ms).min(runtime::LEAVE_LIMIT);
        runtime::run(move || async move {
            let asked = Instant::now();
            // The last tenth of the time is for stopping and releasing the store.
            let cut = asked + limit / 10 * 9;
            // A second tap waits for the first one's leave, and gets the same answer.
            self.leave_by.send_if_modified(|by| {
                let first = by.is_none();
                by.get_or_insert(cut);
                first
            });
            self.closing.send_replace(true);
            let _ = self.commands.send(Command::Leave);
            let mut left = self.left.clone();
            let ended = left.wait_for(Option::is_some);
            let ended = tokio::time::timeout_at((asked + limit).into(), ended)
                .await
                .map(|outcome| outcome.ok().and_then(|outcome| *outcome));
            match ended {
                // None: the wallet was closed before without a leave.
                Ok(outcome) => outcome.ok_or(WalletError::Closed),
                // The host's own store still holds up its release.
                Err(_) => Ok(LeaveOutcome::Pending),
            }
        })
        .await
    }
    /// Read this installation's App ID. It doesn't wait for the wallet, and answers after it is
    /// closed too.
    pub async fn app_id(&self) -> Result<Vec<u8>, WalletError> {
        runtime::refuse_reentry()?;
        Ok(self.app_id.into())
    }
    /// Read the identity key that approved this wallet. It doesn't wait for the wallet, and
    /// answers after it is closed too.
    pub async fn identity(&self) -> Result<Vec<u8>, WalletError> {
        runtime::refuse_reentry()?;
        Ok(self.identity.into())
    }
    /// Produce the SDK backup for explicit protected storage by the host. The first one after a
    /// load reads the Dispatch once, in a removed app too, to see whether another copy of the
    /// app took over (Dispatch spec 3.6): it answers `RetryLater` until the Dispatch answers.
    ///
    /// The bytes are UTF-8 text, which the host may store as a string. Give `restore` the same
    /// bytes back; what the text says is the SDK's own.
    pub async fn backup(&self) -> Result<Vec<u8>, WalletError> {
        // No `tidy_wallet`, since this can ask the Dispatch. It runs in a removed app too.
        self.run(
            |app| Box::pin(async move { Ok(app.backup().await?.to_bytes()?) }),
            false,
        )
        .await
    }
}
impl WalletHost {
    pub(crate) async fn open_wallet(
        &self,
        id: [u8; 16],
        open: impl AsyncFnOnce(AppEnv) -> Result<Paykit, WalletError>,
    ) -> Result<Arc<NativeWallet>, WalletError> {
        let (mut env, owner) = self.session_env(id).await?;
        let transport = OwnDispatch::over(env.transport);
        env.transport = transport.clone();
        match open(env).await {
            Ok(app) => NativeWallet::opened(
                app,
                self.rail.clone(),
                transport,
                self.history.clone(),
                self.relays,
                Some(owner),
            ),
            Err(error) => {
                // The failed SDK open has dropped its store. Wait for the physical
                // writer to release before a host can act on the failure and retry.
                owner.finish().await?;
                Err(error)
            }
        }
    }
    pub(crate) async fn session_env(
        &self,
        id: [u8; 16],
    ) -> Result<(AppEnv, Arc<crate::LeaseOwner>), WalletError> {
        let session = crate::WalletStoreSession::open(
            self.store.clone(),
            pubky_dispatch_client::store::client_namespace(&id),
        )
        .await?;
        let owner = session.ownership.clone();
        let env = AppEnv {
            store: StoreHandle::new(session),
            clock: self.clock.clone(),
            transport: self.transport.clone(),
            homeserver: self.home.clone(),
            homeserver_writer: Some(self.writer.clone()),
        };
        Ok((env, owner))
    }
    /// Load the app with the protocols it runs: Paykit alone, or Paykit and `swap`. An app
    /// takes up a protocol only when it joins or restores, and loads only with exactly the
    /// protocols it took up (Dispatch spec 12.4). The client refuses any other set before it
    /// writes anything, so a refused try leaves the store as it was, and only the set the app
    /// runs loads.
    pub(crate) async fn load_app(&self, env: AppEnv, id: [u8; 16]) -> Result<Paykit, PaykitError> {
        let paykit_only = Paykit::load(
            env.clone(),
            self.config.clone(),
            id,
            self.rail.clone(),
            self.timer.clone(),
        )
        .await;
        match paykit_only {
            Err(refused) if is_usage(&refused) => {
                let mut app = Paykit::load_with_protocols(
                    env,
                    self.config.clone(),
                    id,
                    self.rail.clone(),
                    self.timer.clone(),
                    with_swap,
                )
                .await
                // Neither set loads: the first refusal says why.
                .map_err(|error| if is_usage(&error) { refused } else { error })?;
                // In case the restore, or the call that queued a message, stopped before it did.
                crate::swap_requests::ready_queue(&mut app).await?;
                Ok(app)
            }
            other => other,
        }
    }
}

/// Paykit and the `swap` protocol beside it, the set of an app enrolled with `swap`
/// (`specs/swap/spec.md` Section 2).
pub(crate) fn with_swap(paykit: Arc<PaykitProtocol>) -> Result<ProtocolSet, AppError> {
    ProtocolSet::new(vec![paykit as Arc<dyn Protocol>, Arc::new(wallet_swap())])
}

/// The `swap` protocol as a wallet runs it (`specs/swap/spec.md` Section 2).
pub(crate) fn wallet_swap() -> swap_protocol::SwapProtocol {
    swap_protocol::SwapProtocol::owner(paykit_permissions)
}

/// The Dispatch permissions Paykit's `scopes` need, for the swap protocol's checks that a
/// wallet's certificate holds each permission its scopes need, and an approval no other.
fn paykit_permissions(scopes: &[&str]) -> Vec<pubky_dispatch_core::scopes::Permission> {
    let scopes: Vec<String> = scopes.iter().map(|scope| (*scope).to_owned()).collect();
    paykit_lib::scopes::permissions_for(&scopes)
}

/// Whether the client refused how it was called, such as a protocol set that isn't the
/// app's.
pub(crate) fn is_usage(error: &PaykitError) -> bool {
    matches!(
        error,
        PaykitError::Client(AppError::Refused(Refusal::Usage(_)))
    )
}
#[uniffi::export]
impl WalletHost {
    /// Open the existing wallet under its original App ID and exclusive storage lease.
    pub async fn load(&self, app_id: Vec<u8>) -> Result<Arc<NativeWallet>, WalletError> {
        let id = fixed(app_id, "app id")?;
        let this = self.clone();
        runtime::run(move || async move {
            this.open_wallet(id, async |env| Ok(this.load_app(env, id).await?))
                .await
        })
        .await
    }
}

#[cfg(test)]
mod ends_tests {
    use super::*;

    /// A call that waited between two turns takes its next one just as the host ends the waits. It
    /// hears that either way: before its turn, or as the call under way.
    #[test]
    fn test_ends_told_as_a_turn_begins_is_heard() {
        let start = std::sync::Barrier::new(2);
        for _ in 0..20_000 {
            let ends = Ends::default();
            let between = ends.between.subscribe();
            let heard = std::thread::scope(|threads| {
                threads.spawn(|| {
                    start.wait();
                    ends.tell();
                });
                start.wait();
                ends.begin(Some(&between))
            });
            assert!(heard.is_none_or(Marked::ended));
        }
    }

    /// The host ends a call that is busy: it counts at once, before the call waits for anything
    /// again, and until it returns. The next call has its own end.
    #[test]
    fn test_ends_count_the_call_under_way_at_once() {
        let ends = Ends::default();
        for _ in 0..2 {
            let turn = ends.begin(None).unwrap();
            assert!(!ends.ended.any());
            ends.tell();
            ends.tell();
            assert!(ends.ended.any());
            assert!(turn.ended());
            assert!(!ends.ended.any());
        }
        let dropped = ends.begin(None);
        ends.tell();
        drop(dropped);
        assert!(!ends.ended.any());
        assert!(!ends.begin(None).unwrap().ended());
    }

    /// The host ends a call just as the server answers it, while the wallet only reads what it holds.
    /// The call hears that. Without a stop meanwhile the answer counts, and so it does for a call the
    /// host can't end.
    #[tokio::test]
    async fn test_ends_told_as_a_server_answers_is_heard() {
        let ends = Ends::default();
        let mut stop = ends.listen(&ends.between);
        let _read = ends.read();
        let told = async {
            ends.tell();
            Ok(())
        };
        let ended = ends.unless_ended(Some(&mut stop), told).await;
        assert!(ended.is_err_and(|error| error.is_wait_ended()));
        let untold = ends.unless_ended(Some(&mut stop), async { Ok(()) });
        assert!(untold.await.is_ok());
        let told = async {
            ends.tell();
            Ok(())
        };
        assert!(ends.unless_ended(None, told).await.is_ok());
    }

    /// The turn of a call that was ended while it waited comes up. It isn't the call under way, so
    /// the next end goes to a call that waits now.
    #[test]
    fn test_ends_leave_out_a_turn_ended_before_it_began() {
        let ends = Ends::default();
        let first = ends.listen(&ends.between);
        ends.tell();
        let second = ends.listen(&ends.between);
        let turn = ends.begin(Some(&first));
        ends.tell();
        assert!(was_told(&second));
        assert!(turn.is_none());
    }
}
