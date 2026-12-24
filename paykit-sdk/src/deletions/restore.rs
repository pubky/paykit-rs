//! Reconcile positive receipt evidence and restrictions at an in-place restore.
use std::collections::BTreeMap;

use super::lookup::{index_restored, ReceiptsOf};
use super::{CreditHold, KeptRequest, ReceiptEvidence, RequestEvidence, RetainedEntry};
use crate::error::{PaykitError, Result};
use crate::short_list::ShortList;
use crate::state::{self, key, Tx};
use paykit_lib::collections::Collection;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use pubky_dispatch_client::app::LocalWrite;

/// Positive credit evidence and restrictions selected before the atomic restore.
/// Imported notice assertions never strengthen the previous installation's facts.
#[derive(Default)]
pub(crate) struct RestoredReceipts {
    receipts: BTreeMap<String, ReceiptEvidence>,
    /// The signed requests kept for the receipts of their Billing Periods, by their key.
    requests: BTreeMap<String, RequestEvidence>,
    /// What finds them ([`index_restored`]), built again rather than taken from either copy.
    found_by: BTreeMap<String, ReceiptsOf>,
    holds: BTreeMap<String, CreditHold>,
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
            state::StateKey::CreditHold(_) => {
                let h = state::restored::<CreditHold>(key, value, binder)?;
                self.holds.entry(h.key()).or_insert(h);
            }
            _ => return Err(PaykitError::corrupt()),
        }
        Ok(())
    }

    /// Keep `r`, or, where the same signed receipt is kept already, only the settlement the
    /// method named for it, if that copy has none: the previous installation's are taken
    /// first, so its copy stays. `activity` is the copy of its record it comes from.
    fn receipt(&mut self, r: ReceiptEvidence, activity: &ActivityRecord) {
        index_restored(&mut self.found_by, &r, activity);
        match self.receipts.get_mut(&r.key()) {
            Some(kept) => kept.named = kept.named.take().or(r.named),
            None => {
                self.receipts.insert(r.key(), r);
            }
        }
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

    pub(crate) fn writes(self) -> Result<Vec<LocalWrite>> {
        let mut tx = Tx::default();
        let unnamed = self.receipts.values().filter(|kept| kept.named.is_none());
        let unnamed: Vec<_> = unnamed.map(|kept| kept.hash).collect();
        ShortList::UnnamedReceipts.install(&unnamed, &mut tx)?;
        for (key, receipt) in &self.receipts {
            tx.put(key, receipt)?;
        }
        for (key, request) in &self.requests {
            tx.put(key, request)?;
        }
        for (key, row) in &self.found_by {
            tx.put(key, row)?;
        }
        for (key, hold) in &self.holds {
            tx.put(key, hold)?;
        }
        Ok(tx.into_writes())
    }
}
