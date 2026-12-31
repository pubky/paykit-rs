//! Copies of the records of payments, so that the lists show each payment right after a restore.
//!
//! A backup holds no shared record, and a restored app has none until it has listed them. So the
//! app keeps, in its own state, a copy of what the lists show of a payment: of each record with a
//! proof, but for those whose receipt a payee keeps anyway (`rc/`, [`crate::deletions`]), and of
//! the request record of each subscription accepted, which its Billing Periods are shown with. A
//! copy has the record's own form, so it is read, bound and shown as one. It goes once the device
//! keeps the record from its history file, as a receipt kept does. A Billing Period whose proof the
//! app read before the subscription's acceptance has no request to be shown with until the
//! acceptance comes, or after a restore until the records are listed.
//!
//! **For display alone.** No rule that pays, credits or refuses reads a copy: those go by the
//! records, the claims and the receipts kept.

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::records::{ActivityRecord, ActivitySide, StoredMessage, UnknownMembers};
use paykit_lib::Label;
use pubky_dispatch_client::app::{
    FiledCopy, LocalWrite, ReceiveContext, SharedRecord, StoreFailure,
};
use pubky_dispatch_core::enc::serde_text;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use super::filed::{joined, FiledRecords, ShownRecord};
use super::join::join;
use crate::activity::ActivityTarget;
use crate::error::{PaykitError, Result};
use crate::heap::on_heap;
use crate::paykit::Paykit;
use crate::protocol::{step_failure, view_failure};
use crate::receive::Fail;
use crate::requests::{accepted, request_of};
use crate::state::{self, key, Tx};

/// What the lists show of a record, as it is kept at `cp/<side>/<record key>`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordCopy {
    #[serde(with = "serde_text")]
    value: Vec<u8>,
    #[serde(deserialize_with = "Option::deserialize")]
    label: Option<String>,
}

/// A copy, with its record as the check of it read it.
pub(crate) struct CopiedRecord {
    label: Option<Label>,
    record: ActivityRecord,
}

impl CopiedRecord {
    /// This copy with what `older`, an earlier one of the same record, has and it lacks.
    fn beside(self, older: Option<Self>) -> Self {
        match older {
            Some(older) => Self {
                label: self.label,
                record: with_older(self.record, older.record),
            },
            None => self,
        }
    }
}

impl RecordCopy {
    fn of(record: &ActivityRecord, label: Option<&Label>) -> Result<Self> {
        Ok(Self {
            value: shown_part(record)?,
            label: label.map(|label| label.as_str().to_owned()),
        })
    }

    /// Whether the record copied has a receipt, with nothing checked of it.
    pub(crate) fn has_receipt(&self) -> bool {
        #[derive(Deserialize)]
        struct Messages {
            receipt: Option<IgnoredAny>,
        }
        serde_json::from_slice::<Messages>(&self.value).is_ok_and(|kept| kept.receipt.is_some())
    }

    /// Check in full the copy kept of the record at `key` of `side`, and give the record as the
    /// check read it.
    pub(crate) fn checked(
        &self,
        side: ActivitySide,
        key: &[u8; 32],
        binder: &state::Binder<'_>,
    ) -> Result<CopiedRecord> {
        let label = self.label.as_deref().map(Label::parse).transpose()?;
        let record = signed_copy(&self.value, side, label.as_ref(), key, binder)?;
        Ok(CopiedRecord { label, record })
    }
}

/// What the lists show of `record`, in its own form: its messages, and what its writer noted that
/// a view reads. A stop beside a payment isn't shown.
pub(crate) fn shown_part(record: &ActivityRecord) -> Result<Vec<u8>> {
    let mut shown = record.clone();
    if shown.shows_paid() {
        shown.cancellation = None;
    }
    shown.msg_ids.clear();
    shown.status = None;
    shown.allowance_id = None;
    shown.reassociations.clear();
    shown.unknown = UnknownMembers::default();
    Ok(shown.to_json()?)
}

