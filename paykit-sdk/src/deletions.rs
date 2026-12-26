//! Retain a payee's verified receipts, each until the record it was credited in has moved and the
//! device keeps it from its history file (Paykit spec 6, "Verified receipts", 6.1).

pub(crate) mod lookup;
pub(crate) mod others_requests;
mod restore;

pub(crate) use lookup::{let_receipt_go, ReceiptsOf};
pub(crate) use restore::RestoredReceipts;

use paykit_lib::collections::Collection;
use paykit_lib::identifiers::SettlementId;
use paykit_lib::records::{ActivityRecord, ActivitySide, RecordBinding};
use paykit_lib::Label;
use pubky_dispatch_client::app::{LocalWrite, ReceiveContext, RecordObservation, StoreFailure};
use pubky_dispatch_core::enc::{serde_b64, serde_text};
use serde::{Deserialize, Serialize};

use crate::activity::ActivityTarget;
use crate::error::{PaykitError, Refusal, Result};
use crate::history::{shown_part, signed_copy, with_older};
use crate::paykit::Paykit;
use crate::receipts::{receipt_binding, ReceiptBinding};
use crate::receive::Fail;
use crate::state::{self, key};
use crate::waiting::says_nothing;

/// A signed receipt and what it was credited for, at the key its record had: the signed
/// messages and the settlement the record names give it, whatever the payment method can
/// answer (Paykit wire 5.3, Settlement credited), and the settlement the method named. `value`
/// also keeps what else the lists show of the record, as a copy does ([`crate::history`]). The
/// request a Billing Period's receipt is checked against is kept once for all of them
/// ([`RequestEvidence`]).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiptEvidence {
    #[serde(with = "serde_b64")]
    record: [u8; 32],
    #[serde(with = "serde_b64")]
    hash: [u8; 32],
    #[serde(with = "serde_text")]
    value: Vec<u8>,
    #[serde(deserialize_with = "Option::deserialize")]
    label: Option<String>,
    /// The settlement this app's payment method named for the proof, from the first time it
    /// named one: nothing it says later takes it away (Paykit spec 8.1 step 4).
    #[serde(with = "lookup::named_settlement")]
    named: Option<SettlementId>,
}

impl ReceiptEvidence {
    /// The receipt `activity`, the payee's record at `record`, holds, if it may be a credit:
    /// a Billing Period's is judged against its request when it is used
    /// ([`Paykit::receipt_status`]), whichever of the two records comes first.
    fn of(
        record: [u8; 32],
        activity: &ActivityRecord,
        label: Option<&Label>,
    ) -> Result<Option<Self>> {
        let Some(receipt) = activity
            .receipt
            .as_ref()
            .filter(|_| keeps_receipt(activity))
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            record,
            hash: receipt.hash(),
            value: shown_part(activity)?,
            label: label.map(|l| l.as_str().to_owned()),
            named: None,
        }))
    }

    /// This receipt, kept with `copy` of its record, with what the lists show beside the credit in
    /// `activity`, the record as it is now, such as an acceptance that came later.
    fn beside(mut self, copy: &ActivityRecord, activity: &ActivityRecord) -> Result<Self> {
        if Self::signed_roles(copy)? == Self::signed_roles(activity)? {
            self.value = shown_part(&with_older(activity.clone(), copy.clone()))?;
        }
        Ok(self)
    }

    /// The signed messages that identify the credit in `activity`, and the settlement the record
    /// names. The rest of what is kept is for the lists alone.
    fn signed_roles(activity: &ActivityRecord) -> Result<Vec<u8>> {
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

    fn label(&self) -> Result<Option<Label>> {
        Ok(self.label.as_deref().map(Label::parse).transpose()?)
    }

    /// Check in full the evidence kept at `key`, and give the record it keeps as the check read
    /// it.
    pub(crate) fn checked(&self, key: &str, binder: &state::Binder<'_>) -> Result<ActivityRecord> {
        if key != self.key() {
            return Err(PaykitError::corrupt());
        }
        let (side, label) = (ActivitySide::Payee, self.label()?);
        let activity = signed_copy(&self.value, side, label.as_ref(), &self.record, binder)?;
        if activity.proof.is_none()
            || activity.receipt.as_ref().map(|r| r.hash()) != Some(self.hash)
            || self.value != shown_part(&activity)?
        {
            return Err(PaykitError::corrupt());
        }
        Ok(activity)
    }
}

/// The signed request of a recurring request, by the key of its request record: what the
/// receipts of its Billing Periods are checked against, also once that record no longer opens
/// or is gone (Paykit spec 6, "Verified receipts"; 8.1 step 4). The key names the request by
/// its hash, so there is one for good.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestEvidence {
    #[serde(with = "serde_text")]
    value: Vec<u8>,
    #[serde(deserialize_with = "Option::deserialize")]
    label: Option<String>,
}

