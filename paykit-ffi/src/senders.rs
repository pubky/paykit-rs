//! The wallet's requests to other people's servers, one task per contact. A call only queues
//! its messages; the contact's task goes on in short turns on the wallet's worker and asks the
//! contact's servers in between, without the wallet. So a contact that can't be reached holds up
//! neither a call nor the messages to others (Dispatch spec 11). A contact whose own message
//! waits for them to be looked up has a task too, so a receive waits for no contact either
//! (Dispatch spec 8.2). What a call asks of a payee is asked here too,
//! between the call's turns.

use crate::{
    runtime, swap_requests,
    wallet::{job, Calls, Job},
    WalletError,
};
use paykit_sdk::{PayeeAsk, PayeeLookUp, Paykit, WaitingCall};
use pubky_dispatch_client::{app::PeerWork, transport::BoxFuture};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};

/// A task's turn on the wallet's worker, and its count among the calls that wait.
pub(crate) type Turn = (Job, WaitingCall);

/// Starts the tasks of one wallet, and waits for them.
#[derive(Clone)]
pub(crate) struct Senders {
    /// The tasks' turns. The worker takes one when no call waits.
    turns: mpsc::UnboundedSender<Turn>,
    /// Where each turn counts while it waits, so that a read ends for it.
    calls: Calls,
    /// Set, or left by its sender, once the wallet closes: every task and every wait ends then.
    closing: watch::Receiver<bool>,
    open: Arc<Mutex<Open>>,
}

#[derive(Default)]
struct Open {
    /// The work whose task hasn't made its first step yet: until then it is listed as due.
    starting: HashSet<PeerWork>,
    tasks: Vec<Task>,
    /// The messages somebody waits for, who is told once none of them is still to be tried.
    waits: Vec<(BTreeSet<String>, oneshot::Sender<()>)>,
    /// The pass of swap requests started last for each provider.
    passes: HashMap<[u8; 32], LastPass>,
}

/// How a pass of swap requests went, once it ended. Loses its sender when the pass ends.
type PassEnd = watch::Receiver<Option<Result<(), WalletError>>>;

/// The pass of swap requests to a provider that was started last.
struct LastPass {
    /// Whether it had its first turn. Until then it tries what a later flush finds queued too.
    begun: bool,
    end: PassEnd,
}

/// A task of a wallet.
struct Task {
    /// Loses its sender when the task ends, however it ends.
    ended: watch::Receiver<()>,
    kind: TaskKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    Sends,
    /// A received message waits for its look-up.
    LooksUp,
    /// It asks a newly added contact to send again, which nothing waits for (Paykit spec 9).
    AsksNewContact,
}

impl Task {
    fn is_running(&self) -> bool {
        self.ended.has_changed().is_ok()
    }
}

/// The swap requests of one flush, a pass for each provider.
#[must_use = "its passes go on, but their failures are told to no one"]
pub(crate) struct SwapRequests(Vec<PassEnd>);

impl SwapRequests {
    /// Wait until every provider had its turn. Returns the first failure.
    pub(crate) async fn finish(self) -> Result<(), WalletError> {
        let mut sent = Ok(());
        for mut pass in self.0 {
            let ended = match pass.wait_for(Option::is_some).await {
                Ok(ended) => ended.clone(),
                Err(_) => None,
            };
            sent = sent.and(ended.unwrap_or(Err(WalletError::Closed)));
        }
        sent
    }
}

impl Senders {
    /// The senders of a wallet, and the turns its worker takes for them.
    pub(crate) fn new(
        closing: watch::Receiver<bool>,
        calls: Calls,
    ) -> (Self, mpsc::UnboundedReceiver<Turn>) {
        let (turns, queue) = mpsc::unbounded_channel();
        let senders = Self {
            turns,
            calls,
            closing,
            open: Arc::default(),
        };
        (senders, queue)
    }