/// The record of `side` whose signed messages `value` keeps, read and checked in full, at the key
/// `record` it had.
pub(crate) fn signed_copy(
    value: &[u8],
    side: ActivitySide,
    label: Option<&Label>,
    record: &[u8; 32],
    binder: &state::Binder<'_>,
) -> Result<ActivityRecord> {
    let activity = binder.activity(value, side)?;
    activity.check_label(label)?;
    let natural_key = activity.natural_key(binder.identity())?;
    let target = match side {
        ActivitySide::Payer => ActivityTarget::payer(natural_key),
        ActivitySide::Payee => ActivityTarget::payee(natural_key, label),
    };
    if binder.record_key(&target.record_target())? != *record {
        return Err(PaykitError::corrupt());
    }
    Ok(activity)
}

/// Whether `record` is the request record of a subscription.
fn recurs(record: &ActivityRecord) -> bool {
    request_of(record).is_some_and(|(_, request)| request.is_recurring())
}

/// Whether `shown`, a record the app holds, shows all without the app's copy: the receipt, where
/// the copy `has_receipt`, and else a payment. Only after a provider loss does the app hold a
/// record without the receipt it keeps, or one of a subscription without a paid Billing Period that
/// its copy notes.
pub(super) fn shows_all(shown: &ActivityRecord, has_receipt: bool) -> bool {
    match has_receipt {
        true => shown.receipt.is_some(),
        false => shown.shows_paid(),
    }
}

/// Whether the app keeps a copy of `record`.
fn is_copied(record: &ActivityRecord) -> bool {
    let shown = record.shows_paid() || (recurs(record) && accepted(record));
    shown && !crate::deletions::keeps_receipt(record)
}

/// `newer`, with what `older`, an earlier copy of the same record, has and it lacks. An app may be
/// restored from a backup newer than its own copies, so either may note a paid Billing Period that
/// the other doesn't.
pub(crate) fn with_older(mut newer: ActivityRecord, older: ActivityRecord) -> ActivityRecord {
    if older.shows_paid() {
        return joined(older, newer);
    }
    join(&mut newer, &older);
    newer.paid_periods.take(&older.paid_periods);
    newer
}

/// Keep the copy of the record that the client takes in this step at `key`, which reads as
/// `record` under `label`; a taken one is bound to its key (Paykit wire 5.3). Does no local-store
/// read for one without a payment that isn't a subscription's.
pub(crate) fn observe(
    key: &[u8; 32],
    record: &ActivityRecord,
    label: Option<&Label>,
    cx: &ReceiveContext<'_>,
) -> std::result::Result<Vec<LocalWrite>, StoreFailure> {
    // Only a record bound to `key` under `label` enters `cp/` (Paykit wire 5.3).
    if record.check_label(label).is_err() {
        return Ok(Vec::new());
    }
    let Ok(natural) = record.natural_key(&cx.identity()) else {
        return Ok(Vec::new());
    };
    let target = pubky_dispatch_client::app::RecordTarget::new(
        crate::activity::dispatch_collection(record.side.collection(), label),
        &natural,
    );
    if cx.record_key(&target).ok().as_ref() != Some(key) {
        return Ok(Vec::new());
    }
    let at = key::record_copy(record.side, key);
    if !is_copied(record) {
        // The receipt kept takes the copy's place.
        let kept = record.shows_paid() && state::cx_holds(cx, &at).map_err(step_failure)?;
        return Ok(kept.then(|| delete(at)).into_iter().collect());
    }
    let copy = RecordCopy::of(record, label).map_err(view_failure)?;
    let write = |copy: &RecordCopy| Ok(vec![state::local_put(&at, copy).map_err(view_failure)?]);
    if state::cx_holds_value(cx, &at, &copy).map_err(step_failure)? {
        return Ok(Vec::new());
    }
    let Some(kept) = state::cx_get::<CopiedRecord>(cx, &at).map_err(step_failure)? else {
        return write(&copy);
    };
    let both = with_older(record.clone(), kept.record);
    write(&RecordCopy::of(&both, label).map_err(view_failure)?)
}

