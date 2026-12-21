//! Retain a payee's verified receipts and their credit restriction (Paykit spec 6, "Verified
//! receipts").

mod restore;

pub(crate) use restore::RestoredReceipts;
use std::collections::BTreeSet;

use paykit_lib::collections::Collection;
use paykit_lib::records::{ActivityRecord, ActivitySide, RecordBinding};
use paykit_lib::{derive::natural_key, Label};
use pubky_dispatch_client::app::{LocalWrite, ReceiveContext, RecordObservation, StoreFailure};
use pubky_dispatch_core::enc::{serde_b64, serde_b64_vec};
use serde::{Deserialize, Serialize};

use crate::activity::ActivityTarget;
use crate::error::{PaykitError, Refusal, Result};
use crate::paykit::Paykit;
use crate::receipts::{receipt_binding, ReceiptBinding};
use crate::receive::{Fail, Settlement};
use crate::state::{self, key};

/// A method may be temporarily unavailable when an installation restores its receipts.
/// Keep at most 256 bytes of distinct candidate keys for one signed receipt.
const MAX_RECEIPT_SOURCES: usize = 8;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum ReceiptSource {
    Bound {
        #[serde(with = "serde_b64")]
        record: [u8; 32],
        #[serde(with = "serde_b64_vec")]
        natural_key: Vec<u8>,
    },
    Pending(BTreeSet<[u8; 32]>),
}

impl ReceiptSource {
    fn bound(&self) -> Option<[u8; 32]> {
        match self {
            Self::Bound { record, .. } => Some(*record),
            Self::Pending(_) => None,
        }
    }

    fn contains(&self, key: &[u8; 32]) -> bool {
        match self {
            Self::Bound { record, .. } => key == record,
            Self::Pending(keys) => keys.contains(key),
        }
    }

