//! Sending apart from the calls of the wallet (`Paykit::send_apart`): a call only notes its
//! messages, and the host sends them in turns of their own, one task per contact. A contact
//! that can't be reached then holds up neither the wallet nor the messages to others
//! (Dispatch spec 11).
//!
//! The same task looks up a contact whose own message waits to be judged by their newest
//! `identity.json`, so a read of the feed waits for no contact either (Dispatch spec 8.2).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

use pubky_dispatch_client::app::{
    AppError, Delivery, LookedUpRecipient, OutboxDelivery, PeerAnswer, PeerAsk,
    OUTBOX_TRIES_PER_FLUSH,
};

use crate::error::Result;
use crate::paykit::Paykit;
use crate::send_holds::CarriedTime;
use crate::state::key;

/// The messages noted for the host's sends, and the contacts to look up. In memory only: a
/// load begins with none, what is queued then goes with the first flush, and the first read
/// of the feed notes whom to look up.
#[derive(Debug, Default)]
pub(crate) struct Senders {
    /// Whether the host sends apart ([`Paykit::send_apart`]).
    pub(crate) apart: bool,
    noted: BTreeMap<[u8; 32], Noted>,
    /// The contacts whose last try this handle saw couldn't reach them.
    unreached: BTreeSet<[u8; 32]>,
    /// The service time as the last call that noted a message or tried one knew it, so the
    /// sends of a call read the lists no more often than the call would have.
    time: CarriedTime,
}

/// What is to be sent to one contact: nothing to one who is only to be looked up.
#[derive(Debug, Default)]
struct Noted {
    /// Each message with the tries it had when it was noted, in the order noted.
    messages: Vec<(String, u64)>,
    /// Whether one was noted, or the look-up, since the contact's last [`Sending`] was given
    /// out, so one that is dropped, as by a host whose lookup always panics, isn't given again
    /// for the same.
    due: bool,
    /// The mark of the contact's [`Sending`]: dead once that is dropped.
    open: Weak<()>,
}

impl Senders {
    fn note(&mut self, owed: OutboxDelivery, time: CarriedTime) {
        if owed.unreached {
            self.unreached.insert(owed.to);
        }
        self.keep_time(time);
        let noted = self.noted.entry(owed.to).or_default();
        noted.due = true;
        let messages = &mut noted.messages;
        match messages.iter_mut().find(|(id, _)| *id == owed.msg_id) {
            // Asked for again since: it is tried again too.
            Some((_, tries)) => *tries = owed.tries,
            None => messages.push((owed.msg_id, owed.tries)),
        }
    }

    fn keep_time(&mut self, time: CarriedTime) {
        self.time = CarriedTime {
            observed: time.observed.or(self.time.observed),
            ..time
        };
    }

    /// Whether this value gave out `sending`, and waits for it.
    fn owns(&self, sending: &Sending) -> bool {
        let noted = self.noted.get(&sending.to);
        noted.is_some_and(|noted| std::ptr::eq(noted.open.as_ptr(), Arc::as_ptr(&sending.open)))
    }
}

/// The messages to one contact that the host sends now ([`Paykit::take_sendings`]), one at a
/// time per contact. What a call notes for the contact meanwhile goes with it. It may have no
/// message, only the look-up that a message of the contact's own waits for.
///
/// Dropping it, as a task that is cancelled or panics does, sends nothing more. Its messages stay
/// queued, and go with the contact's next `Sending`, which the next message to the contact or
/// the next [`Paykit::flush`] brings.
///
/// It belongs to the loaded [`Paykit`] that gave it out. To another, such as the same app
/// closed and loaded again while the contact's Homeserver was asked, it means nothing:
/// [`Paykit::send_step`] answers [`SendStep::Done`] there, sends nothing and changes nothing,
/// and the messages, still queued, go with the next flush.
#[derive(Debug)]
#[must_use = "its messages stay queued until it is driven to `SendStep::Done`"]
pub struct Sending {
    to: [u8; 32],
    unreached: bool,
    open: Arc<()>,
    copy: Option<PeerAnswer>,
    looked_up: Option<LookedUpRecipient>,
}

impl Sending {
    /// The contact.
    pub fn to(&self) -> [u8; 32] {
        self.to
    }

    /// Whether the last try couldn't reach the contact. A host that limits how many it asks at
    /// once gives these a limit of their own, so they never hold up the others.
    pub fn unreached(&self) -> bool {
        self.unreached
    }
}

/// What [`Paykit::send_step`] answers.
#[derive(Debug)]
#[must_use = "the messages stay queued until the step is `Done`"]
pub enum SendStep {
    /// Make this request without the wallet, then the next step.
    Ask(SendAsk),
    /// Make the next step at once, once the wallet's other calls had their turn.
    Again(Sending),
    /// Every message was tried.
    Done,
}