fn delete(key: String) -> LocalWrite {
    LocalWrite::Delete {
        key: key.into_bytes(),
    }
}

/// The write that lets the copy of the record at `key` of `side` go, in the commit that lets the
/// app's own copy of it go: once one of `filed`, what the device keeps of it from history files,
/// has the same payment with all that the copy has. From then on the lists show it from there.
pub(crate) fn let_go(
    side: ActivitySide,
    key: &[u8; 32],
    filed: &[FiledCopy],
    cx: &ReceiveContext<'_>,
) -> std::result::Result<Vec<LocalWrite>, Fail> {
    let at = key::record_copy(side, key);
    let Some(CopiedRecord { record: copy, .. }) = state::cx_get(cx, &at)? else {
        return Ok(Vec::new());
    };
    let hash = |message: &Option<StoredMessage>| message.as_ref().map(StoredMessage::hash);
    let has_it_all = |filed: &FiledCopy| {
        ActivityRecord::read(&filed.value, &cx.identity(), side).is_ok_and(|mut filed| {
            !join(&mut filed, &copy)
                && hash(&filed.proof) == hash(&copy.proof)
                && (copy.receipt.is_none() || hash(&filed.receipt) == hash(&copy.receipt))
        })
    };
    let goes = filed.iter().any(has_it_all);
    Ok(goes.then(|| delete(at)).into_iter().collect())
}

/// The copies that a restore keeps: those of the installation it replaces, and those of the backup.
#[derive(Default)]
pub(crate) struct RestoredCopies(BTreeMap<String, ([u8; 32], CopiedRecord)>);

impl RestoredCopies {
    /// Take a copy kept of the record at `key`, beside a newer one taken before it.
    pub(crate) fn take(&mut self, key: [u8; 32], copy: CopiedRecord) {
        let at = key::record_copy(copy.record.side, &key);
        let copy = match self.0.remove(&at) {
            Some((_, newer)) => newer.beside(Some(copy)),
            None => copy,
        };
        self.0.insert(at, (key, copy));
    }

    /// Write them into `tx`, but for those of the payee's records in `receipted`, whose receipts
    /// are kept.
    pub(crate) fn write(self, receipted: &BTreeSet<[u8; 32]>, tx: &mut Tx) -> Result<()> {
        for (at, (key, CopiedRecord { label, record })) in self.0 {
            if record.side == ActivitySide::Payer || !receipted.contains(&key) {
                tx.put(&at, &RecordCopy::of(&record, label.as_ref())?)?;
            }
        }
        Ok(())
    }
}

impl Paykit {
    /// The keys of the records of `side` of which the app keeps a copy or a receipt, and whether
    /// that has the receipt: a payer's copy may, and what a payee keeps is the receipt itself or a
    /// copy without one that counts.
    pub(super) async fn copied(&self, side: ActivitySide) -> Result<BTreeMap<[u8; 32], bool>> {
        let copies = key::record_copies(side);
        let mut keys = BTreeMap::new();
        match side {
            ActivitySide::Payer => {
                let copied = self.local_record_keys(copies, RecordCopy::tells_receipt);
                keys.extend(copied.await?);
            }
            ActivitySide::Payee => {
                keys.extend(self.local_record_keys(copies, |_| false).await?);
                let receipts = self.local_record_keys(key::RECEIPTS_OF_RECORD, |_| true);
                keys.extend(receipts.await?);
            }
        }
        Ok(keys)
    }

