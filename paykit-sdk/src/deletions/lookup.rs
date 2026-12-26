//! Find the receipts kept (`rc/`) of a settlement or of a record without reading the others
//! (Paykit spec 6, "Verified receipts"; 8.1 step 4).
//!
//! The commit that keeps a receipt also writes its hash under each settlement it is of
//! (`rcs/`), the one its record names and the one this app's payment method names for its
//! proof, and under its record (`rcr/`). A receipt whose settlement the method couldn't name
//! is listed (`rcu/`) and asked about again at each credit, until the method names it. So a
//! credit reads by key only the receipts of its settlement and of its record. The rows only
//! find what the receipts themselves keep, so a restore builds them again. A receipt that a third
//! settlement finds too is listed (`rco/`), so that it stays as long as that one names it. A
//! backup holds that list and the rows of such a settlement, which the receipt doesn't name.

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::collections::Collection;
use paykit_lib::identifiers::SettlementId;
use paykit_lib::records::{ActivityRecord, ActivitySide};
use paykit_lib::Body;
use pubky_dispatch_client::app::{FiledCopy, ReceiveContext, RecordTarget};
use pubky_dispatch_core::enc::serde_b64_vec;
use serde::{Deserialize, Serialize};

use super::{ReceiptEvidence, RetainedEntry};
use crate::error::{PaykitError, Result};
use crate::paykit::Paykit;
use crate::rail::Settled;
use crate::receive::Fail;
use crate::records::bind_activity;
use crate::short_list::ShortList;
use crate::state::{self, key, Tx};

const HASH: usize = 32;

/// The receipts kept of one settlement (`rcs/<hash of its ID>`) or of one record
/// (`rcr/<record key>`), by receipt hash, each once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiptsOf {
    /// The settlement ID or the record key.
    #[serde(with = "serde_b64_vec")]
    of: Vec<u8>,
    /// The receipt hashes, one after the other.
    #[serde(with = "serde_b64_vec")]
    receipts: Vec<u8>,
}

impl ReceiptsOf {
    /// `held`, the row of `of` as stored, with the receipt `hash`; `None` when it holds it.
    fn with(held: Option<Self>, of: &[u8], hash: &[u8; HASH]) -> Option<Self> {
        let mut row = held.unwrap_or_else(|| Self {
            of: of.to_vec(),
            receipts: Vec::new(),
        });
        if row.hashes().contains(hash) {
            return None;
        }
        row.receipts.extend_from_slice(hash);
        Some(row)
    }

    /// This row without the receipt `hash`; `None` when it holds no other.
    fn without(mut self, hash: &[u8; HASH]) -> Option<Self> {
        let others = self.hashes().iter().filter(|held| *held != hash);
        self.receipts = others.flatten().copied().collect();
        (!self.receipts.is_empty()).then_some(self)
    }

    fn hashes(&self) -> &[[u8; HASH]] {
        self.receipts.as_chunks().0
    }

    /// Whether the row is well formed and stands at `key`.
    pub(crate) fn stands_at(&self, key: &str) -> bool {
        let (hashes, rest) = self.receipts.as_chunks::<HASH>();
        let whole = !hashes.is_empty() && rest.is_empty();
        let once = hashes.iter().collect::<BTreeSet<_>>().len() == hashes.len();
        let record = <[u8; 32]>::try_from(self.of.as_slice())
            .is_ok_and(|record| key == key::receipts_of_record(&record));
        whole && once && (record || key == key::receipts_of_settlement(&self.of))
    }
}

/// The settlement `activity`, a payee's record, names itself.
pub(super) fn recorded(activity: &ActivityRecord) -> Option<&SettlementId> {
    activity.settlement.as_ref().and_then(|named| named.id())
}

impl ReceiptEvidence {
    /// The one settlement this receipt tells of, if it tells of no other: the payment method named
    /// it, the kept copy of its record names it too (`recorded`), and the receipt isn't among those
    /// `shared` with another settlement ([`ShortList::SharedReceipts`]). Only such a receipt can go
    /// for the mark of its settlement: any other alone refuses a credit of the other one
    /// (Paykit spec 6, "Verified receipts"; 8.1 step 4).
    pub(super) fn sole_settlement(
        &self,
        recorded: Option<&SettlementId>,
        shared: bool,
    ) -> Option<&SettlementId> {
        self.named
            .as_ref()
            .filter(|named| !shared && recorded == Some(*named))
    }

