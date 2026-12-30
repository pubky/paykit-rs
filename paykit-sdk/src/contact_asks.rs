//! The `resend_request` to a contact the user just added (Paykit spec 9, "A newly added
//! contact"). What the contact sent before may have been refused at this identity's Dispatch;
//! hearing from this identity tells their app to try it again now. A contact the Dispatch
//! admitted already, kept or by a reply grant, had nothing refused and isn't asked.
//!
//! Nothing waits for it: it isn't among the messages a host waits for
//! ([`Paykit::messages_to_send`]), and it goes only while no other message is queued for the
//! contact. It is tried once and withdrawn if that try isn't accepted, with nothing told or
//! kept. A try whose answer was dropped was one too.
//!
//! Known limits: 16 contacts added at once whose servers don't answer take half of the places
//! for messages to contacts that answered, until their requests reach their limit. An ask that
//! waits takes its place in the outbox like any message, so an outbox full to its limit may
//! have none for a later one. Two own apps that add the same contact before either read of the
//! other's addition each ask once.
//!
//! Only this load knows which may still go. The entry kept with the message
//! ([`QueuedStop::is_contact_ask`]) says what it is, so one found after a restart or a restore
//! is held back ([`GoingAsk::holds_back`]) and withdrawn at the next receive.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use paykit_lib::kinds::Kind;
use pubky_dispatch_client::app::{
    AppError, Delivery, DeliveryView, KeptBatchStatus, PeerWork, SignedMessage, PEERS_ASKED_AT_ONCE,
};

use crate::contacts::PeersCall;
use crate::error::Result;
use crate::paykit::Paykit;
use crate::protocol::BACKUP_NAME;
use crate::resend::ResendSelection;
use crate::send_holds::QueuedStop;
use crate::state::{self, key, Tx};

/// How many go at a time. The client counts them among the contacts it asks at once but sets
/// them no limit, so many contacts added at once would leave a flush no place for the messages
/// to others.
const ASKS_AT_ONCE: usize = PEERS_ASKED_AT_ONCE / 2;

/// The asks of this load. In memory only: an app that is closed first sends none.
#[derive(Debug, Default)]
pub(crate) struct ContactAsks {
    /// The ask of each contact, until its try ended.
    asks: BTreeMap<[u8; 32], Ask>,
    /// The additions the client keeps unanswered, by their batch.
    unanswered: BTreeMap<[u8; 32], [u8; 16]>,
}

/// The answer to a batch that adds contacts, as its service time
/// ([`Paykit::submit_at_once`]).
type AdditionAnswer = std::result::Result<Option<u64>, AppError>;

#[derive(Debug)]
struct Ask {
    msg_id: String,
    /// It was left to the sends, and nothing else came to wait for the contact since.
    going: bool,
    /// A request of its try was given to the host, and its answer wasn't taken yet.
    out: bool,
}

/// The message ID of the ask the step under way may send, for the protocol's delivery hook.
#[derive(Debug, Default)]
pub(crate) struct GoingAsk(Mutex<Option<String>>);

impl GoingAsk {
    fn set(&self, msg_id: Option<String>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = msg_id;
    }

    /// Whether `delivery` is an ask that may not go now, or never: an earlier load queued it.
    pub(crate) fn holds_back(&self, delivery: &DeliveryView<'_>) -> Result<bool> {
        let message = delivery.message();
        if delivery.resend() || message.kind != Kind::ResendRequest.as_str() {
            return Ok(false);
        }
        let going = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if going.as_ref() == Some(&message.msg_id) {
            return Ok(false);
        }
        let entry = state::delivery_get::<QueuedStop>(delivery, &key::queued_stop(&message.msg_id));
        Ok(entry?.is_some_and(|entry| entry.is_contact_ask()))
    }
}

