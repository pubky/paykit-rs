//! What the app shows of the payments whose records moved to the user's Homeserver (Paykit spec
//! 6.1, "A move changes nothing that an app shows").
//!
//! The device keeps what the history files hold of those records ([`FiledCopy`]). The lists and
//! views read it beside the records the app holds, so that they show a moved payment as before,
//! also while the Homeserver doesn't answer. Nothing is paid, credited or written by it: that goes
//! by the records and by a look-up ([`super::HistoryWork::before`]).

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::collections::Collection;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::Label;
use pubky_dispatch_client::app::{
    AppError, FiledCopy, Moved, RecordContent, Refusal as ClientRefusal, SharedRecord,
};

use super::join::join;
use super::over_a_delete;
use crate::activity::ActivityTarget;
use crate::error::Result;
use crate::paykit::Paykit;
use crate::requests::{cancelled, rejected};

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
    side: Option<ActivitySide>,
    /// By their keys. `None` for one that can't be shown.
    records: BTreeMap<[u8; 32], Option<(Option<Label>, ActivityRecord)>>,
}

impl FiledRecords {
    /// The record at `key` as the app shows it: `held`, the one it holds, if that reads, together
    /// with what the history files have of it.
    pub(crate) fn shown(
        &mut self,
        key: &[u8; 32],
        held: Option<ActivityRecord>,
    ) -> Option<ActivityRecord> {
        let filed = self.records.remove(key).flatten();
        both(held, filed.map(|(_, record)| record))
    }

    /// Whether the record at `key` is to be shown by what the history files have of it.
    pub(crate) fn has(&self, key: &[u8; 32]) -> bool {
        self.records.get(key).is_some_and(Option::is_some)
    }

    /// The records left, of which the app holds nothing itself.
    pub(crate) fn rest(self) -> impl Iterator<Item = ShownRecord> {
        self.records.into_iter().filter_map(|(key, filed)| {
            let (label, record) = filed?;
            Some(ShownRecord {
                key,
                label,
                held: None,
                record,
            })
        })
    }
}

/// `held` and `filed`, the same record as the app holds it and as a history file has it, as one
/// ("Joining"). A payment that moved is shown as its file has it, also where a request that was
/// sent again opened a new record in its place. A receipt is shown with the proof it is for.
fn both(held: Option<ActivityRecord>, filed: Option<ActivityRecord>) -> Option<ActivityRecord> {
    let (mut shown, other) = match (held, filed) {
        (Some(held), Some(filed)) => {
            let newer = held.receipt.is_some() && filed.receipt.is_none();
            if newer || !filed.shows_paid() {
                (held, filed)
            } else {
                (filed, held)
            }
        }
        (held, filed) => return held.or(filed),
    };
    let manual_only = shown.manual_only;
    join(&mut shown, &other);
    // A paid record waits for nobody, whatever the other one says.
    if shown.shows_paid() {
        shown.manual_only = manual_only;
    }
    Some(shown)
}

impl Paykit {
    /// What the device keeps of the moved records of `side`.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn filed_records(&self, side: ActivitySide) -> Result<FiledRecords> {
        let collection = side.collection().name();
        let mut records = BTreeMap::new();
        for copy in self.app.filed_records(collection).await? {
            let filed = self.bind_filed(&copy, side);
            let known = records.entry(copy.key).or_insert(None);
            *known = match (known.take(), filed) {
                (Some((label, known)), Some((_, filed))) => {
                    both(Some(known), Some(filed)).map(|record| (label, record))
                }
                (known, filed) => known.or(filed),
            };
        }
        let side = Some(side);
        Ok(FiledRecords { side, records })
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

    /// `copy` as the record of its key, with its label. `None` for a value that isn't one, and for
    /// one that shows neither a payment nor a stop: it is never shown as unpaid ("Not here").
    fn bind_filed(
        &self,
        copy: &FiledCopy,
        side: ActivitySide,
    ) -> Option<(Option<Label>, ActivityRecord)> {
        let label = side.collection().policy_label(&copy.policy)?;
        let record = self.bind_value(&copy.value, side, label.as_ref(), &copy.key)?;
        (record.shows_paid() || rejected(&record) || cancelled(&record)).then_some((label, record))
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

    /// The record at `target` as the app shows it, `held` what it holds there.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn shown_activity(
        &self,
        target: &ActivityTarget,
        held: Option<&SharedRecord>,
    ) -> Result<Option<ActivityRecord>> {
        let side = target.side.side();
        let label = target.label();
        let mut shown = held.and_then(|held| self.bind_shown(held, side, label.as_ref()));
        let key = self.activity_key(target)?;
        for copy in self
            .app
            .filed_record(side.collection().name(), &key)
            .await?
        {
            let filed = self.bind_filed(&copy, side).map(|(_, record)| record);
            shown = both(shown, filed);
        }
        Ok(shown)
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