    /// Start a task for each contact whose servers are to be asked for something, and one for each
    /// payee's Dispatch that was asked, and end the waits for the messages that were tried. The
    /// worker does it after every use of `app`, before the caller has its answer.
    pub(crate) fn start(&self, app: &mut Paykit) {
        for look_up in app.take_look_ups() {
            let senders = self.clone();
            // No flush waits for it.
            let _ = self.run(async move {
                // Its answer counts for the next payment also when nobody waits for it now.
                look_up.ask().await;
                let turn = senders
                    .turn(|app| Box::pin(async move { Ok(app.look_up_answered(look_up).await?) }));
                let _ = turn.await;
            });
        }
        for work in app.work_due() {
            if self.open().starting.insert(work.clone()) {
                let senders = self.clone();
                // The worker runs on the runtime, so there is one.
                let kind = if work.looks_up() {
                    TaskKind::LooksUp
                } else if app.asks_new_contact(&work) {
                    TaskKind::AsksNewContact
                } else {
                    TaskKind::Sends
                };
                let _ = self.spawn(kind, async move { senders.ask(work, kind).await });
            }
        }
        let mut open = self.open();
        if !open.waits.is_empty() {
            let left = app.messages_to_send();
            open.waits
                .retain(|(messages, _)| !messages.is_disjoint(&left));
        }
    }

    /// Ask the servers of a contact for all that is due there. A step that fails leaves its
    /// messages queued for the next flush, and so does a panic of the host in a request.
    async fn ask(&self, work: PeerWork, kind: TaskKind) {
        let mut answer = None;
        loop {
            let (senders, now) = (self.clone(), work.clone());
            let step = self.turn(move |app| {
                Box::pin(async move {
                    senders.open().starting.remove(&now);
                    Ok(app.peer_step(&now, answer).await?)
                })
            });
            let Ok(Some(ask)) = step.await else { return };
            let Ok(asking) = self.spawn(kind, ask.ask()) else {
                return;
            };
            match asking.await {
                Ok(Some(given)) => answer = Some(given),
                Ok(None) => return,
                Err(_) => break,
            }
        }
        let put_off = self.turn(move |app| {
            Box::pin(async move {
                app.app_mut().put_off(&work);
                Ok(())
            })
        });
        let _ = put_off.await;
    }

    /// Ask the payee's servers for what a call needs before its next turn. No flush waits for it.
    pub(crate) async fn ask_payee(&self, ask: PayeeAsk) -> Result<PayeeLookUp, WalletError> {
        let asked = self
            .run(ask.ask())?
            .await
            .map_err(|_| WalletError::Closed)?;
        asked.ok_or(WalletError::Closed)
    }

    /// In a flush: send the swap requests that wait for their reply grant, those to each
    /// provider in a task of its own ([`Self::pass_to`]).
    pub(crate) async fn send_swap_requests(
        &self,
        app: &mut Paykit,
    ) -> Result<SwapRequests, WalletError> {
        let mut passes = Vec::new();
        for provider in swap_requests::providers(app).await? {
            passes.push(self.pass_to(provider)?);
        }
        Ok(SwapRequests(passes))
    }

    /// The pass that tries what is queued to `provider` now. One runs at a time, since each
    /// lets a request go only once the one before was tried: a new one begins when the last has
    /// ended. One that hasn't begun yet serves this flush too, so however many flushes come,
    /// each waits for two passes at most. For a job of the worker, where no pass has its turn
    /// meanwhile.
    fn pass_to(&self, provider: [u8; 32]) -> Result<PassEnd, WalletError> {
        let (told, end) = watch::channel(None);
        let before = {
            let mut open = self.open();
            open.passes.retain(|_, last| last.end.has_changed().is_ok());
            if let Some(last) = open.passes.get(&provider).filter(|last| !last.begun) {
                return Ok(last.end.clone());
            }
            let last = LastPass {
                begun: false,
                end: end.clone(),
            };
            open.passes.insert(provider, last)
        };
        let senders = self.clone();
        self.spawn(TaskKind::Sends, async move {
            if let Some(mut before) = before {
                let _ = before.end.wait_for(Option::is_some).await;
            }
            let sent = senders.send_swap_requests_to(provider).await;
            told.send_replace(Some(sent));
        })?;
        Ok(end)
    }

    async fn send_swap_requests_to(&self, provider: [u8; 32]) -> Result<(), WalletError> {
        let mut pass = None;
        loop {
            let senders = self.clone();
            let turn = self.turn(move |app| {
                Box::pin(async move {
                    let mut pass = pass.unwrap_or_else(|| senders.begin_pass(provider));
                    app.refuse_removed()?;
                    let sent = pass.send_next(app).await?;
                    Ok((pass, sent.map(|msg_id| senders.tried([msg_id].into()))))
                })
            });
            let (now, tried) = turn.await?;
            let Some(tried) = tried else {
                return now.end();
            };
            self.wait_for(tried).await?;
            pass = Some(now);
        }
    }

