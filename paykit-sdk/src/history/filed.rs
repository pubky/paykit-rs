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

use super::join::join;
use super::{over_a_delete, read_deleted};
use crate::activity::ActivityTarget;
use crate::error::Result;
use crate::heap::on_heap;
use crate::hold::RecordSide;
use crate::loss::LossState;
use crate::paykit::Paykit;
use crate::requests::{cancelled, expiry_deadline, rejected, request_of};
use crate::settlements::taken;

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
    /// The keys of those the app keeps a copy of, and whether that has the receipt
    /// ([`Paykit::copied`]).
    pub(super) copied: BTreeMap<[u8; 32], bool>,
    /// The keys of those that nobody paid, by every file that lists them ([`Paykit::read_filed`]).
    pub(crate) unpaid: BTreeSet<[u8; 32]>,
}

/// What the device has of the moved records of one side, as [`Paykit::not_loaded`] counts them once
/// a list has taken them.
pub(crate) struct FiledHere {
    side: ActivitySide,
    /// The keys of the records in the history files it has.
    keys: BTreeSet<[u8; 32]>,
    /// Those of them whose value can't be shown and of which the app holds nothing but a delete.
    unshown: BTreeSet<[u8; 32]>,
}

impl FiledRecords {
    /// What the device has of them, `held` being the records the app holds. `None` where nothing
    /// was read.
    pub(crate) fn here(&self, held: &[SharedRecord]) -> Option<FiledHere> {
        // A delete alone shows nothing of the payment.
        let is_value = |held: &&SharedRecord| held.content != RecordContent::Deleted;
        let values: BTreeSet<_> = held.iter().filter(is_value).map(|held| held.key).collect();
        let is_unshown =
            |(key, filed): &(&[u8; 32], &Option<_>)| filed.is_none() && !values.contains(*key);
        let unshown = self.records.iter().filter(is_unshown);
        Some(FiledHere {
            side: self.side?,
            keys: self.records.keys().copied().collect(),
            unshown: unshown.map(|(key, _)| *key).collect(),
        })
    }

    /// The record at `key` as the app shows it: `record`, what it reads of `held`, the one it
    /// holds, together with what the history files have of it. One at the Dispatch that it can't
    /// read may hold a payment, so a request that nobody paid by its files isn't shown then.
    pub(super) fn shown(
        &mut self,
        key: &[u8; 32],
        held: Option<&SharedRecord>,
        record: Option<ActivityRecord>,
    ) -> Option<ActivityRecord> {
        let filed = self.records.remove(key).flatten();
        let is_unread = record.is_none() && held.is_some_and(|held| !read_deleted(held));
        if is_unread && self.unpaid.remove(key) {
            return None;
        }
        both(record, filed.map(|(_, record)| record))
    }

