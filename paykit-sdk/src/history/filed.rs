//! What the app shows of the payments whose records moved to the user's Homeserver (Paykit spec
//! 6.1, "A move changes nothing that an app shows").
//!
//! The device keeps what the history files hold of those records ([`FiledCopy`]). The lists and
//! views read it beside the records the app holds, so that they show a moved payment as before,
//! also while the Homeserver doesn't answer. Where neither shows a payment, the copy the app keeps
//! of it does ([`super::copies`]). Nothing is paid, credited or written by it: that goes by the
//! records and by a look-up ([`super::HistoryWork::before`]).

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::collections::Collection;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::Label;
use pubky_dispatch_client::app::{
    AppError, FiledCopy, Moved, RecordContent, Refusal as ClientRefusal, SharedRecord, Wanted,
};

use super::copies::shows_all;
use super::join::join;
use super::{over_a_delete, read_deleted};
use crate::activity::ActivityTarget;
use crate::error::Result;
use crate::heap::on_heap;
use crate::paykit::Paykit;
use crate::requests::{cancelled, expiry_deadline, rejected, request_of};

/// An activity record as the app shows it.
pub(crate) struct ShownRecord {
    pub(crate) key: [u8; 32],
    pub(crate) label: Option<Label>,
    /// What the client holds at its key: nothing for a record that only its history file has.
    pub(crate) held: Option<SharedRecord>,
    pub(crate) record: ActivityRecord,
}

/// What the device keeps of the moved records of one side, to be shown beside those the app holds.
/// The default is nothing, for a read of the held records alone.
#[derive(Default)]
pub(crate) struct FiledRecords {
    /// The side, unless nothing was read.
    pub(crate) side: Option<ActivitySide>,
    /// By their keys. `None` for one that can't be shown.
    records: BTreeMap<[u8; 32], Option<(Option<Label>, ActivityRecord)>>,
    /// The keys of those the app keeps a copy of, and whether that is a receipt kept
    /// ([`Paykit::copied`]).
    pub(super) copied: BTreeMap<[u8; 32], bool>,
    /// The keys of those that nobody paid, by every file that lists them ([`Paykit::read_filed`]).
    pub(crate) unpaid: BTreeSet<[u8; 32]>,
}

impl FiledRecords {
    /// The record at `key` by its history files: `held`, the one the app holds, if that reads,
    /// together with what they have of it.
    pub(super) fn shown(
        &mut self,
        key: &[u8; 32],
        held: Option<ActivityRecord>,
    ) -> Option<ActivityRecord> {
        let filed = self.records.remove(key).flatten();
        both(held, filed.map(|(_, record)| record))
    }

    /// Whether the history files show that the payment at `key` was made or stopped, or a receipt
    /// kept that it was credited.
    pub(crate) fn decides(&self, key: &[u8; 32]) -> bool {
        self.copied.get(key) == Some(&true)
            || self.records.get(key).is_some_and(Option::is_some) && !self.unpaid.contains(key)
    }

    /// Show nothing of the record at `key`, which the app shows by a proof it keeps.
    pub(crate) fn leave(&mut self, key: &[u8; 32]) {
        self.records.remove(key);
        self.copied.remove(key);
    }

    /// Show none of `held` as unpaid by its files where the app read a delete of it, but for those
    /// that [`Paykit::show_expired`] counts as still here: a delete that no file accounts for may
    /// have replaced a write with the payment.
    pub(crate) fn leave_deleted(&mut self, held: &[SharedRecord]) {
        for one in held.iter().filter(|one| read_deleted(one)) {
            if self.unpaid.contains(&one.key) {
                self.records.insert(one.key, None);
            }
        }
    }

    /// The records left, of which the app holds nothing itself.
    pub(super) fn rest(&mut self) -> Vec<ShownRecord> {
        let left = std::mem::take(&mut self.records);
        let read = left.into_iter().filter_map(|(key, filed)| {
            let (label, record) = filed?;
            Some(ShownRecord {
                key,
                label,
                held: None,
                record,
            })
        });
        read.collect()
    }
}

/// [`joined`], where there are both.
fn both(held: Option<ActivityRecord>, filed: Option<ActivityRecord>) -> Option<ActivityRecord> {
    match (held, filed) {
        (Some(held), Some(filed)) => Some(joined(held, filed)),
        (held, filed) => held.or(filed),
    }
}

