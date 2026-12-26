//! What the history files say of a record that moved, for a message about it that comes late: a
//! proof at the payee, or a receipt at the payer (Paykit spec 6.1, "A late message or payment").
//! One that its record lacks brings the record back, and goes into it as into any.
//!
//! The wallet judges by the files the host had read ([`crate::HistoryWork`]) and asks nobody. A
//! message about a record it can't tell of stays kept, and the record as it is.
//!
//! A proof of a Billing Period goes by the note in its request's record first (Paykit spec 6.1,
//! "Paid periods"): one noted is credited ([`Paykit::take_proof_of_noted`]), whatever a file has.

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::bodies::Body;
use paykit_lib::records::{ActivityRecord, ActivitySide, OccurrenceKind, StoredMessage};
use paykit_lib::SettlementId;
use pubky_dispatch_client::app::{Moved, OpBatch, SharedRecord};

use super::filed::ShownRecord;
use super::join::join;
use super::{
    history_of, is_over_a_delete, occurrence_date, read_deleted, request_decides, shows_none,
    subject_date, Absent, UNDATED,
};
use crate::activity::{self, ActivityTarget};
use crate::error::{PaykitError, Result};
use crate::heap::on_heap;
use crate::paykit::Paykit;
use crate::periods::period_key;
use crate::rail::Settled;
use crate::receive::{
    holds_activity, kept_request_target, period_or_request, period_receipt, receipt_finds,
    receipt_parent, receipt_target, PeriodReceipt, ReceiptFinds,
};
use crate::records::KeptMessage;
use crate::requests::request_of;
use crate::state::key;
use crate::stored::{past_window, submitted, BoundNote, Placed};
use crate::SettlementSubject;

/// What a late receipt finds in the record it names ([`Paykit::finds`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    /// The very proof it names, so it goes beside that.
    ItsProof,
    /// As [`ReceiptFinds::AnotherProofOfAttempt`].
    AnotherProofOfAttempt,
    Nothing,
}

/// The record that the late `message`, a proof or a receipt, is about: a Billing Period's own.
/// `None` for any other message, which changes nothing about a payment that was made, and for the
/// proof of a payment without a request, for which the mark of its settlement decides.
pub(crate) fn late_target(own: &[u8; 32], message: &StoredMessage) -> Option<ActivityTarget> {
    match message.body() {
        Body::PaymentReceipt(receipt) => Some(receipt_target(message, own, &receipt.attempt_id)),
        Body::PaymentProof(proof) => {
            let request = message.message().refs.first()?;
            let target = kept_request_target(own, message, request);
            Some(match &proof.billing_period {
                Some(period) => {
                    let natural = period_key(own, request, period);
                    ActivityTarget::payee(natural, target.label().as_ref())
                }
                None => target,
            })
        }
        _ => None,
    }
}

impl Paykit {
    /// Do what the late `message` about the record at `into` does while that isn't at the
    /// Dispatch, and whether the message is done with:
    ///
    /// - A proof is, once the record's payment is credited, by its settlement's mark, a file or the
    ///   app's copy. That of another payment tells the user first (Paykit spec 6, "One message per
    ///   role"). Nothing is written.
    /// - A receipt is, where the record has one, and where the record shows the payment of its
    ///   attempt by another proof, as over a record that is here (Paykit spec 7.3, "A removed app's
    ///   proof").
    /// - A proof of a Billing Period that the request's record notes brings nothing back: the note
    ///   decides ([`Paykit::take_proof_of_noted`]).
    /// - Any other brings the record back, once every file that lists it was read, and is then
    ///   placed as over any record: a proof is credited by the checks of any (Paykit spec 8.1). This
    ///   version moves no payee's record that isn't credited, but a later one may. A receipt of a
    ///   payment this app made settles it meanwhile.
    ///
    /// # Errors
    ///
    /// A store failure, or a Dispatch that doesn't answer. A refused write is none: the message
    /// stays kept, and the next try goes by what the app holds then.
    pub(crate) async fn take_late(
        &mut self,
        message: &StoredMessage,
        into: &ActivityTarget,
    ) -> Result<bool> {
        let is_proof = matches!(message.body(), Body::PaymentProof(_));
        if !self.not_here(into).await? {
            return Ok(false);
        }
        if self.credited_by_mark(message, into).await? {
            return Ok(true);
        }
        let mut known = self.known_of(into).await?;
        known.retain(|record| record.counterparty == message.sender());
        let done = known.iter().find(|record| record.receipt.is_some());
        if let Some(credited) = done.filter(|_| is_proof) {
            self.tell_if_paid_twice(message, into, credited).await?;
            return Ok(true);
        }
        if done.is_none() && self.all_in_files(into).await? {
            if is_proof && !self.unnoted_after_delete(message).await? {
                return Ok(false);
            }
            for record in known.iter().filter(|_| !is_proof) {
                if self.finds(message, record).await? == Found::AnotherProofOfAttempt {
                    return Ok(true);
                }
            }
            on_heap(|| self.write_back(message, into, &known)).await?;
            if !self.not_here(into).await? {
                return Ok(false);
            }
        }
        let settled = on_heap(|| self.settle_own_payment(message, into)).await?;
        Ok(match settled {
            None => done.is_some(),
            // The receipt still waits for its record, and goes with nothing told: it did what it
            // is for.
            Some(Placed::Done) => {
                let accepted_at = message.accepted_at().ok_or_else(PaykitError::corrupt)?;
                done.is_some() || past_window(accepted_at, self.service_time())
            }
            Some(Placed::Waits | Placed::Not) => false,
        })
    }

