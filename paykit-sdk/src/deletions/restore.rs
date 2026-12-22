//! Reconcile positive receipt evidence and restrictions at an in-place restore.
use std::collections::{btree_map::Entry, BTreeMap};

use super::{
    period_parent, receipt_binding, signed_request, CreditHold, ReceiptBinding, ReceiptEvidence,
};
use crate::error::{PaykitError, Result};
use crate::state;
use paykit_lib::collections::Collection;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::Label;
use pubky_dispatch_client::app::LocalWrite;

/// Positive credit evidence and restrictions selected before the atomic restore.
/// Imported notice assertions never strengthen the previous installation's facts.
#[derive(Default)]
pub(crate) struct RestoredReceipts {
    receipts: BTreeMap<String, ReceiptEvidence>,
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
                self.receipt(state::restored::<ReceiptEvidence>(key, value, binder)?);
            }
            state::StateKey::CreditHold(_) => {
                let h = state::restored::<CreditHold>(key, value, binder)?;
                self.holds.entry(h.key()).or_insert(h);
            }
            _ => return Err(PaykitError::corrupt()),
        }
        Ok(())
    }

    /// Keep `r`, or, where the same signed receipt is kept already, its signed request only:
    /// the previous installation's are taken first, so its copy stays.
    fn receipt(&mut self, r: ReceiptEvidence) {
        match self.receipts.entry(r.key()) {
            Entry::Vacant(v) => {
                v.insert(r);
            }
            Entry::Occupied(mut o) => o.get_mut().supplement(r),
        }
    }

    pub(crate) fn previous_activity(
        &mut self,
        restoring: &crate::protocol::Restoring<'_, '_>,
        binder: &state::Binder<'_>,
    ) -> Result<()> {
        let own = restoring.identity();
        let mut periods = BTreeMap::<_, Vec<_>>::new();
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
            let Some(e) = ReceiptEvidence::of(held.key, &activity, label.as_ref(), Vec::new())?
            else {
                continue;
            };
            if let Some(target) = period_parent(&own, &activity, label.as_ref()) {
                let k = binder.record_key(&target.record_target())?;
                periods.entry(k).or_default().push((e, activity));
            } else if receipt_binding(&activity, None) == ReceiptBinding::Verified {
                self.receipt(e);
            }
        }
        if !periods.is_empty() {
            // Check only the signed parents of the period receipts encountered above.
            // No other contents of the previous collection enter the selected layer.
            for held in restoring.previous_records_of(Collection::PayeeActivity.name()) {
                let held = held?;
                let Some(value) = held.content.value() else {
                    continue;
                };
                let Some(waiting) = periods.remove(&held.key) else {
                    continue;
                };
                for (mut e, activity) in waiting {
                    let label = e.label.as_deref().map(Label::parse).transpose()?;
                    let parent = (held.policy == Collection::PayeeActivity.policy(label.as_ref()))
                        .then(|| {
                            crate::records::bind_activity(
                                value,
                                &own,
                                ActivitySide::Payee,
                                label.as_ref(),
                                &held.key,
                                |t| binder.record_key(t).ok(),
                            )
                        })
                        .flatten();
                    match receipt_binding(&activity, parent.as_ref()) {
                        ReceiptBinding::Verified => {
                            if let Some(parent) = parent {
                                e.parent = signed_request(&parent)?;
                            }
                            self.receipt(e);
                        }
                        ReceiptBinding::MissingRequest => self.receipt(e),
                        ReceiptBinding::Invalid => {}
                    }
                }
            }
            // These signed pairs still restrict a second credit of the same settlement.
            // They can only be shown once the original signed request verifies their period.
            for (e, _) in periods.into_values().flatten() {
                self.receipt(e);
            }
        }
        Ok(())
    }

    pub(crate) fn writes(self) -> Result<Vec<LocalWrite>> {
        self.receipts
            .into_iter()
            .map(|(k, v)| state::local_put(&k, &v))
            .chain(
                self.holds
                    .into_iter()
                    .map(|(k, v)| state::local_put(&k, &v)),
            )
            .collect()
    }
}
