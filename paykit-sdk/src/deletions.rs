//! Retain a payee's verified receipts and their credit restriction (Paykit spec 6, "Verified
//! receipts").

mod restore;

pub(crate) use restore::RestoredReceipts;

use paykit_lib::collections::Collection;
use paykit_lib::identifiers::SettlementId;
use paykit_lib::records::{ActivityRecord, ActivitySide, RecordBinding};
use paykit_lib::Label;
use pubky_dispatch_client::app::{LocalWrite, ReceiveContext, RecordObservation, StoreFailure};
use pubky_dispatch_core::enc::{serde_b64, serde_b64_vec};
use serde::{Deserialize, Serialize};

use crate::activity::ActivityTarget;
use crate::error::{PaykitError, Refusal, Result};
use crate::paykit::Paykit;
use crate::receipts::{receipt_binding, ReceiptBinding};
use crate::receive::Fail;
use crate::state::{self, key};

/// A signed receipt and the material needed to check its original occurrence, at the key its
/// record had: the signed messages and the settlement the record names give it, whatever the
/// payment method can answer (Paykit wire 5.3, Settlement credited).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiptEvidence {
    #[serde(with = "serde_b64")]
    record: [u8; 32],
    #[serde(with = "serde_b64")]
    hash: [u8; 32],
    #[serde(with = "serde_b64_vec")]
    value: Vec<u8>,
    #[serde(deserialize_with = "Option::deserialize")]
    label: Option<String>,
    #[serde(with = "serde_b64_vec")]
    parent: Vec<u8>,
}

impl ReceiptEvidence {
    fn of(
        record: [u8; 32],
        activity: &ActivityRecord,
        label: Option<&Label>,
        parent: Vec<u8>,
    ) -> Result<Option<Self>> {
        let (Some(_), Some(receipt)) = (&activity.proof, &activity.receipt) else {
            return Ok(None);
        };
        Ok(Some(Self {
            record,
            hash: receipt.hash(),
            value: Self::signed_roles(activity)?,
            label: label.map(|l| l.as_str().to_owned()),
            parent,
        }))
    }

    fn signed_roles(activity: &ActivityRecord) -> Result<Vec<u8>> {
        // Retain only the signed messages that identify this credit, and the settlement the
        // record names. Other activity, including a later stop or permission, belongs to the
        // selected shared record.
        let mut signed = ActivityRecord::new(ActivitySide::Payee, activity.counterparty);
        signed.request.clone_from(&activity.request);
        signed.proof.clone_from(&activity.proof);
        signed.receipt.clone_from(&activity.receipt);
        signed.settlement.clone_from(&activity.settlement);
        if activity
            .proof
            .as_ref()
            .is_some_and(|p| p.message().refs.get(1).is_some())
        {
            signed.period_details.clone_from(&activity.period_details);
        }
        Ok(signed.to_json()?)
    }

    pub(crate) fn key(&self) -> String {
        key::retained_receipt(&self.hash)
    }

    pub(crate) fn check(
        &self,
        own: &[u8; 32],
        record_key: impl Fn(&pubky_dispatch_client::app::RecordTarget) -> Result<[u8; 32]>,
    ) -> Result<()> {
        let label = self.label.as_deref().map(Label::parse).transpose()?;
        let activity = ActivityRecord::read(&self.value, own, ActivitySide::Payee)?;
        activity.check_label(label.as_ref())?;
        let target = ActivityTarget::payee(activity.natural_key(own)?, label.as_ref());
        if record_key(&target.record_target())? != self.record
            || activity.proof.is_none()
            || activity.receipt.as_ref().map(|r| r.hash()) != Some(self.hash)
            || self.value != Self::signed_roles(&activity)?
        {
            return Err(PaykitError::corrupt());
        }
        if !self.parent.is_empty() {
            let parent = ActivityRecord::read(&self.parent, own, ActivitySide::Payee)?;
            parent.check_label(label.as_ref())?;
            if !matches!(activity.binding()?, RecordBinding::Period { .. })
                || receipt_binding(&activity, Some(&parent)) != ReceiptBinding::Verified
                || self.parent != signed_request(&parent)?
            {
                return Err(PaykitError::corrupt());
            }
        }
        Ok(())
    }

