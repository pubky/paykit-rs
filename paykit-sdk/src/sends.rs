//! Sending apart from the calls of the wallet. A call only notes its messages: the host then
//! makes the requests they need of other people's servers without the wallet, for each contact
//! on its own ([`Paykit::work_due`], [`Paykit::peer_step`]). A contact that can't be reached
//! holds up neither the wallet nor the messages to others (Dispatch spec 11).
//!
//! A contact whose own message waits to be judged by their newest `identity.json` is looked up
//! the same way, so a read of the feed waits for no contact either (Dispatch spec 8.2).

use std::collections::BTreeSet;

use pubky_dispatch_client::app::{
    AppError, PeerWork, ReceiveReport, StepAnswer, StepAsk, WaitingCalls,
};

use crate::error::Result;
use crate::paykit::Paykit;
use crate::send_holds::CarriedTime;
use crate::state::key;

/// What the sends go on with from one step to the next. In memory only: a load begins with
/// none, what is queued then goes with the first flush, and the first read of the feed says
/// whom to look up.
#[derive(Debug, Default)]
pub(crate) struct Sends {
    /// The service time as the last call that noted a message, or the last step, knew it, so
    /// the sends of a call read the lists no more often than the call would have.
    time: CarriedTime,
    /// The deny change told by the last step, with no read of the lists since.
    told: Option<u64>,
    /// A flush wants the cursor move the reads deferred to go once nothing is left to send.
    pub(crate) moves_cursor: bool,
    /// The asks to newly added contacts (Paykit spec 9).
    pub(crate) contact_asks: crate::contact_asks::ContactAsks,
    /// Whether a call sends what it noted before it returns ([`send_before_return`]).
    #[cfg(feature = "test-support")]
    before_return: bool,
}

#[cfg(feature = "test-support")]
thread_local! {
    static BEFORE_RETURN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Have every [`Paykit`] opened on this thread from now on send the messages of a call before
/// the call returns, and look the senders up that a receive met, while it holds the wallet: for
/// tests of what is sent rather than of how. [`Paykit::send_apart`] changes it for one of them.
/// Test builds only.
#[cfg(feature = "test-support")]
pub fn send_before_return() {
    BEFORE_RETURN.set(true);
}

impl Sends {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(feature = "test-support")]
            before_return: BEFORE_RETURN.get(),
            ..Self::default()
        }
    }

    fn keep_time(&mut self, time: CarriedTime) {
        self.time = CarriedTime {
            observed: time.observed.or(self.time.observed),
            ..time
        };
    }
}

impl Paykit {
    /// The contacts whose servers are to be asked for something now: those a call left a
    /// message to send to, and those whose own message waits for their newest `identity.json`.
    /// After a [`Paykit::receive`] both can be due: messages that waited because a contact's
    /// Dispatch asked for it (`429 rate_limited`) go on then. It reads no store.
    ///
    /// The host calls it after every call on the wallet, [`Paykit::flush`] and
    /// [`Paykit::receive`] included, also one that failed, and takes up each contact it lists
    /// with [`Paykit::peer_step`], independent of the others. Otherwise the messages of its
    /// calls stay in the outbox, a received message whose sender has to be looked up stays
    /// unprocessed, and nothing tells the host. Once such a sender was looked up, the wait for
    /// the feed ends (`App::feed_wait`), and the next receive processes the message.
    ///
    /// It lists no more contacts than may be asked at once
    /// ([`PEERS_ASKED_AT_ONCE`](pubky_dispatch_client::app::PEERS_ASKED_AT_ONCE)), so the host
    /// calls it again once one of them is done. A host about to stop goes on until nothing is
    /// listed but asks to newly added contacts ([`Paykit::asks_new_contact`]): a sender still to
    /// be looked up ([`PeerWork::looks_up`]) may be waiting for a place.
    #[must_use]
    pub fn work_due(&self) -> Vec<PeerWork> {
        self.app.work_due()
    }

    /// The messages of earlier calls whose try hasn't ended yet, for a host that waits for the
    /// try of one or all of them. It reads no store. The message that asks a newly added
    /// contact to send again isn't among them: nothing waits for it (Paykit spec 9).
    #[must_use]
    pub fn messages_to_send(&self) -> BTreeSet<String> {
        let mut messages = self.app.messages_to_send();
        messages.retain(|msg_id| !self.has_contact_ask(msg_id));
        messages
    }

