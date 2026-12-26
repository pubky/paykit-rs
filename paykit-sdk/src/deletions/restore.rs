//! Reconcile positive receipt evidence at a restore.
use std::collections::btree_map::{BTreeMap, Entry};
use std::collections::BTreeSet;

use super::lookup::{index_restored, index_shared, recorded, ReceiptsOf};
use super::{KeptRequest, ReceiptEvidence, RequestEvidence, RetainedEntry};
use crate::error::{PaykitError, Result};
use crate::history::{CopiedRecord, RestoredCopies};
use crate::short_list::ShortList;
use crate::state::{self, key, Tx};
use paykit_lib::collections::Collection;
use paykit_lib::identifiers::SettlementId;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use pubky_dispatch_client::app::LocalWrite;

/// Positive credit evidence selected before the atomic restore.
/// Imported notice assertions never strengthen the previous installation's facts.
#[derive(Default)]
pub(crate) struct RestoredReceipts {
    /// Each with the settlement that the copy of its record it has names.
    receipts: BTreeMap<String, (ReceiptEvidence, Option<SettlementId>)>,
    /// The signed requests kept for the receipts of their Billing Periods, by their key.
    requests: BTreeMap<String, RequestEvidence>,
    /// What finds them ([`index_restored`]), built again rather than taken from either copy.
    found_by: BTreeMap<String, ReceiptsOf>,
    /// The receipts that another settlement finds ([`ShortList::SharedReceipts`]).
    shared: BTreeSet<[u8; 32]>,
    /// The rows of the settlements that find those ([`index_shared`]), of the previous installation
    /// and of the backup.
    finds_shared: Vec<ReceiptsOf>,
    /// The copies that the lists show payments by, of both sides.
    copies: RestoredCopies,
}

impl RestoredReceipts {
    pub(crate) fn local(
        &mut self,
        key: &[u8],
        value: &[u8],
        family: &state::StateKey,
        binder: &state::Binder<'_>,
    ) -> Result<()> {
        match family {
            state::StateKey::RetainedReceipt(..) => {
                let kept = state::restored::<RetainedEntry>(key, value, binder)?;
                self.receipt(kept.evidence, &kept.activity);
            }
            state::StateKey::KeptRequest(record) => {
                let kept = state::restored::<KeptRequest>(key, value, binder)?;
                self.request(record, kept.evidence);
            }
            state::StateKey::ShortListed(ShortList::SharedReceipts, receipt) => {
                state::restored::<bool>(key, value, binder)?;
                self.shared.insert(*receipt);
            }
            state::StateKey::RecordCopy { record, .. } => {
                let copy = state::restored::<CopiedRecord>(key, value, binder)?;
                self.copies.take(*record, copy);
            }
            state::StateKey::ReceiptsOfSettlement(_) => {
                let row = state::restored(key, value, binder)?;
                self.finds_shared.push(row);
            }
            _ => return Err(PaykitError::corrupt()),
        }
        Ok(())
    }

    /// Keep `r`, or, where the same signed receipt is kept already, only the settlement the
    /// method named for it, if that copy has none: the previous installation's are taken
    /// first, so its copy stays. `activity` is the copy of its record it comes from. What is
    /// kept is what its rows name, as when a receipt is observed: its own record, and beside
    /// its settlements the one `activity` names.
    fn receipt(&mut self, r: ReceiptEvidence, activity: &ActivityRecord) {
        let named = recorded(activity).cloned();
        let kept = match self.receipts.entry(r.key()) {
            Entry::Occupied(kept) => {
                let (kept, copy_names) = kept.into_mut();
                if named.is_some() && named != *copy_names {
                    self.shared.insert(kept.hash);
                }
                kept.named = kept.named.take().or(r.named);
                kept
            }
            Entry::Vacant(free) => &free.insert((r, named)).0,
        };
        index_restored(&mut self.found_by, kept, activity);
    }

    /// Keep the signed request `r` of `record`, one for good.
    fn request(&mut self, record: &[u8; 32], r: RequestEvidence) {
        self.requests.entry(key::kept_request(record)).or_insert(r);
    }

    pub(crate) fn previous_activity(
        &mut self,
        restoring: &crate::protocol::Restoring<'_, '_>,
        binder: &state::Binder<'_>,
    ) -> Result<()> {
        let own = restoring.identity();
        for held in restoring.previous_records_of(Collection::PayeeActivity.name()) {
            let held = held?;
            let Some(label) = Collection::PayeeActivity.policy_label(&held.policy) else {
                continue;
            };
            if held.policy != Collection::PayeeActivity.policy(label.as_ref()) {
                continue;
            }
            let Some(value) = held.content.value() else {
                continue;
            };
            let Ok(activity) = ActivityRecord::read(value, &own, ActivitySide::Payee) else {
                continue;
            };
            if activity.check_label(label.as_ref()).is_err() {
                continue;
            }
            let Ok(natural_key) = activity.natural_key(&own) else {
                continue;
            };
            let target = crate::activity::ActivityTarget::payee(natural_key, label.as_ref());
            if binder.record_key(&target.record_target())? != held.key {
                continue;
            }
            if let Some(request) = RequestEvidence::of(&activity, label.as_ref())? {
                self.request(&held.key, request);
            }
            if let Some(receipt) = ReceiptEvidence::of(held.key, &activity, label.as_ref())? {
                self.receipt(receipt, &activity);
            }
        }
        Ok(())
    }

    pub(crate) fn writes(mut self) -> Result<Vec<LocalWrite>> {
        let mut tx = Tx::default();
        // The backup leaves out the receipts of other apps' requests (`others_requests`).
        let kept = |hash: &[u8; 32]| self.receipts.contains_key(&key::retained_receipt(hash));
        self.shared.retain(kept);
        for row in &self.finds_shared {
            index_shared(&mut self.found_by, row, &self.shared);
        }
        let receipts = self.receipts.values().map(|(kept, _)| kept);
        let unnamed = receipts.filter(|kept| kept.named.is_none());
        let unnamed: Vec<_> = unnamed.map(|kept| kept.hash).collect();
        ShortList::UnnamedReceipts.install(&unnamed, &mut tx)?;
        let shared: Vec<_> = self.shared.into_iter().collect();
        ShortList::SharedReceipts.install(&shared, &mut tx)?;
        for (key, (receipt, _)) in &self.receipts {
            tx.put(key, receipt)?;
        }
        for (key, request) in &self.requests {
            tx.put(key, request)?;
        }
        for (key, row) in &self.found_by {
            tx.put(key, row)?;
        }
        let receipted = self.receipts.values().map(|(kept, _)| kept.record);
        self.copies.write(&receipted.collect(), &mut tx)?;
        Ok(tx.into_writes())
    }
}