/// A request to a contact's Homeserver that a [`Sending`] needs before it goes on.
#[derive(Debug)]
#[must_use = "the messages stay queued until it is made"]
pub struct SendAsk {
    sending: Sending,
    lookup: PeerAsk,
}

impl SendAsk {
    /// Make the request. It takes as long as the host's reader allows, for a contact that
    /// can't be reached.
    pub async fn ask(self) -> Sending {
        let Self {
            mut sending,
            lookup,
        } = self;
        sending.copy = Some(lookup.ask().await);
        sending
    }
}

impl Paykit {
    /// Send apart from now on, for as long as this value is loaded: no call tries the messages
    /// it queues any more, and neither [`Paykit::flush`] nor [`Paykit::receive`] asks a
    /// contact's Homeserver. An answer that carries a delivery says `Queued` then, and
    /// [`Paykit::message_delivery`] says more once the message was tried.
    ///
    /// The host must then call [`Paykit::take_sendings`] after every call on the wallet,
    /// [`Paykit::flush`] and [`Paykit::receive`] included, and drive each [`Sending`] to
    /// [`SendStep::Done`] ([`Paykit::send_step`]). Otherwise the messages of its calls, and
    /// those to a contact that has to be looked up first, stay in the outbox, a received
    /// message whose sender has to be looked up stays unprocessed, and nothing tells the host.
    /// Once such a sender was looked up, the wait for the feed ends (`App::feed_wait`), and the
    /// next receive processes the message.
    pub fn send_apart(&mut self) {
        self.senders.apart = true;
    }

    /// The contacts that got messages to send, or have to be looked up, since their last
    /// [`Sending`] and have none now. It reads no store, so a host calls it after every call on
    /// the wallet ([`Paykit::send_apart`]). A call that failed may have noted messages too.
    pub fn take_sendings(&mut self) -> Vec<Sending> {
        let Senders {
            noted, unreached, ..
        } = &mut self.senders;
        let free = noted
            .iter_mut()
            .filter(|(_, noted)| noted.due && noted.open.strong_count() == 0);
        free.map(|(to, noted)| {
            let open = Arc::new(());
            noted.open = Arc::downgrade(&open);
            noted.due = false;
            Sending {
                to: *to,
                unreached: unreached.contains(to),
                open,
                copy: None,
                looked_up: None,
            }
        })
        .collect()
    }

    /// The contact whose [`Sending`] is to try the message `msg_id`, for a host that waits for
    /// that try; `None` once it was made, or when none is due.
    pub fn sending_to(&self, msg_id: &str) -> Option<[u8; 32]> {
        let mut noted = self.senders.noted.iter();
        noted
            .find(|(_, noted)| noted.messages.iter().any(|(id, _)| id == msg_id))
            .map(|(to, _)| *to)
    }

    /// Go on with `sending`: take the answer it brings, and try its messages, at most four a
    /// step, or say what has to be asked first ([`SendStep::Ask`]). A message another call
    /// tried since it was noted isn't tried again. Each is judged as it goes: one to a contact
    /// blocked since stays queued (Paykit spec 8.1, "Messages already queued").
    ///
    /// A Rust host gives each contact a task, which holds the wallet only for the steps:
    ///
    /// ```no_run
    /// use paykit_sdk::{Paykit, SendStep};
    /// use std::sync::Arc;
    /// use tokio::sync::Mutex;
    ///
    /// // After every call on the wallet.
    /// async fn send(wallet: &Arc<Mutex<Paykit>>) {
    ///     for sending in wallet.lock().await.take_sendings() {
    ///         let wallet = Arc::clone(wallet);
    ///         tokio::spawn(async move {
    ///             let mut next = Some(sending);
    ///             while let Some(sending) = next {
    ///                 let step = wallet.lock().await.send_step(sending).await;
    ///                 next = match step {
    ///                     // Without the wallet: a contact that can't be reached takes seconds.
    ///                     Ok(SendStep::Ask(ask)) => Some(ask.ask().await),
    ///                     Ok(SendStep::Again(sending)) => Some(sending),
    ///                     // On an error the messages stay queued for the next flush.
    ///                     Ok(SendStep::Done) | Err(_) => None,
    ///                 };
    ///             }
    ///         });
    ///     }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// A refusal of the wallet as a whole, a store failure or an alarm. The messages stay
    /// queued and go with the next flush. A failed try is no error.
    pub async fn send_step(&mut self, sending: Sending) -> Result<SendStep> {
        if !self.senders.owns(&sending) {
            return Ok(SendStep::Done);
        }
        let to = sending.to;
        let step = Box::pin(self.send_step_inner(sending)).await;
        if !matches!(step, Ok(SendStep::Ask(_) | SendStep::Again(_))) {
            self.senders.noted.remove(&to);
            if self.senders.noted.is_empty() {
                self.senders.time = CarriedTime::default();
            }
        }
        // The client lists no more contacts than may be looked up at once: this one's place
        // is free for the next. After an error the next receive notes them, or a wallet that
        // can't go on would try them over and over.
        if matches!(step, Ok(SendStep::Done)) {
            self.note_senders_awaited();
        }
        step
    }