    /// Begin the pass to `provider` that was started last, in its first turn. Only then: later
    /// the last one is the pass that waits for this one to end, and still takes flushes in.
    fn begin_pass(&self, provider: [u8; 32]) -> swap_requests::Pass {
        if let Some(last) = self.open().passes.get_mut(&provider) {
            last.begun = true;
        }
        swap_requests::Pass::new(provider)
    }

    /// Ends once each of `messages` was tried, or the wallet can't go on with it. For a job of
    /// the worker, which starts the sends right after.
    pub(crate) fn tried(&self, messages: BTreeSet<String>) -> oneshot::Receiver<()> {
        let (told, tried) = oneshot::channel();
        self.open().waits.push((messages, told));
        tried
    }

    /// Wait for `tried` ([`Self::tried`]), or fail with `Closed` once the wallet closes.
    pub(crate) async fn wait_for(&self, tried: oneshot::Receiver<()>) -> Result<(), WalletError> {
        let mut closing = self.closing.clone();
        tokio::select! {
            biased;
            _ = closing.wait_for(|closing| *closing) => Err(WalletError::Closed),
            _ = tried => Ok(()),
        }
    }

    /// Wait until the tasks there are now have ended, but for those that ask a newly added
    /// contact. Of those that start meanwhile, only the look-ups that received messages wait for
    /// count: each that ends makes room for the next. It waits for no further ones once `budget`
    /// is over.
    pub(crate) async fn finish_all(&self, budget: Duration) {
        let began = Instant::now();
        let mut tasks = self.running(|kind| kind != TaskKind::AsksNewContact);
        while !tasks.is_empty() {
            for mut ended in tasks {
                while ended.changed().await.is_ok() {}
            }
            let over = began.elapsed() >= budget;
            tasks = self.running(|kind| kind == TaskKind::LooksUp && !over);
        }
    }

    /// The ends of the tasks there are now.
    #[cfg(test)]
    pub(crate) fn under_way(&self) -> Vec<watch::Receiver<()>> {
        self.running(|_| true)
    }

    fn running(&self, which: impl Fn(TaskKind) -> bool) -> Vec<watch::Receiver<()>> {
        let open = self.open();
        let tasks = open
            .tasks
            .iter()
            .filter(|task| task.is_running() && which(task.kind));
        tasks.map(|task| task.ended.clone()).collect()
    }

    fn open(&self) -> MutexGuard<'_, Open> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `call` on the wallet's worker, behind every call that waits there.
    async fn turn<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let (turn, answered) = job(self.clone(), call, false);
        self.turns
            .send((turn, self.calls.add()))
            .map_err(|_| WalletError::Closed)?;
        answered.await.map_err(|_| WalletError::Closed)?
    }

    /// Run `work` in a [`Task`] until the wallet closes.
    fn spawn<F>(
        &self,
        kind: TaskKind,
        work: F,
    ) -> Result<JoinHandle<Option<F::Output>>, WalletError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (end, ended) = watch::channel(());
        {
            let mut open = self.open();
            open.tasks.retain(Task::is_running);
            open.tasks.push(Task { ended, kind });
        }
        self.run(async move {
            let _end = end;
            work.await
        })
    }

    /// Run `work` until the wallet closes, with nobody told of it.
    fn run<F>(&self, work: F) -> Result<JoinHandle<Option<F::Output>>, WalletError>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let mut closing = self.closing.clone();
        runtime::spawn(async move {
            tokio::select! {
                biased;
                _ = closing.wait_for(|closing| *closing) => None,
                done = work => Some(done),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_senders_wait_for_a_try_fails_once_the_wallet_closes() {
        let closing = watch::Sender::new(false);
        let (senders, _turns) = Senders::new(closing.subscribe(), Calls::default());
        let (told, tried) = oneshot::channel();
        told.send(()).unwrap();
        assert!(senders.wait_for(tried).await.is_ok());
        let tried = senders.tried(["message".to_owned()].into());
        closing.send_replace(true);
        let ended = senders.wait_for(tried).await;
        assert!(matches!(ended, Err(WalletError::Closed)), "{ended:?}");
    }
}
