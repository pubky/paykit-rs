//! Proofs of payments without a request kept before their record opens (Paykit spec 8.4,
//! "Opened once verified" and "Who paid").
//!
//! A proof that names no request opens no `payee_activity` record by arriving. The receive
//! step keeps it as a reply before its record (`pr/`, `receive.rs`), under the spam rule and
//! within the bounds on kept replies. After each receive, [`Paykit::open_waiting_proofs`]
//! judges every proof kept for a record key the app holds nothing at. It goes in the order
//! the inbox accepted them, and the earliest proof that may open its record does.
//!
//! A proof may open its record while all of these hold:
//! - the payment method confirms its payment and states that its sender paid it
//!   ([`crate::rail::Rail::paid_by`]);
//! - the app's copy of the lists shows its sender neither blocked nor flagged;
//! - where it names a version of this app's own Private Payment List, that version offered
//!   its sender the endpoint, while the app keeps the offer (`publish/offers.rs`).
//!
//! **Who paid is decided first,** wherever this app keeps such a proof: before its record
//! (`pr/`), as a stored entry (`se/`) or over a divergent record (`dw/`). A proof whose
//! method doesn't declare that it states who paid is asked about nothing
//! ([`Paykit::waiting`]). One whose payment the method confirms while stating that its
//! sender didn't pay it is judged so before anything that holds its opening, a pending
//! opening, a blocked sender or a record held at its key ([`Paykit::judge`]). Nothing is kept
//! of either, at once, with no notice (Paykit spec 8.4, "Who paid"). Each try judges again,
//! so a proof that may not open doesn't hold up another payer's. One kept over a divergent
//! record opens none there: once that record is gone it is filed under `pr/`, and waits as
//! any other (`crate::divergent`).
//!
//! **The write that opens a record.** It is a write at version 0 (Paykit spec 6, First
//! creation). It holds the proof alone, or the proof with its receipt and the settlement's
//! mark when [`Paykit::confirm_payment`] credits it then. It deletes the kept proof in the
//! same commit, and the client saves the ID of any batch it keeps of it
//! (`stored::held_write`). Until that batch applies or goes, the proof isn't judged again,
//! isn't given up and counts no more in the bounds.
//!
//! **Exactly once.** Of two own apps opening one record, one write applies. The other
//! conflicts on version 0, reads the record, and takes its kept proof as a later proof,
//! which a record already reflecting the proof's `msg_id` doesn't take again. A crash
//! between the steps leaves either the kept proof, judged again at the next receive, or the
//! open record. A proof that comes again is reflected by the record, or kept once under its
//! `msg_id`. The credit itself is the settlement's (Paykit spec 8.1 step 4): at most one
//! record is credited with its mark.

use paykit_lib::identifiers::SettlementId;
use paykit_lib::records::StoredMessage;
use paykit_lib::{Body, PaymentAmount, PaymentEndpointIdentifier};
use pubky_dispatch_client::app::RecordContent;
use serde::{Deserialize, Serialize};

use crate::activity::{ActivityTarget, Role};
use crate::error::{PaykitError, Result};
use crate::paykit::Paykit;
use crate::publish::offers::OfferNamed;
use crate::rail::ProofCheck;
use crate::records::{KeptMessage, KeptOrder};
use crate::state::{key, StateKey, Tx};
use crate::Refusal;

/// A proof of a payment without a request that this app keeps because the record of its
/// settlement isn't open yet (Paykit spec 8.4, "Opened once verified").
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct WaitingProof {
    /// The key of the `payee_activity` record the proof opens, derived from its endpoint and
    /// settlement. [`Paykit::verify_payment`] and [`Paykit::confirm_payment`] take it.
    pub record: [u8; 32],
    /// The proof's message ID. Each sender chooses its own message IDs, so one names a proof
    /// only with its `sender`.
    pub msg_id: String,
    /// The identity that sent the proof: the one claiming to have paid.
    pub sender: [u8; 32],
    /// The Payment Endpoint Identifier the proof names.
    pub endpoint: PaymentEndpointIdentifier,
    /// The amount the proof states, if any. The payment method checks it when it confirms
    /// the payment.
    pub amount: Option<PaymentAmount>,
    /// When the inbox accepted the proof, in Unix milliseconds of service time. The proof is
    /// given up 30 days after it, the host told, unless its record opens first.
    pub accepted_at_ms: u64,
    /// Why it waits now.
    pub wait: ProofWait,
}

/// Why a [`WaitingProof`] hasn't opened its record (Paykit spec 8.4).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProofWait {
    /// The payment method doesn't confirm the payment, or the proof names a version of this
    /// app's own Private Payment List that didn't offer its sender that endpoint (Paykit spec
    /// 8.4, "Only what it offered"). It is judged again after each receive.
    NotConfirmed,
    /// The payment method can't answer now. It is asked again after each receive.
    MethodUnavailable,
    /// The app's copy of the lists shows the sender blocked or flagged, or isn't known yet.
    /// The proof is judged again once that copy no longer shows it so.
    SenderHeld,
    /// The proof may open its record: the method confirms the payment and states that this
    /// sender paid it. It opens at the next receive, or now through
    /// [`Paykit::verify_payment`] or [`Paykit::confirm_payment`].
    Opens,
    /// The client keeps a batch that opens the record. Its outcome decides: if it doesn't
    /// apply, the proofs are judged again.
    OpeningPending,
}

/// The receipt batch the client keeps that opens a record with one waiting proof
/// (`ob/<sender>/<msg_id>`, [`Paykit::confirm_payment`]): `at` is the key the client keeps
/// the batch's ID at. Written before the batch is submitted and removed by it when it
/// applies; one whose batch the client no longer keeps goes when read. With the marker of
/// a proof's own later write (`hw/`), it names exactly which proof a kept batch opens its
/// record with (Paykit spec 8.4, "Opened once verified").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpeningBatch {
    pub(crate) at: String,
}

/// Who a settlement stands for, read from what is shared and durable, this app's copy of the
/// `payee_activity` records (Paykit spec 8.1 step 4; 8.4, "Who paid"): the records whose
/// receipt is for it. It holds no state of this app's own,
/// so it shows what another own app opened or credited as it shows this app's, and a restore
/// loses none of it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Standing {
    /// Each record that credits the settlement with a verified receipt, held live or retained
    /// (`rc/`), with the sender it names.
    pub(crate) credited: Vec<([u8; 32], [u8; 32])>,
    /// Each held record of Paykit's policy whose credit this app can't tell: a value that
    /// doesn't open, read or bind, or a receipt of the settlement whose signed request is
    /// unavailable.
    pub(crate) unknown: Vec<[u8; 32]>,
    /// Each retained receipt of the settlement whose signed request is unavailable, by the
    /// record it names.
    pub(crate) retained_unknown: Vec<[u8; 32]>,
    /// Each record holding a different write at its held version: counted for no one here;
    /// a credit's own check decides on it ([`Paykit::confirm_payment`]).
    pub(crate) disputed: Vec<[u8; 32]>,
}