    /// The settlement the kept copy of its record names, without a check of that copy's signed
    /// messages.
    pub(super) fn recorded_unchecked(&self) -> Result<Option<SettlementId>> {
        #[derive(Deserialize)]
        struct Recorded {
            #[serde(default, with = "named_settlement")]
            settlement_id: Option<SettlementId>,
        }
        let read: Recorded =
            serde_json::from_slice(&self.value).map_err(|_| PaykitError::corrupt())?;
        Ok(read.settlement_id)
    }
}

/// The keys `evidence` is found by, each with what it stands for: its record, the settlement
/// `activity`, a copy of that record, names, and the one the method named.
fn found_by<'a>(
    evidence: &'a ReceiptEvidence,
    activity: &'a ActivityRecord,
) -> Vec<(String, &'a [u8])> {
    let settlements: BTreeSet<&[u8]> = recorded(activity)
        .into_iter()
        .chain(&evidence.named)
        .map(SettlementId::as_bytes)
        .collect();
    let record = &evidence.record;
    std::iter::once((key::receipts_of_record(record), record.as_slice()))
        .chain(
            settlements
                .into_iter()
                .map(|id| (key::receipts_of_settlement(id), id)),
        )
        .collect()
}

/// The writes that make `evidence` findable, in the step that takes `activity`, a record with its
/// receipt. `kept` is the copy of its record that it has. While the method has named no settlement
/// for its proof, `answer` asks it, and `evidence` keeps what it names.
pub(super) fn index_in_step(
    cx: &ReceiveContext<'_>,
    evidence: &mut ReceiptEvidence,
    kept: &ActivityRecord,
    activity: &ActivityRecord,
    answer: impl FnOnce() -> Settled,
) -> std::result::Result<Vec<pubky_dispatch_client::app::LocalWrite>, Fail> {
    if evidence.named.is_none() {
        evidence.named = answer().id();
    }
    let mut tx = Tx::default();
    for (key, of) in found_by(evidence, activity) {
        if let Some(row) = ReceiptsOf::with(state::cx_get(cx, &key)?, of, &evidence.hash) {
            tx.put(&key, &row).map_err(|_| Fail::corrupt())?;
        }
    }
    ShortList::UnnamedReceipts.set_in_step(
        cx,
        &evidence.hash,
        evidence.named.is_none(),
        &mut tx,
    )?;
    if recorded(activity).is_some_and(|named| recorded(kept) != Some(named)) {
        ShortList::SharedReceipts.set_in_step(cx, &evidence.hash, true, &mut tx)?;
    }
    Ok(tx.into_writes())
}

/// Add to `rows`, those of a restore, by their key, what makes `evidence` findable, as
/// [`found_by`] says. One the method has named no settlement for is asked about when the
/// listing the restore owes takes its record again, or at the next credit
/// ([`ShortList::UnnamedReceipts`]).
pub(super) fn index_restored(
    rows: &mut BTreeMap<String, ReceiptsOf>,
    evidence: &ReceiptEvidence,
    activity: &ActivityRecord,
) {
    for (key, of) in found_by(evidence, activity) {
        add_restored(rows, key, of, &evidence.hash);
    }
}

/// Add to `rows`, those of a restore, that the settlement of `row`, one of the previous
/// installation's or the backup's, finds those of its receipts that are among `shared`
/// ([`ShortList::SharedReceipts`]).
pub(super) fn index_shared(
    rows: &mut BTreeMap<String, ReceiptsOf>,
    row: &ReceiptsOf,
    shared: &BTreeSet<[u8; HASH]>,
) {
    for hash in row.hashes().iter().filter(|hash| shared.contains(*hash)) {
        add_restored(rows, key::receipts_of_settlement(&row.of), &row.of, hash);
    }
}