impl Paykit {
    /// Add `contact` for the user: the identity's Dispatch keeps it as a peer, so its messages
    /// are admitted (Dispatch spec 7). Once the Dispatch applied that, the app asks the contact
    /// by itself to send what was refused before (Paykit spec 9, "A newly added contact"). That
    /// message goes with the sends the host makes anyway ([`Paykit::work_due`]) and is tried
    /// once. This call neither waits for it nor fails because of it, and nothing is told of it.
    /// None is sent to a contact that was admitted before the call, kept or by a reply grant, so
    /// a host may call this before each of its writes to a contact; nor to one the user blocked,
    /// nor without `paykit_contacts` or a known copy of the deny list. A restored wallet
    /// completes its required first read first (Dispatch spec 12.4). For several contacts, make
    /// one [`PeersCall`].
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::ScopeMissing`] without `paykit_manage_contacts`; the first read's
    /// failure, or the Dispatch client's. An addition the client keeps unanswered is its error
    /// too: the contact is asked once a later call of this load learns that it was applied.
    pub async fn keep_peer(&mut self, contact: &[u8; 32]) -> Result<()> {
        let mut call = PeersCall::keep(std::slice::from_ref(contact));
        let answers = Box::pin(self.peers_turn(&mut call)).await?;
        let only = answers.into_iter().next();
        only.ok_or_else(crate::PaykitError::corrupt)?.answer
    }

    /// Ask the contacts a turn `added`, none of which was admitted before: those of each batch,
    /// with the service time of the answer that says so, or why there is none.
    pub(crate) async fn ask_once_added<'a>(
        &mut self,
        added: impl IntoIterator<Item = (&'a [[u8; 32]], &'a AdditionAnswer)>,
    ) {
        let unanswered = &mut self.sends.contact_asks.unanswered;
        let (mut there, mut any_written) = (Vec::new(), false);
        for (contacts, written) in added {
            any_written |= written.is_ok();
            for contact in contacts {
                match written {
                    Ok(at_ms) => {
                        unanswered.remove(contact);
                        there.extend(at_ms.map(|at_ms| (*contact, at_ms)));
                    }
                    Err(error) => {
                        if let Some(batch) = error.kept_batch() {
                            unanswered.insert(*contact, batch);
                        }
                    }
                }
            }
        }
        // The contacts are added, whatever becomes of the asks.
        let _ = Box::pin(self.queue_contact_asks(there)).await;
        if any_written {
            self.tend_contact_asks().await;
        }
    }

    /// Ask the contacts whose addition the client kept unanswered and has seen applied since,
    /// and have the asks that wait for a place go. No failure is the caller's: what couldn't be
    /// done is done at a later call, or never.
    pub(crate) async fn tend_contact_asks(&mut self) {
        let contact_asks = &self.sends.contact_asks;
        if contact_asks.asks.is_empty() && contact_asks.unanswered.is_empty() {
            return;
        }
        let mut there = Vec::new();
        let known_ms = self.service_time();
        for (contact, batch) in self.sends.contact_asks.unanswered.clone() {
            let status = match self.app.kept_batch(batch).await {
                Ok(Some(KeptBatchStatus::Kept { .. })) | Err(_) => continue,
                Ok(status) => status,
            };
            self.sends.contact_asks.unanswered.remove(&contact);
            // The user may have removed the contact again since.
            let Some(KeptBatchStatus::Applied { applied_at_ms, .. }) = status else {
                continue;
            };
            if self.admits(&contact).await.unwrap_or(false) {
                // The client doesn't keep the service time of an addition it saw applied by
                // itself, only when it did by the device clock: the earlier of that and the
                // service time known now stands for it.
                there.extend(known_ms.map(|known| (contact, applied_at_ms.min(known))));
            }
        }
        if !there.is_empty() {
            self.observe_service_time();
            let _ = Box::pin(self.queue_contact_asks(there)).await;
        }
        self.settle_contact_asks().await;
        let _ = self.leave_to_the_sends().await;
    }

    /// Queue the asks to the contacts `there` since the service time given with each, all in one
    /// commit: a call that waits for the app waits for each commit too. One that can't be queued
    /// keeps no other from it.
    async fn queue_contact_asks(&mut self, there: Vec<([u8; 32], u64)>) -> Result<()> {
        self.refresh_own()?;
        let mut asks = Vec::with_capacity(there.len());
        for (contact, at_ms) in there {
            if let Ok(Some(signed)) = self.contact_ask(contact, at_ms).await {
                asks.push((contact, signed));
            }
        }
        if self.queue_asks(&asks).await.is_err() && asks.len() > 1 {
            for one in asks.chunks(1) {
                let _ = self.queue_asks(one).await;
            }
        }
        Ok(())
    }

    /// The ask to `contact`, under the rules of a recovery request (Paykit spec 9). It names
    /// `at_ms`, the service time of the answer that showed the addition, so it selects nothing the
    /// inbox accepted before. `None` for one that has an ask, or may not be asked.
    async fn contact_ask(&self, contact: [u8; 32], at_ms: u64) -> Result<Option<SignedMessage>> {
        let queued = self.sends.contact_asks.asks.contains_key(&contact);
        if queued || self.asks_held(&contact).await? {
            return Ok(None);
        }
        let selection = ResendSelection::default()
            .with_accepted_from_ms(at_ms)
            .with_accepted_until_ms(at_ms);
        self.resend_request_message(contact, selection).map(Some)
    }

    async fn queue_asks(&mut self, asks: &[([u8; 32], SignedMessage)]) -> Result<()> {
        if asks.is_empty() {
            return Ok(());
        }
        let mut tx = Tx::default();
        for (_, signed) in asks {
            QueuedStop::put_contact_ask(&mut tx, signed)?;
        }
        let messages = asks.iter().map(|(_, signed)| signed.clone()).collect();
        self.app
            .queue_all_signed_with(BACKUP_NAME, messages, &tx.into_writes())
            .await?;
        for (contact, signed) in asks {
            let ask = Ask {
                msg_id: signed.msg_id().to_owned(),
                going: false,
                out: false,
            };
            self.sends.contact_asks.asks.insert(*contact, ask);
        }
        Ok(())
    }

    /// Withdraw each ask whose try ended without an acceptance, and leave the next ones to the
    /// sends. After every step of the sends, so it reads the store only for an ask that ended
    /// or waits while there is a place.
    pub(crate) async fn settle_contact_asks(&mut self) {
        if self.sends.contact_asks.asks.is_empty() {
            return;
        }
        let due = self.app.messages_to_send();
        let (mut going, mut waiting) = (0, Vec::new());
        let mut ended = Vec::new();
        for (contact, ask) in &self.sends.contact_asks.asks {
            match (due.contains(&ask.msg_id), ask.going) {
                (true, true) => going += 1,
                (true, false) => {}
                (false, true) => ended.push(*contact),
                (false, false) => waiting.push(*contact),
            }
        }
        for contact in ended {
            self.end_contact_ask(&contact).await;
        }
        if waiting.is_empty() || going >= ASKS_AT_ONCE {
            return;
        }
        let Ok(others) = self.contacts_with_messages().await else {
            return;
        };
        waiting.retain(|contact| !others.contains(contact));
        for contact in waiting.into_iter().take(ASKS_AT_ONCE - going) {
            let Some(ask) = self.sends.contact_asks.asks.get_mut(&contact) else {
                continue;
            };
            // One whose try had begun when another message came may have had its one try.
            let untried = matches!(
                self.app.delivery(&ask.msg_id).await,
                Ok(Some(Delivery::Queued {
                    last_error: None,
                    ..
                }))
            );
            if untried {
                ask.going = true;
                // One that can't be noted counts as tried, and ends at the next step or receive.
                let _ = self.app.flush_message_apart(&ask.msg_id).await;
            } else {
                self.end_contact_ask(&contact).await;
            }
        }
    }

    async fn end_contact_ask(&mut self, contact: &[u8; 32]) {
        if let Some(ask) = self.sends.contact_asks.asks.remove(contact) {
            // One it can't withdraw now is held back, and withdrawn at the next receive.
            let _ = self.withdraw_contact_ask(&ask.msg_id).await;
        }
    }

    /// Before a step of `work`: let the ask to that contact go in it, unless another message is
    /// queued for them by now, which goes first. `opens`: the step has no answer to take, so an
    /// ask still out had its one try, whose answer was dropped, and ends.
    pub(crate) async fn judge_contact_ask(&mut self, work: &PeerWork, opens: bool) {
        if work.looks_up() {
            return;
        }
        let contact = work.contact();
        let asks = &self.sends.contact_asks.asks;
        if opens && asks.get(&contact).is_some_and(|ask| ask.out) {
            self.end_contact_ask(&contact).await;
        }
        let alone = self.asks_new_contact(work)
            && (self.messages_to_send().is_empty()
                || matches!(self.contacts_with_messages().await, Ok(others) if !others.contains(&contact)));
        let mut goes = None;
        if let Some(ask) = self.sends.contact_asks.asks.get_mut(&contact) {
            ask.going &= alone;
            goes = alone.then(|| ask.msg_id.clone());
        }
        self.protocol.contact_ask.set(goes);
    }

    /// After a step of `work` that did not fail: whether it gave a request, which is the ask's
    /// if that may go.
    pub(crate) fn note_contact_ask(&mut self, work: &PeerWork, gave_request: bool) {
        if work.looks_up() {
            return;
        }
        if let Some(ask) = self.sends.contact_asks.asks.get_mut(&work.contact()) {
            ask.out = gave_request && ask.going;
        }
    }

    /// The contacts a message is queued for, the asks aside.
    async fn contacts_with_messages(&self) -> Result<BTreeSet<[u8; 32]>> {
        let mut contacts = BTreeSet::new();
        for protocol in self.app.protocols().names() {
            let queued = self.app.owed_messages(&protocol).await?;
            let others = queued.iter().filter(|q| !self.has_contact_ask(&q.msg_id));
            contacts.extend(others.map(|q| q.to));
        }
        Ok(contacts)
    }

    /// Whether `work` is there only for the message that asks a newly added contact to send
    /// again ([`Paykit::keep_peer`]). Nothing waits for that message (Paykit spec 9), so a host
    /// that waits for its sends, or is about to stop, doesn't wait for this work.
    #[must_use]
    pub fn asks_new_contact(&self, work: &PeerWork) -> bool {
        let ask = self.sends.contact_asks.asks.get(&work.contact());
        !work.looks_up() && ask.is_some_and(|ask| ask.going)
    }

    /// Whether this load still has the ask `msg_id` to send.
    pub(crate) fn has_contact_ask(&self, msg_id: &str) -> bool {
        let asks = &self.sends.contact_asks.asks;
        asks.values().any(|ask| ask.msg_id == msg_id)
    }

    /// Withdraw the ask `msg_id`, unless it was accepted. The client's report of it is taken at
    /// once and not shown to the host ([`Paykit::ended_untold`]).
    pub(crate) async fn withdraw_contact_ask(&mut self, msg_id: &str) -> Result<()> {
        if self.app.withdraw_message(BACKUP_NAME, msg_id).await? {
            self.take_delivery_duty(msg_id).await?;
        }
        Ok(())
    }
}