    /// Whether `shown`, the record at `key` of `side` that the app holds, shows all without the
    /// app's copy ([`shows_all`]), for one record alone: a list has it from [`Paykit::copied`].
    pub(super) async fn shows_all_alone(
        &self,
        side: ActivitySide,
        key: &[u8; 32],
        shown: &ActivityRecord,
    ) -> Result<bool> {
        let has_receipt = match side {
            // Most payments without a receipt have none in the copy either: it is only looked into.
            ActivitySide::Payer if shown.shows_paid() && shown.receipt.is_none() => {
                self.copy_tells_receipt(&key::record_copy(side, key))
                    .await?
            }
            ActivitySide::Payer => false,
            ActivitySide::Payee => true,
        };
        Ok(shows_all(shown, has_receipt))
    }

    /// The copy kept of the record at `key` of `side`, with its label: the one with its receipt, if
    /// the app keeps that.
    pub(crate) async fn copy_of(
        &self,
        side: ActivitySide,
        key: &[u8; 32],
    ) -> Result<Option<(Option<Label>, ActivityRecord)>> {
        if side == ActivitySide::Payee {
            if let Some(kept) = self.receipts_of_record(key).await?.into_iter().next() {
                return Ok(Some((kept.label()?, kept.activity)));
            }
        }
        let at = key::record_copy(side, key);
        let copy = self.local_get::<CopiedRecord>(&at).await?;
        Ok(copy.map(|copy| (copy.label, copy.record)))
    }

    /// The record at `key` of `side` as the app shows it, where it keeps a copy: `shown`, what the
    /// record it holds and its history files have, together with the copy. Where the app holds the
    /// record of a subscription (`is_held`), that is the one to go by, but the paid Billing Periods
    /// that only the copy notes are shown with it: another own app may have brought an older record
    /// after a provider loss.
    pub(super) async fn beside_copy(
        &self,
        side: ActivitySide,
        key: &[u8; 32],
        is_held: bool,
        shown: Option<ActivityRecord>,
    ) -> Result<Option<ActivityRecord>> {
        Ok(match (self.copy_of(side, key).await?, shown) {
            (Some((_, copy)), Some(mut shown)) if is_held && recurs(&shown) => {
                shown.paid_periods.take(&copy.paid_periods);
                Some(shown)
            }
            (Some((_, copy)), Some(shown)) => Some(joined(copy, shown)),
            (copy, shown) => copy.map(|(_, copy)| copy).or(shown),
        })
    }

    /// The record at the key of `held`, the one the app holds, as a list shows it: `record`, what
    /// the app reads of it, with what `filed` has of it, and its copy,
    /// unless they show all without it ([`shows_all`]).
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn list_shown(
        &self,
        filed: &mut FiledRecords,
        held: &SharedRecord,
        record: Option<ActivityRecord>,
    ) -> Result<Option<ActivityRecord>> {
        let (key, is_held) = (&held.key, record.is_some());
        let shown = filed.shown(key, Some(held), record);
        let all = |receipt| is_held && shown.as_ref().is_some_and(|one| shows_all(one, receipt));
        let copied = filed.copied.remove(key).filter(|receipt| !all(*receipt));
        match filed.side.filter(|_| copied.is_some()) {
            Some(side) => on_heap(|| self.beside_copy(side, key, is_held, shown)).await,
            None => Ok(shown),
        }
    }

    /// The records left in `filed`, of which the app holds nothing itself: those that a history
    /// file has, and those that only a copy shows.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn list_rest(&self, filed: &mut FiledRecords) -> Result<Vec<ShownRecord>> {
        let mut rest = filed.rest();
        let Some(side) = filed.side else {
            return Ok(rest);
        };
        for one in &mut rest {
            if filed.copied.remove(&one.key).is_some() {
                let shown = Some(one.record.clone());
                if let Some(shown) =
                    on_heap(|| self.beside_copy(side, &one.key, false, shown)).await?
                {
                    one.record = shown;
                }
            }
        }
        for key in std::mem::take(&mut filed.copied).into_keys() {
            if let Some((label, record)) = self.copy_of(side, &key).await? {
                rest.push(ShownRecord {
                    key,
                    label,
                    held: None,
                    record,
                });
            }
        }
        Ok(rest)
    }
}