    /// What the request's record says of the Billing Period that the late `message` is about, whose
    /// own record is at `into`: whether it notes the period, and whether it decides for one it
    /// doesn't note ([`request_decides`]).
    async fn note_on(
        &self,
        message: &StoredMessage,
        into: &ActivityTarget,
    ) -> Result<(bool, Option<u64>)> {
        let parent = match (message.body(), message.message().refs.first()) {
            (Body::PaymentProof(_), Some(request)) => {
                Some(kept_request_target(&self.identity(), message, request))
            }
            _ => receipt_parent(message),
        };
        let (Some(parent), Some(period)) = (parent, message.body().billing_period()) else {
            return Ok((false, None));
        };
        let held = self.app.shared_record(&self.activity_key(&parent)?).await?;
        let Some(record) = self.read_activity(&parent, held.as_ref()) else {
            return Ok((false, None));
        };
        if record.paid_periods.notes(period.start_secs()) {
            return Ok((true, None));
        }
        let of_period = self.app.shared_record(&self.activity_key(into)?).await?;
        let by_note = request_decides(&record, held.as_ref(), of_period.as_ref());
        Ok((false, by_note))
    }

    /// Whether the late `proof` may bring a record back as far as the note goes: that of a Billing
    /// Period only once its request's record, read after the delete, doesn't note the period
    /// (Paykit spec 6.1, "Not here"). `false` while that read shows nothing, and for a period that
    /// isn't one of the request's (Paykit wire 4.4).
    async fn unnoted_after_delete(&mut self, proof: &StoredMessage) -> Result<bool> {
        let request = proof.message().refs.first().copied();
        let (Some(period), Some(request)) = (proof.body().billing_period(), request) else {
            return Ok(true);
        };
        let parent = kept_request_target(&self.identity(), proof, &request);
        let Some(record) = self.held_activity(&parent).await? else {
            return Ok(false);
        };
        if period_or_request(&self.identity(), &parent, &record, proof, &request).is_none() {
            return Ok(false);
        }
        let judged = self.request_to_judge_by(&parent, record, proof, &request);
        let judged = Box::pin(judged).await?;
        Ok(judged.is_some_and(|record| !record.paid_periods.notes(period.start_secs())))
    }

