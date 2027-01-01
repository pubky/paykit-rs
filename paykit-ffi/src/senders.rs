//! The wallet's requests to other people's servers, one task per contact. A call only queues
//! its messages; the contact's task goes on in short turns on the wallet's worker and asks the
//! contact's servers in between, without the wallet. So a contact that can't be reached holds up
//! neither a call nor the messages to others (Dispatch spec 11). A contact whose own message
//! waits for them to be looked up has a task too, so a receive waits for no contact either
//! (Dispatch spec 8.2). What a call asks of a payee is asked here too,
//! between the call's turns.

use crate::{
    runtime, swap_requests,
    wallet::{job, refuse_waiting, Calls, Job},
    MessageDelivery, WalletError,
};
use paykit_sdk::{PayeeAsk, PayeeLookUp, Paykit, WaitingCall};
use pubky_dispatch_client::{app::PeerWork, transport::BoxFuture};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};

/// A task's turn on the wallet's worker.
pub(crate) struct Turn {
    job: Job,
    /// Its count among the calls that wait.
    waiting: WaitingCall,
    /// Set for a step of the sends to a contact.
    step: Option<Step>,
}

struct Step {
    contact: [u8; 32],
    /// It takes an answer of the contact's servers. As a rule it then makes no request itself,
    /// while the first step to a contact may write their reply grant or read the lists.
    takes_answer: bool,
}

impl Turn {
    pub(crate) async fn run(self, app: &mut Paykit) {
        // What was taken waits no more.
        drop(self.waiting);
        (self.job)(app).await;
    }

    /// Whether somebody waits for a message to the contact it sends to.
    fn is_awaited(&self, open: &Open) -> bool {
        let awaited = |step: &Step| open.awaits(&step.contact);
        self.step.as_ref().is_some_and(awaited)
    }

    /// Whether it goes before the calls that can wait too.
    fn is_short(&self, open: &Open) -> bool {
        self.step.as_ref().is_some_and(|step| step.takes_answer) && self.is_awaited(open)
    }
}

/// The turns that wait for the wallet's worker, in the order they came. The messages to one contact
/// keep their order whichever goes first: a contact has one turn of its sends at most, or more once
/// a request outlived its time limit, as when the device slept, and then only one of them goes on.
pub(crate) struct Turns {
    queue: mpsc::UnboundedReceiver<Turn>,
    waiting: VecDeque<Turn>,
    calls: Calls,
    open: Arc<Mutex<Open>>,
}

impl Turns {
    /// The next turn: the first of a send somebody waits for, or else the first of all. It waits
    /// for one while there is none, and loses none where that wait is dropped. The others would wait
    /// for ever only in a host that keeps waiting for sends to ever new contacts and never reads:
    /// such a send is one action of the user with a few turns, and each receive takes all that wait.
    pub(crate) async fn next(&mut self) -> Option<Turn> {
        if self.count() == 0 {
            let turn = self.queue.recv().await?;
            self.waiting.push_back(turn);
        }
        let mut waiting = self.count();
        self.next_of(&mut waiting)
    }

    /// How many wait now. Each later one stands behind them, so with this count
    /// [`Self::next_of`] and [`Self::next_short`] take none that came since.
    pub(crate) fn count(&mut self) -> usize {
        while let Ok(turn) = self.queue.try_recv() {
            self.waiting.push_back(turn);
        }
        self.waiting.len()
    }

    /// Take the next of the first `left` turns, which it counts down: one of a send somebody
    /// waits for, or else the first.
    pub(crate) fn next_of(&mut self, left: &mut usize) -> Option<Turn> {
        self.take(left, Turn::is_awaited)
            .or_else(|| self.take(left, |_, _| true))
    }

    /// As [`Self::next_of`], only one that goes before the calls that can wait. None while another
    /// call waits, such as a payment ([`Calls::first`]).
    pub(crate) fn next_short(&mut self, left: &mut usize) -> Option<Turn> {
        if self.calls.first.any() {
            return None;
        }
        self.take(left, Turn::is_short)
    }

    fn take(&mut self, left: &mut usize, which: fn(&Turn, &Open) -> bool) -> Option<Turn> {
        let open = lock(&self.open);
        let mut waiting = self.waiting.iter().take(*left);
        let at = waiting.position(|turn| which(turn, &open))?;
        *left -= 1;
        self.waiting.remove(at)
    }