/// What a settlement's standing says to a credit of `record` ([`Paykit::confirm_payment`]), by the rules below (Paykit spec 6, "Verified receipts";
/// 8.1 step 4; 8.4, "Who paid").
#[derive(Clone, Debug, Default)]
pub(crate) struct Verdict {
    /// Another record credits the settlement, whoever it names: one credit per settlement,
    /// so `record`'s own credit is refused as credited elsewhere.
    pub(crate) credited_elsewhere: bool,
    /// Another record whose credit this app can't tell: a credit waits for the user, or, of a
    /// payment without a request, until it can tell.
    pub(crate) uncertain: bool,
    /// Another record holding a different write at its held version, for the credit's own
    /// check ([`Paykit::confirm_payment`]).
    pub(crate) disputed: Vec<[u8; 32]>,
}

impl Standing {
    /// Add a credit of `record` to `sender`, once. A credit is a record and the sender it
    /// names: a retained receipt naming another sender than the live record at the same
    /// key, as after a provider loss, is a credit of its own.
    fn add_credit(&mut self, record: [u8; 32], sender: [u8; 32]) {
        if !self.credited.contains(&(record, sender)) {
            self.credited.push((record, sender));
        }
    }

    /// The one predicate over the standing ([`Verdict`]): "elsewhere" is always another
    /// record.
    pub(crate) fn verdict(&self, record: &[u8; 32]) -> Verdict {
        Verdict {
            credited_elsewhere: self.credited.iter().any(|(at, _)| at != record),
            uncertain: self.unknown.iter().any(|at| at != record),
            disputed: self
                .disputed
                .iter()
                .filter(|at| *at != record)
                .copied()
                .collect(),
        }
    }
}

/// Whether an opening's outcome decides its settlement for the pass that sent it: only one
/// placed ([`crate::stored::Placed::Done`]). One refused, or one that only waits without
/// sending anything, leaves the settlement's next record to be judged in the same pass.
fn decides_settlement(placed: crate::stored::Placed) -> bool {
    placed == crate::stored::Placed::Done
}

/// One proof waiting for its record: kept before it (`pr/`), or a stored entry's
/// (`se/`) that isn't placed. One kept over a divergent record (`dw/`) is read as one only
/// to judge who paid ([`Paykit::keeps_nothing_kept_over`]).
#[derive(Clone, Debug)]
pub(crate) struct Waiting {
    /// The kept copy's key; `None` for a stored entry's, which `stored.rs` places.
    pub(crate) kept_key: Option<String>,
    /// A stored entry's note key (`se/`); `None` for a kept copy's.
    pub(crate) note_key: Option<String>,
    pub(crate) stored: StoredMessage,
    pub(crate) order: KeptOrder,
    pub(crate) record: [u8; 32],
    pub(crate) target: ActivityTarget,
    pub(crate) settlement: SettlementId,
    /// Whether the app holds its record key, readable or not: such a proof isn't listed or
    /// opened, but it goes if its sender didn't pay ([`Paykit::judge`]), and a batch the client
    /// keeps of its write still counts ([`Paykit::opening_kept`]).
    pub(crate) held: bool,
}

impl Waiting {
    fn proof(&self) -> Option<&paykit_lib::bodies::PaymentProof> {
        match self.stored.body() {
            Body::PaymentProof(proof) => Some(proof),
            _ => None,
        }
    }

    /// The method's check of this proof, sent to `payee`: what it states, with the payload
    /// this app's list `offered` its sender, if any, since no request names one (Paykit spec
    /// 8.4). A proof stating no amount has nothing to confirm.
    fn check(&self, payee: [u8; 32], offered: &OfferNamed) -> Option<ProofCheck> {
        let proof = self.proof()?;
        let amount = proof.amount.clone()?;
        Some(ProofCheck::of(
            &self.stored,
            proof,
            payee,
            offered.payload(),
            amount,
        ))
    }
}

/// The proofs waiting for their records ([`Paykit::waiting`]), with what the method couldn't
/// read now.
pub(crate) struct Pending {
    proofs: Vec<Waiting>,
    /// Every kept proof of a payment without a request, its settlement read or not.
    seen: Vec<StoredMessage>,
    /// Each proof the method names no settlement for now, whether it can't say or says it
    /// names none: one kept under a record key, with that key, the record then known from
    /// the key alone, or a stored entry's, with `None`, its record unknown. A batch of its
    /// write the client keeps may still apply, so it counts for the kept openings
    /// ([`Paykit::opening_kept`]).
    unnamed_kept: Vec<(StoredMessage, Option<[u8; 32]>)>,
}

/// What [`Paykit::waiting`] notes beside the proofs it lists, as [`Pending`] keeps it.
#[derive(Default)]
struct Unread {
    /// As [`Pending`]'s `seen`.
    seen: Vec<StoredMessage>,
    /// As [`Pending`]'s `unnamed_kept`.
    unnamed_kept: Vec<(StoredMessage, Option<[u8; 32]>)>,
}

impl std::ops::Deref for Pending {
    type Target = [Waiting];

    fn deref(&self) -> &[Waiting] {
        &self.proofs
    }
}

/// The method's answers about the kept proofs of payments without a request, kept for one
/// receive or one credit: every judgement and credit in it asks the method once per proof,
/// an answer it can't give now included, so every pass of one receive or credit goes by the
/// same answer. The next receive or credit, and a credit's retry after a conflict
/// ([`Paykit::prepare_again`]), start from none.
#[derive(Default)]
pub(crate) struct MethodAnswers {
    /// Kept for a receive, not for a credit outside one: the proofs kept with no record yet
    /// are filed by the receive's passes ([`Paykit::waiting`]).
    in_receive: bool,
    /// By proof hash: what the method says of the settlement it names, "not now" included.
    settlements: std::collections::BTreeMap<[u8; 32], crate::rail::Settled>,
    /// By proof hash: whether the method confirms the payment.
    confirmed: std::collections::BTreeMap<[u8; 32], bool>,
    /// By proof hash and sender: whether the method states that sender paid, `None` when it
    /// can't say now.
    paid_by: std::collections::BTreeMap<([u8; 32], [u8; 32]), Option<bool>>,
    /// By settlement: who it stands for ([`Standing`]), cleared whenever this app opens a
    /// record.
    standing: std::collections::BTreeMap<SettlementId, Standing>,
    /// The retained receipts (`rc/`), read once ([`Paykit::retained_index`]), cleared with
    /// the standing and by every write of a retained receipt.
    retained: Option<Vec<crate::deletions::RetainedEntry>>,
    /// Whose each record held is, as the last pass for a standing opened them, for the
    /// credit's pause check after it ([`Paykit::refuse_credit_while_paused`]), cleared with
    /// the standing.
    counterparties: Option<RecordCounterparties>,
}

/// Every `payee_activity` record held, in the order the client lists them, with its
/// counterparty: `None` for one that doesn't open or bind, a delete among them, which may be
/// of any.
pub(crate) type RecordCounterparties = Vec<([u8; 32], Option<[u8; 32]>)>;

/// What this app's own payment method states of who paid a payment without a request it
/// confirms ([`Paykit::who_paid`]; Paykit spec 7.2, "What a payment method declares"; 8.4,
/// "Who paid").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WhoPaid {
    /// The method doesn't declare that it states who paid: the payer is unknown, and nothing
    /// is kept of the proof.
    NotDeclared,
    /// The method states that the proof's sender paid it: the proof may open its record and
    /// be credited.
    Sender,
    /// The method states that the sender didn't pay it: nothing is kept of the proof, with no
    /// notice.
    NotSender,
    /// The method can't say now: nothing is credited now, and it is asked again later.
    NotNow,
}