    fn merge(&mut self, other: Self) -> Result<()> {
        if let Self::Pending(keys) = self {
            match other {
                Self::Bound { .. } => *self = other,
                Self::Pending(more) => {
                    // More source keys than a retained receipt holds: its credit history
                    // can't be kept (Paykit spec 6).
                    if keys.union(&more).count() > MAX_RECEIPT_SOURCES {
                        return Err(Refusal::CreditHistoryLost.into());
                    }
                    keys.extend(more);
                }
            }
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
enum SourceDecision {
    Bound,
    MethodUnavailable,
    Misplaced,
}

/// A payee's unrequested payment needs its method's settlement ID to derive its
/// original activity key. Its signed messages can be checked independently.
fn payee_natural_key(
    activity: &ActivityRecord,
    own: &[u8; 32],
    settlement: Settlement<'_>,
) -> Result<Option<Vec<u8>>> {
    if matches!(activity.binding()?, RecordBinding::Unrequested) {
        let Some(paykit_lib::Body::PaymentProof(proof)) = activity.proof.as_ref().map(|p| p.body())
        else {
            return Err(PaykitError::corrupt());
        };
        return Ok(settlement(&proof.payment_endpoint_identifier, &proof.proof)
            .map(|id| natural_key::payee_payment_record(&proof.payment_endpoint_identifier, &id)));
    }
    Ok(Some(activity.natural_key_with(own, settlement)?))
}

/// A signed receipt and the material needed to check its original occurrence.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiptEvidence {
    source: ReceiptSource,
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
        source: ReceiptSource,
        activity: &ActivityRecord,
        label: Option<&Label>,
        parent: Vec<u8>,
    ) -> Result<Option<Self>> {
        let (Some(_), Some(receipt)) = (&activity.proof, &activity.receipt) else {
            return Ok(None);
        };
        Ok(Some(Self {
            source,
            hash: receipt.hash(),
            value: Self::signed_roles(activity)?,
            label: label.map(|l| l.as_str().to_owned()),
            parent,
        }))
    }

    fn signed_roles(activity: &ActivityRecord) -> Result<Vec<u8>> {
        // Retain only the signed messages that identify this credit. Other activity,
        // including a later stop or permission, belongs to the selected shared record.
        let mut signed = ActivityRecord::new(ActivitySide::Payee, activity.counterparty);
        signed.request.clone_from(&activity.request);
        signed.proof.clone_from(&activity.proof);
        signed.receipt.clone_from(&activity.receipt);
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
        let unrequested = matches!(activity.binding()?, RecordBinding::Unrequested);
        let source_valid = match &self.source {
            ReceiptSource::Bound {
                record,
                natural_key,
            } => {
                let target = ActivityTarget::payee(natural_key.clone(), label.as_ref());
                record_key(&target.record_target())? == *record
                    // A record bound to a request or period is keyed by it, never by a
                    // settlement, so no reader is needed for it.
                    && (unrequested || activity.natural_key_with(own, &|_, _| None)? == *natural_key)
            }
            ReceiptSource::Pending(keys) => {
                unrequested && (1..=MAX_RECEIPT_SOURCES).contains(&keys.len())
            }
        };
        if !source_valid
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

    /// Bind the signed proof to an original source key with the method currently
    /// installed. An imported natural key cannot attest to an unavailable method.
    fn resolve(
        &mut self,
        own: &[u8; 32],
        settlement: Settlement<'_>,
        record_key: impl Fn(&pubky_dispatch_client::app::RecordTarget) -> Result<[u8; 32]>,
        imported: bool,
    ) -> Result<(SourceDecision, ActivityRecord)> {
        let activity = self.activity(own)?;
        self.resolve_read(activity, own, settlement, record_key, imported)
    }

    /// The receipt's signed roles, read.
    fn activity(&self, own: &[u8; 32]) -> Result<ActivityRecord> {
        Ok(ActivityRecord::read(&self.value, own, ActivitySide::Payee)?)
    }

    /// [`ReceiptEvidence::resolve`] on `activity`, the receipt's signed roles already read.
    fn resolve_read(
        &mut self,
        activity: ActivityRecord,
        own: &[u8; 32],
        settlement: Settlement<'_>,
        record_key: impl Fn(&pubky_dispatch_client::app::RecordTarget) -> Result<[u8; 32]>,
        imported: bool,
    ) -> Result<(SourceDecision, ActivityRecord)> {
        let Some(natural_key) = payee_natural_key(&activity, own, settlement)? else {
            if imported {
                if let Some(key) = self.source.bound() {
                    self.source = ReceiptSource::Pending(BTreeSet::from([key]));
                }
            }
            return Ok((SourceDecision::MethodUnavailable, activity));
        };
        let label = self.label.as_deref().map(Label::parse).transpose()?;
        let target = ActivityTarget::payee(natural_key.clone(), label.as_ref());
        let record = record_key(&target.record_target())?;
        if !self.source.contains(&record) {
            return Ok((SourceDecision::Misplaced, activity));
        }
        self.source = ReceiptSource::Bound {
            record,
            natural_key,
        };
        Ok((SourceDecision::Bound, activity))
    }

    fn supplement(&mut self, other: Self) -> Result<()> {
        self.source.merge(other.source)?;
        if self.parent.is_empty() {
            self.parent = other.parent;
        }
        Ok(())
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
    settlement: Settlement<'_>,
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
    let Ok(natural_key) = payee_natural_key(&activity, &own, settlement) else {
        return Ok(Vec::new());
    };
    let source = match natural_key {
        Some(natural_key) => {
            let target = ActivityTarget::payee(natural_key.clone(), label.as_ref());
            let Ok(expected_key) = cx.record_key(&target.record_target()) else {
                return Ok(Vec::new());
            };
            if expected_key != observation.record.key {
                return Ok(Vec::new());
            }
            ReceiptSource::Bound {
                record: observation.record.key,
                natural_key,
            }
        }
        None => ReceiptSource::Pending([observation.record.key].into()),
    };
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
                        settlement,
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
    let Some(evidence) = ReceiptEvidence::of(source, &activity, label.as_ref(), parent_bytes)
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
            if held.supplement(evidence).is_err() {
                return Ok(Vec::new());
            }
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

    async fn checked_receipt(
        &mut self,
        evidence: &mut ReceiptEvidence,
    ) -> Result<Option<(ActivityRecord, ReceiptBinding)>> {
        let was_pending = evidence.source.bound().is_none();
        let Some(checked) = self.receipt_status(evidence).await? else {
            return Ok(None);
        };
        if was_pending {
            self.local_put(&evidence.key(), evidence).await?;
            self.standing_changed();
        }
        Ok(Some(checked))
    }

    /// [`Paykit::checked_receipt`] without keeping what it resolves: `evidence` is bound to
    /// its source here only, for a reader that writes nothing.
    async fn receipt_status(
        &self,
        evidence: &mut ReceiptEvidence,
    ) -> Result<Option<(ActivityRecord, ReceiptBinding)>> {
        // The receipt's proof is asked about through the call's answers, as a live record's
        // ([`Paykit::settlement_answer_of`]).
        let activity = evidence.activity(&self.identity())?;
        let stored = activity.proof.clone();
        let (decision, activity) = evidence.resolve_read(
            activity,
            &self.identity(),
            &|endpoint, proof| self.settlement_id_of(stored.as_ref(), endpoint, proof),
            |t| Ok(self.app.record_key(t)?),
            false,
        )?;
        if decision != SourceDecision::Bound {
            return Ok(None);
        }
        let label = evidence.label.as_deref().map(Label::parse).transpose()?;
        let read = |bytes: &[u8], key: &[u8; 32]| {
            crate::records::bind_activity(
                bytes,
                &self.identity(),
                ActivitySide::Payee,
                label.as_ref(),
                key,
                |t| self.app.record_key(t).ok(),
                &|endpoint, proof| self.rail.settlement_id(endpoint, proof),
            )
        };
        let parent =
            if let Some(target) = period_parent(&self.identity(), &activity, label.as_ref()) {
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
        let status = receipt_binding(&activity, parent.as_ref());
        Ok(Some((activity, status)))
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

    /// Check `entry`, already matched to what is asked: the record it credits and how its
    /// receipt binds, read only, nothing resolved kept. `None` when it binds to no record
    /// now, or when its own check is refused (`says_nothing`): such a receipt says nothing,
    /// as a live record whose check is refused.
    ///
    /// # Errors
    ///
    /// A store failure, or any error `says_nothing` doesn't take as the receipt's own.
    pub(crate) async fn retained_status(
        &self,
        entry: &RetainedEntry,
        says_nothing: fn(&PaykitError) -> bool,
    ) -> Result<Option<([u8; 32], ReceiptBinding)>> {
        let mut evidence = entry.evidence.clone();
        match self.receipt_status(&mut evidence).await {
            Ok(Some((_, status))) => Ok(evidence.source.bound().map(|record| (record, status))),
            Ok(None) => Ok(None),
            Err(error) if says_nothing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn credits_settlement(&self, other: &ActivityRecord, settlement: &[u8]) -> bool {
        other.receipt.is_some()
            && other.proof.as_ref().is_some_and(|p| {
                matches!(p.body(), paykit_lib::Body::PaymentProof(proof)
                if self.rail.settlement_id(&proof.payment_endpoint_identifier, &proof.proof).as_deref() == Some(settlement))
            })
    }

    /// Which occurrence a verified receipt credits: `record`'s own, retained by this app, or
    /// another, held live or retained, by `standing`, the settlement's one answer of who it
    /// is credited to ([`Paykit::settlement_standing`]) (Paykit spec 6, "Verified receipts",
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
            if Some(entry.evidence.hash) == already_shown || !entry.evidence.source.contains(record)
            {
                continue;
            }
            let Some((at, status)) = self.retained_status(entry, says_nothing).await? else {
                continue;
            };
            if at != *record {
                continue;
            }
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
    /// from its previous installation. Each signed receipt appears once. When a
    /// payment method becomes available, its verified source key replaces the
    /// pending keys before the receipt is shown.
    ///
    /// # Errors
    ///
    /// A local store failure.
    pub async fn retained_payee_receipts(&mut self) -> Result<Vec<RetainedPayeeReceipt>> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let mut result = Vec::new();
        for (_, mut e) in self
            .local_scan::<ReceiptEvidence>(key::RETAINED_RECEIPTS)
            .await?
        {
            let label = e.label.as_deref().map(Label::parse).transpose()?;
            if !self
                .app
                .cert()
                .holds_scope(&Collection::PayeeActivity.policy(label.as_ref()).read_scope)
            {
                continue;
            }
            if let Some((activity, ReceiptBinding::Verified)) = self.checked_receipt(&mut e).await?
            {
                if let Some(receipt) = activity.receipt {
                    let record = e.source.bound().ok_or_else(PaykitError::corrupt)?;
                    result.push(RetainedPayeeReceipt { record, receipt });
                }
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