    /// Drop those that wait, and every later one ([`refuse_waiting`]).
    pub(crate) async fn refuse(self) {
        refuse_waiting(self.queue).await;
    }
}

/// Starts the tasks of one wallet, and waits for them.
#[derive(Clone)]
pub(crate) struct Senders {
    /// The tasks' turns. The worker takes one when no call waits, and one of a send somebody waits
    /// for sooner ([`Turns`]).
    turns: mpsc::UnboundedSender<Turn>,
    /// Where each turn counts while it waits, so that a read ends for it.
    calls: Calls,
    /// Set, or left by its sender, once the wallet closes: every task and every wait ends then.
    closing: watch::Receiver<bool>,
    open: Arc<Mutex<Open>>,
    /// How many turns the tasks asked for so far.
    #[cfg(test)]
    pub(crate) turns_asked: Arc<std::sync::atomic::AtomicUsize>,
    /// How many look-ups of a payee that no flush waits for are still to end, each with the turn
    /// that takes its answer.
    #[cfg(test)]
    pub(crate) look_ups_left: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Default)]
struct Open {
    /// The work whose task hasn't made its first step yet: until then it is listed as due.
    starting: HashSet<PeerWork>,
    tasks: Vec<Task>,
    /// The messages somebody waits for, who is told once none of them is still to be tried.
    waits: Vec<(BTreeSet<String>, oneshot::Sender<()>)>,
    awaited: Vec<Awaited>,
    /// The pass of swap requests started last for each provider.
    passes: HashMap<[u8; 32], LastPass>,
}

/// A message whose outcome the host waits for.
struct Awaited {
    msg_id: String,
    /// Its recipient, unless the outbox can't say.
    to: Option<[u8; 32]>,
    tell: oneshot::Sender<Delivered>,
}

/// Where a message stands once its try has ended.
type Delivered = Result<Option<MessageDelivery>, WalletError>;

impl Open {
    /// Whether somebody still waits for a message to `contact`.
    fn awaits(&self, contact: &[u8; 32]) -> bool {
        let mut awaited = self.awaited.iter();
        awaited.any(|awaited| awaited.to == Some(*contact) && !awaited.tell.is_closed())
    }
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
    pub(crate) fn new(closing: watch::Receiver<bool>, calls: Calls) -> (Self, Turns) {
        let (turns, queue) = mpsc::unbounded_channel();
        let senders = Self {
            turns,
            calls: calls.clone(),
            closing,
            open: Arc::default(),
            #[cfg(test)]
            turns_asked: Arc::default(),
            #[cfg(test)]
            look_ups_left: Arc::default(),
        };
        let turns = Turns {
            queue,
            waiting: VecDeque::new(),
            calls,
            open: senders.open.clone(),
        };
        (senders, turns)
    }