/// What a stored entry's proof of a payment without a request may do now
/// ([`Paykit::may_open`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoredOpening {
    /// It opens its record.
    Opens,
    /// It waits, placed again at a later receive.
    Waits,
    /// Nothing is kept of it: its note and entry are ended already, where the answer was
    /// learnt ([`Paykit::judge`]; Paykit spec 8.4, "Who paid").
    KeepsNothing,
}

/// Where a handle keeps the method's answers during a receive ([`MethodAnswers`]).
#[derive(Clone, Default)]
pub(crate) struct AnswersCell(std::sync::Arc<std::sync::Mutex<Option<MethodAnswers>>>);

impl AnswersCell {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<MethodAnswers>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The answer kept for the proof of the message hashed `message`, if answers are kept
    /// and it was asked.
    pub(crate) fn settlement(&self, message: &[u8; 32]) -> Option<crate::rail::Settled> {
        self.lock()
            .as_ref()
            .and_then(|a| a.settlements.get(message).cloned())
    }

    /// Keep `answer` for the proof of the message hashed `message`, while answers are kept.
    pub(crate) fn keep_settlement(&self, message: [u8; 32], answer: &crate::rail::Settled) {
        if let Some(a) = self.lock().as_mut() {
            a.settlements.insert(message, answer.clone());
        }
    }
}

/// Forgets the method's answers when it drops, as a receive ends, whether it returns or its
/// future is dropped midway.
pub(crate) struct AnswersGuard(AnswersCell);

impl Drop for AnswersGuard {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

/// The Payment Endpoint Identifier and `proof` object of a proof without a request; `None`
/// for another message.
pub(crate) fn unrequested_proof(
    stored: &StoredMessage,
) -> Option<&paykit_lib::bodies::PaymentProof> {
    match stored.body() {
        Body::PaymentProof(proof) if stored.message().refs.is_empty() => Some(proof),
        _ => None,
    }
}

/// How a held `payee_activity` record of Paykit's policy enters a settlement's standing,
/// before its value is read ([`Paykit::standing_with`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StandingEntry {
    /// Deleted: it credits no one.
    Skipped,
    /// A different write at its held version: counted for no one, whatever its value says,
    /// as by every reader of a record's value; the credit's own check decides on it.
    Disputed,
    /// A value this app can't open: its credit can't be told.
    Unknown,
    /// A value to read and bind.
    Read,
}

/// Whether `error`, met reading one record or retained receipt for a settlement's standing,
/// is that record's own: a refusal of it or of what it names (a parent request held flagged,
/// not taken or disputed), or a value that doesn't parse. Such a record says nothing of
/// who is credited, and its credit, where it is of the settlement, can't be told; any
/// other error, a store failure or an alarm among them, ends the read
/// ([`Paykit::standing_with`]).
pub(crate) fn says_nothing(error: &PaykitError) -> bool {
    matches!(error, PaykitError::Refused(_) | PaykitError::Lib(_))
}

fn standing_entry(different_write: bool, content: &RecordContent) -> StandingEntry {
    if different_write {
        return StandingEntry::Disputed;
    }
    match content {
        RecordContent::Deleted => StandingEntry::Skipped,
        RecordContent::Value(_) => StandingEntry::Read,
        _ => StandingEntry::Unknown,
    }
}

impl Paykit {
    /// Every proof of a payment without a request this app keeps for a record it holds
    /// nothing at, in the order its inbox accepted them (Paykit spec 8.4), with why each
    /// waits. A proof kept for a record that is open, or held but unreadable, is a later
    /// proof and isn't listed. Only an endpoint whose payment method states who paid
    /// ([`crate::rail::Rail::states_payer`]) leaves proofs to list: for any other, no proof
    /// of a payment without a request is kept (Paykit spec 8.4, "Who paid").
    ///
    /// The call asks the payment method about each proof, as a receive does. It writes
    /// nothing shared and keeps no proof. Locally it drops the markers of a proof's later
    /// write whose batch the client no longer keeps. A proof whose sender the method states
    /// didn't pay isn't listed, and its kept copy goes locally at once, with no notice
    /// (Paykit spec 8.4, "Who paid").
    ///
    /// # Errors
    ///
    /// A store failure, or an alarm met while the lists are read for a proof that goes. The
    /// method's errors aren't errors here: the proof shows [`ProofWait::MethodUnavailable`].
    pub async fn waiting_proofs(&mut self) -> Result<Vec<WaitingProof>> {
        let all = self.waiting().await?;
        let mut out = Vec::with_capacity(all.len());
        for one in all.iter().filter(|w| !w.held) {
            let Some(wait) = self.judge(one, &all).await? else {
                continue;
            };
            let Some(proof) = one.proof() else {
                continue;
            };
            out.push(WaitingProof {
                record: one.record,
                msg_id: one.stored.message().msg_id.clone(),
                sender: one.stored.sender(),
                endpoint: proof.payment_endpoint_identifier.clone(),
                amount: proof.amount.clone(),
                accepted_at_ms: one.order.0,
                wait,
            });
        }
        Ok(out)
    }

    /// Every proof waiting for its record ([`Waiting`]): kept before it (`pr/`), and stored
    /// entries' not placed (`se/`), whose record key, as the method reads the proof now,
    /// is the one it was kept for, each marked when the app holds that key
    /// ([`Waiting::held`]). Sorted by the order the inbox accepted them. A proof kept over a
    /// divergent record (`dw/`) isn't one until that record is gone
    /// ([`Paykit::file_proofs_of_gone_records`]).
    ///
    /// A proof whose method doesn't declare that it states who paid goes here, before the
    /// method is asked anything about it ([`Paykit::undeclared`]).
    ///
    /// In a receive, each proof kept with no record yet is filed first as the method now
    /// reads it (`Paykit::file_unnamed_proof`): one it names is judged under its record with
    /// the proofs kept there, so whichever pass judges first, a stored entry's placement or
    /// the opening of kept proofs, the earliest the inbox accepted is among them when the
    /// opener is chosen (Paykit spec 8.4, "Opened once verified"). Outside a receive nothing
    /// is filed: the method is asked again after each later receive.
    pub(crate) async fn waiting(&mut self) -> Result<Pending> {
        let file = self.with_answers(|a| a.in_receive).unwrap_or(false);
        let own = self.identity();
        let mut out = Vec::new();
        let mut unread = Unread::default();
        for (rest, kept) in self.local_scan::<KeptMessage>(key::KEPT_REPLIES).await? {
            let kept_key = format!("{}{rest}", key::KEPT_REPLIES);
            let Some(StateKey::KeptReply { record, .. }) = StateKey::parse(kept_key.as_bytes())
            else {
                return Err(PaykitError::corrupt());
            };
            let stored = kept.stored(&own)?;
            if self.undeclared(&kept_key, &stored).await? {
                continue;
            }
            let (kept_key, record) = if file && crate::receive::no_record_yet(&record) {
                match Box::pin(self.file_unnamed_proof(&kept_key, &kept, &stored)).await? {
                    crate::receive::Filed::Under(filed, record) => (filed, record),
                    crate::receive::Filed::Gone => continue,
                    crate::receive::Filed::NotNow => (kept_key, record),
                }
            } else {
                (kept_key, record)
            };
            if let Some(one) = self
                .waiting_one(
                    Some(kept_key),
                    stored,
                    kept.order()?,
                    Some(record),
                    &mut unread,
                )
                .await?
            {
                out.push(one);
            }
        }
        for (rest, crate::stored::BoundNote { note, message }) in
            self.local_scan(key::STORED_NOTES).await?
        {
            let note_key = format!("{}{rest}", key::STORED_NOTES);
            if note.placed || self.undeclared(&note_key, &message).await? {
                continue;
            }
            if let Some(mut one) = self
                .waiting_one(None, message, note.message.order()?, None, &mut unread)
                .await?
            {
                one.note_key = Some(note_key);
                out.push(one);
            }
        }
        out.sort_by(|a, b| {
            (a.order, &a.stored.message().msg_id).cmp(&(b.order, &b.stored.message().msg_id))
        });
        Ok(Pending {
            proofs: out,
            seen: unread.seen,
            unnamed_kept: unread.unnamed_kept,
        })
    }