impl RequestEvidence {
    /// The request `activity`, a payee's record, holds, if it recurs.
    fn of(activity: &ActivityRecord, label: Option<&Label>) -> Result<Option<Self>> {
        if !matches!(activity.binding(), Ok(RecordBinding::Request { .. }))
            || crate::requests::request_of(activity)
                .is_none_or(|(_, request)| request.recurrence.is_none())
        {
            return Ok(None);
        }
        Ok(Some(Self {
            value: Self::signed_request(activity)?,
            label: label.map(|l| l.as_str().to_owned()),
        }))
    }

    fn signed_request(activity: &ActivityRecord) -> Result<Vec<u8>> {
        let mut signed = ActivityRecord::new(ActivitySide::Payee, activity.counterparty);
        signed.request.clone_from(&activity.request);
        Ok(signed.to_json()?)
    }

    /// Check in full the request kept of `record`, and give the record as the check read it.
    pub(crate) fn checked(
        &self,
        record: &[u8; 32],
        binder: &state::Binder<'_>,
    ) -> Result<ActivityRecord> {
        let label = self.label.as_deref().map(Label::parse).transpose()?;
        let side = ActivitySide::Payee;
        let activity = signed_copy(&self.value, side, label.as_ref(), record, binder)?;
        if self.value != Self::signed_request(&activity)? {
            return Err(PaykitError::corrupt());
        }
        Ok(activity)
    }
}

