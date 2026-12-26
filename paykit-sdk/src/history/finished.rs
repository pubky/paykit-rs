//! Which records are finished, so that they may move to the user's Homeserver (Paykit spec 6.1,
//! "Which records move").
//!
//! Only the record of a payment that was made is, on the payee's side of one credited: every other
//! record stays at the Dispatch, a subscription's own with the note of its paid Billing Periods.
//! Paykit says which is finished from what the app holds and, for the payer's, from its claim,
//! with nothing asked of the user; in doubt a record stays. The client does the moving
//! ([`HistoryRun::moving`]). It checks that nothing is open about the copy held, and moves a
//! record once 30 days and 10 minutes have passed, by the service's clock, since the time given
//! here and since its last write.
//!
//! [`HistoryRun::moving`]: pubky_dispatch_client::app::HistoryRun::moving

mod paid_periods;
mod payer;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::billing_period_date;
use paykit_lib::records::{ActivityRecord, ActivitySide, RecordBinding};
use pubky_dispatch_client::app::{App, FileFill, Finished, Movable, SharedRecord, ToJudge};
use pubky_dispatch_core::ops::RecordVersion;
use serde::de::IgnoredAny;
use serde::Deserialize;

use super::read_deleted;
use crate::activity::ActivityTarget;
use crate::error::Result;
use crate::hold::{HeldAnswer, RecordSide};
use crate::paykit::Paykit;
use crate::periods::request_for_payment;
use crate::receipts::period_request_target;
use crate::records::KeptMessage;
use crate::requests::request_of;
use crate::settlements::{occurrence_kind, taken};
use crate::state::key;
use crate::stored::BoundNote;
use payer::Payers;

/// The record of a payment that was made whose times are past, so that it may go if nothing else
/// speaks against it.
struct Past {
    held: SharedRecord,
    target: ActivityTarget,
    record: ActivityRecord,
    /// For a Billing Period's record, that of its request.
    request: Option<RequestHeld>,
    /// The later of its date and its deadline, 0 for a payment without a request, which has
    /// neither (Paykit wire 5.11).
    since_ms: u64,
}

/// The record of the request of a Billing Period, and what the app holds it in.
struct RequestHeld {
    target: ActivityTarget,
    record: ActivityRecord,
    held: SharedRecord,
    /// The start of the Billing Period, in Unix seconds.
    period: u64,
}

impl Past {
    /// The record that holds its request, if it is of one.
    fn request_record(&self) -> &ActivityRecord {
        self.request.as_ref().map_or(&self.record, |of| &of.record)
    }

    fn finished(&self) -> Finished {
        Finished {
            key: self.held.key,
            version: self.held.version,
            since_ms: self.since_ms,
        }
    }
}

/// The finished records of one history, up to a full file.
#[derive(Default)]
struct NextFile {
    fill: FileFill,
    full: bool,
    payments: Vec<Past>,
    /// Those judged that may be let go later without a write of them, finished ones included.
    left: Vec<ToJudge>,
    /// Whether the next idle work has to judge this history again, though nothing in it is new.
    again: bool,
}

impl NextFile {
    fn add(&mut self, payment: Past) {
        self.full = self.fill.add(&payment.held);
        self.payments.push(payment);
    }
}

/// What this app found of its records since it was opened, each for as long as nobody writes it.
/// It is forgotten with the generation it was found in: after a provider loss an attempt may be
/// open that the service lost.
#[derive(Default)]
pub(crate) struct Judged {
    generation: u64,
    records: BTreeMap<[u8; 32], (RecordVersion, Judgement)>,
    /// The records that the last idle work judged and left where they are, for a reason that may
    /// pass without a write or because they fill no file. They aren't read again until another
    /// one of their history could move.
    left: BTreeSet<ToJudge>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Judgement {
    /// It is finished.
    Finished,
    /// It stays at least until it is 30 days and 10 minutes past this time, in Unix milliseconds:
    /// `u64::MAX` for one that stays while nobody writes it.
    StaysFrom(u64),
}

impl Judged {
    /// Forget what was found before `generation`.
    fn at(&mut self, generation: u64) {
        if self.generation != generation {
            *self = Self {
                generation,
                ..Self::default()
            };
        }
    }

    fn keep(&mut self, held: &SharedRecord, judgement: Judgement) {
        self.records.insert(held.key, (held.version, judgement));
    }

    fn stays_from(&mut self, held: &SharedRecord, since_ms: u64) {
        self.keep(held, Judgement::StaysFrom(since_ms));
    }

