//! The requests that other apps of the identity sent under a label, such as the orders a shop's
//! server manages, stay out of this app's backup: they are that app's to keep, and this one
//! neither sent nor credits them. What this app knows of the settlements they were credited with
//! stays, so it credits none of them again after a restore (Paykit spec 6, "Verified receipts";
//! 8.1 step 4).

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::derive::{
    mark_settlement_tag, occurrence_tag_blinded, settlement_bucket, settlement_tag_blinded,
    settlement_tag_material,
};
use paykit_lib::records::{ActivityRecord, ActivitySide, SeenActivity, SettlementMark};
use pubky_dispatch_client::store::KeyValue;
use pubky_dispatch_core::records::AppCert;

use super::ReceiptEvidence;
use crate::settlement_marks::ObservedMark;
use crate::short_list::ShortList;
use crate::state::{key, unbound, StateKey};

/// Leave out of `state`, the rows of a backup, the receipts (`rc/`), the signed request (`rq/`)
/// and the copies for the lists (`cp/`, [`crate::history`]) of each request that another app than
/// that of `own` sent under a label `own` doesn't name. Returns the records of these requests and
/// of their Billing Periods, whose seen marks, of `marks`, stay out with them. `blind` blinds with
/// the naming key.
///
/// A request's rows go only when what stays still tells of each credit they tell of: the mark
/// that credits its settlement to this very occurrence (`sm/`), which refuses any further
/// credit of it. So a request with a receipt credited without a mark stays whole, also where
/// another occurrence's mark names its settlement, and so does one with a receipt that tells of
/// another settlement too, or of none that the payment method named
/// ([`ReceiptEvidence::sole_settlement`]). `None`, and nothing left out, for a row that doesn't
/// read: the backup's own check says so.
pub(crate) fn leave_out(
    state: &mut Vec<KeyValue>,
    marks: &[([u8; 32], &[u8])],
    own: &AppCert,
    blind: &dyn Fn(&[u8]) -> [u8; 32],
) -> Option<BTreeSet<[u8; 32]>> {
    let seen: BTreeMap<_, _> = marks
        .iter()
        .filter_map(|(record, mark)| Some((*record, SeenActivity::read(mark).ok()?)))
        .collect();
    let mut requests: BTreeSet<_> = seen
        .values()
        .filter(|record| record.sent_by_another_app(own))
        .filter_map(SeenActivity::payee_request)
        .collect();
    if requests.is_empty() {
        return None;
    }
    let (mut credited, mut shared) = (BTreeSet::new(), BTreeSet::new());
    let mut receipts = Vec::new();
    for (key, value) in state.iter() {
        if key.starts_with(key::SETTLEMENT_MARKS.as_bytes()) {
            let observed: ObservedMark = unbound(value).ok()?;
            let mark = SettlementMark::from_bytes(&observed.mark);
            credited.insert((observed.bucket, mark.settlement, mark.kind, mark.occurrence));
        } else if key.starts_with(key::RETAINED_RECEIPTS.as_bytes()) {
            receipts.push(unbound::<ReceiptEvidence>(value).ok()?);
        } else if let Some(StateKey::ShortListed(ShortList::SharedReceipts, receipt)) =
            StateKey::parse(key)
        {
            shared.insert(receipt);
        }
    }
    for receipt in &receipts {
        let recorded = receipt.recorded_unchecked().ok()?;
        let sole = receipt.sole_settlement(recorded.as_ref(), shared.contains(&receipt.hash));
        let record = seen.get(&receipt.record);
        let mark = record.zip(sole).and_then(|(record, settlement)| {
            let (kind, natural) = record.payee_occurrence(&own.identity())?;
            let tag =
                settlement_tag_blinded(&blind(&settlement_tag_material(settlement.as_bytes())));
            let occurrence = occurrence_tag_blinded(&blind(&natural));
            Some((
                settlement_bucket(&tag),
                mark_settlement_tag(&tag),
                kind.code(),
                occurrence,
            ))
        });
        if !mark.is_some_and(|mark| credited.contains(&mark)) {
            let signed = ActivityRecord::read(&receipt.value, &own.identity(), ActivitySide::Payee);
            if let Some(request) = signed.ok()?.seen().ok()?.payee_request() {
                requests.remove(&request);
            }
        }
    }
    let records: BTreeSet<_> = seen
        .iter()
        .filter(|(_, record)| {
            record
                .payee_request()
                .is_some_and(|r| requests.contains(&r))
        })
        .map(|(record, _)| *record)
        .collect();
    let kept = receipts.iter().filter(|r| records.contains(&r.record));
    let mut rows: BTreeSet<_> = kept.map(ReceiptEvidence::key).collect();
    rows.extend(records.iter().map(key::kept_request));
    let copy = |record| key::record_copy(ActivitySide::Payee, record);
    rows.extend(records.iter().map(copy));
    state.retain(|(key, _)| !std::str::from_utf8(key).is_ok_and(|key| rows.contains(key)));
    Some(records)
}