    /// Whether nothing is kept of `stored`, kept at `at`, because the payment method of its
    /// endpoint doesn't declare that it states who paid: it goes at once, before the method is
    /// asked anything about it (Paykit spec 8.4, "Who paid"), unless a batch of its write is
    /// still kept ([`Paykit::keep_nothing_of`]).
    pub(crate) async fn undeclared(&mut self, at: &str, stored: &StoredMessage) -> Result<bool> {
        let declared = unrequested_proof(stored)
            .is_none_or(|proof| self.states_payer(&proof.payment_endpoint_identifier));
        Ok(!declared && self.keep_nothing_of(at, stored).await?)
    }

    /// Keep nothing of `stored`, a proof kept at `at`, with no notice (Paykit spec 8.4, "Who
    /// paid"): a kept copy (`pr/`, `dw/`) is retired, and a stored entry's note (`se/`) ended
    /// with its entry, as its placement ends it ([`Paykit::end_stored_note`]). `false`, with
    /// nothing done, while the client keeps a batch of its write, which may still apply
    /// (Paykit spec 8.1, "Kept batch"). A stored entry's step was refused with all its effects,
    /// so what its proof says of the list it names is told first, whichever call ends it
    /// ([`Paykit::note_kept_proof`]; Paykit spec 8.4, "Who paid"; 9).
    async fn keep_nothing_of(&mut self, at: &str, stored: &StoredMessage) -> Result<bool> {
        if !at.starts_with(key::STORED_NOTES) {
            let ended = self
                .end_kept_copy(at, stored, crate::stored::KeptEnd::Retired)
                .await?;
            return Ok(ended != crate::stored::Ended::Waits);
        }
        if self.held_write_kept(stored).await? {
            return Ok(false);
        }
        if let Some(note) = self.local_get::<crate::stored::StoredNote>(at).await? {
            if !note.placed {
                Box::pin(self.note_kept_proof(stored)).await?;
            }
            self.end_stored_note(at, note).await?;
        }
        Ok(true)
    }

    /// `stored` as a [`Waiting`] proof, noted in `unread` ([`Unread`]) when it is a proof of
    /// a payment without a request (Paykit spec 8.4, "Opened once verified").
    async fn waiting_one(
        &self,
        kept_key: Option<String>,
        stored: StoredMessage,
        order: KeptOrder,
        kept_for: Option<[u8; 32]>,
        unread: &mut Unread,
    ) -> Result<Option<Waiting>> {
        let Unread { seen, unnamed_kept } = unread;
        if !crate::receive::is_unrequested_proof(&stored) {
            return Ok(None);
        }
        seen.push(stored.clone());
        // A proof kept with no record yet may be of any settlement until it is filed under
        // its record (`Paykit::open_waiting_proofs`), whatever the method says of it now
        // (Paykit spec 8.4, "Opened once verified").
        if kept_for.is_some_and(|kept| crate::receive::no_record_yet(&kept)) {
            return Ok(None);
        }
        let named = unrequested_proof(&stored).and_then(|proof| {
            let settlement = self
                .settlement_answer_of(&stored, &proof.payment_endpoint_identifier, &proof.proof)
                .id()?;
            let endpoint = &proof.payment_endpoint_identifier;
            let target = ActivityTarget::payment_received(endpoint, settlement.clone());
            Some((target, settlement))
        });
        let Some((target, settlement)) = named else {
            unnamed_kept.push((stored, kept_for));
            return Ok(None);
        };
        let record = self.activity_key(&target)?;
        if kept_for.is_some_and(|kept| kept != record) {
            return Ok(None);
        }
        let held = self.app.shared_record(&record).await?;
        let held = crate::receive::holds_activity(held.as_ref());
        Ok(Some(Waiting {
            kept_key,
            note_key: None,
            stored,
            order,
            record,
            target,
            settlement,
            held,
        }))
    }

    /// Whether `activity`, a payee's record, is of `settlement`: the settlement it names
    /// itself (Paykit wire 5.3, Settlement credited), or the one this app's own payment
    /// method names for its proof. Where the two differ it is of both, so neither is credited
    /// again. A method that names none, or can't say now, adds nothing.
    pub(crate) fn of_settlement(
        &self,
        activity: &paykit_lib::records::ActivityRecord,
        settlement: &SettlementId,
    ) -> bool {
        let named = activity.settlement.as_ref().and_then(|named| named.id());
        named == Some(settlement)
            || activity.proof.as_ref().is_some_and(|stored| {
                let Body::PaymentProof(proof) = stored.body() else {
                    return false;
                };
                self.settlement_answer_of(stored, &proof.payment_endpoint_identifier, &proof.proof)
                    == crate::rail::Settled::Named(settlement.clone())
            })
    }

