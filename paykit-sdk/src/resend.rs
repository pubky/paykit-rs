//! Re-sends (Paykit spec 9, Paykit wire 4.12).
//!
//! - **Answering** a `resend_request`, kept by the receive step with the cursor move and
//!   answered by [`crate::Paykit::receive`]: the sender re-sends, from the messages it keeps (the
//!   client keeps each for 30 days from its first acceptance, Dispatch spec 11), those the
//!   request selects, of kinds its own certificate still sends and the requesting app's
//!   receives, and a payer's replies only to an app that takes them under their label (Paykit
//!   spec 3.3, 3.4). It re-sends one message to one requester identity at most once an hour,
//!   and at most a daily number of messages per requester identity.
//! - **Asking**: entries the app can't read, `missed` items and a provider loss queue
//!   `resend_request`s, which [`crate::Paykit::receive`] sends; the client bounds their times
//!   (Paykit spec 9, "What an app asks for"). The marks of messages dropped before they were
//!   taken ask on their own cadence (`marks.rs`). A `resend_request` adds no reply
//!   grant.

use paykit_lib::bodies::ResendRequest;
use paykit_lib::kinds::{check_sender_scopes, holds_role, targets_app, Kind, Side, OPAQUE_MEMBERS};
use paykit_lib::scopes::verify_certificate;
use pubky_dispatch_client::app::{Delivery, SENT_RETENTION_MS};
use pubky_dispatch_core::enc::unb64_array;
use pubky_dispatch_core::message::Message;
use pubky_dispatch_core::records::DAY_MS;
use pubky_dispatch_core::sig::SignedDoc;

use crate::activity::{KeptSide, SideTag};
use crate::error::{PaykitError, Refusal, Result};
use crate::marks::QueuedRequest;
use crate::paykit::Paykit;
use crate::protocol::{body_label, MissedItemMark, QueuedAsk};
use crate::send_holds::{HeldKind, QueuedStop};
use crate::state::{key, Tx};

/// What became of the request signed for an ask ([`Paykit::queued_ask`]).
enum QueuedAskState {
    /// The client is still resolving the original delivery.
    Waiting,
    /// In the outbox, or delivered.
    Queued,
    /// Never queued, refused for good, or one the outbox no longer knows (after a restore, or
    /// 30 days after its delivery): the ask is asked anew, at most a second request, never
    /// an ask dropped.
    NotQueued,
}

/// One message is re-sent to one requester identity at most once an hour (Paykit wire 4.12).
pub const RESEND_COOLDOWN_MS: u64 = 3_600_000;

/// What to ask a counterparty to re-send (Paykit wire 4.12).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResendSelection {
    /// Messages by `msg_id`.
    pub msg_ids: Vec<String>,
    /// Messages the counterparty's inbox accepted at or after this time.
    pub accepted_from_ms: Option<u64>,
    /// ... and at or before this time.
    pub accepted_until_ms: Option<u64>,
    /// Requests by hash, with every message that names one.
    pub request_hashes: Vec<[u8; 32]>,
}

impl ResendSelection {
    pub(crate) fn request(&self) -> ResendRequest {
        ResendRequest {
            msg_ids: self.msg_ids.clone(),
            accepted_from: self.accepted_from_ms,
            accepted_until: self.accepted_until_ms,
            request_hashes: self.request_hashes.clone(),
            billing_period: None,
        }
    }

    /// Messages by `msg_id`.
    #[must_use]
    pub fn with_msg_ids(mut self, msg_ids: Vec<String>) -> Self {
        self.msg_ids = msg_ids;
        self
    }

    /// Messages the counterparty's inbox accepted at or after this time.
    #[must_use]
    pub fn with_accepted_from_ms(mut self, accepted_from_ms: u64) -> Self {
        self.accepted_from_ms = Some(accepted_from_ms);
        self
    }

    /// Messages the counterparty's inbox accepted at or before this time.
    #[must_use]
    pub fn with_accepted_until_ms(mut self, accepted_until_ms: u64) -> Self {
        self.accepted_until_ms = Some(accepted_until_ms);
        self
    }

    /// Requests by hash, with every message that names one.
    #[must_use]
    pub fn with_request_hashes(mut self, request_hashes: Vec<[u8; 32]>) -> Self {
        self.request_hashes = request_hashes;
        self
    }
}