    /// One step of `work`: with no `answer`, what to ask the contact's server, and with the
    /// answer to that, what to ask next. `None` when nothing is left to ask of them. A step
    /// asks no contact itself. Each message is judged as it goes: one to a contact blocked since
    /// stays queued (Paykit spec 8.1, "Messages already queued").
    ///
    /// Dropping what a step gave, as a task that is cancelled or panics does, loses no message:
    /// the work is due again, but for an ask to a newly added contact, which has one try
    /// ([`Paykit::keep_peer`]). An answer given to another loaded [`Paykit`], such as the same app
    /// closed and loaded again meanwhile, changes nothing there.
    ///
    /// A Rust host gives each contact a task, which holds the wallet only for the steps:
    ///
    /// ```no_run
    /// use paykit_sdk::{Paykit, PeerWork};
    /// use std::{future::Future, pin::Pin, sync::Arc};
    /// use tokio::sync::Mutex;
    ///
    /// type Wallet = Arc<Mutex<Paykit>>;
    ///
    /// // After every call on the wallet, each step included: one may make room for others.
    /// fn start(wallet: &Wallet, app: &Paykit) {
    ///     for work in app.work_due() {
    ///         tokio::spawn(ask(Arc::clone(wallet), work));
    ///     }
    /// }
    ///
    /// fn ask(wallet: Wallet, work: PeerWork) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    ///     Box::pin(async move {
    ///         let mut answer = None;
    ///         loop {
    ///             let step = {
    ///                 let mut app = wallet.lock().await;
    ///                 let step = app.peer_step(&work, answer).await;
    ///                 start(&wallet, &app);
    ///                 step
    ///             };
    ///             // On an error the messages stay queued for the next flush.
    ///             let Ok(Some(ask)) = step else { break };
    ///             // Without the wallet: a contact that can't be reached takes seconds.
    ///             answer = Some(ask.ask().await);
    ///         }
    ///     })
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// A refusal of the wallet as a whole, a store failure or an alarm. The messages stay
    /// queued and go with the next flush. A failed try is no error. A refusal by Paykit's rules
    /// stops the messages only: a sender is looked up all the same, since what waits for them
    /// may be another protocol's. An app that was removed ([`Paykit::app_removed`]) looks nobody
    /// up either, nor does a restored one before its first read, which finds again whom to look
    /// up.
    pub async fn peer_step(
        &mut self,
        work: &PeerWork,
        answer: Option<StepAnswer>,
    ) -> Result<Option<StepAsk>> {
        self.judge_contact_ask(work, answer.is_none()).await;
        let step = Box::pin(self.peer_step_inner(work, answer)).await;
        if let Ok(ask) = &step {
            self.note_contact_ask(work, ask.is_some());
        }
        if step.is_err() {
            // A wallet that can't go on would try the same over and over.
            self.app.put_off(work);
        }
        self.settle_contact_asks().await;
        self.forget_time_once_sent();
        if step.is_ok() {
            self.move_cursor().await?;
        }
        step
    }

    /// With nothing left to send, the time known is no later call's: that one observes its own
    /// (Paykit spec 8.1).
    fn forget_time_once_sent(&mut self) {
        if self.app.messages_to_send().is_empty() {
            self.sends.time = CarriedTime::default();
            self.sends.told = None;
        }
    }

    /// Send the cursor move the reads deferred, if a flush wants it and nothing is left to
    /// send: the app may stop reading then (Dispatch spec 8.2). A reply grant that went with a
    /// message has taken it along.
    pub(crate) async fn move_cursor(&mut self) -> Result<()> {
        if self.sends.moves_cursor && self.messages_to_send().is_empty() {
            self.sends.moves_cursor = false;
            // One that can't go now goes with a later write.
            if let Err(error) = Box::pin(self.app.flush_cursor()).await {
                crate::pay::unless_stop(error)?;
            }
        }
        Ok(())
    }