    /// Take the signed request another copy of the same receipt holds, when this one has
    /// none. The rest of the first copy kept stays, the settlement its record named too.
    fn supplement(&mut self, other: Self) {
        if self.parent.is_empty() && self.record == other.record && self.value == other.value {
            self.parent = other.parent;
        }
    }
}

/// A deletion restriction in current signed activity, without an observation of
/// the deleting operation itself.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreditHold {
    #[serde(with = "serde_b64")]
    pub(crate) record: [u8; 32],
    #[serde(with = "serde_b64")]
    marker: [u8; 32],
}

impl CreditHold {
    pub(crate) fn key(&self) -> String {
        key::credit_hold(&self.record)
    }
}

/// What the verified receipts a payee app retained say of an occurrence's credit
/// ([`Paykit::retained_credit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetainedCredit {
    /// No retained receipt credits it or its settlement.
    None,
    /// A retained receipt credits this occurrence.
    ThisOccurrence,
    /// A retained receipt credits its settlement to another occurrence.
    OtherOccurrence,
}

/// The retained receipts that name an occurrence or its settlement, taken in scan order
/// ([`Paykit::retained_credit`]).
#[derive(Default)]
struct RetainedScan {
    elsewhere: bool,
    incomplete: bool,
}

impl RetainedScan {
    /// Takes one matching receipt. Returns the answer once a verified receipt of the
    /// occurrence itself settles it: that wins over any other occurrence's receipt.
    fn add(&mut self, same_occurrence: bool, status: ReceiptBinding) -> Option<RetainedCredit> {
        match status {
            ReceiptBinding::Verified if same_occurrence => {
                return Some(RetainedCredit::ThisOccurrence)
            }
            ReceiptBinding::Verified => self.elsewhere = true,
            ReceiptBinding::MissingRequest => self.incomplete = true,
            ReceiptBinding::Invalid => {}
        }
        None
    }

    /// The answer once every retained receipt is taken without a verified receipt of the
    /// occurrence itself. Another occurrence's verified receipt wins over one whose signed
    /// request is unavailable.
    fn finish(self) -> Result<RetainedCredit> {
        if self.elsewhere {
            return Ok(RetainedCredit::OtherOccurrence);
        }
        if self.incomplete {
            return Err(
                Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(
                    "the signed request of a retained receipt is unavailable",
                ))
                .into(),
            );
        }
        Ok(RetainedCredit::None)
    }
}

/// A retained receipt (`rc/`) as one read of them holds it, not yet checked
/// ([`Paykit::retained_index`]).
#[derive(Clone)]
pub(crate) struct RetainedEntry {
    evidence: ReceiptEvidence,
    /// Its signed roles, read.
    pub(crate) activity: ActivityRecord,
}

impl RetainedEntry {
    /// The record the receipt was credited in.
    pub(crate) fn record(&self) -> [u8; 32] {
        self.evidence.record
    }
}

/// A signed receipt retained for the payee's payment history (Paykit spec 6).
#[derive(Clone, Debug)]
pub struct RetainedPayeeReceipt {
    /// The original activity record key.
    pub record: [u8; 32],
    /// The original verified receipt signed by the payee.
    pub receipt: paykit_lib::records::StoredMessage,
}

fn period_parent(
    own: &[u8; 32],
    record: &ActivityRecord,
    label: Option<&Label>,
) -> Option<ActivityTarget> {
    crate::receipts::period_request_target(record, own, label)
}

fn signed_request(parent: &ActivityRecord) -> Result<Vec<u8>> {
    let mut signed = ActivityRecord::new(ActivitySide::Payee, parent.counterparty);
    signed.request.clone_from(&parent.request);
    Ok(signed.to_json()?)
}

fn usable(r: &pubky_dispatch_client::app::SharedRecord, label: Option<&Label>) -> bool {
    !r.not_taken
        && !r.flagged
        && !r.different_write_at_held_version
        && !r.divergent
        && r.policy == Collection::PayeeActivity.policy(label)
}

pub(crate) fn held_on_receive(
    cx: &ReceiveContext<'_>,
    record: &[u8; 32],
) -> std::result::Result<bool, Fail> {
    Ok(state::cx_get::<CreditHold>(cx, &key::credit_hold(record))?.is_some())
}

