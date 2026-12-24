//! The wallet's sends, one task per contact. A call only queues its messages; the contact's
//! task tries them in short turns on the wallet's worker and asks the contact's Homeserver in
//! between, without the wallet. So a contact that can't be reached holds up neither a call nor
//! the messages to others (Dispatch spec 11). The same task looks up a contact whose own
//! message waits for it, so a receive waits for no contact either (Dispatch spec 8.2). What a
//! call asks of a payee is asked here too, between the call's turns.

use crate::{
    runtime, swap_requests,
    wallet::{job, Job},
    MessageDelivery, WalletError,
};
use paykit_sdk::{PayeeAsk, PayeeLookUp, Paykit, SendStep, Sending};
use pubky_dispatch_client::{
    app::{PeerAsk, DEFAULT_CALL_BUDGET_MS},
    transport::BoxFuture,
};
use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{
    sync::{mpsc, watch, Notify, Semaphore},
    task::JoinHandle,
    time::Instant,
};

/// How many contacts are looked up at once. Those the last try couldn't reach have as many
/// places of their own, so they never take the others'.
const LOOKUPS_AT_ONCE: usize = 32;

/// What a call that sent one message answers.
pub(crate) trait Sent {
    /// The message's ID and where it stands.
    fn message(&mut self) -> (&str, &mut MessageDelivery);
}

/// Starts the tasks that send for one wallet, and waits for them.
#[derive(Clone)]
pub(crate) struct Senders {
    /// The tasks' turns. The worker takes one when no call waits.
    turns: mpsc::UnboundedSender<Job>,
    /// Set, or left by its sender, once the wallet closes: every task ends then.
    closing: watch::Receiver<bool>,
    open: Arc<Mutex<HashMap<Sends, Task>>>,
    lookups: Arc<Semaphore>,
    lookups_of_unreached: Arc<Semaphore>,
}

/// What a task sends.
#[derive(PartialEq, Eq, Hash)]
enum Sends {
    /// The messages to a contact.
    Messages([u8; 32]),
    /// The swap requests to a provider that wait for their reply grant.
    SwapRequests([u8; 32]),
}

/// A task that sends to one contact and looks them up.
struct Task {
    /// Loses its sender, in [`Running`], when the task ends, however it ends.
    ended: watch::Receiver<()>,
    /// Whether a received message waits for the contact's look-up.
    looks_up: bool,
    /// Told when a call waits for the task, whose lookup then waits for no place.
    waited_for: Arc<Notify>,
}

impl Task {
    fn is_running(&self) -> bool {
        self.ended.has_changed().is_ok()
    }
}

/// A [`Task`]'s own side of it, held for as long as it may still send.
struct Running {
    _end: watch::Sender<()>,
    waited_for: Arc<Notify>,
}

/// The swap requests of one flush.
#[must_use = "its tasks go on, but their failures are told to no one"]
pub(crate) struct SwapRequests {
    /// How those went whose provider needed no lookup.
    sent: Result<(), WalletError>,
    /// One for each of the other providers.
    tasks: Vec<JoinHandle<Option<Result<(), WalletError>>>>,
}

impl SwapRequests {
    /// Wait until every provider had its turn. Returns the first failure.
    pub(crate) async fn finish(self) -> Result<(), WalletError> {
        let mut sent = self.sent;
        for task in self.tasks {
            let ended = task.await.ok().flatten();
            sent = sent.and(ended.unwrap_or(Err(WalletError::Closed)));
        }
        sent
    }
}

impl Senders {
    /// The senders of a wallet, and the turns its worker takes for them.
    pub(crate) fn new(closing: watch::Receiver<bool>) -> (Self, mpsc::UnboundedReceiver<Job>) {
        let (turns, queue) = mpsc::unbounded_channel();
        let senders = Self {
            turns,
            closing,
            open: Arc::default(),
            lookups: Arc::new(Semaphore::new(LOOKUPS_AT_ONCE)),
            lookups_of_unreached: Arc::new(Semaphore::new(LOOKUPS_AT_ONCE)),
        };
        (senders, queue)
    }

    /// Start a task for each contact that has messages to send, or has to be looked up, and no
    /// task yet, and one for each payee's Dispatch that was asked. The worker does it after
    /// every use of `app`, before the caller has its answer.
    pub(crate) fn start(&self, app: &mut Paykit) {
        for look_up in app.take_look_ups() {
            let senders = self.clone();
            let _ = self.spawn(async move {
                // Its answer counts for the next payment also when nobody waits for it now.
                look_up.ask().await;
                let turn = senders
                    .turn(|app| Box::pin(async move { Ok(app.look_up_answered(look_up).await?) }));
                let _ = turn.await;
            });
        }
        for sending in app.take_sendings() {
            let running = self.begin(Sends::Messages(sending.to()), sending.looks_up());
            let senders = self.clone();
            // The worker runs on the runtime, so there is one.
            let _ = self.spawn(async move { senders.send(sending, running).await });
        }
    }

    /// Note a task that begins.
    fn begin(&self, sends: Sends, looks_up: bool) -> Running {
        let (end, ended) = watch::channel(());
        let waited_for = Arc::new(Notify::new());
        let task = Task {
            ended,
            looks_up,
            waited_for: Arc::clone(&waited_for),
        };
        let mut open = self.open();
        open.retain(|_, task| task.is_running());
        open.insert(sends, task);
        Running {
            _end: end,
            waited_for,
        }
    }