    async fn peer_step_inner(
        &mut self,
        work: &PeerWork,
        answer: Option<StepAnswer>,
    ) -> Result<Option<StepAsk>> {
        if work.looks_up() {
            // Nothing is sent. A removed app acts for none. The restore's first read notes the
            // senders again (Dispatch spec 12.4).
            self.refuse_removed()?;
            self.require_first_read()?;
            return Ok(self.app.peer_step(work, answer).await?);
        }
        self.refresh_own()?;
        self.require_first_read()?;
        let _delivery = self.delivery_operation();
        // The time goes on, aged by the device clock as within one call. When an answer verified
        // a higher one since, the hook reads that from the store.
        let time = self.sends.time;
        self.protocol.delivery.carry(time);
        if time.observed.map(|(at_ms, _)| at_ms) < self.service_time() {
            self.note_service_time().await?;
        }
        self.protocol.delivery.note_held_back(true);
        let step = self.app.peer_step(work, answer).await;
        let held_back = self.protocol.delivery.note_held_back(false);
        let mut ask = step?;
        if !held_back.is_empty() && self.observe_for_held_back().await? {
            for msg_id in held_back.iter().rev() {
                self.app.flush_message_first(msg_id).await?;
            }
            if ask.is_none() {
                ask = self.app.peer_step(work, None).await?;
            }
        }
        self.sends.keep_time(self.protocol.delivery.carried());
        Ok(ask)
    }

    /// Whether a message the hook held back in this step may go now: it may have waited only
    /// for a service time, or for a fresh copy of the lists. A deny change told makes the copy
    /// old, so the lists are read again whatever time is known (Paykit spec 8.1). A read of
    /// them that failed isn't made again for each contact, but once for each change told.
    async fn observe_for_held_back(&mut self) -> Result<bool> {
        let told = self.local_get::<u64>(key::LISTS_TOLD).await?;
        let mut time = self.protocol.delivery.carried();
        if told.is_some() {
            time.observed = None;
        }
        time.failed &= told == self.sends.told;
        self.sends.told = told;
        self.protocol.delivery.carry(time);
        self.observe_for_delivery().await
    }

    /// Read the feed, or, with `calls`, until one of them waits
    /// ([`Paykit::receive_until_called`]). The senders whose messages wait for their newest
    /// `identity.json` are the host's to look up ([`Paykit::work_due`]).
    pub(crate) async fn read_feed(
        &mut self,
        wait: Option<u32>,
        calls: Option<&WaitingCalls>,
    ) -> std::result::Result<ReceiveReport, AppError> {
        if let Some(calls) = calls {
            return self.app.receive_until_called(calls).await;
        }
        #[cfg(feature = "test-support")]
        if self.sends.before_return {
            return self.app.receive_and_look_up(wait).await;
        }
        self.app.receive(wait).await
    }

    /// Leave the messages this call noted to the host's sends, with the service time it
    /// observed.
    pub(crate) async fn leave_to_the_sends(&mut self) -> Result<()> {
        self.sends.keep_time(self.protocol.delivery.carried());
        self.forget_time_once_sent();
        #[cfg(feature = "test-support")]
        if self.sends.before_return {
            self.send_now().await?;
        }
        Ok(())
    }

    /// Whether the host makes the requests a call leaves: always, but in a test
    /// ([`send_before_return`]).
    pub(crate) fn sends_apart(&self) -> bool {
        #[cfg(feature = "test-support")]
        let apart = !self.sends.before_return;
        #[cfg(not(feature = "test-support"))]
        let apart = true;
        apart
    }

    /// Whether this wallet sends as in a production build, where a call only notes its messages,
    /// or as after [`send_before_return`], whatever thread opened it. Test builds only.
    #[cfg(feature = "test-support")]
    pub fn send_apart(&mut self, apart: bool) {
        self.sends.before_return = !apart;
    }

    /// Make every request there is, one after the other, with the wallet held: test builds
    /// only.
    ///
    /// # Errors
    ///
    /// Those of [`Paykit::peer_step`].
    #[cfg(feature = "test-support")]
    pub fn send_now(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            while let Some(work) = self.work_due().first().cloned() {
                let mut next = self.peer_step(&work, None).await?;
                while let Some(ask) = next {
                    let answer = ask.ask().await;
                    next = self.peer_step(&work, Some(answer)).await?;
                }
            }
            Ok(())
        })
    }
}