/// Durably retain a verified receipt whenever a payee app issues or observes one in
/// `paykit.payee_activity` (Paykit spec 6, "Verified receipts"; Paykit wire 5).
///
/// Does no local-store reads when the record carries no receipt, and rejects a Billing Period
/// receipt whose signed request does not match its period boundaries.
pub(crate) fn observe_receipt(
    observation: &RecordObservation<'_>,
    cx: &ReceiveContext<'_>,
) -> std::result::Result<Vec<LocalWrite>, StoreFailure> {
    if observation.record.collection != Collection::PayeeActivity.name()
        || observation.record.not_taken
        || observation.record.flagged
    {
        return Ok(Vec::new());
    }
    let Some(bytes) = observation.record.content.value() else {
        return Ok(Vec::new());
    };
    let Some(label) = Collection::PayeeActivity.policy_label(&observation.record.policy) else {
        return Ok(Vec::new());
    };
    let own = cx.identity();
    let Ok(activity) = ActivityRecord::read(bytes, &own, ActivitySide::Payee) else {
        return Ok(Vec::new());
    };
    if activity.proof.is_none() || activity.receipt.is_none() {
        return Ok(Vec::new());
    }
    if activity.check_label(label.as_ref()).is_err() {
        return Ok(Vec::new());
    }
    let Ok(natural_key) = activity.natural_key(&own) else {
        return Ok(Vec::new());
    };
    let target = ActivityTarget::payee(natural_key, label.as_ref());
    if cx.record_key(&target.record_target()).ok() != Some(observation.record.key) {
        return Ok(Vec::new());
    }
    let parent_bytes = if let Some(parent_target) = period_parent(&own, &activity, label.as_ref()) {
        let parent_key = cx
            .record_key(&parent_target.record_target())
            .map_err(|_| crate::protocol::view_failure(PaykitError::corrupt()))?;
        let parent = cx
            .record(&parent_target.record_target())
            .map_err(|_| crate::protocol::view_failure(PaykitError::corrupt()))?
            .filter(|r| usable(r, label.as_ref()))
            .and_then(|r| {
                r.content.value().and_then(|v| {
                    crate::records::bind_activity(
                        v,
                        &own,
                        ActivitySide::Payee,
                        label.as_ref(),
                        &parent_key,
                        |t| cx.record_key(t).ok(),
                    )
                })
            });
        match receipt_binding(&activity, parent.as_ref()) {
            ReceiptBinding::Verified => match parent {
                Some(parent) => signed_request(&parent).map_err(crate::protocol::view_failure)?,
                None => return Ok(Vec::new()),
            },
            ReceiptBinding::MissingRequest => Vec::new(),
            ReceiptBinding::Invalid => return Ok(Vec::new()),
        }
    } else if receipt_binding(&activity, None) == ReceiptBinding::Verified {
        Vec::new()
    } else {
        return Ok(Vec::new());
    };
    let Some(evidence) = ReceiptEvidence::of(
        observation.record.key,
        &activity,
        label.as_ref(),
        parent_bytes,
    )
    .map_err(crate::protocol::view_failure)?
    else {
        return Ok(Vec::new());
    };
    let storage_key = evidence.key();
    let existing =
        state::cx_get::<ReceiptEvidence>(cx, &storage_key).map_err(|fail| match fail {
            Fail::Store(store) => store,
            _ => crate::protocol::view_failure(PaykitError::corrupt()),
        })?;
    let merged = match existing {
        Some(mut held) => {
            let before = held.clone();
            held.supplement(evidence);
            if held == before {
                return Ok(Vec::new());
            }
            held
        }
        None => evidence,
    };
    let write = state::local_put(&storage_key, &merged).map_err(crate::protocol::view_failure)?;
    Ok(vec![write])
}

impl Paykit {
    pub(crate) async fn payee_deletion_held(&self, record: &[u8; 32]) -> Result<bool> {
        Ok(self
            .local_get::<CreditHold>(&key::credit_hold(record))
            .await?
            .is_some())
    }