    /// Send a contact's messages. A step that fails leaves them queued for the next flush.
    async fn send(&self, sending: Sending, running: Running) {
        let lookups = if sending.unreached() {
            &self.lookups_of_unreached
        } else {
            &self.lookups
        };
        let mut next = Some(sending);
        while let Some(sending) = next {
            let step = self.turn(|app| Box::pin(async move { Ok(app.send_step(sending).await?) }));
            next = match step.await {
                Ok(SendStep::Ask(ask)) => {
                    let _place = tokio::select! {
                        place = lookups.acquire() => Some(place),
                        () = running.waited_for.notified() => None,
                    };
                    Some(ask.ask().await)
                }
                Ok(SendStep::Again(sending)) => Some(sending),
                Ok(SendStep::Done) | Err(_) => None,
            };
        }
    }

    /// Ask the payee's servers for what a call needs before its next turn.
    pub(crate) async fn ask_payee(&self, ask: PayeeAsk) -> Result<PayeeLookUp, WalletError> {
        let asked = self
            .spawn(ask.ask())?
            .await
            .map_err(|_| WalletError::Closed)?;
        asked.ok_or(WalletError::Closed)
    }

    /// In a flush: send the swap requests that wait for their reply grant. Those to a provider
    /// that has to be looked up go in a task of its own, the others at once. A provider that has
    /// a task of an earlier flush is left to it.
    pub(crate) async fn send_swap_requests(
        &self,
        app: &mut Paykit,
    ) -> Result<SwapRequests, WalletError> {
        let mut known = BTreeSet::new();
        let mut lookups = Vec::new();
        for provider in swap_requests::providers(app).await? {
            let task = Sends::SwapRequests(provider);
            if self.open().get(&task).is_some_and(Task::is_running) {
                continue;
            }
            match app.app_mut().recipient_lookup(&provider).await? {
                Some(lookup) => lookups.push((provider, lookup)),
                None => {
                    known.insert(provider);
                }
            }
        }
        let sent = match swap_requests::send_requests(app, |to| known.contains(to)).await {
            // The call's own answer, so that the worker looks for the app's removal ([`job`]).
            Err(error) if error.refuses_app() => return Err(error),
            sent => sent,
        };
        let mut tasks = Vec::new();
        for (provider, lookup) in lookups {
            tasks.push(self.send_swap_requests_to(provider, lookup)?);
        }
        Ok(SwapRequests { sent, tasks })
    }

    /// Look the swap provider up, then send it the requests that wait for their reply grant.
    fn send_swap_requests_to(
        &self,
        provider: [u8; 32],
        lookup: PeerAsk,
    ) -> Result<JoinHandle<Option<Result<(), WalletError>>>, WalletError> {
        let running = self.begin(Sends::SwapRequests(provider), false);
        let senders = self.clone();
        self.spawn(async move {
            let copy = {
                let _place = senders.lookups.acquire().await;
                lookup.ask().await
            };
            let turn = senders.turn(move |app| {
                Box::pin(async move {
                    // It ends with the turn, so the next flush leaves no request to it that the
                    // turn didn't see.
                    let _running = running;
                    app.refuse_removed()?;
                    let _held = app.app_mut().take_recipient(copy).await?;
                    swap_requests::send_requests(app, |to| *to == provider).await
                })
            });
            turn.await
        })
    }

    /// Wait until the task that sends the messages to `to` has ended, if there is one.
    pub(crate) async fn finish(&self, to: [u8; 32]) {
        let task = self.open().get(&Sends::Messages(to)).map(|task| {
            task.waited_for.notify_one();
            task.ended.clone()
        });
        if let Some(mut ended) = task {
            while ended.changed().await.is_ok() {}
        }
    }

    /// Wait until the tasks there are now have ended. Of those that start meanwhile, only the
    /// look-ups that received messages wait for count: each that ends makes room for the next.
    /// It waits for no further ones once the time of a call's sends is over.
    pub(crate) async fn finish_all(&self) {
        let began = Instant::now();
        let mut tasks = self.running(|_| true);
        while !tasks.is_empty() {
            for mut ended in tasks {
                while ended.changed().await.is_ok() {}
            }
            let over = began.elapsed().as_millis() >= u128::from(DEFAULT_CALL_BUDGET_MS);
            tasks = self.running(|task| task.looks_up && !over);
        }
    }

    /// The ends of the tasks there are now.
    #[cfg(test)]
    pub(crate) fn under_way(&self) -> Vec<watch::Receiver<()>> {
        self.running(|_| true)
    }

    fn running(&self, which: impl Fn(&Task) -> bool) -> Vec<watch::Receiver<()>> {
        let open = self.open();
        let tasks = open
            .values()
            .filter(|task| task.is_running() && which(task));
        tasks.map(|task| task.ended.clone()).collect()
    }

    fn open(&self) -> MutexGuard<'_, HashMap<Sends, Task>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `call` on the wallet's worker, behind every call that waits there.
    async fn turn<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let (turn, answered) = job(self.clone(), call, false);
        self.turns.send(turn).map_err(|_| WalletError::Closed)?;
        answered.await.map_err(|_| WalletError::Closed)?
    }

    /// Run `work` until the wallet closes.
    fn spawn<F>(&self, work: F) -> Result<JoinHandle<Option<F::Output>>, WalletError>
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