    /// Who `settlement` is credited to ([`Standing`]): the one answer every credit
    /// ([`Paykit::confirm_payment`]) asks (Paykit spec 6, "Verified receipts"; 8.1 step 4),
    /// on `index`, the retained receipts already read, so a credit that reads them for its
    /// own occurrence too reads them once. Read from this app's copy of the
    /// `payee_activity` records and the verified receipts it retained (`rc/`), read only,
    /// which stand for a record a provider loss or a restore took from the copy.
    ///
    /// A record credits the settlement when it holds a verified receipt
    /// ([`Paykit::verified_credit`]) and is of the settlement ([`Paykit::of_settlement`]),
    /// marked or not; so does a retained receipt. The settlement's mark is the credit's own
    /// check ([`Paykit::settlement_credit`]). A record holding a different write at its held
    /// version is counted for no one, as by every other reader of a record's value, and
    /// listed for the credit's check. Kept for the rest of the receive, until a writer
    /// forgets it ([`Paykit::standing_changed`]), with whose each record is
    /// ([`Paykit::kept_counterparties`]).
    pub(crate) async fn standing_with(
        &self,
        settlement: &SettlementId,
        index: &[crate::deletions::RetainedEntry],
    ) -> Result<Standing> {
        if let Some(Some(known)) = self.with_answers(|a| a.standing.get(settlement).cloned()) {
            return Ok(known);
        }
        let mut standing = Standing::default();
        let mut counterparties = RecordCounterparties::new();
        for held in self
            .app
            .records_of(paykit_lib::collections::Collection::PayeeActivity.name())
            .await?
        {
            // Opened once, for the standing and for the pause check after it, which takes
            // the counterparty of a disputed record too.
            let opened = match self.bound_payee_record(&held) {
                Err(error) if !says_nothing(&error) => return Err(error),
                opened => opened.ok(),
            };
            let counterparty = opened.as_ref().map(|(_, bound)| bound.counterparty);
            counterparties.push((held.key, counterparty));
            if paykit_lib::collections::Collection::PayeeActivity
                .policy_label(&held.policy)
                .is_none()
            {
                continue;
            }
            match standing_entry(held.different_write_at_held_version, &held.content) {
                // A deleted record decides nothing: a receipt retained of it stands for it.
                StandingEntry::Skipped => continue,
                StandingEntry::Disputed => {
                    standing.disputed.push(held.key);
                    continue;
                }
                StandingEntry::Unknown => {
                    standing.unknown.push(held.key);
                    continue;
                }
                StandingEntry::Read => {}
            }
            let Some((target, bound)) = opened else {
                standing.unknown.push(held.key);
                continue;
            };
            // The settlement is matched first: a record of another settlement is never
            // checked for a credit, so nothing of its own, such as a parent request held
            // flagged, reaches this settlement's answer. One without a receipt credits
            // nothing.
            if bound.receipt.is_none() || !self.of_settlement(&bound, settlement) {
                continue;
            }
            match self.verified_credit(&target, &bound).await {
                Ok(crate::receipts::ReceiptBinding::Verified) => {
                    standing.credited.push((held.key, bound.counterparty));
                }
                Ok(crate::receipts::ReceiptBinding::MissingRequest) => {
                    standing.unknown.push(held.key);
                }
                Ok(crate::receipts::ReceiptBinding::Invalid) => {}
                Err(error) if says_nothing(&error) => standing.unknown.push(held.key),
                Err(error) => return Err(error),
            }
        }
        // A retained receipt is matched to the settlement before it is checked, as a live
        // record; one whose own check is refused says nothing.
        for entry in index.iter() {
            if !self.of_settlement(&entry.activity, settlement) {
                continue;
            }
            let Some(status) = self.retained_status(entry, says_nothing).await? else {
                continue;
            };
            let record = entry.record();
            match status {
                crate::receipts::ReceiptBinding::Verified => {
                    standing.add_credit(record, entry.activity.counterparty);
                }
                crate::receipts::ReceiptBinding::MissingRequest => {
                    standing.retained_unknown.push(record);
                }
                crate::receipts::ReceiptBinding::Invalid => {}
            }
        }
        self.with_answers(|a| {
            a.standing.insert(settlement.clone(), standing.clone());
            a.counterparties = Some(counterparties);
        });
        Ok(standing)
    }

    /// Start a credit attempt from nothing: every answer of the method, the standing and the
    /// retained receipts kept so far go. They belong to one prepared attempt, so a retry of
    /// a credit after a conflict asks again and never credits on an answer the method has
    /// since changed (Paykit spec 8.4, "Who paid"). Called where each attempt begins.
    pub(crate) fn prepare_again(&self) {
        self.with_answers(|a| {
            *a = MethodAnswers {
                in_receive: a.in_receive,
                ..MethodAnswers::default()
            }
        });
    }

    /// Forget every settlement's standing kept for this receive: a `payee_activity` record,
    /// so a credit, may have changed. Called by the writers, never by a reader: a batch this
    /// app submits ([`Paykit::submit`], which every write of a payee record goes through,
    /// openings, placements, kept replies and credits alike), answered or not, as a refused
    /// write is followed by a read of the record; and the receive's read, which imports the
    /// records other own apps wrote and sends again the batches the client keeps.
    pub(crate) fn standing_changed(&self) {
        self.with_answers(|a| {
            a.standing.clear();
            a.retained = None;
            a.counterparties = None;
        });
    }

    /// What the method says of the settlement `stored`'s proof, `proof` on `endpoint`,
    /// names ([`crate::Rail::settlement_answer`]), asked once per receive or credit
    /// ([`MethodAnswers`]): every judgement, placement and credit in it acts on one answer
    /// per proof, "not now" included, which is asked again at the next receive or credit
    /// (Paykit spec 8.4, "Opened once verified"; Paykit wire 1.5).
    pub(crate) fn settlement_answer_of(
        &self,
        stored: &StoredMessage,
        endpoint: &PaymentEndpointIdentifier,
        proof: &serde_json::Map<String, serde_json::Value>,
    ) -> crate::rail::Settled {
        let hash = stored.hash();
        if let Some(Some(known)) = self.with_answers(|a| a.settlements.get(&hash).cloned()) {
            return known;
        }
        let answer = crate::rail::settled(&*self.rail, endpoint, proof);
        self.with_answers(|a| a.settlements.insert(hash, answer.clone()));
        answer
    }

    /// Run `f` on the method's answers kept for this receive, if one is under way.
    fn with_answers<T>(&self, f: impl FnOnce(&mut MethodAnswers) -> T) -> Option<T> {
        self.method_answers.lock().as_mut().map(f)
    }

    /// Whether the method confirms the payment of `one`'s proof (`Rail::verify`), asked
    /// once per receive.
    async fn confirms(
        &self,
        one: &Waiting,
        check: ProofCheck,
    ) -> std::result::Result<bool, crate::rail::RailError> {
        let hash = one.stored.hash();
        if let Some(Some(known)) = self.with_answers(|a| a.confirmed.get(&hash).copied()) {
            return Ok(known);
        }
        let confirmed = self.rail.verify(check).await?.is_some();
        self.with_answers(|a| a.confirmed.insert(hash, confirmed));
        Ok(confirmed)
    }

    /// Whether this app's own payment method states who paid a payment to `endpoint`
    /// ([`crate::rail::Rail::states_payer`]): the first part of
    /// [`Paykit::who_paid`]'s answer. It is decided first, before a record is looked up, a
    /// block judged or the method asked anything, so the receive step, a stored entry's
    /// placement and a credit read it before the rest (Paykit spec 8.4, "Who paid").
    pub(crate) fn states_payer(&self, endpoint: &PaymentEndpointIdentifier) -> bool {
        self.rail.states_payer(endpoint)
    }

    /// What this app's own payment method states of who paid the payment of `stored`'s
    /// proof, checked as `check`, for `sender`, once the method confirms that payment
    /// ([`WhoPaid`]; Paykit spec 7.2, "What a payment method declares"; 8.4, "Who paid").
    /// Every place that keeps, opens, credits, marks, receipts or tells of a proof of a
    /// payment without a request goes by this answer. A method that doesn't declare it is
    /// asked nothing; one that does is asked once per proof and sender in a receive or a
    /// credit ([`MethodAnswers`]), an answer it can't give now kept for the rest of it too,
    /// and asked again at the next.
    pub(crate) async fn who_paid(
        &self,
        stored: &StoredMessage,
        check: ProofCheck,
        sender: [u8; 32],
    ) -> WhoPaid {
        if !self.states_payer(&check.endpoint_id) {
            return WhoPaid::NotDeclared;
        }
        let at = (stored.hash(), sender);
        let paid = match self.with_answers(|a| a.paid_by.get(&at).copied()) {
            Some(Some(known)) => known,
            _ => {
                let paid = self.rail.paid_by(check, sender).await.ok();
                self.with_answers(|a| a.paid_by.insert(at, paid));
                paid
            }
        };
        let Some(paid) = paid else {
            return WhoPaid::NotNow;
        };
        if paid {
            WhoPaid::Sender
        } else {
            WhoPaid::NotSender
        }
    }