    /// The signed roles of `evidence`, a receipt retained, as `activity` read them, checked
    /// again: how its receipt binds, with the signed request kept with it or held live.
    async fn receipt_status(
        &self,
        evidence: &ReceiptEvidence,
        activity: &ActivityRecord,
    ) -> Result<ReceiptBinding> {
        let label = evidence.label.as_deref().map(Label::parse).transpose()?;
        let read = |bytes: &[u8], key: &[u8; 32]| {
            crate::records::bind_activity(
                bytes,
                &self.identity(),
                ActivitySide::Payee,
                label.as_ref(),
                key,
                |t| self.app.record_key(t).ok(),
            )
        };
        let parent = if let Some(target) = period_parent(&self.identity(), activity, label.as_ref())
        {
            let k = self.activity_key(&target)?;
            match read(&evidence.parent, &k) {
                Some(parent) => Some(parent),
                None => self
                    .app
                    .shared_record(&k)
                    .await?
                    .filter(|r| usable(r, label.as_ref()))
                    .and_then(|r| r.content.value().and_then(|v| read(v, &k))),
            }
        } else {
            None
        };
        Ok(receipt_binding(activity, parent.as_ref()))
    }

    /// Every receipt this app retained (`rc/`), read once for one answer of who a
    /// settlement is credited to, unchecked: each is matched to the settlement or the
    /// occurrence asked about first, and only then checked ([`Paykit::retained_status`]).
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn retained_index(&self) -> Result<Vec<RetainedEntry>> {
        if let Some(kept) = self.kept_retained() {
            return Ok(kept);
        }
        let own = self.identity();
        let mut out = Vec::new();
        for (_, evidence) in self
            .local_scan::<ReceiptEvidence>(key::RETAINED_RECEIPTS)
            .await?
        {
            // A value whose signed roles don't read says nothing of any settlement, as one
            // whose own check is refused.
            let Ok(activity) = ActivityRecord::read(&evidence.value, &own, ActivitySide::Payee)
            else {
                continue;
            };
            out.push(RetainedEntry { evidence, activity });
        }
        self.keep_retained(&out);
        Ok(out)
    }