    /// Whether the record at `target` isn't at the Dispatch, for all this app has read.
    async fn not_here(&self, target: &ActivityTarget) -> Result<bool> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        Ok(!is_here(held.as_ref()))
    }

    /// The record at `target` as each file read has it, and as the app's own copy does.
    async fn known_of(&self, target: &ActivityTarget) -> Result<Vec<ActivityRecord>> {
        let key = self.activity_key(target)?;
        let mut known: Vec<_> = self.files_of(&key).cloned().collect();
        // The copy as it was held, without the `manual_only` one over a delete counts with.
        let held = self.app.shared_record(&key).await?;
        let (side, label) = (target.side.side(), target.label());
        let copy = held.as_ref().and_then(|held| held.content.value());
        known.extend(copy.and_then(|copy| self.bind_value(copy, side, label.as_ref(), &key)));
        Ok(known)
    }

    /// Whether the files read hold all that was moved of the record at `target`: each that lists
    /// it came.
    async fn all_in_files(&self, target: &ActivityTarget) -> Result<bool> {
        let Some(filed) = self.filed.get(&self.activity_key(target)?) else {
            return Ok(false);
        };
        let moved = self.moved(&target.record_target(), UNDATED, None).await?;
        Ok(matches!(moved, Moved::Listed(files) if filed.has_all_of(&files)))
    }

    /// Whether `proof` is of a payment credited to the occurrence whose payee's record is at
    /// `into`, and that record moved since ([`Paykit::credited_then_moved`]). `false` while the
    /// method can't name the settlement.
    pub(crate) async fn credited_by_mark(
        &self,
        proof: &StoredMessage,
        into: &ActivityTarget,
    ) -> Result<bool> {
        let Some((settlement, kind)) = self.settled_by(proof) else {
            return Ok(false);
        };
        self.credited_then_moved(settlement.as_bytes(), kind, into)
            .await
    }

    /// The settlement that `proof` is of, as the method names it, and what it pays.
    fn settled_by(&self, proof: &StoredMessage) -> Option<(SettlementId, OccurrenceKind)> {
        let Body::PaymentProof(paid) = proof.body() else {
            return None;
        };
        let endpoint = &paid.payment_endpoint_identifier;
        let settled = self.settlement_answer_of(proof, endpoint, &paid.proof);
        let Settled::Named(settlement) = settled else {
            return None;
        };
        let kind = match (paid.billing_period, proof.message().refs.first()) {
            (Some(_), _) => OccurrenceKind::BillingPeriod,
            (None, Some(_)) => OccurrenceKind::OneTimeRequest,
            (None, None) => OccurrenceKind::PaymentWithoutRequest,
        };
        Some((settlement, kind))
    }

    /// The keys of those of `shown`, payments of the payee that no record here holds, whose
    /// settlement's mark says that they are credited: the app may have kept the copy that shows
    /// one ([`super::copies`]) before that. For display alone.
    pub(crate) async fn marked_without_a_record(
        &self,
        shown: &[ShownRecord],
    ) -> Result<Vec<[u8; 32]>> {
        let holds = |held: &SharedRecord| held.content.value().is_some();
        let mut marked = Vec::new();
        for one in shown {
            if one.held.as_ref().is_some_and(holds) || one.record.receipt.is_some() {
                continue;
            }
            let Some((settlement, kind)) =
                one.record.proof.as_ref().and_then(|p| self.settled_by(p))
            else {
                continue;
            };
            let natural_key = one.record.natural_key(&self.identity())?;
            let target = ActivityTarget::payee(natural_key, one.label.as_ref());
            let id = settlement.as_bytes();
            if self.marked_as_credited(id, kind, &target).await? {
                marked.push(one.key);
            }
        }
        Ok(marked)
    }

    /// Whether a file read holds the receipt of the payment that `record`, what the app holds of
    /// the payee's record at `target`, shows without one (Paykit spec 6.1, "Here counts").
    pub(crate) fn credited_in_files(
        &self,
        target: &ActivityTarget,
        record: &ActivityRecord,
    ) -> Result<bool> {
        let mut filed = self.files_of(&self.activity_key(target)?);
        Ok(record.receipt.is_none() && filed.any(|record| record.receipt.is_some()))
    }

    /// Whether the payment that `record`, a copy over a delete, shows without a receipt was
    /// credited all the same: a file says so, or the mark of its proof's settlement (Paykit spec
    /// 6.1, "Not here").
    pub(crate) async fn credited_after(
        &self,
        target: &ActivityTarget,
        record: &ActivityRecord,
    ) -> Result<bool> {
        if self.credited_in_files(target, record)? {
            return Ok(true);
        }
        match &record.proof {
            Some(proof) if record.receipt.is_none() => self.credited_by_mark(proof, target).await,
            _ => Ok(false),
        }
    }

    /// The keys of the copies over a delete among `held`, the payee's records, that are credited
    /// all the same ([`Paykit::credited_after`]).
    pub(crate) async fn credited_copies(
        &self,
        held: &[SharedRecord],
    ) -> Result<BTreeSet<[u8; 32]>> {
        let mut credited = BTreeSet::new();
        for copy in held.iter().filter(|held| is_over_a_delete(held)) {
            // One that doesn't bind shows nothing, and isn't acted on (Paykit wire 5.3).
            let Ok((target, record)) = self.bound_payee_record(copy) else {
                continue;
            };
            if self.credited_after(&target, &record).await? {
                credited.insert(copy.key);
            }
        }
        Ok(credited)
    }

    /// Tell the user where the late `message` is the proof of another payment than the one that
    /// `record`, the one at `into`, holds.
    async fn tell_if_paid_twice(
        &mut self,
        message: &StoredMessage,
        into: &ActivityTarget,
        record: &ActivityRecord,
    ) -> Result<()> {
        if !activity::shows_duplicate_payment(into, record, message) {
            return Ok(());
        }
        let record = self.activity_key(into)?;
        self.raise_settlement_notice(
            SettlementSubject::DuplicateProof { record },
            message.sender(),
        )
        .await
    }

    /// Write the record at `into` back to the Dispatch, all that is `known` of it joined (Paykit
    /// spec 6.1, "Joining"), if `message` goes into it: over the version or the delete the app holds
    /// of it, or at version 0 where the service has forgotten that. Nothing while it waits for its
    /// user (Paykit spec 6), where a read doesn't show that the Dispatch holds none now
    /// ([`shows_none`]), nor where it moved again, to a file that wasn't read.
    async fn write_back(
        &mut self,
        message: &StoredMessage,
        into: &ActivityTarget,
        known: &[ActivityRecord],
    ) -> Result<()> {
        let Some((first, others)) = known.split_first() else {
            return Ok(());
        };
        let mut record = first.clone();
        for other in others {
            join(&mut record, other);
        }
        let goes_into = match message.body() {
            // The request's own record of a recurring request takes no proof, and is joined by
            // rules of its own ([`join`]).
            Body::PaymentProof(_) => {
                !request_of(&record).is_some_and(|(_, request)| request.is_recurring())
            }
            _ => self.finds(message, &record).await? == Found::ItsProof,
        };
        if !goes_into {
            return Ok(());
        }
        // Messages that can't be in one record leave it where it is.
        let Ok(value) = record.to_json() else {
            return Ok(());
        };
        let (key, place) = (self.activity_key(into)?, into.record_target());
        // Only a read shows what came since the app last read its feed: another write, one the app
        // refuses, an upload that conflicts with the delete, or the delete of a later move.
        match on_heap(|| self.app.read_record_fresh(&place)).await {
            Ok(read) if shows_none(&read) => {}
            Ok(_) => return Ok(()),
            Err(error) => return crate::pay::unless_stop(error),
        }
        // Read after that, the history record names the file of such a move.
        self.read_history_again(&place, UNDATED, None).await?;
        if !self.all_in_files(into).await? {
            return Ok(());
        }
        if let Some(held) = self.app.shared_record(&key).await? {
            // Every own write takes the record's view first (`divergent.rs`).
            if Box::pin(self.pause_of(&held)).await?.adds_no_stop_waits() {
                return Ok(());
            }
        }
        // The files hold all that moved only while the history record is the one they were judged by.
        let Some((history, _)) = history_of(&self.identity(), &place) else {
            return Ok(());
        };
        let history = self.app.record_key(&history)?;
        let judged_by = vec![self.app.record_condition(&history).await?];
        let written = match self.app.record_op(&place, Some(&value), judged_by).await {
            Ok(write) => {
                let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME).entry(write);
                self.submit(batch).await.map(drop)
            }
            Err(error) => Err(error),
        };
        // One that can't be built yet, for want of a key, waits as a refused one does.
        submitted(written)?;
        Ok(())
    }

    /// What `receipt` finds in the payer's `record`, whose key it names, by the checks of one that
    /// is here: in a Billing Period's by the terms of its request, which stays at the Dispatch.
    async fn finds(&self, receipt: &StoredMessage, record: &ActivityRecord) -> Result<Found> {
        let Some(request) = receipt_parent(receipt) else {
            return Ok(match receipt_finds(record, receipt) {
                ReceiptFinds::Record(found) if found.names_held_proof => Found::ItsProof,
                ReceiptFinds::AnotherProofOfAttempt => Found::AnotherProofOfAttempt,
                ReceiptFinds::Record(_) | ReceiptFinds::Nothing => Found::Nothing,
            });
        };
        let request = self.held_activity(&request).await?;
        let found = request.map(|request| period_receipt(receipt, record, &request));
        Ok(match found {
            Some(PeriodReceipt::Matched) => Found::ItsProof,
            Some(PeriodReceipt::AnotherProofOfAttempt) => Found::AnotherProofOfAttempt,
            _ => Found::Nothing,
        })
    }

    /// The records that late messages wait for, and whose files weren't read since the app was
    /// opened: messages kept before their record, and those whose first write didn't go.
    pub(super) async fn late_records(&self) -> Result<Vec<(ActivityTarget, u64)>> {
        let own = self.identity();
        let mut waiting = Vec::new();
        for (_, kept) in self.local_scan::<KeptMessage>(key::KEPT_REPLIES).await? {
            waiting.push(kept.stored(&own)?);
        }
        for (_, BoundNote { note, message }) in self.local_scan(key::STORED_NOTES).await? {
            if !note.placed {
                waiting.push(message);
            }
        }
        let mut late = BTreeMap::new();
        for message in waiting {
            let Some(target) = late_target(&own, &message) else {
                continue;
            };
            if self.may_be_in_files(&message, &target).await?
                && !self.was_read(&target, UNDATED).await?
            {
                late.insert(self.activity_key(&target)?, (target, UNDATED));
            }
        }
        Ok(late.into_values().collect())
    }

    /// Whether the record at `target` that the late `message` is about, which isn't at the
    /// Dispatch, may have been moved, and a file says more of it than the note in its request's
    /// record. One that the whole index doesn't list wasn't moved, nor was a Billing Period's that
    /// this record decides for.
    async fn may_be_in_files(
        &self,
        message: &StoredMessage,
        target: &ActivityTarget,
    ) -> Result<bool> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        let (noted, by_note) = self.note_on(message, target).await?;
        let is_proof = matches!(message.body(), Body::PaymentProof(_));
        if is_here(held.as_ref()) || noted && is_proof {
            return Ok(false);
        }
        let absent = self
            .absent(&target.record_target(), held.as_ref(), UNDATED, by_note)
            .await?;
        Ok(!matches!(absent, Absent::New | Absent::NotListed))
    }

    /// The payee's records from before a provider loss that show a payment not credited: the
    /// record at the new service may be an older copy (Paykit spec 6.1, "Here counts").
    pub(super) async fn credits_before_a_loss(&self) -> Result<Vec<(ActivityTarget, u64)>> {
        let mut credits = Vec::new();
        if !self.dated_before_a_loss(UNDATED).await? {
            return Ok(credits);
        }
        let payee = ActivitySide::Payee.collection().name();
        for held in self.app.records_of(payee).await? {
            if is_over_a_delete(&held) {
                continue;
            }
            credits.extend(self.to_credit(&held).await?);
        }
        Ok(credits)
    }

    /// The payee's record that the app holds as `held`, and the date of its subject, if it shows a
    /// payment not credited that a file may show credited, and that wasn't read yet.
    async fn to_credit(&self, held: &SharedRecord) -> Result<Option<(ActivityTarget, u64)>> {
        let Ok((target, record)) = self.bound_payee_record(held) else {
            return Ok(None);
        };
        let Some(proof) = record.proof.as_ref().filter(|_| record.receipt.is_none()) else {
            return Ok(None);
        };
        let parent = match self.payee_period_parent(&target, &record) {
            Some(parent) => self.held_activity(&parent).await?,
            None => None,
        };
        let date = match request_of(parent.as_ref().unwrap_or(&record)) {
            Some((request, _)) => match subject_date(proof, Some(request))? {
                Some(date) => date,
                None => occurrence_date(request, None)?,
            },
            None => UNDATED,
        };
        let may_be_credited = is_over_a_delete(held) || self.before_a_loss_and_old(date).await?;
        let unread = may_be_credited && !self.was_read(&target, date).await?;
        Ok(unread.then_some((target, date)))
    }

    /// The payee's record at `record`, to look up before its user credits the payment there, if a
    /// file may show it credited (Paykit spec 6.1, "Here counts"). As for the credit itself, that of
    /// a kept proof counts only where the record isn't here ([`Paykit::credits_by_hand`]).
    pub(super) async fn before_a_credit(
        &self,
        record: &[u8; 32],
    ) -> Result<Vec<(ActivityTarget, u64)>> {
        let held = self.app.shared_record(record).await?;
        let by_hand = match held.as_ref().is_none_or(read_deleted) {
            true => on_heap(|| self.credit_by_hand(record)).await?,
            false => None,
        };
        let one = match (by_hand, held) {
            (Some(by_hand), _) => {
                let unread = !self.was_read(&by_hand.target, UNDATED).await?;
                unread.then_some((by_hand.target, UNDATED))
            }
            (None, Some(held)) => self.to_credit(&held).await?,
            (None, None) => None,
        };
        Ok(one.into_iter().collect())
    }

    /// Once the files were read: place the late messages the app can judge now.
    pub(super) async fn place_late(&mut self) -> Result<()> {
        let keys = self.scope_keys_awaited().await?;
        if self.payer_waits(keys).await? {
            return Ok(());
        }
        on_heap(|| self.place_kept_replies()).await
    }
}

/// Whether the app holds a record as it is at the Dispatch, not a copy over a delete.
fn is_here(held: Option<&SharedRecord>) -> bool {
    holds_activity(held) && !held.is_some_and(read_deleted)
}