    /// Begin keeping the method's answers for one receive ([`MethodAnswers`]), or for one
    /// credit outside a receive when `in_receive` is false, until the returned guard drops:
    /// otherwise the method is asked each time.
    pub(crate) fn begin_method_answers(&self, in_receive: bool) -> AnswersGuard {
        *self.method_answers.lock() = Some(MethodAnswers {
            in_receive,
            ..MethodAnswers::default()
        });
        AnswersGuard(self.method_answers.clone())
    }

    /// [`Paykit::begin_method_answers`] for the passes after a read ([`Paykit::after_read`]),
    /// as in a receive: `None` when answers are kept already, as by the receive that made the
    /// read, whose guard then keeps them.
    pub(crate) fn begin_read_answers(&self) -> Option<AnswersGuard> {
        if self.method_answers.lock().is_some() {
            return None;
        }
        Some(self.begin_method_answers(true))
    }

    /// [`Paykit::begin_method_answers`] for one credit outside a receive
    /// ([`Paykit::confirm_payment`], [`Paykit::verify_payment`]), so the call reads the
    /// settlement's standing and the retained receipts once and asks the method once per
    /// proof. `None` inside a receive, whose guard keeps them already.
    pub(crate) fn begin_call_answers(&self) -> Option<AnswersGuard> {
        if self.method_answers.lock().is_some() {
            return None;
        }
        Some(self.begin_method_answers(false))
    }

    /// Whose each record held is, if the standing of this credit attempt opened them and no
    /// record may have changed since.
    pub(crate) fn kept_counterparties(&self) -> Option<RecordCounterparties> {
        self.with_answers(|a| a.counterparties.clone()).flatten()
    }

    /// The retained receipts kept for this receive or call, if read already.
    pub(crate) fn kept_retained(&self) -> Option<Vec<crate::deletions::RetainedEntry>> {
        self.with_answers(|a| a.retained.clone()).flatten()
    }

    /// Keep `index`, the retained receipts just read, for this receive or call.
    pub(crate) fn keep_retained(&self, index: &[crate::deletions::RetainedEntry]) {
        self.with_answers(|a| a.retained = Some(index.to_vec()));
    }

    /// Whether `one` is past its 30 days with the copy of the payee side listed: it is given
    /// up, so no batch opens its record with it any more (Paykit spec 8.1, "Kept batch";
    /// 8.4).
    pub(crate) async fn past_its_window(&self, one: &Waiting) -> Result<bool> {
        Ok(crate::stored::past_window(one.order.0, self.service_time())
            && !self.side_unlisted(crate::hold::RecordSide::Payee).await?)
    }

    /// Whether the app's copy of the lists shows `sender` blocked or flagged, or isn't known
    /// (Paykit spec 8.4, "Opened once verified"; Paykit wire 4.1). An app that doesn't read
    /// the lists holds no one. As for the spam rule, a block or unblock of `sender` this app
    /// wrote counts once the lists show it, not before (Paykit spec 8.1, "How fresh the deny
    /// list is"): while one is kept (`bk/`), the sender is held, an unblock included.
    async fn opening_held_for(&self, sender: &[u8; 32]) -> Result<bool> {
        if self
            .local_get::<crate::state::OwnBlockMark>(&key::own_block(sender))
            .await?
            .is_some()
        {
            return Ok(true);
        }
        if self.sends_held(sender).await? {
            return Ok(true);
        }
        // The spam rule, as for a stored request ([`Paykit::lists_hold_of`]).
        Ok(!matches!(
            self.lists_hold_of(sender).await?,
            crate::receive::SenderHold::Admitted
        ))
    }

    /// What the method says of `one`'s proof, apart from what else holds its opening: `None`
    /// when it doesn't declare that it states who paid, or confirms the payment and states
    /// that the proof's sender didn't pay it (Paykit spec 8.4, "Who paid"). A method that
    /// doesn't declare it isn't asked to verify the payment either.
    async fn method_says(&self, one: &Waiting) -> Result<Option<ProofWait>> {
        if one
            .proof()
            .is_some_and(|proof| !self.states_payer(&proof.payment_endpoint_identifier))
        {
            return Ok(None);
        }
        let offered = match one.proof() {
            Some(proof) => self.list_offer_of(&one.stored, proof).await?,
            None => OfferNamed::None,
        };
        let Some(check) = one.check(self.identity(), &offered) else {
            return Ok(Some(ProofWait::NotConfirmed));
        };
        match self.confirms(one, check.clone()).await {
            Ok(true) => {}
            Ok(false) => return Ok(Some(ProofWait::NotConfirmed)),
            Err(_) => return Ok(Some(ProofWait::MethodUnavailable)),
        }
        // Who paid: one of the method's three answers for a payment it confirms.
        Ok(
            match self.who_paid(&one.stored, check, one.stored.sender()).await {
                // A payload or version of this app's own list that it didn't offer the sender
                // opens nothing. The proof stays kept, since the counter this app knows may be
                // behind after a restore (Paykit spec 8.4, "Only what it offered").
                WhoPaid::Sender if offered == OfferNamed::NotOffered => {
                    Some(ProofWait::NotConfirmed)
                }
                WhoPaid::Sender => Some(ProofWait::Opens),
                WhoPaid::NotNow => Some(ProofWait::MethodUnavailable),
                WhoPaid::NotDeclared | WhoPaid::NotSender => None,
            },
        )
    }

    /// Whether nothing is kept of `proof`, kept over a divergent record (`dw/`), since the
    /// method rules its sender out ([`Paykit::method_says`]; Paykit spec 8.4, "Who paid"). It
    /// goes at once, with no notice, whatever the record shows, unless a batch of its write is
    /// still kept.
    pub(crate) async fn keeps_nothing_kept_over(&mut self, proof: &Waiting) -> Result<bool> {
        if self.held_write_kept(&proof.stored).await? || self.method_says(proof).await?.is_some() {
            return Ok(false);
        }
        match &proof.kept_key {
            Some(kept_key) => self.keep_nothing_of(kept_key, &proof.stored).await,
            None => Ok(false),
        }
    }