    /// Whether the history files show the payment at `key`, or a receipt that the payee keeps: a
    /// proof that came for it since isn't shown in its place. One that was only stopped decides
    /// nothing: a valid proof counts all the same (Paykit spec 8.1, "Messages that cross").
    pub(crate) fn decides(&self, key: &[u8; 32]) -> bool {
        let filed = self.records.get(key).and_then(Option::as_ref);
        self.copied.get(key) == Some(&true) || filed.is_some_and(|(_, record)| record.shows_paid())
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
        let copied = self.copied(side).await?;
        self.make_room(copies.len().saturating_add(copied.len()));
        let mut filed = self.read_filed(copies, side).await?;
        filed.copied = copied;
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
    /// device has every file that lists it: another one may hold the payment. Nor may the app lack
    /// one that came since ([`Paykit::nothing_since`]). Any other can't be shown ("Not here").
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
                let to_find = Wanted {
                    collection: side.collection().name().into(),
                    policy: side.collection().policy(label.as_ref()),
                    key: *key,
                    dated_ms,
                };
                wanted.push((to_find, record));
            }
        }
        let mut unpaid = BTreeSet::new();
        if !wanted.is_empty() {
            let nothing_since = self.nothing_since(side).await?;
            wanted.retain(|(_, record)| nothing_since(record));
            let wanted: Vec<_> = wanted.into_iter().map(|(wanted, _)| wanted).collect();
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

    /// Whether the app would know of a payment, made after what it keeps, of the request in a
    /// record of `side`: the history at the record's key is otherwise continuous (Paykit spec 6,
    /// "Continuous history"). It isn't under an alarm, while the side isn't listed or while a
    /// stretch of the chain isn't verified, nor for a request from before the end of a provider
    /// loss's window. Every request that nobody paid passes here before a list shows it by a
    /// history file or by a copy over a delete.
    async fn nothing_since(&self, side: ActivitySide) -> Result<impl Fn(&ActivityRecord) -> bool> {
        let listed_by = match side {
            ActivitySide::Payer => RecordSide::Payer,
            ActivitySide::Payee => RecordSide::Payee,
        };
        let is_whole = self.app.alarm().is_none() && !self.side_unlisted(listed_by).await?;
        let loss = self.loss_state().await?;
        Ok(move |record: &ActivityRecord| {
            let request = request_of(record).map(|(stored, _)| stored);
            is_whole
                && match &loss {
                    LossState::None => true,
                    LossState::Unverified { .. } => false,
                    LossState::Decisive(loss) => !match side {
                        ActivitySide::Payer => loss.boundary.uncertain(request),
                        // No inbox accepted the payee's own request.
                        ActivitySide::Payee => {
                            let created_at = request.map(|stored| stored.message().created_at_ms);
                            loss.boundary.occurrence_uncertain(created_at)
                        }
                    },
                }
        })
    }

    /// The date of the one-time request in `record`, if its deadline has passed.
    fn expired_request(&self, record: &ActivityRecord) -> Option<u64> {
        let (stored, request) = request_of(record)?;
        let expired = !request.is_recurring() && self.reached(expiry_deadline(record, request));
        expired.then(|| stored.message().created_at_ms)
    }

    /// How many moved records a list that shows `shown` lacks ([`crate::ActivityList::not_loaded`]),
    /// `here` being what the device has of them: those in a history file that it has nothing of yet,
    /// whatever else the app holds of them and leaves out, and those whose value can't be shown.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn not_loaded(
        &self,
        here: Option<FiledHere>,
        shown: &[ShownRecord],
    ) -> Result<usize> {
        let Some(FiledHere {
            side,
            mut keys,
            mut unshown,
        }) = here
        else {
            return Ok(0);
        };
        for one in shown {
            keys.insert(one.key);
            unshown.remove(&one.key);
        }
        let left = self.app.filed_left(side.collection().name(), &keys).await?;
        Ok(left.saturating_add(unshown.len()))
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
    /// it has a one-time request past its deadline (Paykit spec 6.1, "A copy over a delete").
    /// Nothing was written in between. Not so where the app may lack a write made since: one that
    /// it read and didn't take, or any ([`Paykit::nothing_since`]). For display alone: what is paid
    /// and credited goes by the record as the app holds it.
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
        for one in held
            .iter_mut()
            .filter(|one| one.deleted_as_held && taken(one))
        {
            let label = side.collection().policy_label(&one.policy);
            let record = label
                .zip(one.content.value())
                .and_then(|(label, value)| self.bind_value(value, side, label.as_ref(), &one.key));
            if let Some(record) = record.filter(|record| self.expired_request(record).is_some()) {
                expired.push((one, record));
            }
        }
        if expired.is_empty() {
            return Ok(());
        }
        let nothing_since = self.nothing_since(side).await?;
        for (one, record) in expired {
            one.deleted = !nothing_since(&record);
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
        let record = held.and_then(|held| self.bind_shown(held, side, target.label().as_ref()));
        let is_held = record.is_some();
        let shown = filed.shown(&key, held, record);
        let all = match shown.as_ref().filter(|_| is_held) {
            Some(shown) => self.shows_all_alone(side, &key, shown).await?,
            None => false,
        };
        let shown = match all {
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
    use crate::history::finished::tests::{a_month_passes, asked};
    use crate::loss::LossBoundary;
    use crate::state::key;
    use crate::testkit::{object, Party};
    use paykit_lib::bodies::Body;
    use paykit_lib::AttemptId;
    use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    use pubky_dispatch_core::time::rfc3339;

    /// A copy over the delete made of it is shown as a request still here only where the app takes
    /// what the Dispatch has now.
    #[tokio::test]
    async fn test_history_copy_over_a_delete_counts_only_with_the_current_write_taken() {
        let (w, mut shop, mut wallet, _) = asked().await;
        a_month_passes(&w, [&mut shop, &mut wallet]).await;
        let held = wallet.app.records_of(Collection::PayerActivity.name());
        let held = held.await.unwrap().pop().unwrap();
        for not_taken in [false, true] {
            let mut copy = [SharedRecord {
                deleted: true,
                deleted_as_held: true,
                not_taken,
                ..held.clone()
            }];
            let shown = wallet.show_expired(&mut copy, ActivitySide::Payer);
            shown.await.unwrap();
            assert_eq!(copy[0].deleted, not_taken);
        }
    }

    /// A request that the payer's inbox accepted before the end of a provider loss's window may
    /// have been paid at the lost service, also where the payee's clock dates it after the window.
    #[tokio::test]
    async fn test_history_copy_over_a_delete_goes_by_when_the_request_was_accepted() {
        let (w, mut shop, mut wallet, _) = asked().await;
        a_month_passes(&w, [&mut shop, &mut wallet]).await;
        let held = wallet.app.records_of(Collection::PayerActivity.name());
        let held = held.await.unwrap().pop().unwrap();
        let value = held.content.value().unwrap();
        let record = wallet.bind_value(value, ActivitySide::Payer, None, &held.key);
        let created_ms = record.unwrap().request.unwrap().message().created_at_ms;
        let until_ms = created_ms - CLOCK_TOLERANCE_MS;
        let loss = LossBoundary {
            generation: 2,
            declared_at_ms: 1,
            uncertain_until_ms: until_ms,
        };
        wallet.local_put(key::LOSS_BOUNDARY, &loss).await.unwrap();
        for (accepted_ms, is_shown) in [(until_ms, true), (until_ms - 1, false)] {
            let mut value: serde_json::Value = serde_json::from_slice(value).unwrap();
            value["request"]["accepted_at"] = rfc3339(accepted_ms).into();
            let mut copy = [SharedRecord {
                content: RecordContent::Value(serde_json::to_vec(&value).unwrap()),
                deleted: true,
                deleted_as_held: true,
                ..held.clone()
            }];
            let shown = wallet.show_expired(&mut copy, ActivitySide::Payer);
            shown.await.unwrap();
            assert_eq!(copy[0].deleted, !is_shown);
        }
    }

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