    /// Whether the record at `key` was found to stay at `version`.
    fn stays(&self, key: &[u8; 32], version: RecordVersion) -> bool {
        let judged = self.records.get(key);
        judged
            .is_some_and(|(at, judged)| *at == version && matches!(judged, Judgement::StaysFrom(_)))
    }

    /// Keep which records idle work left, once it went through.
    pub(super) fn leave(&mut self, left: Vec<ToJudge>) {
        self.left = left.into_iter().collect();
    }

    /// The records that stay whatever else is found of them, by the clock of `app`.
    fn staying(&self, app: &App) -> BTreeMap<[u8; 32], RecordVersion> {
        let staying = self.records.iter().filter(|(_, (_, judgement))| {
            matches!(judgement, Judgement::StaysFrom(since) if !app.may_move_since(*since))
        });
        staying
            .map(|(key, (version, _))| (*key, *version))
            .collect()
    }

    fn is_finished(&self, held: &SharedRecord) -> bool {
        self.records.get(&held.key) == Some(&(held.version, Judgement::Finished))
    }
}

/// The records to move, while they are judged one after the other and the paid Billing Periods
/// among them are noted. Judging one can take a request for a claim, and the wallet's other calls
/// go on in between ([`crate::HistoryWork`]).
#[derive(Default)]
pub(super) struct Finishing {
    /// The records of each history not judged yet, the oldest first.
    histories: Vec<VecDeque<ToJudge>>,
    /// The finished ones of the last of these.
    file: NextFile,
    payers: Payers,
    unplaced: Unplaced,
    /// The Billing Periods to note, once all are judged.
    to_note: Vec<Past>,
    finished: Vec<Finished>,
    /// Those that needn't be judged again for now ([`Judged::leave`]).
    left: Vec<ToJudge>,
}

impl Finishing {
    /// The records that may go now, and those left for [`Judged::leave`].
    pub(super) fn finished(self) -> (Vec<Finished>, Vec<ToJudge>) {
        (self.finished, self.left)
    }
}

/// What this app keeps for its records, read once for all of them.
#[derive(Default)]
struct Unplaced {
    /// The messages of stored entries not written into their records yet.
    notes: Vec<BoundNote>,
    /// The keys of the records with a message that still waits to be sent, as to a blocked
    /// counterparty, or with a receipt of before a restore that the host isn't told of yet. Once
    /// one can't be sent any more, the record says what the host is told.
    unsent: BTreeSet<[u8; 32]>,
}

impl Paykit {
    /// The records that [`Paykit::finish_next`] judges. The client first says which could move by
    /// their size and their last write. Until those can fill a file, none of them is read, and
    /// neither is a history with none but those that the last idle work left.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(super) async fn begin_finishing(&mut self) -> Result<Finishing> {
        self.judged.at(self.app.own_identity().generation());
        let collections = self.collections_to_move().await?;
        let staying = self.judged.staying(&self.app);
        let histories = self.app.movable(&collections, &staying).await?;
        let is_left = |of: &Vec<ToJudge>| of.iter().all(|one| self.judged.left.contains(one));
        let (left, histories): (Vec<_>, Vec<_>) = histories.into_iter().partition(is_left);
        let mut finishing = Finishing {
            histories: histories.into_iter().map(VecDeque::from).collect(),
            left: left.concat(),
            ..Finishing::default()
        };
        if !finishing.histories.is_empty() {
            finishing.unplaced = self.unplaced_messages().await?;
        }
        Ok(finishing)
    }

    /// Judge the next record, which can take a request for its claim, or note paid Billing Periods
    /// in the record of their request, which takes a write of it. Returns `false` when nothing is
    /// left to do.
    ///
    /// # Errors
    ///
    /// A store failure, a claim the Dispatch refuses to show, or a Dispatch that doesn't answer
    /// the write.
    pub(super) async fn finish_next(&mut self, finishing: &mut Finishing) -> Result<bool> {
        Ok(self.judge_next(finishing).await? || self.note_next(finishing).await?)
    }