    /// Check `entry`, already matched to what is asked: how its receipt binds, read only.
    /// `None` when its own check is refused (`says_nothing`): such a receipt says nothing, as
    /// a live record whose check is refused.
    ///
    /// # Errors
    ///
    /// A store failure, or any error `says_nothing` doesn't take as the receipt's own.
    pub(crate) async fn retained_status(
        &self,
        entry: &RetainedEntry,
        says_nothing: fn(&PaykitError) -> bool,
    ) -> Result<Option<ReceiptBinding>> {
        match self.receipt_status(&entry.evidence, &entry.activity).await {
            Ok(status) => Ok(Some(status)),
            Err(error) if says_nothing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Whether `other`, a payee's record, holds a receipt for `settlement`
    /// ([`Paykit::of_settlement`]).
    pub(crate) fn credits_settlement(
        &self,
        other: &ActivityRecord,
        settlement: &SettlementId,
    ) -> bool {
        other.receipt.is_some() && self.of_settlement(other, settlement)
    }

    /// Which occurrence a verified receipt credits: `record`'s own, retained by this app, or
    /// another, held live or retained, by `standing`, the settlement's one answer of who it
    /// is credited to ([`Paykit::standing_with`]) (Paykit spec 6, "Verified receipts",
    /// and 8.1 step 4). The retained receipts are `index`, read once with the standing; each
    /// is matched to `record` before it is checked, and one whose own check is refused says
    /// nothing. A receipt of `record` wins over another occurrence's.
    ///
    /// # Errors
    ///
    /// [`Refusal::HeldForUser`] when no matching receipt verifies and one whose signed
    /// request is unavailable may; a store failure.
    pub(crate) async fn retained_credit(
        &self,
        record: &[u8; 32],
        already_shown: Option<[u8; 32]>,
        index: &[RetainedEntry],
        standing: &crate::waiting::Standing,
        says_nothing: fn(&PaykitError) -> bool,
    ) -> Result<RetainedCredit> {
        let mut scan = RetainedScan::default();
        for entry in index {
            if Some(entry.evidence.hash) == already_shown || entry.record() != *record {
                continue;
            }
            let Some(status) = self.retained_status(entry, says_nothing).await? else {
                continue;
            };
            if let Some(credit) = scan.add(true, status) {
                return Ok(credit);
            }
        }
        // Another occurrence's credit of the settlement, retained or live, and a retained
        // receipt of it whose signed request is unavailable, from the settlement's standing.
        if standing.credited.iter().any(|(other, _)| other != record) {
            scan.add(false, ReceiptBinding::Verified);
        }
        if standing
            .retained_unknown
            .iter()
            .any(|other| other != record)
        {
            scan.add(false, ReceiptBinding::MissingRequest);
        }
        scan.finish()
    }

    /// The original verified receipts this app retained, including a receipt recovered
    /// from its previous installation. Each signed receipt appears once, at the record it was
    /// credited in, whatever the payment method can answer.
    ///
    /// # Errors
    ///
    /// A local store failure.
    pub async fn retained_payee_receipts(&self) -> Result<Vec<RetainedPayeeReceipt>> {
        let mut result = Vec::new();
        for (_, evidence) in self
            .local_scan::<ReceiptEvidence>(key::RETAINED_RECEIPTS)
            .await?
        {
            let label = evidence.label.as_deref().map(Label::parse).transpose()?;
            if !self
                .app
                .cert()
                .holds_scope(&Collection::PayeeActivity.policy(label.as_ref()).read_scope)
            {
                continue;
            }
            let activity =
                ActivityRecord::read(&evidence.value, &self.identity(), ActivitySide::Payee)?;
            if self.receipt_status(&evidence, &activity).await? != ReceiptBinding::Verified {
                continue;
            }
            if let Some(receipt) = activity.receipt {
                result.push(RetainedPayeeReceipt {
                    record: evidence.record,
                    receipt,
                });
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scans `matches`, each a receipt naming the occurrence (`true`) or another occurrence
    /// with its settlement (`false`), as [`Paykit::retained_credit`] takes them.
    fn scanned(matches: &[(bool, ReceiptBinding)]) -> Result<RetainedCredit> {
        let mut scan = RetainedScan::default();
        for &(same_occurrence, status) in matches {
            if let Some(credit) = scan.add(same_occurrence, status) {
                return Ok(credit);
            }
        }
        scan.finish()
    }

    fn held_for_user(result: Result<RetainedCredit>) -> bool {
        matches!(
            result,
            Err(PaykitError::Refused(Refusal::HeldForUser(
                crate::HeldForUserReason::RecordUnreadable(_)
            )))
        )
    }

    #[test]
    fn test_retained_credit_own_receipt_wins_over_another_occurrence() {
        // A receipt of the occurrence itself credits it, whichever is scanned first: the
        // settlement isn't credited elsewhere (Paykit spec 6, "Verified receipts").
        for matches in [
            [
                (false, ReceiptBinding::Verified),
                (true, ReceiptBinding::Verified),
            ],
            [
                (true, ReceiptBinding::Verified),
                (false, ReceiptBinding::Verified),
            ],
        ] {
            assert_eq!(scanned(&matches).ok(), Some(RetainedCredit::ThisOccurrence));
        }
        assert_eq!(
            scanned(&[
                (true, ReceiptBinding::MissingRequest),
                (true, ReceiptBinding::Verified)
            ])
            .ok(),
            Some(RetainedCredit::ThisOccurrence)
        );
    }

    #[test]
    fn test_retained_credit_another_occurrence_wins_over_an_unavailable_request() {
        // Another occurrence's verified receipt names where the settlement is credited, so a
        // receipt whose signed request is unavailable holds nothing (Paykit spec 8.1 step 4).
        for matches in [
            [
                (true, ReceiptBinding::MissingRequest),
                (false, ReceiptBinding::Verified),
            ],
            [
                (false, ReceiptBinding::Verified),
                (false, ReceiptBinding::MissingRequest),
            ],
        ] {
            assert_eq!(
                scanned(&matches).ok(),
                Some(RetainedCredit::OtherOccurrence)
            );
        }
    }

    #[test]
    fn test_retained_credit_unavailable_request_alone_is_held_for_the_user() {
        assert!(held_for_user(scanned(&[(
            true,
            ReceiptBinding::MissingRequest
        )])));
        assert!(held_for_user(scanned(&[
            (false, ReceiptBinding::MissingRequest),
            (true, ReceiptBinding::Invalid),
        ])));
    }

    #[test]
    fn test_retained_credit_none_without_a_verified_receipt() {
        assert_eq!(scanned(&[]).ok(), Some(RetainedCredit::None));
        assert_eq!(
            scanned(&[
                (true, ReceiptBinding::Invalid),
                (false, ReceiptBinding::Invalid)
            ])
            .ok(),
            Some(RetainedCredit::None)
        );
    }
}