fn add_restored(
    rows: &mut BTreeMap<String, ReceiptsOf>,
    key: String,
    of: &[u8],
    hash: &[u8; HASH],
) {
    if let Some(row) = ReceiptsOf::with(rows.get(&key).cloned(), of, hash) {
        rows.insert(key, row);
    }
}

/// Whether `row`, the stored bytes of a [`ReceiptsOf`], holds one of `receipts`. One that doesn't
/// read holds none.
pub(crate) fn finds_any(row: &[u8], receipts: &BTreeSet<[u8; HASH]>) -> bool {
    state::unbound::<ReceiptsOf>(row)
        .is_ok_and(|row| row.hashes().iter().any(|hash| receipts.contains(hash)))
}

/// The writes that let the receipt kept of the payee's `record` go in the commit that lets the
/// app's copy of it go, once the device keeps the record as its history file has it, in `filed`
/// (Paykit spec 6, "Verified receipts", 6.1). From then on the app is as one that joined after the
/// move: the settlement's mark forbids another credit of it, the lists show the receipt from the
/// file, and a backup leaves it out, so that a restored app takes it from there.
///
/// A mark the app only remembers from before a provider loss is enough: the app keeps it, and it
/// refuses the credit whatever the bucket shows.
///
/// The receipt stays where no file that the app acts on (Paykit wire 5.3) has it with the same
/// request, proof and settlement, where this app hasn't seen the settlement marked as credited to
/// `record`, and where its own payment method hasn't named that settlement: then the receipt alone
/// tells of the credit, or of the other settlement it is for. So does one that a credit of another
/// settlement finds ([`ShortList::SharedReceipts`]), and one beside another receipt for the record,
/// here or in a file: its user has to look at that.
pub(crate) fn let_receipt_go(
    record: &[u8; 32],
    filed: &[FiledCopy],
    cx: &ReceiveContext<'_>,
) -> std::result::Result<Vec<pubky_dispatch_client::app::LocalWrite>, Fail> {
    let of_record = key::receipts_of_record(record);
    let row: Option<ReceiptsOf> = state::cx_get(cx, &of_record)?;
    let Some([hash]) = row.as_ref().map(ReceiptsOf::hashes) else {
        return Ok(Vec::new());
    };
    let entry: RetainedEntry =
        state::cx_get(cx, &key::retained_receipt(hash))?.ok_or_else(Fail::corrupt)?;
    let shared = ShortList::SharedReceipts.lists_in_step(cx, hash)?;
    let recorded = recorded(&entry.activity);
    let Some(named) = entry.evidence.sole_settlement(recorded, shared) else {
        return Ok(Vec::new());
    };
    if !crate::settlement_marks::credited_in_step(cx, named, &entry.activity)? {
        return Ok(Vec::new());
    }
    let own = cx.identity();
    let filed: Vec<_> = filed
        .iter()
        .filter_map(|copy| {
            let label = Collection::PayeeActivity.policy_label(&copy.policy)?;
            let (side, label) = (ActivitySide::Payee, label.as_ref());
            let record_key = |target: &RecordTarget| cx.record_key(target).ok();
            bind_activity(&copy.value, &own, side, label, record, record_key)
        })
        .collect();
    let credit = ReceiptEvidence::signed_roles(&entry.activity).map_err(|_| Fail::corrupt())?;
    let is_kept = |filed: &ActivityRecord| {
        ReceiptEvidence::signed_roles(filed).is_ok_and(|signed| signed == credit)
    };
    let mut receipts = filed.iter().filter_map(|filed| filed.receipt.as_ref());
    if !filed.iter().any(is_kept) || receipts.any(|receipt| receipt.hash() != *hash) {
        return Ok(Vec::new());
    }
    let mut tx = Tx::default();
    tx.delete(&of_record);
    tx.delete(&entry.evidence.key());
    let of_settlement = key::receipts_of_settlement(named.as_bytes());
    let row: Option<ReceiptsOf> = state::cx_get(cx, &of_settlement)?;
    match row.and_then(|row| row.without(hash)) {
        Some(row) => tx.put(&of_settlement, &row).map_err(|_| Fail::corrupt())?,
        None => tx.delete(&of_settlement),
    };
    Ok(tx.into_writes())
}