    /// Why `one` waits, or that it may open its record now, judged anew; `None` when the
    /// method rules its sender out ([`Paykit::method_says`]), so the app keeps nothing of it
    /// (Paykit spec 8.4, "Who paid"). That is decided first, whatever else holds the opening:
    /// left for later, such a proof would stay kept for as long as another's opening is
    /// pending, its sender is blocked or its record doesn't read, and be told as given up at
    /// its 30 days. On `None` it is ended at once, whichever call learns the answer
    /// ([`Paykit::keep_nothing_of`]): left until the next receive, a kept copy could take a
    /// place among the kept replies, or be dropped from it as a message never processed, a
    /// re-send asked; either would come back as waiting while the method can't say again.
    /// Locally it also drops the marker of a batch the client applied or dropped. It writes
    /// nothing shared.
    pub(crate) async fn judge(
        &mut self,
        one: &Waiting,
        all: &Pending,
    ) -> Result<Option<ProofWait>> {
        // A batch that opens the record with this very proof may still apply: the method is
        // asked neither to verify it nor who paid meanwhile, as that could change nothing.
        if self.held_write_kept(&one.stored).await? {
            return Ok(Some(ProofWait::OpeningPending));
        }
        let Some(wait) = self.method_says(one).await? else {
            if let Some(at) = one.kept_key.as_deref().or(one.note_key.as_deref()) {
                self.keep_nothing_of(at, &one.stored).await?;
            }
            return Ok(None);
        };
        // A batch that opens a record of the settlement, kept by the client, decides before
        // any other opening, whichever proof it opens it with: that proof's own later write or
        // a receipt's that carries it. A marker of a batch the client applied or dropped goes
        // here (Paykit spec 8.4).
        if self.opening_kept(&one.settlement, all).await? {
            return Ok(Some(ProofWait::OpeningPending));
        }
        if self.opening_held_for(&one.stored.sender()).await? {
            return Ok(Some(ProofWait::SenderHeld));
        }
        Ok(Some(wait))
    }

    /// The records of `settlement` on every endpoint a kept proof in `all` names, from the
    /// settlement alone: no answer of the method is asked again, so a proof whose settlement
    /// it can't say now still has its record found (Paykit wire 1.5).
    fn settlement_records(
        &self,
        all: &Pending,
        settlement: &SettlementId,
    ) -> Result<std::collections::BTreeSet<[u8; 32]>> {
        let mut records = std::collections::BTreeSet::new();
        for stored in &all.seen {
            let Body::PaymentProof(proof) = stored.body() else {
                continue;
            };
            records.insert(self.activity_key(&ActivityTarget::payment_received(
                &proof.payment_endpoint_identifier,
                settlement.clone(),
            ))?);
        }
        Ok(records)
    }

