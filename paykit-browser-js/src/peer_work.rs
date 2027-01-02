//! The wallet's requests to other people's servers, one task per contact ([`Peers`]).
//!
//! A call only notes its messages. After every command the driver asks the SDK whose servers are
//! to be asked for something ([`Paykit::work_due`]), and starts a task for each contact that has
//! none. The task takes short turns in the wallet ([`Paykit::peer_step`]) and makes its requests
//! between them, without the wallet. So a contact that can't be reached holds up neither a call
//! nor the messages to others (Dispatch spec 11). A contact whose own message waits for them to be
//! looked up has a task too (Dispatch spec 8.2), and so has each look-up of a payee's Dispatch
//! that a call didn't wait for ([`Paykit::take_look_ups`]).
//!
//! Every task, and whoever waits for one, ends as the wallet closes.

use std::collections::{BTreeMap, BTreeSet};
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;

use futures_channel::oneshot;
use paykit_sdk::{MessageDelivery, Paykit, PeerWork, StepAnswer, StepAsk};
use pubky_dispatch_client::app::DEFAULT_CALL_BUDGET_MS;
use pubky_dispatch_client::transport::BoxFuture;

use crate::driver::{Shared, Wallet};
use crate::error::WalletError;
use crate::runtime::{is_over, started, Runtime};

/// Where a message stands once its try has ended.
type Delivered = Result<Option<MessageDelivery>, WalletError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskKind {
    /// It sends messages to a contact.
    Sends,
    /// It looks up the sender of a received message that waits for it.
    LooksUp,
    /// Nothing waits for it: it asks a newly added contact to send again (Paykit spec 9), or looks
    /// up a payee for the next payment (Paykit spec 4).
    Unawaited,
}

struct Task {
    kind: TaskKind,
    /// Dropped as the task ends.
    ended: Vec<oneshot::Sender<()>>,
}

#[derive(Default)]
struct State {
    /// No task and no wait begins any more.
    closed: bool,
    /// The contacts whose task hasn't made its first step yet, and whether it looks them up. Until
    /// then their work is listed as due.
    starting: BTreeSet<([u8; 32], bool)>,
    running: BTreeMap<u64, Task>,
    /// The number of the next task.
    next: u64,
    /// Those who wait until none of these messages is still to be tried.
    tries: Vec<(BTreeSet<String>, oneshot::Sender<()>)>,
    /// Those who wait to be told where a message stands then.
    deliveries: Vec<(String, oneshot::Sender<Delivered>)>,
    /// Those who wait for the wallet to close, each task among them.
    open: Vec<oneshot::Sender<()>>,
    /// A loop follows the feed.
    followed: bool,
}

/// The tasks of one wallet, and whoever waits for them.
pub(crate) struct Tasks {
    pub(crate) runtime: Arc<dyn Runtime>,
    state: Mutex<State>,
}

/// Dropped with its task, however that ends.
struct End {
    tasks: Arc<Tasks>,
    number: u64,
}

impl Drop for End {
    fn drop(&mut self) {
        let ended = self.tasks.state().running.remove(&self.number);
        // Those who wait for it are told without the lock.
        drop(ended);
    }
}

/// The one loop that follows the feed. Another can begin once this is dropped.
pub(crate) struct Following(Arc<Tasks>);

impl Drop for Following {
    fn drop(&mut self) {
        self.0.state().followed = false;
    }
}