/// Whether `activity` is a payee's record whose receipt the app keeps, as it may be a credit.
pub(crate) fn keeps_receipt(activity: &ActivityRecord) -> bool {
    activity.side == ActivitySide::Payee
        && activity.proof.is_some()
        && activity.receipt.is_some()
        && receipt_binding(activity, None) != ReceiptBinding::Invalid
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

/// A retained receipt (`rc/`) as one read of them holds it, bound to its key and its signed
/// messages checked, how its receipt binds to its request not judged yet
/// ([`Paykit::retained_status`]).
pub(crate) struct RetainedEntry {
    pub(crate) evidence: ReceiptEvidence,
    /// The record it keeps, as its check read it.
    pub(crate) activity: ActivityRecord,
}

impl RetainedEntry {
    /// The record the receipt was credited in.
    pub(crate) fn record(&self) -> [u8; 32] {
        self.evidence.record
    }

    /// The label its record is under.
    pub(crate) fn label(&self) -> Result<Option<Label>> {
        self.evidence.label()
    }
}

/// A signed request kept (`rq/`), with its record as the check of it read it.
pub(crate) struct KeptRequest {
    pub(crate) evidence: RequestEvidence,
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

fn usable(r: &pubky_dispatch_client::app::SharedRecord, label: Option<&Label>) -> bool {
    !r.not_taken
        && !r.flagged
        && !r.different_write_at_held_version
        && !r.divergent
        && r.policy == Collection::PayeeActivity.policy(label)
}

/// Durably retain a payee's signed receipt whenever a payee app issues or observes one in
/// `paykit.payee_activity`, and the signed request of a recurring request (Paykit spec 6,
/// "Verified receipts"; Paykit wire 5).
///
/// Does no local-store reads for a record that carries neither.
///
/// The same writes make the receipt findable by its settlements and its record
/// ([`lookup::index_in_step`]); `answer` asks this app's method which settlement the record's
/// proof names.
pub(crate) fn observe_receipt(
    observation: &RecordObservation<'_>,
    activity: &ActivityRecord,
    label: Option<&Label>,
    cx: &ReceiveContext<'_>,
    answer: impl FnOnce() -> crate::rail::Settled,
) -> std::result::Result<Vec<LocalWrite>, StoreFailure> {
    let record = observation.record.key;
    let request = RequestEvidence::of(activity, label).map_err(crate::protocol::view_failure)?;
    let receipt =
        ReceiptEvidence::of(record, activity, label).map_err(crate::protocol::view_failure)?;
    if request.is_none() && receipt.is_none() {
        return Ok(Vec::new());
    }
    let Ok(natural_key) = activity.natural_key(&cx.identity()) else {
        return Ok(Vec::new());
    };
    let target = ActivityTarget::payee(natural_key, label);
    if cx.record_key(&target.record_target()).ok() != Some(record) {
        return Ok(Vec::new());
    }
    let corrupt = |fail| match fail {
        Fail::Store(store) => store,
        _ => crate::protocol::view_failure(PaykitError::corrupt()),
    };
    let mut writes = Vec::new();
    if let Some(request) = request {
        let key = key::kept_request(&record);
        if !state::cx_holds(cx, &key).map_err(corrupt)? {
            writes.push(state::local_put(&key, &request).map_err(crate::protocol::view_failure)?);
        }
    }
    let Some(evidence) = receipt else {
        return Ok(writes);
    };
    let storage_key = evidence.key();
    let kept = state::cx_get::<RetainedEntry>(cx, &storage_key).map_err(corrupt)?;
    let (mut evidence, copy) = match &kept {
        Some(kept) => {
            let evidence = kept.evidence.clone().beside(&kept.activity, activity);
            let evidence = evidence.map_err(crate::protocol::view_failure)?;
            (evidence, &kept.activity)
        }
        None => (evidence, activity),
    };
    let found = lookup::index_in_step(cx, &mut evidence, copy, activity, answer);
    writes.extend(found.map_err(corrupt)?);
    if kept.as_ref().map(|kept| &kept.evidence) != Some(&evidence) {
        writes.push(
            state::local_put(&storage_key, &evidence).map_err(crate::protocol::view_failure)?,
        );
    }
    Ok(writes)
}

impl Paykit {
    /// How the receipt of `activity`, a payee's record under `label`, binds: a Billing
    /// Period's to the signed request kept of its request record, or, while the app took
    /// none, to the one a noted request record holds (Paykit spec 8.1 step 4).
    pub(crate) async fn receipt_status(
        &self,
        activity: &ActivityRecord,
        label: Option<&Label>,
    ) -> Result<ReceiptBinding> {
        let own = self.identity();
        let Some(target) = crate::receipts::period_request_target(activity, &own, label) else {
            return Ok(receipt_binding(activity, None));
        };
        let record = self.activity_key(&target)?;
        let kept = self
            .local_get::<KeptRequest>(&key::kept_request(&record))
            .await?;
        let request = match kept {
            Some(KeptRequest { activity, .. }) => Some(activity),
            None => self
                .app
                .shared_record(&record)
                .await?
                .filter(|held| usable(held, label))
                .and_then(|held| {
                    crate::records::bind_activity(
                        held.content.value()?,
                        &own,
                        ActivitySide::Payee,
                        label,
                        &record,
                        |t| self.app.record_key(t).ok(),
                    )
                }),
        };
        Ok(receipt_binding(activity, request.as_ref()))
    }

    /// Check `entry`, found by what is asked: how its receipt binds, read only. `None` when its
    /// own check is refused ([`says_nothing`]): such a receipt says nothing, as a live record
    /// whose check is refused.
    ///
    /// # Errors
    ///
    /// A store failure, or any error [`says_nothing`] doesn't take as the receipt's own.
    pub(crate) async fn retained_status(
        &self,
        entry: &RetainedEntry,
    ) -> Result<Option<ReceiptBinding>> {
        let label = entry.evidence.label()?;
        match self.receipt_status(&entry.activity, label.as_ref()).await {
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
    /// another, by `standing`, the settlement's one answer of who it is credited to
    /// ([`Paykit::standing_of`]) (Paykit spec 6, "Verified receipts", and 8.1 step 4). A
    /// receipt whose own check is refused says nothing. One of `record` wins over another
    /// occurrence's.
    ///
    /// # Errors
    ///
    /// [`Refusal::HeldForUser`] when no matching receipt verifies and one whose signed
    /// request is unavailable may; a store failure.
    pub(crate) async fn retained_credit(
        &self,
        record: &[u8; 32],
        standing: &crate::waiting::Standing,
    ) -> Result<RetainedCredit> {
        let mut scan = RetainedScan::default();
        for entry in self.receipts_of_record(record).await? {
            let Some(status) = self.retained_status(&entry).await? else {
                continue;
            };
            if let Some(credit) = scan.add(true, status) {
                return Ok(credit);
            }
        }
        // Another occurrence's credit of the settlement, retained or live, and a receipt of
        // it, in either place, whose signed request is unavailable, from the settlement's
        // standing.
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
        for (_, RetainedEntry { evidence, activity }) in
            self.local_scan(key::RETAINED_RECEIPTS).await?
        {
            let label = evidence.label()?;
            if !self
                .app
                .cert()
                .holds_scope(&Collection::PayeeActivity.policy(label.as_ref()).read_scope)
            {
                continue;
            }
            if self.receipt_status(&activity, label.as_ref()).await? != ReceiptBinding::Verified {
                continue;
            }
            if let Some(receipt) = activity.receipt {
                result.push(RetainedPayeeReceipt {
                    record: evidence.record,
                    receipt,
                });
            }
        }
        // An app that joined after a record moved has its receipt from the history file alone.
        // Each file counts: two can have the record with different receipts.
        let mut known: std::collections::HashSet<[u8; 32]> =
            result.iter().map(|kept| kept.receipt.hash()).collect();
        for crate::history::ShownRecord {
            key, label, record, ..
        } in self.each_filed(ActivitySide::Payee).await?
        {
            let read_scope = Collection::PayeeActivity.policy(label.as_ref()).read_scope;
            if !self.app.cert().holds_scope(&read_scope)
                || self.receipt_status(&record, label.as_ref()).await? != ReceiptBinding::Verified
            {
                continue;
            }
            if let Some(receipt) = record
                .receipt
                .filter(|receipt| known.insert(receipt.hash()))
            {
                result.push(RetainedPayeeReceipt {
                    record: key,
                    receipt,
                });
            }
        }
        result.sort_by_cached_key(|kept| pubky_dispatch_core::enc::b64(&kept.receipt.hash()));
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