    /// Whether the client keeps a batch that opens a record of `settlement` with one of the
    /// proofs waiting in `all`, whatever its endpoint: that proof's own later write (`hw/`) or
    /// a receipt's (`ob/`, [`Paykit::held_write_kept`]). A proof the method names no
    /// settlement for now counts too, with no answer of the method asked, as its batch may
    /// still apply: one kept under a record key by that key, when it is a record of the
    /// settlement, and a stored entry's, whose record isn't known, for every settlement. Both
    /// families go through this one rule (Paykit spec 8.1, "Kept batch"; 8.4, "Who paid").
    pub(crate) async fn opening_kept(
        &mut self,
        settlement: &SettlementId,
        all: &Pending,
    ) -> Result<bool> {
        for one in all.iter().filter(|w| w.settlement == *settlement) {
            if self.held_write_kept(&one.stored).await? {
                return Ok(true);
            }
        }
        if all.unnamed_kept.is_empty() {
            return Ok(false);
        }
        let records = self.settlement_records(all, settlement)?;
        for (stored, record) in &all.unnamed_kept {
            if record.is_none_or(|record| records.contains(&record))
                && self.held_write_kept(stored).await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Open each record whose earliest waiting proof may open it, with that proof alone, and
    /// keep nothing of a proof whose sender the method states didn't pay, wherever it is kept
    /// and whatever holds its opening (Paykit spec 8.4).
    /// Run after each receive's read, never before it: a proof opens only under the lists
    /// that read left, so a block or flag told by the read, or a copy it marks behind, holds
    /// the opening (Paykit spec 8.4, "Opened once verified": the app "asks the method again
    /// after each later receive"). It runs before the kept replies are placed, so a record
    /// opened here takes the later proofs kept for it in the same pass, and before the pool
    /// of kept replies is brought back within its bounds. A stored entry's proof is opened
    /// by its own placement (`stored.rs`), through [`Paykit::may_open`]. A proof past its 30
    /// days is never opened (Paykit spec 8.1, 8.4).
    pub(crate) async fn open_waiting_proofs(&mut self) -> Result<()> {
        // The proofs kept with no record yet the method now names are filed under their
        // records by this scan, if no earlier pass of the receive filed them, so the
        // earliest of a record is among those judged for it.
        let all = self.waiting().await?;
        // A proof isn't judged on a copy of the lists behind them: one read comes first.
        self.read_lists_if_behind(!all.is_empty()).await?;
        // One record of a settlement opens per pass: the others are judged against it at the
        // next.
        let mut decided = std::collections::BTreeSet::new();
        for one in all.iter() {
            // Every proof is judged, one that can't open now too: nothing is kept of it if
            // its sender didn't pay (Paykit spec 8.4, "Who paid").
            let wait = self.judge(one, &all).await?;
            if one.held || decided.contains(&one.settlement) {
                continue;
            }
            match wait {
                Some(ProofWait::Opens) => {
                    // A proof past its 30 days is given up, not opened (Paykit spec 8.1).
                    if self.past_its_window(one).await? {
                        continue;
                    }
                    // A stored entry's proof is opened by its own placement: nothing is
                    // sent here, so another record of the settlement may still open.
                    let Some(kept_key) = &one.kept_key else {
                        continue;
                    };
                    // The settlement is decided for this pass only once an opening of it
                    // is placed: one refused, or one that only waits, leaves the next record
                    // of the settlement to be judged.
                    if decides_settlement(self.open_alone(one, kept_key).await?) {
                        decided.insert(one.settlement.clone());
                    }
                }
                Some(ProofWait::OpeningPending) => {
                    decided.insert(one.settlement.clone());
                }
                Some(
                    ProofWait::NotConfirmed | ProofWait::MethodUnavailable | ProofWait::SenderHeld,
                ) => {}
                // The method states that its sender didn't pay, or doesn't state who paid:
                // `judge` kept nothing of it (Paykit spec 8.4, "Who paid").
                None => {}
            }
        }
        Ok(())
    }

    /// Open the record `record`, which isn't open, with its earliest waiting proof that may
    /// open it, the proof alone ([`Paykit::verify_payment`]): whether its write applied.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] when no proof waits for it; a store or client failure.
    pub(crate) async fn open_waiting_at(&mut self, record: &[u8; 32]) -> Result<bool> {
        match self.opening_for(record).await? {
            Some(one) => match &one.kept_key {
                Some(kept_key) => {
                    Ok(self.open_alone(&one, kept_key).await? == crate::stored::Placed::Done)
                }
                // A stored entry's proof is opened by its own placement, at the next receive.
                None => Ok(false),
            },
            None => Ok(false),
        }
    }

    /// Open `one`'s record with its proof alone, by a write at version 0 that deletes the
    /// kept copy in the same commit (Paykit spec 6, First creation).
    pub(crate) async fn open_alone(
        &mut self,
        one: &Waiting,
        kept_key: &str,
    ) -> Result<crate::stored::Placed> {
        let mut tx = Tx::default();
        tx.delete(kept_key);
        Box::pin(self.place_note(
            &one.target,
            Role::Proof,
            true,
            one.stored.clone(),
            one.order,
            tx,
        ))
        .await
    }

    /// What `stored`, a stored entry's proof of a payment without a request, may do now
    /// ([`StoredOpening`]): open its record, when it may and no proof the inbox accepted
    /// earlier for that record may; wait; or keep nothing, when [`Paykit::judge`] keeps
    /// nothing of it and has ended its note, whatever another sender's proof claims and
    /// whether or not its record is open (Paykit spec 8.1, "Stored entries"; 8.4, "Who
    /// paid"). An earlier proof judged here may have its own note ended too: the placement
    /// skips a note gone since its scan.
    pub(crate) async fn may_open(&mut self, stored: &StoredMessage) -> Result<StoredOpening> {
        let all = self.waiting().await?;
        let msg_id = &stored.message().msg_id;
        let Some(index) = all.iter().position(|w| {
            w.kept_key.is_none()
                && &w.stored.message().msg_id == msg_id
                && w.stored.sender() == stored.sender()
        }) else {
            return Ok(StoredOpening::Waits);
        };
        let own = &all[index];
        match self.judge(own, &all).await? {
            None => return Ok(StoredOpening::KeepsNothing),
            // A proof past its 30 days is given up, not opened (Paykit spec 8.1).
            Some(ProofWait::Opens) if !own.held && !self.past_its_window(own).await? => {}
            Some(
                ProofWait::Opens
                | ProofWait::OpeningPending
                | ProofWait::NotConfirmed
                | ProofWait::MethodUnavailable
                | ProofWait::SenderHeld,
            ) => return Ok(StoredOpening::Waits),
        }
        for one in all.iter().take(index).filter(|w| w.record == own.record) {
            match self.judge(one, &all).await? {
                Some(ProofWait::Opens) if self.past_its_window(one).await? => {}
                Some(ProofWait::Opens | ProofWait::OpeningPending) => {
                    return Ok(StoredOpening::Waits)
                }
                Some(
                    ProofWait::NotConfirmed | ProofWait::MethodUnavailable | ProofWait::SenderHeld,
                )
                | None => {}
            }
        }
        Ok(StoredOpening::Opens)
    }

    /// The earliest proof waiting for `record` that may open it now, with every proof
    /// waiting ([`Paykit::confirm_payment`] on a record not open yet); `None` while none may.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] when no proof waits for it; a store failure.
    pub(crate) async fn opening_for(&mut self, record: &[u8; 32]) -> Result<Option<Waiting>> {
        let all = self.waiting().await?;
        let mut waits = false;
        for one in all.iter().filter(|w| w.record == *record && !w.held) {
            match self.judge(one, &all).await? {
                // A proof past its 30 days is given up, not opened (Paykit spec 8.1).
                Some(ProofWait::Opens) if self.past_its_window(one).await? => {}
                Some(ProofWait::Opens) => return Ok(Some(one.clone())),
                Some(ProofWait::OpeningPending) => return Ok(None),
                Some(
                    ProofWait::NotConfirmed | ProofWait::MethodUnavailable | ProofWait::SenderHeld,
                ) => waits = true,
                // Kept nothing of by `judge`, as this call learnt it: the record still
                // waits, for this call, as it did when the call began (Paykit spec 8.4,
                // "Who paid").
                None => waits = true,
            }
        }
        if waits {
            Ok(None)
        } else {
            Err(Refusal::NotFound.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{standing_entry, RecordContent, StandingEntry};

    #[test]
    fn test_settlement_standing_different_write_credits_no_one() {
        use pubky_dispatch_client::app::Unopened;
        // A record holding a different write at its held version is counted for no one,
        // whatever its value or a delete says (Paykit spec 6; Dispatch spec 8.2).
        for content in [
            RecordContent::Value(b"{}".to_vec()),
            RecordContent::Deleted,
            RecordContent::Unreadable(Unopened::Refused),
        ] {
            assert_eq!(standing_entry(true, &content), StandingEntry::Disputed);
        }
    }

    #[test]
    fn test_settlement_standing_entry_without_a_different_write() {
        use pubky_dispatch_client::app::Unopened;
        assert_eq!(
            standing_entry(false, &RecordContent::Value(b"{}".to_vec())),
            StandingEntry::Read
        );
        assert_eq!(
            standing_entry(false, &RecordContent::Deleted),
            StandingEntry::Skipped
        );
        assert_eq!(
            standing_entry(false, &RecordContent::Unreadable(Unopened::Refused)),
            StandingEntry::Unknown
        );
    }

    #[tokio::test]
    async fn test_settlement_standing_forgets_whose_its_records_are_with_itself() {
        // Whose each record is serves the pause check of the same attempt only: what forgets
        // a standing forgets it too, a record that may have changed as well as a new attempt
        // (Paykit spec 8.1 step 4).
        use crate::Paykit;
        let dispatches = crate::testkit::Dispatches::new();
        let selling = crate::AppScopes::new().request().build().unwrap();
        let shop = dispatches.join(&dispatches.bob, "shop", selling).await;
        let settlement = super::SettlementId::new(vec![7; 32]).unwrap();
        let _answers = shop.begin_call_answers();
        for forget in [Paykit::standing_changed, Paykit::prepare_again] {
            assert_eq!(shop.kept_counterparties(), None);
            shop.standing_with(&settlement, &[]).await.unwrap();
            assert_eq!(shop.kept_counterparties(), Some(Vec::new()));
            forget(&shop);
        }
        assert_eq!(shop.kept_counterparties(), None);
    }

    #[test]
    fn test_settlement_standing_credit_at_one_key_counts_each_sender() {
        let (record, alice, carol) = ([1; 32], [0xa; 32], [0xc; 32]);
        let mut standing = super::Standing {
            credited: vec![(record, carol)],
            ..Default::default()
        };
        // The same credit again adds nothing.
        standing.add_credit(record, carol);
        assert_eq!(standing.credited, vec![(record, carol)]);
        // A retained receipt naming alice at carol's key is a credit of its own: carol's
        // record there is credited to another sender too.
        standing.add_credit(record, alice);
        assert_eq!(standing.credited, vec![(record, carol), (record, alice)]);
    }

    #[test]
    fn test_settlement_standing_verdict_elsewhere_is_another_record() {
        let (record, other) = ([1; 32], [2; 32]);
        let carol = [0xc; 32];
        // Credited at the record's own key: not elsewhere.
        let standing = super::Standing {
            credited: vec![(record, carol)],
            ..Default::default()
        };
        assert!(!standing.verdict(&record).credited_elsewhere);
        // Credited on another record: elsewhere, whoever it names.
        let standing = super::Standing {
            credited: vec![(other, carol)],
            ..Default::default()
        };
        assert!(standing.verdict(&record).credited_elsewhere);
    }

    #[test]
    fn test_waiting_proofs_only_a_placed_opening_decides_its_settlement() {
        use crate::stored::Placed;
        assert!(super::decides_settlement(Placed::Done));
        // Refused, or only waiting with nothing sent: the next record is judged.
        assert!(!super::decides_settlement(Placed::Not));
        assert!(!super::decides_settlement(Placed::Waits));
    }
}
