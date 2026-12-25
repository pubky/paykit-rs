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
    /// The deny change told by the last turn, with no read of the lists since.
    told: Option<u64>,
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
    /// Whether the last request for the look-up failed.
    unreached: bool,
    /// Whether the contact is to be looked up for a message of their own.
    looks_up: bool,
    /// The mark of the contact's [`Sending`]: dead once that is dropped.
    open: Weak<()>,
}

impl Noted {
    /// Whether a [`Sending`] is out for the contact.
    fn is_open(&self) -> bool {
        self.open.strong_count() > 0
    }

    /// Whether the messages are to be tried without another flush: not once the contact's
    /// [`Sending`] was dropped, until one is noted again.
    fn is_coming(&self) -> bool {
        self.due || self.is_open()
    }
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

    /// Forget what was noted for the contacts that `ended` takes, and with the last contact
    /// what its sends went on with.
    fn forget(&mut self, ended: impl Fn(&[u8; 32], &Noted) -> bool) {
        self.noted.retain(|to, noted| !ended(to, noted));
        if self.noted.is_empty() {
            self.time = CarriedTime::default();
            self.told = None;
        }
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
    looks_up: bool,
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

    /// Whether a message of the contact's own waits for them to be looked up. A host that is
    /// about to stop waits for these, and for those that follow them, as no more than 32 are
    /// looked up at once.
    pub fn looks_up(&self) -> bool {
        self.looks_up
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

/// Whether the try of a message couldn't reach its contact, by the delivery still `owed`, if it
/// is, and where the message is now. `None` for one that is gone without an answer, as past its
/// time: that says nothing of the contact.
fn unreached(owed: Option<bool>, now: Option<&Delivery>) -> Option<bool> {
    let answered = matches!(
        now,
        Some(Delivery::Accepted { .. } | Delivery::Failed { .. })
    );
    owed.or(answered.then_some(false))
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
            .filter(|(_, noted)| noted.due && !noted.is_open());
        free.map(|(to, noted)| {
            let open = Arc::new(());
            noted.open = Arc::downgrade(&open);
            noted.due = false;
            Sending {
                to: *to,
                unreached: noted.unreached || unreached.contains(to),
                looks_up: noted.looks_up,
                open,
                copy: None,
                looked_up: None,
            }
        })
        .collect()
    }

    /// The contact whose [`Sending`] is to try the message `msg_id`, for a host that waits for
    /// that try; `None` once it was made, or when none is due, as after that `Sending` was
    /// dropped.
    pub fn sending_to(&self, msg_id: &str) -> Option<[u8; 32]> {
        let mut coming = self.senders.noted.iter().filter(|(_, n)| n.is_coming());
        coming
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
    /// use paykit_sdk::{Paykit, SendStep, Sending};
    /// use std::{future::Future, pin::Pin, sync::Arc};
    /// use tokio::sync::Mutex;
    ///
    /// type Wallet = Arc<Mutex<Paykit>>;
    ///
    /// // After every call on the wallet, each step included: one may bring further contacts.
    /// fn start(wallet: &Wallet, app: &mut Paykit) {
    ///     for sending in app.take_sendings() {
    ///         tokio::spawn(send(Arc::clone(wallet), sending));
    ///     }
    /// }
    ///
    /// fn send(wallet: Wallet, sending: Sending) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    ///     Box::pin(async move {
    ///         let mut next = Some(sending);
    ///         while let Some(sending) = next {
    ///             let step = {
    ///                 let mut app = wallet.lock().await;
    ///                 let step = app.send_step(sending).await;
    ///                 start(&wallet, &mut app);
    ///                 step
    ///             };
    ///             next = match step {
    ///                 // Without the wallet: a contact that can't be reached takes seconds.
    ///                 Ok(SendStep::Ask(ask)) => Some(ask.ask().await),
    ///                 Ok(SendStep::Again(sending)) => Some(sending),
    ///                 // On an error the messages stay queued for the next flush.
    ///                 Ok(SendStep::Done) | Err(_) => None,
    ///             };
    ///         }
    ///     })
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
            self.senders.forget(|contact, _| *contact == to);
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
        self.refuse_removed()?;
        if let Err(refused) = self.refresh_own() {
            // Paykit refuses the certificate. It sends nothing, but the contact's own message
            // may be another protocol's.
            if let Some(copy) = sending.copy.take() {
                sending.looked_up = Some(self.app.take_recipient(copy).await?);
            }
            let noted = self.senders.noted.get(&to);
            let sends = noted.is_some_and(|noted| !noted.messages.is_empty());
            return match self.sender_lookup(&to).await? {
                Some(lookup) => Ok(SendStep::Ask(SendAsk { sending, lookup })),
                None if sends => {
                    // Its place is free for the next contact, though its messages stay.
                    self.note_senders_awaited();
                    Err(refused)
                }
                None => Ok(SendStep::Done),
            };
        }
        self.require_first_read()?;
        let _delivery = self.delivery_operation();
        // The time goes on, aged by the device clock as within one call, unless a deny change
        // was told: the lists are then read again (Paykit spec 8.1). A read of them that failed
        // isn't made again for each contact, but once for each change told.
        let mut time = self.senders.time;
        let told = self.local_get::<u64>(key::LISTS_TOLD).await?;
        if told.is_some() {
            time.observed = None;
        }
        time.failed &= told == self.senders.told;
        self.senders.told = told;
        self.protocol.delivery.carry(time);
        self.note_service_time().await?;
        if let Some(copy) = sending.copy.take() {
            sending.looked_up = Some(self.app.take_recipient(copy).await?);
        }
        let mut left = self.still_to_try(&to).await?;
        self.senders.keep_time(self.protocol.delivery.carried());
        let mut tried = 0;
        let step = loop {
            let Some((msg_id, _)) = left.get(tried) else {
                break match self.sender_lookup(&to).await? {
                    Some(lookup) => SendStep::Ask(SendAsk { sending, lookup }),
                    None => SendStep::Done,
                };
            };
            if tried == OUTBOX_TRIES_PER_FLUSH {
                break SendStep::Again(sending);
            }
            // Before each: the copy held of the contact can end during the try before.
            if let Some(lookup) = self.app.recipient_lookup(&to).await? {
                break SendStep::Ask(SendAsk { sending, lookup });
            }
            let delivery = Box::pin(self.app.flush_message(msg_id)).await?;
            let owed = self.app.outbox_delivery(msg_id).await?;
            match unreached(owed.map(|owed| owed.unreached), delivery.as_ref()) {
                Some(true) => {
                    self.senders.unreached.insert(to);
                }
                Some(false) => {
                    self.senders.unreached.remove(&to);
                }
                None => {}
            }
            tried += 1;
        };
        left.drain(..tried);
        if let Some(noted) = self.senders.noted.get_mut(&to) {
            noted.messages = left;
        }
        Ok(step)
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
            let noted = self.senders.noted.entry(work.contact()).or_default();
            noted.due = true;
            noted.unreached = work.unreached();
            noted.looks_up = true;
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
                self.observe_for_delivery(Some(&msg_id)).await?;
                owed = self.app.outbox_delivery(&msg_id).await?;
            }
            if owed.is_some_and(|owed| !owed.waits && owed.tries == tries) {
                left.push((msg_id, tries));
            }
        }
        Ok(left)
    }