    /// The collections whose records may move: none that the app hasn't listed in full, since what
    /// isn't here then decides nothing, such as a message or a mark.
    async fn collections_to_move(&self) -> Result<Vec<&'static str>> {
        let mut collections = Vec::new();
        if !self.side_unlisted(RecordSide::Payee).await? {
            collections.push(Collection::PayeeActivity.name());
        }
        // Until its check has run after a restore, also over a record that opened since, the
        // journal may lack an attempt of this app.
        if !self.side_unlisted(RecordSide::Payer).await?
            && !self.payer_pass_owed().await?
            && !self.payer_pass_due_again().await?
        {
            collections.push(Collection::PayerActivity.name());
        }
        Ok(collections)
    }

    /// Judge the next record, and take it as finished if it is. Once the file of its history is
    /// full or none of its records is left, take what was found of them. Returns `false` when no
    /// history is left.
    async fn judge_next(&mut self, finishing: &mut Finishing) -> Result<bool> {
        let Some(history) = finishing.histories.last_mut() else {
            return Ok(false);
        };
        let next = history.pop_front();
        let Some(next) = next.filter(|_| !finishing.file.full) else {
            finishing.histories.pop();
            finishing.take_judged();
            return Ok(true);
        };
        let could_move = self.app.movable_record(&next).await?;
        let Some(Movable { record: held, .. }) = could_move else {
            finishing.file.left.push(next);
            return Ok(true);
        };
        let (key, version) = (held.key, held.version);
        let unplaced = &finishing.unplaced;
        let finished = if held.collection == Collection::PayeeActivity.name() {
            self.finished_payee(held, unplaced).await?
        } else {
            let payers = &mut finishing.payers;
            let finished = self.finished_payer(held, payers, unplaced).await?;
            if payers.stopped {
                history.clear();
                finishing.file.again = true;
            }
            finished
        };
        if let Some(payment) = finished {
            finishing.file.again |= next.is_filed();
            finishing.file.add(payment);
        }
        if !self.judged.stays(&key, version) {
            finishing.file.left.push(next);
        }
        Ok(true)
    }

    /// The payee's record `held` if it is finished: credited, with its settlement marked so at the
    /// Dispatch, since the mark alone forbids another credit when the record is gone.
    async fn finished_payee(
        &mut self,
        held: SharedRecord,
        unplaced: &Unplaced,
    ) -> Result<Option<Past>> {
        let Some(payment) = self.past(ActivitySide::Payee, held).await? else {
            return Ok(None);
        };
        let is_finished = self.credited_with_mark(&payment).await?
            && !self.something_waits(&payment, unplaced).await?;
        Ok(is_finished.then_some(payment))
    }

    /// The record of `side` that `held` holds, if this app reads it, it is of a payment that was
    /// made and its dates are past.
    async fn past(&mut self, side: ActivitySide, held: SharedRecord) -> Result<Option<Past>> {
        // One without a payment stays for as long as nobody writes it, however many there are.
        let bound = match names_payment(side, &held) {
            true => self.bound_record(side, &held)?,
            false => None,
        };
        let Some((target, record)) = bound else {
            self.judged.stays_from(&held, u64::MAX);
            return Ok(None);
        };
        let request = self.period_request(&target, &record).await?;
        let Some(since_ms) = date_of(&record, request.as_ref().map(|of| &of.record)) else {
            return Ok(None);
        };
        if !self.app.may_move_since(since_ms) {
            self.judged.stays_from(&held, since_ms);
            return Ok(None);
        }
        Ok(Some(Past {
            held,
            target,
            record,
            request,
            since_ms,
        }))
    }

    /// The record of the request of `period`, a Billing Period's record at `target`. `None` for a
    /// record of another kind, for a request that isn't here or doesn't read, and for one whose
    /// current write the app can't go by ([`takes_note`]) or that the Dispatch may lack since a
    /// provider loss: that write has to note the period before the period's own record goes (Paykit
    /// spec 6.1, "Paid periods").
    async fn period_request(
        &self,
        target: &ActivityTarget,
        period: &ActivityRecord,
    ) -> Result<Option<RequestHeld>> {
        // Its messages name the period, also where its own member isn't written.
        let RecordBinding::Period { billing_period, .. } = period.binding()? else {
            return Ok(None);
        };
        let label = target.label();
        let Some(target) = period_request_target(period, &self.identity(), label.as_ref()) else {
            return Ok(None);
        };
        let key = self.activity_key(&target)?;
        if !self.is_at_the_dispatch(&key).await? {
            return Ok(None);
        }
        let held = self.app.shared_record(&key).await?.filter(takes_note);
        let record = self.read_activity(&target, held.as_ref());
        Ok(record.zip(held).map(|(record, held)| RequestHeld {
            target,
            record,
            held,
            period: billing_period.start_secs(),
        }))
    }

    /// The activity record `held` holds, bound at its key, with its target; `None` for one that
    /// doesn't read.
    fn bound_record(
        &self,
        side: ActivitySide,
        held: &SharedRecord,
    ) -> Result<Option<(ActivityTarget, ActivityRecord)>> {
        let Some(label) = side.collection().policy_label(&held.policy) else {
            return Ok(None);
        };
        let Some(record) = self.bind_held(held, side, label.as_ref()) else {
            return Ok(None);
        };
        let own = self.identity();
        let target = match side {
            ActivitySide::Payer => ActivityTarget::payer(record.natural_key(&own)?),
            ActivitySide::Payee => ActivityTarget::of_payee_record(&record, &own, label.as_ref())?,
        };
        Ok(Some((target, record)))
    }

    /// Whether `payment` holds a verified credit whose settlement is marked at the Dispatch as
    /// credited to it. A credit made by hand without a mark has none.
    async fn credited_with_mark(&self, payment: &Past) -> Result<bool> {
        let Past { target, record, .. } = payment;
        let named = record.settlement.as_ref().and_then(|named| named.id());
        let Some(settlement) = named else {
            return Ok(false);
        };
        if !self.receipt_verified(target, record).await? {
            return Ok(false);
        }
        let kind = occurrence_kind(&record.binding()?);
        self.marked_at_the_dispatch(settlement.as_bytes(), kind, target)
            .await
    }

    async fn unplaced_messages(&self) -> Result<Unplaced> {
        let notes = self.local_scan::<BoundNote>(key::STORED_NOTES).await?;
        let notes = notes.into_iter().map(|(_, kept)| kept);
        let mut unsent = self.records_with_unsent_messages().await?;
        for (_, answer) in self.local_scan::<HeldAnswer>(key::HELD_ANSWERS).await? {
            let request = natural_key::request_record(&answer.payee, &answer.request_hash);
            unsent.insert(self.activity_key(&ActivityTarget::payer(request))?);
        }
        unsent.extend(self.records_with_imported_receipts().await?);
        Ok(Unplaced {
            notes: notes.filter(|kept| !kept.note.placed).collect(),
            unsent,
        })
    }

    /// Whether something about the record still waits for the user or for a write: a pause, a
    /// stop, or a message kept for it (Paykit spec 6.1, "Which records move").
    async fn something_waits(&self, about: &Past, unplaced: &Unplaced) -> Result<bool> {
        let Past { held, record, .. } = about;
        if unplaced.unsent.contains(&held.key) {
            return Ok(true);
        }
        // What waits for a Billing Period can also be kept at its request's record.
        let request = about.request.as_ref().map(|of| &of.held);
        let records = [Some(held), request].into_iter().flatten();
        for held in records.clone() {
            let pause = self.pause_seen_held(held).await?;
            let waits = match record.side {
                ActivitySide::Payee => pause.blocks_credit(),
                // A payer's record holds no credit that its user could confirm.
                ActivitySide::Payer => pause.blocks_by_hand(),
            };
            if waits {
                return Ok(true);
            }
        }
        let from = &record.counterparty;
        let replies = records.map(|held| key::kept_reply(from, &held.key, ""));
        for prefix in replies.chain([key::kept_cancellations(&held.key)]) {
            // One that doesn't read any more waits too.
            let kept = self.local_scan_or_damaged::<KeptMessage>(&prefix).await?;
            if !kept.is_empty() {
                return Ok(true);
            }
        }
        // A proof of a payment without a request names nothing, and its receipt names the proof.
        let (named, unrequested) = match record.binding()? {
            RecordBinding::Request { request_hash }
            | RecordBinding::Period { request_hash, .. } => (Some(request_hash), false),
            RecordBinding::Unrequested => (record.proof.as_ref().map(|proof| proof.hash()), true),
        };
        Ok(unplaced.notes.iter().any(|kept| {
            let refs = &kept.message.message().refs;
            let about_it = (unrequested && refs.is_empty())
                || named.is_some_and(|named| kept.message.hash() == named || refs.contains(&named));
            kept.note.sender == *from && about_it
        }))
    }
}