impl Tasks {
    pub(crate) fn new(runtime: Arc<dyn Runtime>) -> Self {
        Self {
            runtime,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `work` in a task of its own, until the wallet closes.
    fn spawn(self: &Arc<Self>, kind: TaskKind, work: impl Future<Output = ()> + Send + 'static) {
        let number = {
            let mut state = self.state();
            if state.closed {
                return;
            }
            let number = state.next;
            state.next += 1;
            let ended = Vec::new();
            state.running.insert(number, Task { kind, ended });
            number
        };
        let end = End {
            tasks: Arc::clone(self),
            number,
        };
        self.runtime.spawn(Box::pin(async move {
            let end = end;
            let _ = end.tasks.unless_closed(work).await;
        }));
    }

    /// End every task and every wait, and begin no other.
    pub(crate) fn close(&self) {
        let ended = {
            let mut state = self.state();
            state.closed = true;
            (
                std::mem::take(&mut state.running),
                std::mem::take(&mut state.tries),
                std::mem::take(&mut state.deliveries),
                std::mem::take(&mut state.open),
            )
        };
        drop(ended);
    }

    pub(crate) fn closed(&self) -> bool {
        self.state().closed
    }

    /// Ends as the wallet closes, or at once if it has closed.
    pub(crate) fn until_closed(&self) -> BoxFuture<'static, ()> {
        let (open, closed) = oneshot::channel();
        let mut state = self.state();
        if !state.closed {
            state.open.retain(|open| !open.is_canceled());
            state.open.push(open);
        }
        Box::pin(async move {
            let _ = closed.await;
        })
    }

    /// What `work` gives.
    ///
    /// # Errors
    ///
    /// [`WalletError::Closed`] once the wallet closes, which ends `work` where it is.
    pub(crate) async fn unless_closed<T>(
        &self,
        work: impl Future<Output = T>,
    ) -> Result<T, WalletError> {
        let mut closed = self.until_closed();
        let mut work = pin!(work);
        poll_fn(|cx| {
            // First, so that a closed wallet makes no further request.
            if closed.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(WalletError::Closed));
            }
            work.as_mut().poll(cx).map(Ok)
        })
        .await
    }

    /// The right to follow the feed, which one loop has at a time. `None` while another has it.
    pub(crate) fn follow(self: &Arc<Self>) -> Option<Following> {
        let followed = std::mem::replace(&mut self.state().followed, true);
        (!followed).then(|| Following(Arc::clone(self)))
    }

    /// Ends once each of `messages` was tried, or the wallet can't go on with it, or closes. For a
    /// job of the worker, which looks at the waits after it.
    pub(crate) fn tried(&self, messages: BTreeSet<String>) -> oneshot::Receiver<()> {
        let (told, tried) = oneshot::channel();
        let mut state = self.state();
        if !state.closed {
            state.tries.push((messages, told));
        }
        tried
    }

    /// Where `msg_id` stands once its try has ended, or at once if none is due. It gives nothing
    /// once the wallet closes. For a job of the worker, as [`Self::tried`].
    pub(crate) fn delivery(&self, msg_id: String) -> oneshot::Receiver<Delivered> {
        let (tell, told) = oneshot::channel();
        let mut state = self.state();
        if !state.closed {
            state.deliveries.push((msg_id, tell));
        }
        told
    }

    fn has_waits(&self) -> bool {
        let state = self.state();
        !state.tries.is_empty() || !state.deliveries.is_empty()
    }

    /// End the waits for the messages that are no longer among those `left` to try. Returns those
    /// whose outcome is to be told.
    fn end_waits(&self, left: &BTreeSet<String>) -> Vec<(String, oneshot::Sender<Delivered>)> {
        let mut state = self.state();
        state
            .tries
            .retain(|(messages, told)| !told.is_canceled() && !messages.is_disjoint(left));
        let waits = std::mem::take(&mut state.deliveries).into_iter();
        let (waiting, tried) = waits
            .filter(|(_, tell)| !tell.is_canceled())
            .partition(|(msg_id, _)| left.contains(msg_id));
        state.deliveries = waiting;
        tried
    }

    /// Wait until the tasks there are now have ended, but for those nothing waits for. Of those
    /// that start meanwhile only the look-ups of senders count: each that ends makes room for the
    /// next. It waits for no further ones after 20 seconds.
    pub(crate) async fn finish(&self) {
        let mut budget = started(&*self.runtime, DEFAULT_CALL_BUDGET_MS).await;
        let mut running = self.running(|kind| kind != TaskKind::Unawaited);
        while !running.is_empty() {
            for ended in running {
                let _ = ended.await;
            }
            if is_over(&mut budget).await {
                return;
            }
            running = self.running(|kind| kind == TaskKind::LooksUp);
        }
    }

    /// The ends of the tasks there are now.
    fn running(&self, which: impl Fn(TaskKind) -> bool) -> Vec<oneshot::Receiver<()>> {
        let mut state = self.state();
        let running = state.running.values_mut().filter(|task| which(task.kind));
        let ends = running.map(|task| {
            let (tell, ended) = oneshot::channel();
            task.ended.push(tell);
            ended
        });
        ends.collect()
    }
}