    async fn send_step_inner(&mut self, mut sending: Sending) -> Result<SendStep> {
        let to = sending.to;
        self.refresh_own()?;
        self.require_first_read()?;
        let _delivery = self.delivery_operation();
        // The time goes on, aged by the device clock as within one call, unless a deny change
        // was told since: the lists are then read again (Paykit spec 8.1).
        let mut time = self.senders.time;
        if self.local_get::<u64>(key::LISTS_TOLD).await?.is_some() {
            time.observed = None;
        }
        self.protocol.delivery.carry(time);
        self.note_service_time().await?;
        if let Some(copy) = sending.copy.take() {
            sending.looked_up = Some(self.app.take_recipient(copy).await?);
        }
        let mut left = self.still_to_try(&to).await?;
        self.senders.keep_time(self.protocol.delivery.carried());
        let mut lookup = None;
        if !left.is_empty() {
            lookup = self.app.recipient_lookup(&to).await?;
            if lookup.is_none() {
                let later = left.split_off(left.len().min(OUTBOX_TRIES_PER_FLUSH));
                for (msg_id, _) in left {
                    Box::pin(self.app.flush_message(&msg_id)).await?;
                    let owed = self.app.outbox_delivery(&msg_id).await?;
                    if owed.is_some_and(|owed| owed.unreached) {
                        self.senders.unreached.insert(to);
                    } else {
                        self.senders.unreached.remove(&to);
                    }
                }
                left = later;
            }
        }
        let again = lookup.is_none() && !left.is_empty();
        if lookup.is_none() && !again {
            lookup = self.sender_lookup(&to).await?;
        }
        if let Some(noted) = self.senders.noted.get_mut(&to) {
            noted.messages = left;
        }
        Ok(match lookup {
            Some(lookup) => SendStep::Ask(SendAsk { sending, lookup }),
            None if again => SendStep::Again(sending),
            None => SendStep::Done,
        })
    }

    /// What to ask for `from`, whose message waits for their newest `identity.json`.
    async fn sender_lookup(&mut self, from: &[u8; 32]) -> Result<Option<PeerAsk>> {
        let due = self.app.work_due();
        match due.iter().find(|work| work.contact() == *from) {
            Some(work) => Ok(self.app.peer_step(work, None).await?),
            None => Ok(None),
        }
    }

    /// Note the contacts whose messages a read of the feed left waiting for their newest
    /// `identity.json`, for the contacts' [`Sending`]s to look up.
    pub(crate) fn note_senders_awaited(&mut self) {
        if !self.senders.apart {
            return;
        }
        for work in self.app.work_due() {
            let from = work.contact();
            if work.unreached() {
                self.senders.unreached.insert(from);
            } else {
                self.senders.unreached.remove(&from);
            }
            self.senders.noted.entry(from).or_default().due = true;
        }
    }

    /// The messages noted for `to` that no call tried since and nothing holds back now.
    async fn still_to_try(&mut self, to: &[u8; 32]) -> Result<Vec<(String, u64)>> {
        let noted = self.senders.noted.get(to);
        let noted = noted.map_or_else(Vec::new, |noted| noted.messages.clone());
        let mut left = Vec::new();
        for (msg_id, tries) in noted {
            let mut owed = self.app.outbox_delivery(&msg_id).await?;
            if owed.as_ref().is_some_and(|owed| owed.waits) {
                // It may wait only for a service time, or for a fresh copy of the lists.
                self.observe_for_delivery().await?;
                owed = self.app.outbox_delivery(&msg_id).await?;
            }
            if owed.is_some_and(|owed| !owed.waits && owed.tries == tries) {
                left.push((msg_id, tries));
            }
        }
        Ok(left)
    }

    /// Whom [`Paykit::flush`] leaves alone: those with messages to send apart.
    pub(crate) fn sending_apart_to(&self) -> BTreeSet<[u8; 32]> {
        let noted = self.senders.noted.iter();
        noted
            .filter(|(_, noted)| !noted.messages.is_empty())
            .map(|(to, _)| *to)
            .collect()
    }

    /// Note `owed` for the contact's [`Sending`], with the service time this call observed.
    pub(crate) fn note_to_send(&mut self, owed: OutboxDelivery) {
        let time = self.protocol.delivery.carried();
        self.senders.note(owed, time);
    }

    /// Note the queued message `msg_id` to be sent apart, and answer where it is now.
    pub(crate) async fn send_later(
        &mut self,
        msg_id: &str,
    ) -> std::result::Result<Option<Delivery>, AppError> {
        if let Some(owed) = self.app.outbox_delivery(msg_id).await? {
            self.note_to_send(owed);
        }
        self.app.delivery(msg_id).await
    }
}