/// `held` and `filed`, the same record as the app holds it and as a history file has it, as one
/// ("Joining"). A payment that moved is shown as its file has it, also where a request that was
/// sent again opened a new record in its place. A receipt is shown with the proof it is for, and a
/// subscription with each Billing Period that either notes as paid.
pub(super) fn joined(held: ActivityRecord, filed: ActivityRecord) -> ActivityRecord {
    let newer = held.receipt.is_some() && filed.receipt.is_none();
    let (mut shown, other) = if newer || !filed.shows_paid() {
        (held, filed)
    } else {
        (filed, held)
    };
    let manual_only = shown.manual_only;
    join(&mut shown, &other);
    shown.paid_periods.take(&other.paid_periods);
    // A paid record waits for nobody, whatever the other one says.
    if shown.shows_paid() {
        shown.manual_only = manual_only;
    }
    shown
}

impl Paykit {
    /// What the device keeps of the moved records of `side`, and which records the app keeps a copy
    /// of.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn filed_records(&self, side: ActivitySide) -> Result<FiledRecords> {
        let copies = self.app.filed_records(side.collection().name()).await?;
        let mut filed = self.read_filed(copies, side).await?;
        filed.copied = self.copied(side).await?;
        Ok(filed)
    }

    /// The moved records of `side` as each history file on the device has them: a record comes once
    /// for each file. Indexes joined after a provider loss can list two files of one record that
    /// differ.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn each_filed(&self, side: ActivitySide) -> Result<Vec<ShownRecord>> {
        let copies = self.app.filed_records(side.collection().name()).await?;
        let read = copies.iter().filter_map(|copy| {
            let (label, record) = self.bind_filed(copy, side)?;
            Some(ShownRecord {
                key: copy.key,
                label,
                held: None,
                record,
            })
        });
        Ok(read.collect())
    }

    /// `copies`, of records of `side`, each record by all of its own. One that shows neither a
    /// payment nor a stop is shown only as an expired request that nobody paid, and only where the
    /// device has every file that lists it: another one may hold the payment. A provider loss since
    /// may have taken one too. Any other can't be shown ("Not here").
    async fn read_filed(&self, copies: Vec<FiledCopy>, side: ActivitySide) -> Result<FiledRecords> {
        let mut records = BTreeMap::new();
        let mut unread = BTreeSet::new();
        for copy in copies {
            let known = records.entry(copy.key).or_insert(None);
            if let Some((label, filed)) = self.bind_filed(&copy, side) {
                let earlier = known.take().map(|(_, record)| record);
                *known = both(earlier, Some(filed)).map(|record| (label, record));
            } else {
                unread.insert(copy.key);
            }
        }
        let decided =
            |record: &ActivityRecord| record.shows_paid() || rejected(record) || cancelled(record);
        let mut wanted = Vec::new();
        for (key, filed) in &records {
            let filed = filed.as_ref().filter(|_| !unread.contains(key));
            let Some((label, record)) = filed.filter(|(_, record)| !decided(record)) else {
                continue;
            };
            if let Some(dated_ms) = self.expired_request(record) {
                wanted.push(Wanted {
                    collection: side.collection().name().into(),
                    policy: side.collection().policy(label.as_ref()),
                    key: *key,
                    dated_ms,
                });
            }
        }
        let mut unpaid = BTreeSet::new();
        if !wanted.is_empty() {
            let before_a_loss = self.before_a_loss().await?;
            wanted.retain(|one| !before_a_loss(one.dated_ms));
            unpaid = self.app.filed_in_full(&wanted).await?;
        }
        for (key, filed) in &mut records {
            if !unpaid.contains(key) {
                *filed = filed.take().filter(|(_, record)| decided(record));
            }
        }
        Ok(FiledRecords {
            side: Some(side),
            records,
            copied: BTreeMap::new(),
            unpaid,
        })
    }

    /// The date of the one-time request in `record`, if its deadline has passed.
    fn expired_request(&self, record: &ActivityRecord) -> Option<u64> {
        let (stored, request) = request_of(record)?;
        let expired = !request.is_recurring() && self.reached(expiry_deadline(record, request));
        expired.then(|| stored.message().created_at_ms)
    }

    /// How many moved records of the side of `filed` can't be shown now, `held` being the records
    /// the app holds of it ([`crate::ActivityList::not_loaded`]): those the device has nothing of
    /// yet, and those whose value can't be shown.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn not_loaded(
        &self,
        filed: &FiledRecords,
        held: &[SharedRecord],
    ) -> Result<usize> {
        let Some(side) = filed.side else {
            return Ok(0);
        };
        // A delete alone shows nothing of the payment.
        let held = held
            .iter()
            .filter(|held| held.content != RecordContent::Deleted);
        let mut here: BTreeSet<_> = held.map(|held| held.key).collect();
        here.extend(filed.copied.keys());
        let mut unshown = 0_usize;
        for (key, filed) in &filed.records {
            if filed.is_none() && !here.contains(key) {
                unshown += 1;
            }
        }
        here.extend(filed.records.keys());
        let left = self.app.filed_left(side.collection().name(), &here).await?;
        Ok(left.saturating_add(unshown))
    }

    /// Whether the lists leave out what the app holds as `held`, which they can't show
    /// ([`crate::ActivityList::left_out`]). Not so a delete alone, as an app reads it after a
    /// restore, of a record that moved or may have: that is one to load ([`Paykit::not_loaded`]).
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn is_left_out(&self, held: &SharedRecord) -> Result<bool> {
        let side = Collection::from_name(&held.collection);
        let is_paykits = side.is_some_and(|side| side.policy_label(&held.policy).is_some());
        if held.content != RecordContent::Deleted || !is_paykits {
            return Ok(true);
        }
        let moved = self.app.moved(&held.collection, &held.policy, &held.key, 0);
        Ok(match moved.await {
            Ok(moved) => matches!(moved, Moved::NoHistory | Moved::NotListed),
            // After a failed save the app can't say until its next read: the list still shows.
            Err(AppError::Refused(ClientRefusal::NotNow(_))) => true,
            Err(error) => return Err(error.into()),
        })
    }

    /// `copy` as the record of its key, with its label. `None` for a value that isn't one.
    fn bind_filed(
        &self,
        copy: &FiledCopy,
        side: ActivitySide,
    ) -> Option<(Option<Label>, ActivityRecord)> {
        let label = side.collection().policy_label(&copy.policy)?;
        let record = self.bind_value(&copy.value, side, label.as_ref(), &copy.key)?;
        Some((label, record))
    }

    /// Have the lists show the records of `held`, of `side`, as before a move of requests that
    /// nobody paid: a copy over a delete made of that very copy counts as a record still here, if
    /// it has a one-time request past its deadline and no provider was lost since the request's
    /// date (Paykit spec 6.1, "A copy over a delete"). Nothing was written in between. For display
    /// alone: what is paid and credited goes by the record as the app holds it.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn show_expired(
        &self,
        held: &mut [SharedRecord],
        side: ActivitySide,
    ) -> Result<()> {
        let mut expired = Vec::new();
        for one in held.iter_mut().filter(|one| one.deleted_as_held) {
            let label = side.collection().policy_label(&one.policy);
            let record = label
                .zip(one.content.value())
                .and_then(|(label, value)| self.bind_value(value, side, label.as_ref(), &one.key));
            if let Some(dated_ms) = record.and_then(|record| self.expired_request(&record)) {
                expired.push((one, dated_ms));
            }
        }
        if expired.is_empty() {
            return Ok(());
        }
        let before_a_loss = self.before_a_loss().await?;
        for (one, dated_ms) in expired {
            one.deleted = before_a_loss(dated_ms);
        }
        Ok(())
    }

    /// The value of `held` as a list shows it. A copy over a delete counts as one paid only by hand
    /// ([`over_a_delete`]); one that shows a payment is shown as it was.
    pub(crate) fn bind_shown(
        &self,
        held: &SharedRecord,
        side: ActivitySide,
        label: Option<&Label>,
    ) -> Option<ActivityRecord> {
        let record = self.bind_value(held.content.value()?, side, label, &held.key)?;
        Some(if record.shows_paid() {
            record
        } else {
            over_a_delete(record, held)
        })
    }

    /// The record at `target` as the app shows it, `held` what it holds there, and whether it is of
    /// a request that nobody paid, by its history files. For display alone, as a copy can show it.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn shown_activity(
        &self,
        target: &ActivityTarget,
        held: Option<&SharedRecord>,
    ) -> Result<Option<(ActivityRecord, bool)>> {
        let side = target.side.side();
        let key = self.activity_key(target)?;
        let copies = self.app.filed_record(side.collection().name(), &key);
        let mut filed = self.read_filed(copies.await?, side).await?;
        let held = held.and_then(|held| self.bind_shown(held, side, target.label().as_ref()));
        let is_held = held.is_some();
        let shown = filed.shown(&key, held);
        let all = |one| shows_all(one, side == ActivitySide::Payee);
        let shown = match is_held && shown.as_ref().is_some_and(all) {
            true => shown,
            false => on_heap(|| self.beside_copy(side, &key, is_held, shown)).await?,
        };
        Ok(shown.map(|record| (record, filed.unpaid.contains(&key))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::{empty, place, Role};
    use crate::testkit::{object, Party};
    use paykit_lib::bodies::Body;
    use paykit_lib::AttemptId;

    /// Alice's record of a request bob sent her, with the proof and the receipt of the attempts
    /// named, if any.
    fn paid(proof: Option<u8>, receipt: Option<u8>) -> ActivityRecord {
        let [alice, bob] = [("alice", "paykit_pay"), ("bob", "paykit_request")]
            .map(|(name, scope)| Party::new(name, "app", &[scope, "paykit_contacts"]));
        let request = [1; 32];
        let text = |attempt| AttemptId::from_bytes([attempt; 16]).to_text();
        let mut record = empty(ActivitySide::Payer, bob.id());
        if let Some(attempt) = proof {
            let body = object(serde_json::json!({
                "attempt_id": text(attempt),
                "payment_app_id": pubky_dispatch_core::enc::app_id(&bob.keys.signing_public()),
                "payment_endpoint_identifier": "btc-lightning-bolt11",
                "proof": { "rail": "fake", "tx": "t1" },
            }));
            let proof = alice.message(&bob, "paykit.payment_proof", vec![request], body);
            assert!(place(&mut record, Role::Proof, proof));
        }
        if let Some(attempt) = receipt {
            let body = object(serde_json::json!({ "attempt_id": text(attempt) }));
            let refs = vec![request, [2; 32]];
            let receipt = bob.message(&alice, "paykit.payment_receipt", refs, body);
            assert!(place(&mut record, Role::Receipt, receipt));
        }
        record
    }

    /// The attempts of the proof and of the receipt in `record`.
    fn attempts(record: &ActivityRecord) -> [Option<u8>; 2] {
        [&record.proof, &record.receipt].map(|message| {
            let attempt = match message.as_ref()?.body() {
                Body::PaymentProof(proof) => proof.attempt_id,
                Body::PaymentReceipt(receipt) => receipt.attempt_id,
                other => panic!("{other:?}"),
            };
            Some(attempt.to_bytes()[0])
        })
    }

    #[test]
    fn test_history_filed_kept_receipt_decides_and_a_copy_doesnt() {
        // A proof that came again isn't shown in the place of a payment credited already.
        let mut filed = FiledRecords::default();
        filed.copied.extend([([1; 32], true), ([2; 32], false)]);
        assert!(filed.decides(&[1; 32]));
        assert!(!filed.decides(&[2; 32]) && !filed.decides(&[3; 32]));
    }

    #[test]
    fn test_history_filed_receipt_is_shown_with_its_own_proof() {
        // The proofs of two attempts, one in each part: the receipt says which was credited.
        for (held, filed, shown) in [
            ([Some(2), Some(2)], [Some(1), None], [Some(2), Some(2)]),
            ([Some(2), None], [Some(1), Some(1)], [Some(1), Some(1)]),
            ([Some(2), None], [Some(1), None], [Some(1), None]),
            ([None, Some(1)], [Some(1), None], [Some(1), Some(1)]),
        ] {
            let [held, filed] = [held, filed].map(|[proof, receipt]| paid(proof, receipt));
            let joined = both(Some(held), Some(filed)).unwrap();
            assert_eq!(attempts(&joined), shown);
        }
    }

    #[test]
    fn test_history_filed_payment_is_not_left_to_the_user() {
        let mut opened_again = paid(None, None);
        opened_again.manual_only = true;
        for (filed, left_to_the_user) in [(paid(Some(1), None), false), (paid(None, None), true)] {
            let shown = both(Some(opened_again.clone()), Some(filed)).unwrap();
            assert_eq!(shown.manual_only, left_to_the_user);
        }
    }
}