/// The driver of a wallet, as its tasks reach it.
pub struct Peers<W: Wallet>(pub(crate) Arc<Shared<W>>);

impl Peers<Paykit> {
    /// Start a task for each contact whose servers are to be asked for something, and one for each
    /// payee's Dispatch a call began to ask, and end the waits for the messages that were tried.
    /// The driver does it after everything that used `wallet`.
    pub(crate) async fn start(&self, wallet: &mut Paykit) {
        let tasks = &self.0.tasks;
        for look_up in wallet.take_look_ups() {
            let shared = Arc::clone(&self.0);
            tasks.spawn(TaskKind::Unawaited, async move {
                // Its answer counts for the next payment also when nobody waits for it now.
                look_up.ask().await;
                let turn = shared.turn(|wallet| {
                    Box::pin(async move { Ok(wallet.look_up_answered(look_up).await?) })
                });
                let _ = turn.await;
            });
        }
        for work in wallet.work_due() {
            let starts = (work.contact(), work.looks_up());
            if !tasks.state().starting.insert(starts) {
                continue;
            }
            let kind = if work.looks_up() {
                TaskKind::LooksUp
            } else if wallet.asks_new_contact(&work) {
                TaskKind::Unawaited
            } else {
                TaskKind::Sends
            };
            tasks.spawn(kind, ask_contact(Arc::clone(&self.0), work, kind));
        }
        if tasks.has_waits() {
            for (msg_id, tell) in tasks.end_waits(&wallet.messages_to_send()) {
                // Read here: a call of its own would wait behind whatever was queued meanwhile.
                let delivery = wallet.message_delivery(&msg_id).await;
                let _ = tell.send(delivery.map_err(WalletError::from));
            }
        }
    }
}

/// Ask the servers of a contact for all that is due there.
async fn ask_contact(shared: Arc<Shared<Paykit>>, work: PeerWork, kind: TaskKind) {
    let mut answer = None;
    loop {
        let (tasks, now) = (Arc::clone(&shared.tasks), work.clone());
        let step = shared.turn(move |wallet| {
            Box::pin(async move {
                let starts = (now.contact(), now.looks_up());
                tasks.state().starting.remove(&starts);
                Ok(wallet.peer_step(&now, answer).await?)
            })
        });
        // A step that fails puts the work off itself.
        let Ok(Some(ask)) = step.await else { return };
        answer = answer_to(&shared.tasks, ask, kind).await;
        if answer.is_none() {
            break;
        }
    }
    // Listed again at once otherwise. Its messages stay queued for the next flush.
    let put_off = shared.turn(move |wallet| {
        Box::pin(async move {
            wallet.app_mut().put_off(&work);
            Ok(())
        })
    });
    let _ = put_off.await;
}

/// Make the request, in a task of its own: a panic in it, of the host's code too, ends only that
/// one. `None` when it ended without an answer.
async fn answer_to(tasks: &Arc<Tasks>, ask: StepAsk, kind: TaskKind) -> Option<StepAnswer> {
    let (give, given) = oneshot::channel();
    tasks.spawn(kind, async move {
        let _ = give.send(ask.ask().await);
    });
    given.await.ok()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