    /// Start a task for each contact whose servers are to be asked for something, and one for each
    /// payee's Dispatch that was asked, and end the waits for the messages that were tried. The
    /// worker does it after every use of `app`, before the caller has its answer.
    pub(crate) async fn start(&self, app: &mut Paykit) {
        for look_up in app.take_look_ups() {
            let senders = self.clone();
            #[cfg(test)]
            self.look_ups_left
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // No flush waits for it.
            let _ = self.run(async move {
                // Its answer counts for the next payment also when nobody waits for it now.
                look_up.ask().await;
                let turn = senders
                    .turn(|app| Box::pin(async move { Ok(app.look_up_answered(look_up).await?) }));
                let _ = turn.await;
                #[cfg(test)]
                senders
                    .look_ups_left
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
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
        for Awaited { msg_id, tell, .. } in self.end_waits(app) {
            // Read here: a call of its own would wait behind whatever was queued meanwhile.
            let delivery = app.message_delivery(&msg_id).await;
            let delivery = delivery.map(|delivery| delivery.map(Into::into));
            let _ = tell.send(delivery.map_err(Into::into));
        }
    }

    /// End the waits for the messages that were tried. Returns those whose outcome is to be told.
    fn end_waits(&self, app: &Paykit) -> Vec<Awaited> {
        let mut open = self.open();
        if open.waits.is_empty() && open.awaited.is_empty() {
            return Vec::new();
        }
        let left = app.messages_to_send();
        open.waits
            .retain(|(messages, _)| !messages.is_disjoint(&left));
        let awaited = std::mem::take(&mut open.awaited);
        let awaited = awaited.into_iter().filter(|one| !one.tell.is_closed());
        let (still, tried) = awaited.partition(|one| left.contains(&one.msg_id));
        open.awaited = still;
        tried
    }

    /// Drop every pending wait so callers waiting on `flush` or `message_delivery_after_try`
    /// unblock immediately after the wallet worker exits. Must be called only after `closing`
    /// has been marked true so `wait_for` returns `WalletError::Closed` rather than `Ok(())`.
    pub(crate) fn abort_waits(&self) {
        let mut open = self.open();
        open.waits.clear();
        open.awaited.clear();
    }

    /// Ask the servers of a contact for all that is due there. A step that fails leaves its
    /// messages queued for the next flush, and so does a panic of the host in a request.
    async fn ask(&self, work: PeerWork, kind: TaskKind) {
        let mut answer = None;
        loop {
            let (senders, now) = (self.clone(), work.clone());
            let step = (!work.looks_up()).then(|| Step {
                contact: work.contact(),
                takes_answer: answer.is_some(),
            });
            let step = self.turn_of(step, move |app| {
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

    /// What tells where `msg_id` stands once its try has ended, or at once if none is due. For a
    /// job of the worker, as [`Self::tried`]. Until then the turns of the sends to its recipient
    /// go before the others ([`Turns`]).
    pub(crate) async fn awaited(
        &self,
        app: &Paykit,
        msg_id: String,
    ) -> oneshot::Receiver<Delivered> {
        // Where this can't be read the message only goes in its usual place.
        let to = app.app().outbox_delivery(&msg_id).await.ok().flatten();
        let to = to.map(|delivery| delivery.to);
        let (tell, told) = oneshot::channel();
        self.open().awaited.push(Awaited { msg_id, to, tell });
        told
    }

    /// Wait for `tried` ([`Self::tried`]), or fail with `Closed` once the wallet closes.
    pub(crate) async fn wait_for(&self, tried: impl Future) -> Result<(), WalletError> {
        let mut closing = self.closing.clone();
        tokio::select! {
            biased;
            _ = closing.wait_for(|closing| *closing) => Err(WalletError::Closed),
            _ = tried => {
                if *self.closing.borrow() || self.closing.has_changed().is_err() {
                    Err(WalletError::Closed)
                } else {
                    Ok(())
                }
            }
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
        lock(&self.open)
    }

    /// Run `call` on the wallet's worker, behind every call that waits there.
    pub(crate) async fn turn<T, F>(&self, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        self.turn_of(None, call).await
    }

    /// [`Self::turn`] for a `step` of the sends to a contact, which can go sooner ([`Turns`]).
    async fn turn_of<T, F>(&self, step: Option<Step>, call: F) -> Result<T, WalletError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Paykit) -> BoxFuture<'a, Result<T, WalletError>> + Send + 'static,
    {
        let (job, answered) = job(self.clone(), call, false);
        let waiting = self.calls.add();
        let turn = Turn { job, waiting, step };
        self.turns.send(turn).map_err(|_| WalletError::Closed)?;
        #[cfg(test)]
        self.turns_asked
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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

fn lock(open: &Mutex<Open>) -> MutexGuard<'_, Open> {
    open.lock().unwrap_or_else(PoisonError::into_inner)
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

    /// Queue a turn of the sends to `contact`, or another one.
    fn queue(senders: &Senders, contact: Option<u8>, takes_answer: bool) {
        let step = contact.map(|contact| Step {
            contact: [contact; 32],
            takes_answer,
        });
        let turn = Turn {
            job: Box::new(|_| Box::pin(async {})),
            waiting: senders.calls.add(),
            step,
        };
        assert!(senders.turns.send(turn).is_ok());
    }

    /// Wait for a message to `contact` until what this returns is dropped.
    fn wait_for_one_to(senders: &Senders, contact: u8) -> oneshot::Receiver<Delivered> {
        let (tell, told) = oneshot::channel();
        senders.open().awaited.push(Awaited {
            msg_id: contact.to_string(),
            to: Some([contact; 32]),
            tell,
        });
        told
    }

    fn contact(turn: Option<Turn>) -> Option<u8> {
        turn.map(|turn| turn.step.map_or(0, |step| step.contact[0]))
    }

    #[test]
    fn test_senders_turns_of_awaited_sends_go_first() {
        let closing = watch::Sender::new(false);
        let (senders, mut turns) = Senders::new(closing.subscribe(), Calls::default());
        assert!(turns.next_short(&mut 0).is_none());
        queue(&senders, None, false);
        queue(&senders, Some(1), true);
        // The first step to a contact may make a request: it goes before no call.
        queue(&senders, Some(2), false);
        queue(&senders, Some(3), true);
        queue(&senders, Some(4), true);
        let _awaited = [2, 3, 4, 5].map(|contact| wait_for_one_to(&senders, contact));
        let mut left = turns.count();
        assert_eq!(contact(turns.next_short(&mut left)), Some(3));
        // One that comes in between isn't among them.
        queue(&senders, Some(5), true);
        // A payment that comes in between goes before the rest.
        let payment = senders.calls.first.add();
        assert!(turns.next_short(&mut left).is_none());
        drop(payment);
        assert_eq!(contact(turns.next_short(&mut left)), Some(4));
        assert!(turns.next_short(&mut left).is_none());

        // A receive takes those that wait as it begins, the awaited one first.
        assert_eq!((left, turns.count()), (3, 4));
        for expected in [Some(2), Some(0), Some(1), None] {
            assert_eq!(contact(turns.next_of(&mut left)), expected);
        }
        assert_eq!(turns.count(), 1);
    }

    #[test]
    fn test_senders_turn_goes_in_its_place_once_nobody_waits() {
        let closing = watch::Sender::new(false);
        let (senders, mut turns) = Senders::new(closing.subscribe(), Calls::default());
        queue(&senders, Some(1), true);
        queue(&senders, Some(2), true);
        drop(wait_for_one_to(&senders, 2));
        let mut left = turns.count();
        assert!(turns.next_short(&mut left).is_none());
        assert_eq!(contact(turns.next_of(&mut left)), Some(1));
    }

    #[tokio::test]
    async fn test_senders_abort_waits_after_closing_fails_waits_with_closed() {
        let closing = Arc::new(watch::Sender::new(false));
        let (senders, _turns) = Senders::new(closing.subscribe(), Calls::default());
        let tried = senders.tried(["msg-1".to_owned()].into());
        let awaited = wait_for_one_to(&senders, 1);
        // Matches WorkerClose::drop ordering: mark closing before clearing waits so
        // wait_for returns Err(Closed) instead of Ok(()).
        closing.send_replace(true);
        senders.abort_waits();
        let waited = senders.wait_for(tried).await;
        assert!(matches!(waited, Err(WalletError::Closed)), "{waited:?}");
        assert!(awaited.await.is_err());
    }

    #[tokio::test]
    async fn test_senders_wait_for_rechecks_closing_when_tried_resolves_after_close() {
        use std::task::Poll;

        // Arm 1 (`closing.wait_for`) returns `Pending` before arm 2 (`tried`) runs in the same
        // `select!` poll; closing inside arm 2 must still be caught by the recheck and return
        // `Closed` rather than `Ok(())`.
        let closing = Arc::new(watch::Sender::new(false));
        let (senders, _turns) = Senders::new(closing.subscribe(), Calls::default());
        let waited = senders
            .wait_for(std::future::poll_fn(|_| {
                closing.send_replace(true);
                senders.abort_waits();
                Poll::Ready(())
            }))
            .await;
        assert!(matches!(waited, Err(WalletError::Closed)), "{waited:?}");

        // Same inter-arm race when the last `closing` sender drops without writing `true`.
        let closing = watch::Sender::new(false);
        let (senders, _turns) = Senders::new(closing.subscribe(), Calls::default());
        let mut sender = Some(closing);
        let waited = senders
            .wait_for(std::future::poll_fn(|_| {
                sender.take();
                Poll::Ready(())
            }))
            .await;
        assert!(matches!(waited, Err(WalletError::Closed)), "{waited:?}");
    }
}