impl Paykit {
    /// The receipts kept at the look-up row `key`.
    ///
    /// # Errors
    ///
    /// A store failure; a corrupt store for a row naming a receipt that isn't kept, so no
    /// credit is judged without it.
    async fn receipts_at(&self, key: &str) -> Result<Vec<RetainedEntry>> {
        let Some(row) = self.local_get::<ReceiptsOf>(key).await? else {
            return Ok(Vec::new());
        };
        let mut found = Vec::new();
        for hash in row.hashes() {
            found.push(self.kept_receipt(hash).await?);
        }
        Ok(found)
    }

    async fn kept_receipt(&self, hash: &[u8; HASH]) -> Result<RetainedEntry> {
        self.local_get(&key::retained_receipt(hash))
            .await?
            .ok_or_else(PaykitError::corrupt)
    }

    /// Every receipt kept that `record` was credited with.
    ///
    /// # Errors
    ///
    /// As [`Paykit::receipts_of_settlement`].
    pub(crate) async fn receipts_of_record(&self, record: &[u8; 32]) -> Result<Vec<RetainedEntry>> {
        let found = self.receipts_at(&key::receipts_of_record(record)).await?;
        if found.iter().any(|entry| entry.record() != *record) {
            return Err(PaykitError::corrupt());
        }
        Ok(found)
    }

    /// Every receipt kept of `settlement`: its record names it, or this app's method named
    /// it for its proof when the receipt was kept, or names it now if it couldn't then
    /// (Paykit spec 8.1 step 4, Paykit wire 5.3). A receipt found here need not name
    /// `settlement` in the copy kept of it: the row also holds one that a later write of its
    /// record named.
    ///
    /// # Errors
    ///
    /// A store failure; a corrupt store for a receipt that isn't kept where it is named, or
    /// doesn't read or bind to its key.
    pub(crate) async fn receipts_of_settlement(
        &mut self,
        settlement: &SettlementId,
    ) -> Result<Vec<RetainedEntry>> {
        for hash in self.short_list(ShortList::UnnamedReceipts).await? {
            let entry = self.kept_receipt(&hash).await?;
            let Some(stored) = &entry.activity.proof else {
                return Err(PaykitError::corrupt());
            };
            let Body::PaymentProof(proof) = stored.body() else {
                return Err(PaykitError::corrupt());
            };
            let answer =
                self.settlement_answer_of(stored, &proof.payment_endpoint_identifier, &proof.proof);
            if let Settled::Named(named) = answer {
                self.file_named(entry.evidence, named).await?;
            }
        }
        self.receipts_at(&key::receipts_of_settlement(settlement.as_bytes()))
            .await
    }

    /// Keep `named`, the settlement the method names now for the proof of `evidence`, find the
    /// receipt by it too, and ask about it no more.
    async fn file_named(
        &mut self,
        mut evidence: ReceiptEvidence,
        named: SettlementId,
    ) -> Result<()> {
        let mut tx = Tx::default();
        let (hash, of) = (evidence.hash, named.as_bytes());
        let key = key::receipts_of_settlement(of);
        if let Some(row) = ReceiptsOf::with(self.local_get(&key).await?, of, &hash) {
            tx.put(&key, &row)?;
        }
        self.leave_short_list(ShortList::UnnamedReceipts, &hash, &mut tx)
            .await?;
        evidence.named = Some(named);
        tx.put(&evidence.key(), &evidence)?;
        self.local_commit(tx).await
    }
}

/// The settlement a receipt's method named, as the store holds it: its text, or `null`.
pub(super) mod named_settlement {
    use paykit_lib::identifiers::SettlementId;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(in super::super) fn serialize<S: Serializer>(
        named: &Option<SettlementId>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        named
            .as_ref()
            .map(SettlementId::to_text)
            .serialize(serializer)
    }

    pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SettlementId>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| SettlementId::parse(&text).map_err(serde::de::Error::custom))
            .transpose()
    }
}