impl Paykit {
    /// Ask `counterparty` to re-send messages (Paykit spec 9, Paykit wire 4.12). Best effort: the
    /// counterparty can't be made to answer. Returns the request's `msg_id`. Nothing is queued
    /// while sends to `counterparty` are held: while the copy of the deny list holds it, or, at an
    /// app holding `paykit_contacts`, while that copy isn't known, which a read of the lists is
    /// tried for first (Paykit spec 8.1, "Blocked counterparties"), and while a floor raise this
    /// app owes isn't written, its unblock's or any widening's (Paykit wire 5.6, Raising).
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::ScopeMissing`] without `paykit_contacts`. Sends wait while the
    /// recipient is blocked, the deny list is unknown or a floor raise is owed. An empty
    /// selection fails validation. Client errors from queuing are returned to the caller; once
    /// the request is queued, a failed try to deliver it is no error, and
    /// [`Paykit::message_delivery`] says where it is. No event and no notice tells that one was
    /// given up, whether or not it may have arrived: another may follow (Paykit spec 9).
    pub async fn request_resend(
        &mut self,
        counterparty: [u8; 32],
        selection: ResendSelection,
    ) -> Result<String> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        Box::pin(self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.refuse_while_sends_held(&counterparty).await?;
        self.refuse_while_raise_owed_to(&counterparty).await?;
        let signed = self.resend_request_message(counterparty, selection)?;
        let msg_id = signed.msg_id().to_owned();
        let mut tx = Tx::default();
        QueuedStop::put_resend_request(&mut tx, &signed)?;
        self.app
            .queue_signed_with(crate::protocol::BACKUP_NAME, signed, &tx.into_writes())
            .await?;
        // Queued: a try that fails now leaves it for the next flush.
        self.delivered(&msg_id).await;
        Ok(msg_id)
    }

    fn resend_scope_refusal(&self) -> Option<Refusal> {
        let scope = paykit_lib::scopes::CONTACTS;
        (!self.holds(scope)).then(|| Refusal::ScopeMissing(scope.into()))
    }

    /// A recovery ask waits under a missing sender scope or a deny hold. Report the
    /// missing scope while retaining the obligation and processing other incoming work.
    pub(crate) async fn resend_held(
        &self,
        sender: &[u8; 32],
        refused: &mut Option<Refusal>,
    ) -> Result<bool> {
        if let Some(reason) = self.resend_scope_refusal() {
            *refused = Some(reason);
            return Ok(true);
        }
        self.asks_held(sender).await
    }

    /// Whether asks to `sender` are held: while sends to it are ([`Paykit::sends_held`]), and
    /// while a raise this app owes isn't written, its unblock's or any widening's, when no one
    /// it covers is asked (Paykit wire 5.6, Raising; [`crate::floor::OwedRaises`]).
    pub(crate) async fn asks_held(&self, sender: &[u8; 32]) -> Result<bool> {
        Ok(self.sends_held(sender).await? || self.raise_holds_asks_to(sender).await?)
    }

    /// Whether the outbox still owes `sender` a `resend_request`, whatever it was made for. The
    /// app makes none of its own beside it, so a duty to ask waits until that one ended (Paykit
    /// spec 9, "Messages dropped for a bound"). Each has its entry from the commit that queued it
    /// (`qs/`), which a restore in place keeps, whether or not a restored mark names the
    /// request; the entry can stay a while after the message ended, so the outbox answers.
    pub(crate) async fn owes_an_ask(&self, sender: &[u8; 32]) -> Result<bool> {
        let entries = self.local_scan::<QueuedStop>(key::QUEUED_STOPS).await?;
        for (_, stop) in entries {
            if stop.held == HeldKind::ResendRequest && stop.to == *sender {
                let delivery = self.app.delivery(&stop.msg_id).await?;
                if let Some(Delivery::Queued { .. } | Delivery::Kept { .. }) = delivery {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// A `resend_request` to `counterparty` for `selection`, signed and not yet queued.
    pub(crate) fn resend_request_message(
        &self,
        counterparty: [u8; 32],
        selection: ResendSelection,
    ) -> Result<pubky_dispatch_client::app::SignedMessage> {
        if let Some(reason) = self.resend_scope_refusal() {
            return Err(reason.into());
        }
        let body = selection.request().to_body()?;
        self.sign(counterparty, Kind::ResendRequest, Vec::new(), body)
    }

    /// Send the re-sends the protocol queued: for entries the app couldn't read, to their
    /// sender; after a provider loss, to every counterparty with Paykit activity; after
    /// `missed` items, to the counterparties [`Paykit::missed_counterparties`] names; after a
    /// restore, to the payees of open requests. Each is an ask kept for its counterparty
    /// (`ask/`), sent and dropped once nothing holds sends to it back
    /// ([`Paykit::sends_held`]): while the counterparty is blocked, or the copy of the deny
    /// list isn't known, the ask stays, and goes once it is unblocked (Paykit spec 8.1,
    /// "Blocked counterparties"), until 30 days after the latest time it asks for, when the
    /// counterparty keeps none of it any longer. It also waits while the outbox owes another
    /// request to its counterparty ([`Paykit::owes_an_ask`]). Returns how many requests went out.
    pub(crate) async fn send_asks(&mut self, refused: &mut Option<Refusal>) -> Result<u64> {
        self.queue_missed_asks().await?;
        // Each read bound to its key, as a restore reads it (`state::Stored`).
        let asks = self.local_scan::<QueuedAsk>(key::ASKS).await?;
        // A pending ask needs a current deny list, including after a restore.
        if !asks.is_empty() {
            self.refresh_lists_when_due().await?;
        }
        let mut sent = 0u64;
        let service = self.service_time();
        for (rest, mut ask) in asks {
            let ask_key = format!("{}{rest}", key::ASKS);
            // A request signed for this ask before: one the outbox holds or delivered is the
            // ask's, which goes, the request tried now unless sends to its counterparty are
            // held; one still in a batch the client keeps waits for it; one never queued,
            // refused for good, or one the outbox no longer knows, as 30 days after its
            // delivery, leaves the ask to be asked anew: at most a second request, never an
            // ask dropped. A restored ask names only one the replaced store still owes.
            // Without contacts, keep the queued association until a receive can act on it
            // or the obligation expires under the usual retention rule.
            let selection = ResendSelection {
                accepted_from_ms: Some(ask.from_ms),
                accepted_until_ms: ask.until_ms,
                ..ResendSelection::default()
            };
            if let Some(queued) = ask
                .queued
                .as_ref()
                .filter(|_| self.holds(paykit_lib::scopes::CONTACTS))
            {
                match self.queued_ask(&ask.sender, queued).await? {
                    QueuedAskState::Waiting => continue,
                    QueuedAskState::Queued => {
                        let msg_id = queued.msg_id.clone();
                        self.local_delete(&ask_key).await?;
                        // Held, the queued message waits at its delivery (`may_deliver_to_contact`,
                        // `floor::delivery_raise_holds`).
                        if !self.asks_held(&ask.sender).await? {
                            self.send_message(&msg_id).await?;
                            sent = sent.saturating_add(1);
                        }
                        continue;
                    }
                    QueuedAskState::NotQueued => {}
                }
            }
            if self.resend_held(&ask.sender, refused).await? {
                // Held back, an ask stays until its counterparty keeps nothing it asks for:
                // once 30 days have passed since the latest time it names (its `until`, or
                // its `from` for an ask of everything since), on the highest service time
                // verified, it goes unsent. So the asks held for a blocked counterparty are
                // bounded by the `missed` items, losses and unreadable entries of 30 days.
                let latest = ask.until_ms.unwrap_or(ask.from_ms);
                if crate::stored::past_window(latest, service) {
                    self.local_delete(&ask_key).await?;
                }
                continue;
            }
            if self.owes_an_ask(&ask.sender).await? {
                continue;
            }
            self.refresh_own()?;
            let signed = self.resend_request_message(ask.sender, selection)?;
            let msg_id = signed.msg_id().to_owned();
            let hash = signed.hash();
            ask.queued = Some(QueuedRequest {
                msg_id: msg_id.clone(),
                hash,
            });
            let mut tx = Tx::default();
            tx.put(&ask_key, &ask)?;
            QueuedStop::put_resend_request(&mut tx, &signed)?;
            self.app
                .queue_signed_with(crate::protocol::BACKUP_NAME, signed, &tx.into_writes())
                .await?;
            self.local_delete(&ask_key).await?;
            self.send_message(&msg_id).await?;
            sent = sent.saturating_add(1);
        }
        Ok(sent)
    }

    /// What became of `queued`, the request signed for an ask of `sender`: still waiting in
    /// a batch the client keeps; queued in the outbox or delivered, and shown to be that
    /// request; or neither: never queued, refused for good, or no longer known to the outbox
    /// (after a restore, or 30 days after its delivery).
    ///
    /// # Errors
    ///
    /// A store failure; a corrupt store when the message delivered under its `msg_id` is
    /// another one ([`Paykit::delivered_request`]).
    async fn queued_ask(
        &self,
        sender: &[u8; 32],
        queued: &QueuedRequest,
    ) -> Result<QueuedAskState> {
        Ok(match self.app.delivery(&queued.msg_id).await? {
            Some(Delivery::Kept { .. }) => QueuedAskState::Waiting,
            Some(Delivery::Queued { .. }) => QueuedAskState::Queued,
            Some(Delivery::Accepted { .. }) => {
                self.delivered_request(sender, queued).await?;
                QueuedAskState::Queued
            }
            _ => QueuedAskState::NotQueued,
        })
    }

    /// Turn the marks of missed entries into asks, one per counterparty (`ask/`).
    ///
    /// - A provider loss's marks (`missed/`) ask every counterparty with Paykit activity from
    ///   their earliest time, and go.
    /// - A `missed` item's mark (`mi/`) asks the counterparties [`Paykit::missed_counterparties`]
    ///   reads from the copy of the records, once the copy is listed and no scope key is
    ///   awaited. Those it can read now are asked now, each once per mark. While a record of
    ///   the copy is sealed under a scope key the app doesn't hold yet, its counterparty
    ///   can't be read: the mark stays, naming the counterparties asked already, and asks
    ///   those that show once the record opens. It goes once no record is sealed, or once
    ///   [`crate::KEPT_MESSAGE_MS`] have passed since its time on the highest service time
    ///   verified, when no counterparty keeps what it would ask for any longer.
    async fn queue_missed_asks(&mut self) -> Result<()> {
        let lost = self.missed_marks(key::MISSED).await?;
        if !lost.is_empty() {
            let peers: Vec<[u8; 32]> = self
                .local_scan::<u64>(key::PEERS)
                .await?
                .into_iter()
                .map(|(rest, _)| unb64_array::<32>(&rest).map_err(|_| PaykitError::corrupt()))
                .collect::<Result<_>>()?;
            let from = lost.iter().map(|(_, from)| *from).min().unwrap_or(0);
            let mut tx = Tx::default();
            for peer in peers {
                self.queue_ask(&mut tx, peer, from).await?;
            }
            for (rest, _) in lost {
                tx.delete(&format!("{}{rest}", key::MISSED));
            }
            self.local_commit(tx).await?;
        }
        let items = self.missed_item_marks().await?;
        // The counterparties come from the copy of the records, so the asks and their marks
        // wait while it may lack records or waits for scope keys, for the receive that
        // completes it.
        if items.is_empty()
            || self.unlisted().await?.is_some()
            || self.scope_keys_awaited().await?.is_some()
        {
            return Ok(());
        }
        let counterparties = self.missed_counterparties().await?;
        let sealed = self.copy_awaits_key().await?;
        let service = self.service_time();
        let mut tx = Tx::default();
        for (mark_key, mut mark) in items {
            let mut asked: std::collections::BTreeSet<[u8; 32]> =
                mark.asked.iter().copied().collect();
            for counterparty in &counterparties {
                if asked.insert(*counterparty) {
                    self.queue_ask(&mut tx, *counterparty, mark.from_ms).await?;
                }
            }
            if sealed && !crate::stored::past_window(mark.from_ms, service) {
                mark.asked = asked.into_iter().collect();
                tx.put(&mark_key, &mark)?;
            } else {
                tx.delete(&mark_key);
            }
        }
        self.local_commit(tx).await
    }

    /// Ask `counterparty`, in `tx`, to send again what its inbox accepted from `from_ms` on
    /// (`ask/<counterparty>/<from>`). An ask kept already at that key, read bound to it, is
    /// widened to everything from then on.
    pub(crate) async fn queue_ask(
        &self,
        tx: &mut Tx,
        counterparty: [u8; 32],
        from_ms: u64,
    ) -> Result<()> {
        let ask_key = key::ask(&counterparty, from_ms);
        // One kept already is read bound to its key: a value that isn't its key's is a
        // corrupt store, never written over.
        self.local_get::<QueuedAsk>(&ask_key).await?;
        tx.put(
            &ask_key,
            &QueuedAsk {
                sender: counterparty,
                from_ms,
                until_ms: None,
                queued: None,
            },
        )?;
        Ok(())
    }

    /// The marks of missed entries under `prefix` (`missed/`), each read bound to its key,
    /// whose time it must be (`state::Stored`): one that fails it is a corrupt store, never
    /// no mark.
    async fn missed_marks(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.local_scan::<u64>(prefix).await
    }

    /// The marks of `missed` items (`mi/`), each read bound to its key (`state::Stored`),
    /// with its full key: one that fails it is a corrupt store, never no mark.
    async fn missed_item_marks(&self) -> Result<Vec<(String, MissedItemMark)>> {
        Ok(self
            .local_scan::<MissedItemMark>(key::MISSED_ITEMS)
            .await?
            .into_iter()
            .map(|(rest, mark)| (format!("{}{rest}", key::MISSED_ITEMS), mark))
            .collect())
    }

    /// The counterparties a `missed` item asks to send again (Paykit spec 9): a payee's
    /// cancellation, or any reply, may be among the entries the service deleted. Each
    /// counterparty of an open request, on either side, and of an unfinished payment, from
    /// whatever records the copy holds, so a request another own app recorded counts too:
    /// - as the payer, each payee of a request not paid, cancelled, rejected or expired;
    /// - as the payee, each payer of a request not rejected, cancelled or receipted, and of
    ///   a proof without a request not receipted yet;
    /// - each payee of a payment in the journal not finished or abandoned;
    /// - each counterparty of an Allowance not ended, rejected or conflicted, whose end may
    ///   be among the deleted entries (Paykit spec 8.3).
    ///
    /// Called once the copy is listed: the copy it reads must not lack records.
    pub(crate) async fn missed_counterparties(
        &self,
    ) -> Result<std::collections::BTreeSet<[u8; 32]>> {
        use crate::journal::Stage;
        use crate::requests::{PayeeStatus, RequestStatus};
        let mut counterparties = std::collections::BTreeSet::new();
        for view in self.requests().await? {
            if !matches!(
                view.status,
                RequestStatus::Paid
                    | RequestStatus::Cancelled
                    | RequestStatus::Rejected
                    | RequestStatus::Expired
            ) {
                counterparties.insert(view.request.payee);
            }
        }
        for activity in self.payee_activity().await? {
            if !matches!(
                activity.status,
                PayeeStatus::Rejected | PayeeStatus::Cancelled | PayeeStatus::Receipted
            ) {
                counterparties.insert(activity.payer);
            }
        }
        for payment in self.payments().await? {
            if !matches!(payment.stage, Stage::Finished | Stage::Abandoned) {
                counterparties.insert(payment.payee);
            }
        }
        counterparties.extend(self.open_allowance_counterparties().await?);
        Ok(counterparties)
    }

    /// Answer a `resend_request` from `requester`, whose app presented `cert` (Paykit spec 9,
    /// Paykit wire 4.12). Returns how many messages were re-sent.
    pub(crate) async fn answer_resend(
        &mut self,
        requester: &[u8; 32],
        cert: &SignedDoc,
        request: &ResendRequest,
    ) -> Result<u64> {
        let Ok(cert) = verify_certificate(cert, requester) else {
            return Ok(0);
        };
        let now = self.now();
        let since = now.saturating_sub(SENT_RETENTION_MS);
        let day = now / DAY_MS;
        let mut count: u64 = self
            .local_get(&key::resent_day(requester, day))
            .await?
            .unwrap_or(0);
        let mut resent = 0u64;
        // A time selector matches a message's first acceptance or any later re-send's
        // (Paykit wire 4.12). The client keeps every acceptance time and selects by any of
        // them in a range, but reports only the first with each message: the range is read
        // once, and its messages are selected by time; the other selectors are evaluated
        // below without times.
        let by_time: std::collections::BTreeSet<String> = match request.accepted_from {
            Some(from) => self
                .app
                .sent_to(requester, from, request.accepted_until.unwrap_or(u64::MAX))
                .await?
                .into_iter()
                .map(|sent| sent.msg_id)
                .collect(),
            None => std::collections::BTreeSet::new(),
        };
        for sent in self.app.sent_to(requester, since, u64::MAX).await? {
            if count >= self.config.resend_budget {
                break;
            }
            let Ok(message) = Message::parse(sent.plaintext.json(), OPAQUE_MEMBERS) else {
                continue;
            };
            let first = sent.accepted_at_ms;
            // Only messages first accepted in the last 30 days (Paykit spec 9).
            if first < since {
                continue;
            }
            let period = paykit_lib::Body::parse(&message)
                .ok()
                .and_then(|b| b.billing_period().copied());
            let selected = by_time.contains(&sent.msg_id)
                || request.selects(&message, &sent.plaintext.hash(), &[], period.as_ref());
            if !selected {
                continue;
            }
            if !self.still_sends(&message).await?
                || !self.requester_takes(&message, cert.scopes()).await?
            {
                continue;
            }
            if message.kind == Kind::AllowanceEnd.as_str()
                && !Box::pin(self.may_queue_stored_end(&message, sent.plaintext.hash())).await?
            {
                continue;
            }
            let last: Option<u64> = self
                .local_get(&key::resent(requester, &sent.msg_id))
                .await?;
            // The cooldown is judged, and stamped, on the clock now: the loop awaits the store
            // and the network between messages.
            let now = self.now();
            // A time ahead of the clock (restored, or the clock set back) is due: it never
            // holds a re-send back for longer than the hour.
            if last.is_some_and(|at| at <= now && now - at < RESEND_COOLDOWN_MS) {
                continue;
            }
            // The limits are counted before the re-send goes out (Paykit spec 9): a crash
            // after it can't let the message out again within the hour, or past the day's
            // budget. A re-send that then fails counts all the same.
            count = count.saturating_add(1);
            let mut tx = Tx::default();
            tx.put(&key::resent(requester, &sent.msg_id), &now)?;
            tx.put(&key::resent_day(requester, day), &count)?;
            self.local_commit(tx).await?;
            if self.send_again(&sent.msg_id).await.is_ok() {
                resent = resent.saturating_add(1);
            }
        }
        Ok(resent)
    }

    /// Whether this app's certificate still sends `message`, which it sent under an earlier
    /// one: a renewal can take scopes away, `paykit_contacts` among them (Paykit spec 3.1,
    /// 3.3). Every delivery is checked the same way (`PaykitProtocol::goes_now`), so a re-send
    /// queued without this would wait in the outbox until its 30 days end, its message shown
    /// as queued again although it was delivered.
    async fn still_sends(&self, message: &Message) -> Result<bool> {
        let scopes = self.app.cert().scopes();
        if check_sender_scopes(message, scopes).is_err() {
            return Ok(false);
        }
        if message.kind != Kind::PaymentRequestCancellation.as_str() {
            return Ok(true);
        }
        let kept = self
            .local_get::<KeptSide>(&key::side(&message.msg_id))
            .await?;
        Ok(crate::send_holds::sends_cancellation(kept.as_ref(), scopes))
    }

    /// Whether the requesting app takes `message` (Paykit wire 4.12): its kind is one its
    /// certificate receives, and a payer's reply only under the label rule of Paykit spec 3.4.
    async fn requester_takes(&self, message: &Message, scopes: &[String]) -> Result<bool> {
        let Some(kind) = Kind::from_kind(&message.kind) else {
            return Ok(false);
        };
        if !holds_role(scopes, kind.recipients()) {
            return Ok(false);
        }
        if !kind.is_payer_reply() {
            return Ok(true);
        }
        let side = if kind == Kind::PaymentRequestCancellation {
            // The side is kept with every cancellation this app sends. One without it isn't
            // re-sent: taking either side would guess which apps may get it (Paykit spec
            // 3.4).
            let kept = self
                .local_get::<KeptSide>(&key::side(&message.msg_id))
                .await?;
            // Bound to its key: a side kept for another message doesn't read.
            match kept.map(|kept| kept.side) {
                Some(SideTag::Payee) => Side::Payee,
                Some(SideTag::Payer) => Side::Payer,
                None => return Ok(false),
            }
        } else {
            Side::Payer
        };
        Ok(targets_app(
            kind,
            side,
            body_label(message).as_ref(),
            scopes,
        ))
    }
}