    /// Whom [`Paykit::flush`] leaves alone: those with messages to send apart. A contact whose
    /// [`Sending`] was dropped is the flush's again.
    pub(crate) fn sending_apart_to(&mut self) -> BTreeSet<[u8; 32]> {
        self.senders.forget(|_, noted| !noted.is_coming());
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

#[cfg(test)]
mod tests {
    use super::{unreached, Delivery, SendStep};
    use crate::requests::RequestDraft;
    use crate::testkit::Dispatches;
    use paykit_lib::bodies::RequestDestination;
    use paykit_lib::{
        Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
        PaymentReference,
    };
    use pubky_dispatch_client::testing::{Seeds, TestIdentity};

    /// A host whose tasks always end early leaves nothing behind for good: the next flush takes
    /// all of it over, wherever each task ended. Until then no try of its messages is to come.
    #[tokio::test]
    async fn test_senders_flush_takes_over_all_that_cut_off_sends_left() {
        let w = Dispatches::new();
        let scopes = crate::AppScopes::new().request().build().unwrap();
        let mut shop = Box::pin(w.join(&w.bob, "shop", scopes)).await;
        shop.send_apart();
        let seeds = Seeds::default();
        let mut queued = Vec::new();
        for contact in 0..12 {
            let to = TestIdentity::new(&seeds, &format!("contact-{contact}")).public();
            let endpoints = [(
                PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
                PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
            )];
            let draft = RequestDraft::new(
                PaymentAmount {
                    value: Decimal::new("1").unwrap(),
                    asset: Asset::new("btc").unwrap(),
                },
                PaymentReference::new("order-1").unwrap(),
                RequestDestination::Endpoints(endpoints.into()),
            );
            let sent = Box::pin(shop.send_request(to, draft)).await.unwrap();
            assert_eq!(shop.sending_to(&sent.msg_id), Some(to));
            let sending = shop.take_sendings().pop().unwrap();
            match contact % 3 {
                0 => drop(sending),
                1 => drop(shop.send_step(sending).await.unwrap()),
                _ => {
                    let SendStep::Ask(ask) = shop.send_step(sending).await.unwrap() else {
                        panic!("the contact is looked up first");
                    };
                    drop(ask.ask().await);
                }
            }
            assert_eq!(shop.sending_to(&sent.msg_id), None);
            queued.push((sent.msg_id, to));
        }
        assert_eq!(shop.senders.noted.len(), 12);
        Box::pin(shop.flush()).await.unwrap();
        // What is noted now is this flush's own, for the host's next sends.
        assert!(shop.senders.noted.values().all(|noted| noted.due));
        while Box::pin(shop.flush()).await.unwrap() {}
        for (msg_id, to) in &queued {
            assert_eq!(shop.sending_to(msg_id), Some(*to));
        }
        for sending in shop.take_sendings() {
            let mut next = Some(sending);
            while let Some(sending) = next {
                next = match shop.send_step(sending).await.unwrap() {
                    SendStep::Ask(ask) => Some(ask.ask().await),
                    SendStep::Again(sending) => Some(sending),
                    SendStep::Done => None,
                };
            }
        }
        assert!(shop.senders.noted.is_empty());
        let time = shop.senders.time;
        assert!(time.observed.is_none() && !time.failed && shop.senders.told.is_none());
    }

    #[test]
    fn test_senders_message_gone_without_an_answer_says_nothing_of_its_contact() {
        assert_eq!(unreached(None, None), None);
        let accepted = Delivery::Accepted { accepted_at_ms: 1 };
        let refused = Delivery::Failed {
            reason: String::new(),
            failed_at_ms: 1,
        };
        for answer in [accepted, refused] {
            assert_eq!(unreached(None, Some(&answer)), Some(false));
            // A re-send still owed decides, whatever became of the first delivery.
            assert_eq!(unreached(Some(true), Some(&answer)), Some(true));
        }
        assert_eq!(unreached(Some(false), None), Some(false));
    }
}