/// Whether `held`, a request's record, may take the note of a Billing Period paid: it is the
/// Dispatch's current write, which the app takes, and something dates it. A note writes the whole
/// record again under this app's name, with a date. So over a write that nothing dates, or that a
/// removed app made, it would end the doubt that keeps every period to be paid by hand (Paykit
/// spec 8.2).
fn takes_note(held: &SharedRecord) -> bool {
    let is_dated = held.authenticated && held.written_at_ms.is_some();
    taken(held) && !read_deleted(held) && is_dated
}

/// Whether the record in `held` has the payer's proof, for one of the payer's, or a receipt, for
/// one of the payee's, with nothing checked of it.
fn names_payment(side: ActivitySide, held: &SharedRecord) -> bool {
    #[derive(Deserialize)]
    struct Messages {
        proof: Option<IgnoredAny>,
        receipt: Option<IgnoredAny>,
    }
    let value = held.content.value();
    let messages = value.and_then(|value| serde_json::from_slice::<Messages>(value).ok());
    messages.is_some_and(|messages| match side {
        ActivitySide::Payer => messages.proof.is_some(),
        ActivitySide::Payee => messages.receipt.is_some(),
    })
}

/// The later of the date and the deadline of the payment in `record`, a Billing Period's by the
/// record of its `request`: 0 for a payment without a request, which has neither (Paykit spec
/// 6.1, "When it moves"; Paykit wire 5.11). `None` where the app can't tell.
fn date_of(record: &ActivityRecord, request: Option<&ActivityRecord>) -> Option<u64> {
    let binding = record.binding().ok()?;
    let (date, deadline) = match &binding {
        RecordBinding::Unrequested => return Some(0),
        RecordBinding::Request { .. } => {
            let (stored, body) = request_of(record)?;
            let deadline = body.attempt_deadline(None).ok()?;
            (stored.message().created_at_ms, deadline)
        }
        RecordBinding::Period { billing_period, .. } => {
            let (_, body) = request_for_payment(request?, record, &binding)?;
            let named = body.named_period(billing_period).ok()?;
            let deadline = body.attempt_deadline(Some(&named)).ok()?;
            (billing_period_date(body, billing_period).ok()?, deadline)
        }
    };
    Some(deadline.map_or(date, |deadline| deadline.max(date)))
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use paykit_lib::bodies::RequestDestination;
    use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
    use paykit_lib::records::StoredMessage;
    use paykit_lib::{
        Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
        PaymentReference,
    };
    use pubky_dispatch_client::app::{LocalWrite, OpBatch};
    use pubky_dispatch_client::clock::Clock;
    use pubky_dispatch_core::records::DAY_MS;

    use super::*;
    use crate::hold::PayerPass;
    use crate::protocol::BACKUP_NAME;
    use crate::send_holds::{HeldKind, HeldRecord, QueuedStop};
    use crate::stored::StoredNote;
    use crate::testkit::{object, Dispatches, Party};
    use crate::{AppScopes, PayOptions, RequestDraft, RequestRef};

    pub(super) const MSG_ID: &str = "223e4567-e89b-42d3-a456-426614174000";

    /// Bob's shop, alice's wallet and a request the wallet has read, open for a day.
    pub(in crate::history) async fn asked() -> (Dispatches, Paykit, Paykit, RequestRef) {
        asked_for(|_, draft| draft).await
    }

    /// The draft of a request every month from now on.
    pub(super) fn monthly(w: &Dispatches, draft: RequestDraft) -> RequestDraft {
        let now = w.clock.now_ms();
        let rule = AnchoredRule::new(now, 1, Unit::Month).unwrap();
        draft.with_recurrence(Recurrence::new(rule, now, None).unwrap())
    }

    /// [`asked`], for a request like `edit` makes it.
    pub(super) async fn asked_for(
        edit: impl FnOnce(&Dispatches, RequestDraft) -> RequestDraft,
    ) -> (Dispatches, Paykit, Paykit, RequestRef) {
        let w = Dispatches::new();
        let pay = AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&w.alice, "wallet", pay).await;
        let sell = AppScopes::new().request().build().unwrap();
        let mut shop = w.join(&w.bob, "shop", sell).await;
        wallet.app_mut().invite(&shop.identity()).await.unwrap();
        let mut endpoints = BTreeMap::new();
        endpoints.insert(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
        );
        let draft = RequestDraft::new(
            PaymentAmount {
                value: Decimal::new("1").unwrap(),
                asset: Asset::new("btc").unwrap(),
            },
            PaymentReference::new("order-1").unwrap(),
            RequestDestination::Endpoints(endpoints),
        )
        .with_proposal_expires_at_ms(w.clock.now_ms() + DAY_MS);
        let sent = shop.send_request(wallet.identity(), edit(&w, draft)).await;
        let request = sent.unwrap().request.unwrap();
        wallet.receive(None).await.unwrap();
        (w, shop, wallet, request)
    }

    pub(in crate::history) async fn a_month_passes(w: &Dispatches, apps: [&mut Paykit; 2]) {
        w.clock.advance_ms(32 * DAY_MS);
        for app in apps {
            app.receive(None).await.unwrap();
        }
    }

    /// [`asked`], a month after the wallet paid the request and the shop credited it.
    pub(super) async fn a_month_after() -> (Dispatches, Paykit, Paykit, RequestRef) {
        let (w, mut shop, mut wallet, request) = asked().await;
        let paid = wallet.pay_request(&request, PayOptions::default()).await;
        paid.outcome.unwrap();
        shop.rail = Arc::clone(&wallet.rail);
        shop.receive(None).await.unwrap();
        let record = shop.payee_activity().await.unwrap()[0].record;
        shop.confirm_payment(&record).await.unwrap().unwrap();
        a_month_passes(&w, [&mut wallet, &mut shop]).await;
        (w, shop, wallet, request)
    }

    /// The records of `side` that `app` holds and whose dates are past, though they fill no file.
    pub(super) async fn past_records(app: &mut Paykit, side: ActivitySide) -> Vec<Past> {
        let mut past = Vec::new();
        for held in app.app.records_of(side.collection().name()).await.unwrap() {
            past.extend(app.past(side, held).await.unwrap());
        }
        past
    }

    /// The payee's finished records, though they fill no file.
    async fn finished(shop: &mut Paykit) -> Vec<Past> {
        let unplaced = shop.unplaced_messages().await.unwrap();
        let held = shop.app.records_of(Collection::PayeeActivity.name());
        let mut finished = Vec::new();
        for held in held.await.unwrap() {
            finished.extend(shop.finished_payee(held, &unplaced).await.unwrap());
        }
        finished
    }

    fn parties() -> [Party; 2] {
        [("alice", "paykit_pay"), ("bob", "paykit_request")]
            .map(|(name, scope)| Party::new(name, "app", &[scope, "paykit_contacts"]))
    }

    /// The payer's rejection of the request `named`.
    fn rejection(named: [u8; 32]) -> StoredMessage {
        let [alice, bob] = parties();
        let body = object(serde_json::json!({}));
        alice.message(&bob, "paykit.payment_request_rejection", vec![named], body)
    }

    /// `message` of `from` in a stored entry not written into its record yet.
    fn noted(message: StoredMessage, from: [u8; 32]) -> Unplaced {
        let note = StoredNote {
            stored_id: 1,
            hash: message.hash(),
            sender: from,
            msg_id: message.message().msg_id.clone(),
            message: KeptMessage::taken(&message, 1),
            placed: false,
        };
        Unplaced {
            notes: vec![BoundNote { note, message }],
            ..Unplaced::default()
        }
    }

    /// A credited payment is held back by each thing kept for it alone: a stop of the payer's, a
    /// reply, and a stored message that names it.
    #[tokio::test]
    async fn test_history_record_waits_for_what_is_kept_for_it() {
        let (_w, mut shop, wallet, request) = a_month_after().await;
        let payer = wallet.identity();
        let request = request.request_hash;
        let mut past = past_records(&mut shop, ActivitySide::Payee).await;
        let mut payment = past.pop().unwrap();
        let none = Unplaced::default();
        assert!(!shop.something_waits(&payment, &none).await.unwrap());
        assert_eq!(finished(&mut shop).await.len(), 1);

        // Neither reads at its key. What doesn't read any more waits as well.
        let kept = KeptMessage::taken(&rejection(request), 1);
        let kept_for = |record: &[u8; 32]| {
            [
                key::kept_cancellation(record, &[1; 32], 0),
                key::kept_reply(&payer, record, MSG_ID),
            ]
        };
        for at in kept_for(&[9; 32]) {
            shop.local_put(&at, &kept).await.unwrap();
        }
        assert!(!shop.something_waits(&payment, &none).await.unwrap());
        for at in kept_for(&payment.held.key) {
            shop.local_put(&at, &kept).await.unwrap();
            assert!(shop.something_waits(&payment, &none).await.unwrap(), "{at}");
            assert!(finished(&mut shop).await.is_empty(), "{at}");
            shop.local_delete(&at).await.unwrap();
        }
        for (named, from, waits) in [
            (request, payer, true),
            ([9; 32], payer, false),
            (request, [8; 32], false),
        ] {
            let kept = noted(rejection(named), from);
            assert_eq!(shop.something_waits(&payment, &kept).await.unwrap(), waits);
        }
        // A reply about a Billing Period is kept at its request's record.
        let mut held = payment.held.clone();
        held.key = [9; 32];
        payment.request = Some(RequestHeld {
            target: payment.target.clone(),
            record: payment.record.clone(),
            held,
            period: 0,
        });
        assert!(shop.something_waits(&payment, &none).await.unwrap());
    }

    /// A payment without a request waits for a stored receipt that names its proof, and for a
    /// stored proof, which names nothing.
    #[tokio::test]
    async fn test_history_payment_without_a_request_waits_for_its_messages() {
        let (_w, mut shop, _wallet, _request) = a_month_after().await;
        let mut past = past_records(&mut shop, ActivitySide::Payee).await;
        let mut payment = past.pop().unwrap();
        let [alice, bob] = parties();
        let body = object(serde_json::json!({
            "attempt_id": paykit_lib::AttemptId::from_bytes([1; 16]).to_text(),
            "payment_app_id": pubky_dispatch_core::enc::app_id(&bob.keys.signing_public()),
            "payment_endpoint_identifier": "btc-lightning-bolt11",
            "amount": { "asset": "btc", "value": "1" },
            "proof": { "rail": "fake", "tx": "t1" },
        }));
        let proof = alice.message(&bob, "paykit.payment_proof", Vec::new(), body);
        payment.record = ActivityRecord::new(ActivitySide::Payer, payment.record.counterparty);
        payment.record.proof = Some(proof.clone());
        let from = payment.record.counterparty;
        for (message, waits) in [
            (rejection(proof.hash()), true),
            (rejection([9; 32]), false),
            (proof, true),
        ] {
            let kept = noted(message, from);
            assert_eq!(shop.something_waits(&payment, &kept).await.unwrap(), waits);
        }
    }

    /// A mark that names the payment is no credit without a receipt that agrees with the proof.
    #[tokio::test]
    async fn test_history_mark_alone_is_no_credit() {
        let (_w, mut shop, _wallet, _request) = a_month_after().await;
        let mut past = past_records(&mut shop, ActivitySide::Payee).await;
        let mut payment = past.pop().unwrap();
        assert!(shop.credited_with_mark(&payment).await.unwrap());
        payment.record.proof = None;
        assert!(!shop.credited_with_mark(&payment).await.unwrap());
    }

    /// The request's record stays while a message in it still waits to be sent, and no longer
    /// once the host was told that it never went.
    #[tokio::test]
    async fn test_history_record_waits_for_its_unsent_message() {
        let (_w, mut shop, wallet, request) = a_month_after().await;
        let past = past_records(&mut shop, ActivitySide::Payee).await;
        let mut unsent = QueuedStop {
            msg_id: MSG_ID.into(),
            held: HeldKind::Request,
            to: wallet.identity(),
            request_hash: Some(request.request_hash),
            record: Some(HeldRecord::of(&past[0].target)),
            hash: request.request_hash,
            created_at_ms: 1,
            given_up: None,
            told: false,
        };
        for (told, ready) in [(false, 0), (true, 1)] {
            unsent.told = told;
            let at = key::queued_stop(&unsent.msg_id);
            shop.local_put(&at, &unsent).await.unwrap();
            assert_eq!(finished(&mut shop).await.len(), ready);
        }
    }

    /// A credited record stays while the host isn't told that its receipt, sent before a restore,
    /// may not have been delivered: the app finds the receipt in the record.
    #[tokio::test]
    async fn test_history_record_waits_for_its_restored_receipt() {
        let (_w, mut shop, _wallet, _request) = a_month_after().await;
        let past = past_records(&mut shop, ActivitySide::Payee).await;
        let receipt = past[0].record.receipt.as_ref().unwrap();
        let (record, id) = (past[0].held.key, &receipt.message().msg_id);
        let marker = key::receipt_batch(&record, &receipt.hash(), id, true);
        let kept = [LocalWrite::Put {
            key: marker.clone().into_bytes(),
            value: vec![7; 16],
        }];
        let app = shop.app_mut();
        app.protocol_commit(BACKUP_NAME, &kept).await.unwrap();
        assert!(finished(&mut shop).await.is_empty());
        shop.local_delete(&marker).await.unwrap();
        assert_eq!(finished(&mut shop).await.len(), 1);
    }

    /// A request's record takes the note of a period paid only where the app goes by its write and
    /// something dates it.
    #[tokio::test]
    async fn test_history_note_takes_a_dated_write_alone() {
        let (_w, _shop, wallet, _request) = asked().await;
        let held = wallet.app.records_of(Collection::PayerActivity.name());
        let held = held.await.unwrap().pop().unwrap();
        assert!(takes_note(&held));
        let doubts: [fn(&mut SharedRecord); 5] = [
            |held| held.authenticated = false,
            |held| held.written_at_ms = None,
            |held| held.doubtful = true,
            |held| held.not_taken = true,
            |held| held.deleted = true,
        ];
        for doubt in doubts {
            let mut held = held.clone();
            doubt(&mut held);
            assert!(!takes_note(&held), "{held:?}");
        }
    }

    /// Nothing moves while the app hasn't listed all of its records, and nothing of the payer's
    /// while the check of its own attempts is owed since a restore, or again since it couldn't
    /// open a record that is open or gone now.
    #[tokio::test]
    async fn test_history_nothing_moves_before_the_records_are_listed() {
        let (_w, _shop, mut wallet, _request) = asked().await;
        let both = [Collection::PayeeActivity, Collection::PayerActivity].map(Collection::name);
        assert_eq!(wallet.collections_to_move().await.unwrap(), both);
        for (pass, collections) in [
            (PayerPass::Owed, &both[..1]),
            (PayerPass::Sealed(vec![[9; 32]]), &both[..1]),
        ] {
            wallet.local_put(key::PAYER_PASS_OWED, &pass).await.unwrap();
            let found = wallet.collections_to_move().await.unwrap();
            assert_eq!(found, collections, "{pass:?}");
        }
        wallet.local_delete(key::PAYER_PASS_OWED).await.unwrap();
        assert_eq!(wallet.collections_to_move().await.unwrap(), both);
        let unlisted = wallet.local_put(key::RECORDS_UNLISTED, &true);
        unlisted.await.unwrap();
        assert!(wallet.collections_to_move().await.unwrap().is_empty());
    }

    /// An app reads no record before old ones fill a file, however many it holds, and none without
    /// a payment at all. What it can't move while nobody writes it is read once.
    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn test_history_idle_app_reads_no_record_before_a_file_is_full() {
        const RECORDS: u32 = 2_000;
        const BATCH: usize = 8;
        let (w, mut shop, mut wallet, _request) = a_month_after().await;
        let own = shop.identity();
        for batch in (0..RECORDS).collect::<Vec<_>>().chunks(BATCH) {
            let mut put = OpBatch::for_protocol("paykit");
            for index in batch {
                // Of a later version, so that it stays, every second one with a receipt.
                let receipt = (index % 2 == 0).then_some(1);
                let pad = "p".repeat(200);
                let value =
                    serde_json::json!({ "v": 2, "n": index, "pad": pad, "receipt": receipt });
                let mut hash = [0; 32];
                hash[..4].copy_from_slice(&index.to_be_bytes());
                let target = ActivityTarget::payee(natural_key::request_record(&own, &hash), None);
                let value = value.to_string().into_bytes();
                let target = target.record_target();
                let op = shop
                    .app
                    .record_op(&target, Some(value.as_slice()), Vec::new());
                put = put.entry(op.await.unwrap());
            }
            shop.app.submit_batch(put).await.unwrap();
        }
        let mut read = Vec::new();
        for month in 0..3 {
            let before = shop.activity_binds();
            let mut finishing = shop.begin_finishing().await.unwrap();
            while shop.finish_next(&mut finishing).await.unwrap() {}
            read.push(shop.activity_binds() - before);
            assert_eq!(finishing.finished().0.len(), usize::from(month == 1));
            if month == 0 {
                a_month_passes(&w, [&mut wallet, &mut shop]).await;
            }
        }
        // The one that is finished is read again only while it fills a file with others.
        assert_eq!(read, [0, u64::from(RECORDS) / 2 + 1, 0]);
    }

    /// What was found of a record holds while nobody writes it, and a provider loss ends it.
    #[tokio::test]
    async fn test_history_findings_end_with_the_version_and_the_generation() {
        let (w, mut shop, _wallet, _request) = a_month_after().await;
        let mut past = past_records(&mut shop, ActivitySide::Payee).await;
        let mut held = past.pop().unwrap().held;
        let now = w.clock.now_ms();
        shop.begin_finishing().await.unwrap();
        for (since_ms, stays) in [(u64::MAX, 1), (now, 1), (0, 0)] {
            shop.judged.stays_from(&held, since_ms);
            assert_eq!(shop.judged.staying(&shop.app).len(), stays, "{since_ms}");
            assert!(!shop.judged.is_finished(&held));
        }
        shop.judged.keep(&held, Judgement::Finished);
        assert!(shop.judged.staying(&shop.app).is_empty());
        shop.begin_finishing().await.unwrap();
        assert!(shop.judged.is_finished(&held));
        held.version.version += 1;
        assert!(!shop.judged.is_finished(&held));
        held.version.version -= 1;
        shop.judged.generation += 1;
        shop.begin_finishing().await.unwrap();
        assert!(!shop.judged.is_finished(&held));
    }
}
