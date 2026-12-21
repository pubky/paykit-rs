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
//! - the payment method confirms its payment;
//! - the app's copy of the lists shows its sender neither blocked nor flagged;
//! - its sender is settled: either the method states that this sender paid
//!   ([`crate::rail::Rail::paid_by`]), or the user picked this proof
//!   ([`Paykit::pick_payer`]) and the method states no other sender of that settlement paid.
//!
//! Each try judges again, so a proof that may not open doesn't hold up another payer's.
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

use paykit_lib::derive::natural_key;
use paykit_lib::records::StoredMessage;
use paykit_lib::{Body, PaymentAmount, PaymentEndpointIdentifier};
use pubky_dispatch_client::app::{RecordContent, UserConfirmed};
use pubky_dispatch_core::enc::serde_b64;
use serde::{Deserialize, Serialize};

use crate::activity::{ActivityTarget, Role};
use crate::error::{PaykitError, Result};
use crate::paykit::Paykit;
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
    /// settlement. [`Paykit::verify_payment`], [`Paykit::confirm_payment`] and
    /// [`Paykit::pick_payer`] take it.
    pub record: [u8; 32],
    /// The proof's message ID. [`Paykit::pick_payer`] takes it, with `sender`: each sender
    /// chooses its own message IDs, so one names a proof only with its sender.
    pub msg_id: String,
    /// The identity that sent the proof: the one claiming to have paid.
    /// [`Paykit::pick_payer`] takes it.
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
    /// The payment method doesn't confirm the payment. It is asked again after each
    /// receive.
    NotConfirmed,
    /// The payment method can't answer now. It is asked again after each receive.
    MethodUnavailable,
    /// The app's copy of the lists shows the sender blocked or flagged, or isn't known yet.
    /// The proof is judged again once that copy no longer shows it so.
    SenderHeld,
    /// The method confirms the payment but doesn't state who paid it. The user picks one of
    /// `senders`, every sender whose kept proof claims this settlement
    /// ([`Paykit::pick_payer`]). Nothing is credited automatically, even with one sender.
    PayerToPick {
        /// The senders whose kept proofs claim this settlement, in ascending order.
        senders: Vec<[u8; 32]>,
    },
    /// Another sender is who paid this settlement: a record of it this app can read is
    /// credited to another sender, marked or not, a record of it, under any endpoint, is open
    /// for another sender, or the method states that the sender of another kept proof of it
    /// paid. This proof opens no record while that holds; once the settlement is credited,
    /// that is for good. A credit in a record this app can't read says nothing here: the
    /// proof is judged as any, and its own credit is refused as credited elsewhere.
    PaidByOther,
    /// The proof may open its record: the method confirms the payment, and states that this
    /// sender paid, or the user picked it (`picked`). It opens at the next receive, or now
    /// through [`Paykit::verify_payment`] or [`Paykit::confirm_payment`].
    Opens {
        /// The user picked this proof.
        picked: bool,
    },
    /// The client keeps a batch that opens the record. Its outcome decides: if it doesn't
    /// apply, the proofs are judged again.
    OpeningPending,
}

/// The user's pick of who paid a payment without a request (`wp/<record key>`, Paykit spec
/// 8.4, "Who paid").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PayerPick {
    #[serde(with = "serde_b64")]
    pub(crate) sender: [u8; 32],
    pub(crate) msg_id: String,
    /// The picked proof's hash, which names it in the notice that the pick ended
    /// ([`crate::SettlementSubject::PickEnded`]), wherever it ends.
    #[serde(with = "serde_b64")]
    pub(crate) proof: [u8; 32],
}

impl PayerPick {
    /// Whether the pick names the proof `msg_id` of `sender`.
    pub(crate) fn names(&self, sender: [u8; 32], msg_id: &str) -> bool {
        self.sender == sender && self.msg_id == msg_id
    }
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
/// `payee_activity` records (Paykit spec 8.4, "Who paid"): the record its mark credits, and
/// the records of it a proof without a request opened. It holds no state of this app's own,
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
    /// Each record with a verified receipt, held live or retained, whose proof the method
    /// can't name now and which no mark seen names: it may credit the settlement.
    pub(crate) unnamed: Vec<[u8; 32]>,
    /// Each record holding a different write at its held version: counted for no one here;
    /// a credit's own check decides on it ([`Paykit::confirm_payment`]).
    pub(crate) disputed: Vec<[u8; 32]>,
    /// Each record of the settlement opened by a proof without a request, with its sender.
    pub(crate) open: Vec<([u8; 32], [u8; 32])>,
}

/// What a settlement's standing says to one candidate, a proof of `sender` for `record`, or
/// a credit of `record` naming `sender`: the one predicate the judgement of a proof
/// ([`Paykit::judge`]), a pick ([`Paykit::pick_payer`]) and a credit
/// ([`Paykit::confirm_payment`]) take, each by its own rule below (Paykit spec 6,
/// "Verified receipts"; 8.1 step 4; 8.4, "Who paid").
#[derive(Clone, Debug, Default)]
pub(crate) struct Verdict {
    /// A record, held live or by a retained receipt, credits the settlement to another
    /// sender, whatever its key: a copy at the same endpoint as the credited record
    /// included. Who paid is decided for good: no judgement or pick opens a record for
    /// `sender`.
    pub(crate) credited_to_other_sender: bool,
    /// Another record credits the settlement, whoever it names: one credit per settlement,
    /// so `record`'s own credit is refused as credited elsewhere.
    pub(crate) credited_elsewhere: bool,
    /// A record of the settlement is open for another sender, not credited yet. A pick of
    /// `sender` is refused, and a proof of `sender` is taken as paid by another unless the
    /// method states `sender` paid, as what the method states comes before a pick. A credit
    /// of either record then waits for the user, shown both senders.
    pub(crate) open_for_other_sender: bool,
    /// Another record whose credit this app can't tell: a credit waits for the user.
    pub(crate) uncertain: bool,
    /// Another record with a receipt whose proof the method can't name now: a credit of a
    /// payment without a request waits for the user.
    pub(crate) unnamed_elsewhere: bool,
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

    /// The one predicate over the standing ([`Verdict`]): "another" sender is always a
    /// sender, never a record key, and "elsewhere" is always another record.
    pub(crate) fn verdict(&self, record: &[u8; 32], sender: &[u8; 32]) -> Verdict {
        Verdict {
            credited_to_other_sender: self.credited.iter().any(|(_, by)| by != sender),
            credited_elsewhere: self.credited.iter().any(|(at, _)| at != record),
            open_for_other_sender: self.open.iter().any(|(_, by)| by != sender),
            uncertain: self.unknown.iter().any(|at| at != record),
            unnamed_elsewhere: self.unnamed.iter().any(|at| at != record),
            disputed: self
                .disputed
                .iter()
                .filter(|at| *at != record)
                .copied()
                .collect(),
        }
    }
}

/// The key and value of the notice that `pick`, of who paid for `record`, ended
/// ([`crate::NoticeKind::PayerPickEnded`]), told at `now`: built from the pick alone, so the
/// receive step's eviction writes it as any other path does.
pub(crate) fn pick_ended_notice(
    record: &[u8; 32],
    pick: &PayerPick,
    now: u64,
) -> (String, crate::notices::KeptNotice) {
    let subject = crate::SettlementSubject::PickEnded {
        record: *record,
        proof: pick.proof,
    };
    let at = format!("{}{}", key::SETTLEMENT_NOTICES, subject.path());
    (
        at,
        crate::notices::KeptNotice::settlement(subject, Some(pick.sender), now),
    )
}

/// The prefix of every notice that a pick of `record` ended
/// ([`crate::SettlementSubject::PickEnded`], [`pick_ended_notice`]), whichever proof it named.
fn pick_ended_prefix(record: &[u8; 32]) -> String {
    format!(
        "{}{}",
        key::SETTLEMENT_NOTICES,
        crate::SettlementSubject::pick_ended_prefix(record)
    )
}

/// Whether an opening's outcome decides its settlement for the pass that sent it: only one
/// placed ([`crate::stored::Placed::Done`]). One refused, or one that only waits without
/// sending anything, leaves the settlement's next record to be judged in the same pass.
fn decides_settlement(placed: crate::stored::Placed) -> bool {
    placed == crate::stored::Placed::Done
}

/// One proof waiting for its record: kept before it (`pr/`), or a stored entry's
/// (`se/`) that isn't placed.
#[derive(Clone, Debug)]
pub(crate) struct Waiting {
    /// The kept copy's key; `None` for a stored entry's, which `stored.rs` places.
    pub(crate) kept_key: Option<String>,
    pub(crate) stored: StoredMessage,
    pub(crate) order: KeptOrder,
    pub(crate) record: [u8; 32],
    pub(crate) target: ActivityTarget,
    pub(crate) settlement: Vec<u8>,
    /// Whether the app holds its record key, readable or not: such a proof isn't listed,
    /// picked or opened, but is asked about when who paid its settlement is judged (Paykit
    /// spec 8.4, "Who paid": the app "asks the method about every proof it keeps of that
    /// settlement").
    pub(crate) held: bool,
}

impl Waiting {
    fn proof(&self) -> Option<&paykit_lib::bodies::PaymentProof> {
        match self.stored.body() {
            Body::PaymentProof(proof) => Some(proof),
            _ => None,
        }
    }

    /// The method's check of this proof: what it states, with no payload, since no request
    /// names one (Paykit spec 8.4). A proof stating no amount has nothing to confirm.
    fn check(&self) -> Option<ProofCheck> {
        let proof = self.proof()?;
        Some(ProofCheck {
            endpoint_id: proof.payment_endpoint_identifier.clone(),
            payload: None,
            amount: proof.amount.clone()?,
            attempt_id: proof.attempt_id,
            proof: proof.proof.clone(),
        })
    }
}

/// The proofs waiting for their records ([`Paykit::waiting`]), with what the method couldn't
/// read now.
pub(crate) struct Pending {
    proofs: Vec<Waiting>,
    /// Every kept proof of a payment without a request, its settlement read or not.
    seen: Vec<StoredMessage>,
    /// Whether the method couldn't say now which settlement one of `seen` names: the list
    /// may lack a proof of any settlement, so nothing is decided on a proof's absence.
    in_doubt: bool,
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
    /// As [`Pending`]'s `in_doubt`.
    in_doubt: bool,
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
/// receive or one credit: every judgement, pick and credit in it asks the method once per
/// proof. Errors aren't kept: they are asked again.
#[derive(Default)]
pub(crate) struct MethodAnswers {
    /// Kept for a receive, not for a credit outside one: the proofs kept with no record yet
    /// are filed by the receive's passes ([`Paykit::waiting`]).
    in_receive: bool,
    /// By proof hash: what the method says of the settlement it names, "not now" included.
    settlements: std::collections::BTreeMap<[u8; 32], crate::rail::SettlementAnswer>,
    /// By proof hash: whether the method confirms the payment.
    confirmed: std::collections::BTreeMap<[u8; 32], bool>,
    /// By proof hash and sender: whether the method states that sender paid.
    paid_by: std::collections::BTreeMap<([u8; 32], [u8; 32]), bool>,
    /// By settlement: who it stands for ([`Standing`]), cleared whenever this app opens a
    /// record.
    standing: std::collections::BTreeMap<Vec<u8>, Standing>,
    /// The retained receipts (`rc/`), read once ([`Paykit::retained_index`]), cleared with
    /// the standing and by every write of a retained receipt.
    retained: Option<Vec<crate::deletions::RetainedEntry>>,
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
    pub(crate) fn settlement(&self, message: &[u8; 32]) -> Option<crate::rail::SettlementAnswer> {
        self.lock()
            .as_ref()
            .and_then(|a| a.settlements.get(message).cloned())
    }

    /// Keep `answer` for the proof of the message hashed `message`, while answers are kept.
    pub(crate) fn keep_settlement(
        &self,
        message: [u8; 32],
        answer: &crate::rail::SettlementAnswer,
    ) {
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

/// The settlement a proof without a request names, and its record's target, as this app's
/// payment method reads them now; `None` for another message, or a proof the method names
/// no settlement for.
pub(crate) fn unrequested_target(
    stored: &StoredMessage,
    settlement: impl FnOnce(
        &PaymentEndpointIdentifier,
        &serde_json::Map<String, serde_json::Value>,
    ) -> Option<Vec<u8>>,
) -> Option<(ActivityTarget, Vec<u8>)> {
    let Body::PaymentProof(proof) = stored.body() else {
        return None;
    };
    if !stored.message().refs.is_empty() {
        return None;
    }
    let settled = settlement(&proof.payment_endpoint_identifier, &proof.proof)?;
    let target = ActivityTarget::payee(
        natural_key::payee_payment_record(&proof.payment_endpoint_identifier, &settled),
        None,
    );
    Some((target, settled))
}

/// The local key of the notice that `record` waits for the user's pick
/// ([`crate::SettlementSubject::PickNeeded`]).
/// How a held `payee_activity` record of Paykit's policy enters a settlement's standing,
/// before its value is read ([`Paykit::settlement_standing`]).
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
/// ([`Paykit::settlement_standing`]).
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

/// Whether a record's proofs judged in one pass ask the user who paid
/// ([`Paykit::settle_pick_notices`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickChoice {
    /// Every proof judged asks for no pick: paid by another, not confirmed, or its sender
    /// held.
    NoneAsked,
    /// No proof asks, but the method can't answer now for one of them: what it would ask
    /// isn't known, so the record's notice stays as it is.
    Unknown,
    /// A proof asks the user, the first such sender named.
    Asked([u8; 32]),
    /// A record of the settlement opens, on the method's statement or the user's pick: no
    /// record of it asks, whatever its proofs.
    Stated,
}

impl PickChoice {
    /// What a record's proofs together say, `self` from those judged before and `next`
    /// from one more: an opening outweighs a proof that asks, which outweighs one the
    /// method can't answer for, which outweighs one that asks nothing; between two proofs
    /// that ask, the first named stays.
    fn with(self, next: PickChoice) -> PickChoice {
        let rank = |c: &PickChoice| match c {
            PickChoice::NoneAsked => 0,
            PickChoice::Unknown => 1,
            PickChoice::Asked(_) => 2,
            PickChoice::Stated => 3,
        };
        if rank(&next) > rank(&self) {
            next
        } else {
            self
        }
    }
}

/// Add what one more proof of `record` says to the record's choice ([`PickChoice::with`]).
fn add_choice(
    choices: &mut std::collections::BTreeMap<[u8; 32], PickChoice>,
    record: [u8; 32],
    next: PickChoice,
) {
    let choice = choices.remove(&record).map_or(next, |c| c.with(next));
    choices.insert(record, choice);
}

fn pick_needed(record: &[u8; 32]) -> String {
    format!(
        "{}{}",
        key::SETTLEMENT_NOTICES,
        crate::SettlementSubject::PickNeeded { record: *record }.path()
    )
}

impl Paykit {
    /// Every proof of a payment without a request this app keeps for a record it holds
    /// nothing at, in the order its inbox accepted them (Paykit spec 8.4), with why each
    /// waits. A proof kept for a record that is open, or held but unreadable, is a later
    /// proof and isn't listed.
    ///
    /// Show the [`ProofWait::PayerToPick`] ones to the user. The user picks who paid with
    /// [`Paykit::pick_payer`], then the host credits the payment with
    /// [`Paykit::confirm_payment`] on the proof's `record`.
    ///
    /// The call asks the payment method about each proof, as a receive does. It writes
    /// nothing shared and keeps no proof. Locally it drops the markers of a proof's later
    /// write whose batch the client no longer keeps, and, where the method states who paid,
    /// ends a pick of another sender with its notice ([`crate::NoticeKind::PayerPickEnded`])
    /// and the record's notice that it waits for a pick, as every judgement does.
    ///
    /// # Errors
    ///
    /// A store failure. The method's errors aren't errors here: the proof shows
    /// [`ProofWait::MethodUnavailable`].
    pub async fn waiting_proofs(&mut self) -> Result<Vec<WaitingProof>> {
        let all = self.waiting().await?;
        let mut out = Vec::with_capacity(all.len());
        for one in all.iter().filter(|w| !w.held) {
            let wait = self.judge(one, &all).await?;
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

    /// The user picks `sender`, whose proof `msg_id` is kept, as who paid the payment without a request whose
    /// record `record` isn't open yet (Paykit spec 8.4, "Who paid"). The record then opens
    /// only for that sender: at the next receive with the proof alone, or now with its
    /// receipt through [`Paykit::confirm_payment`]. The other senders' proofs go once it
    /// opens. A pick is of the payment's settlement, not of one endpoint's record: a later
    /// pick on any record of it replaces this one.
    ///
    /// What is decided comes first: once the settlement is credited to another sender, for
    /// good, and while the method states that another kept proof's sender paid, or a record
    /// of the settlement is open for another sender, the pick is refused.
    /// If either comes to hold later, the pick ends and the host is told
    /// ([`crate::NoticeKind::PayerPickEnded`]). A picked sender shown blocked
    /// gets no opening batch until unblocked. The pick isn't restored.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] when this app keeps no such proof for a record it holds nothing
    /// at; [`Refusal::Rejected`] while another sender paid, as above;
    /// [`Refusal::NotNow`] while the client keeps a batch that opens a record of the
    /// settlement; a store failure.
    pub async fn pick_payer(
        &mut self,
        record: &[u8; 32],
        sender: &[u8; 32],
        msg_id: &str,
        _confirmed: UserConfirmed,
    ) -> Result<()> {
        let all = self.waiting().await?;
        // A proof is named by its sender and `msg_id` together: each sender chooses its own
        // message IDs, so another sender's proof may carry the same one.
        let Some(one) = all.iter().find(|w| {
            !w.held
                && w.record == *record
                && w.stored.sender() == *sender
                && w.stored.message().msg_id == msg_id
        }) else {
            return Err(Refusal::NotFound.into());
        };
        // A proof past its 30 days is given up, never picked (Paykit spec 8.1).
        if self.past_its_window(one).await? {
            return Err(Refusal::NotFound.into());
        }
        // In the order every judgement takes ([`Paykit::judge`]): a kept batch that opens a
        // record of the settlement decides first, and no pick replaces it; then a settlement
        // credited to another sender is decided for good.
        if self.opening_kept(&one.settlement, &all).await? {
            return Err(Refusal::NotNow(crate::NotNowReason::CallAgain(
                "a batch that opens a record of this settlement is kept",
            ))
            .into());
        }
        if self.credited_to_other(one).await? {
            return Err(Refusal::Rejected.into());
        }
        if self.stated_other(one, &all).await? == Some(true) {
            return Err(Refusal::Rejected.into());
        }
        // While a kept proof's settlement can't be said, it may be another sender's proof of
        // this payment: no pick is taken, as none is offered ([`Paykit::judge`]).
        if all.in_doubt {
            return Err(Refusal::NotNow(crate::NotNowReason::CallAgain(
                "a kept proof's settlement can't be said now",
            ))
            .into());
        }
        let pick = PayerPick {
            sender: one.stored.sender(),
            msg_id: msg_id.to_owned(),
            proof: one.stored.hash(),
        };
        // A pick is of the settlement: it replaces a pick on any of its records.
        let mut tx = Tx::default();
        for other in self.settlement_records(&all, &one.settlement)? {
            if other != *record {
                tx.delete(&key::payer_pick(&other));
            }
        }
        tx.put(&key::payer_pick(record), &pick)?;
        // A notice that an earlier pick of this record ended is about that pick, whichever
        // proof it named: it goes, so an end of this one is told again.
        let ended = pick_ended_prefix(record);
        for (rest, _) in self
            .local_scan::<crate::notices::KeptNotice>(&ended)
            .await?
        {
            tx.delete(&format!("{ended}{rest}"));
        }
        self.local_commit(tx).await?;
        // The pick lets its proof open at the next receive's pass after its read.
        Ok(())
    }

    /// Every proof waiting for its record ([`Waiting`]): kept before it (`pr/`), and stored
    /// entries' not placed (`se/`), whose record key, as the method reads the proof now,
    /// is the one it was kept for, each marked when the app holds that key
    /// ([`Waiting::held`]). Sorted by the order the inbox accepted them.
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
        for (_, crate::stored::BoundNote { note, message }) in
            self.local_scan(key::STORED_NOTES).await?
        {
            if note.placed {
                continue;
            }
            if let Some(one) = self
                .waiting_one(None, message, note.message.order()?, None, &mut unread)
                .await?
            {
                out.push(one);
            }
        }
        out.sort_by(|a, b| {
            (a.order, &a.stored.message().msg_id).cmp(&(b.order, &b.stored.message().msg_id))
        });
        Ok(Pending {
            proofs: out,
            seen: unread.seen,
            in_doubt: unread.in_doubt,
            unnamed_kept: unread.unnamed_kept,
        })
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
        let Unread {
            seen,
            in_doubt,
            unnamed_kept,
        } = unread;
        if !crate::receive::is_unrequested_proof(&stored) {
            return Ok(None);
        }
        seen.push(stored.clone());
        // A proof kept with no record yet may be of any settlement until it is filed under
        // its record (`Paykit::open_waiting_proofs`), whatever the method says of it now
        // (Paykit spec 8.4, "Opened once verified").
        if kept_for.is_some_and(|kept| crate::receive::no_record_yet(&kept)) {
            *in_doubt = true;
            return Ok(None);
        }
        let mut not_now = false;
        let named = unrequested_target(&stored, |e, p| {
            self.settlement_named(&stored, e, p, &mut not_now)
        });
        *in_doubt |= not_now;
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
            stored,
            order,
            record,
            target,
            settlement,
            held,
        }))
    }

    /// Who `settlement` is credited to ([`Standing`]): the one answer every judgement of a
    /// proof, every pick and every credit ([`Paykit::confirm_payment`]) asks (Paykit spec 6,
    /// "Verified receipts"; 8.1 step 4; 8.4, "Who paid"). Read from this app's copy of the
    /// `payee_activity` records, the settlement's mark, from this app's copy of the bucket and
    /// the marks it has seen (Paykit wire 5.7), and the verified receipts it retained (`rc/`),
    /// read only, which stand for a record a provider loss or a restore took from the copy.
    ///
    /// A record credits the settlement with a verified receipt
    /// ([`Paykit::verified_credit`]) when the mark's occurrence tag is the record's, or,
    /// marked or not, when the method names the settlement for the record's proof, as for a
    /// credit the user confirmed without a mark; a retained receipt by the latter. A record
    /// holding a different write at its held version is counted for no one, as by every
    /// other reader of a record's value, and listed for the credit's check. A record of the
    /// settlement opened without a request is found by the key its own proof's endpoint and
    /// the settlement give. Kept for the rest of the receive, until a writer forgets it
    /// ([`Paykit::standing_changed`]).
    pub(crate) async fn settlement_standing(&self, settlement: &[u8]) -> Result<Standing> {
        if let Some(Some(known)) = self.with_answers(|a| a.standing.get(settlement).cloned()) {
            return Ok(known);
        }
        let index = self.retained_index().await?;
        self.standing_with(settlement, &index).await
    }

    /// [`Paykit::settlement_standing`] on `index`, the retained receipts already read, so a
    /// credit that reads them for its own occurrence too reads them once.
    pub(crate) async fn standing_with(
        &self,
        settlement: &[u8],
        index: &[crate::deletions::RetainedEntry],
    ) -> Result<Standing> {
        if let Some(Some(known)) = self.with_answers(|a| a.standing.get(settlement).cloned()) {
            return Ok(known);
        }
        // Whether the method names the settlement for a record's proof: `None` when it can't
        // say now, which never reads as "names another" (Paykit spec 8.4, "Opened once
        // verified").
        let names = |bound: &paykit_lib::records::ActivityRecord| -> Option<bool> {
            let Some(stored) = bound.proof.as_ref() else {
                return Some(false);
            };
            let Body::PaymentProof(proof) = stored.body() else {
                return Some(false);
            };
            let mut not_now = false;
            let named = self.settlement_named(
                stored,
                &proof.payment_endpoint_identifier,
                &proof.proof,
                &mut not_now,
            );
            if not_now {
                return None;
            }
            Some(named.as_deref() == Some(settlement))
        };
        // The settlement's mark is read only for a record with a receipt its proof doesn't
        // already match.
        let mut mark = None;
        let mut standing = Standing::default();
        // The records held live, which decide for themselves over a receipt retained of them.
        let mut live = std::collections::BTreeSet::new();
        for held in self
            .app
            .records_of(paykit_lib::collections::Collection::PayeeActivity.name())
            .await?
        {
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
            live.insert(held.key);
            let (target, bound) = match self.bound_payee_record(&held) {
                Ok(bound) => bound,
                Err(error) if says_nothing(&error) => {
                    standing.unknown.push(held.key);
                    continue;
                }
                Err(error) => return Err(error),
            };
            // The settlement is matched first: a record of another settlement is never
            // checked for a credit, so nothing of its own, such as a parent request held
            // flagged, reaches this settlement's answer.
            let occurrence =
                paykit_lib::derive::occurrence_tag(self.app.naming_key(), &target.natural_key);
            // Only a record with a receipt is asked about: one without credits nothing.
            let named = if bound.receipt.is_some() {
                names(&bound)
            } else {
                Some(false)
            };
            let matched = bound.receipt.is_some()
                && (named == Some(true) || {
                    if mark.is_none() {
                        mark = Some(self.known_settlement_mark(settlement).await?);
                    }
                    mark.as_ref()
                        .and_then(Option::as_ref)
                        .is_some_and(|m| m.occurrence == occurrence)
                });
            // A credit the method can't place now: a receipted record whose proof it can't
            // name, with no mark of this settlement naming it, and no mark seen naming it
            // for another, may credit this settlement. It is listed, so a credit of a
            // payment without a request waits for the user rather than crediting the
            // settlement twice. A marked record is decided by its mark and never counts
            // here (Paykit spec 8.1 step 4; 8.4, "Who paid"; Paykit wire 5.7).
            if !matched
                && named.is_none()
                && bound.receipt.is_some()
                && !self.occurrence_marked(&occurrence).await?
            {
                standing.unnamed.push(held.key);
            }
            if matched {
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
            if let Some(Body::PaymentProof(proof)) = bound.proof.as_ref().map(|p| p.body()) {
                if bound
                    .proof
                    .as_ref()
                    .is_some_and(|p| p.message().refs.is_empty())
                    && target.natural_key
                        == natural_key::payee_payment_record(
                            &proof.payment_endpoint_identifier,
                            settlement,
                        )
                {
                    standing.open.push((held.key, bound.counterparty));
                }
            }
        }
        // A retained receipt is matched to the settlement by its proof before it is
        // checked; one whose own check is refused says nothing, as a live record.
        for entry in index.iter() {
            let named = names(&entry.activity);
            if named == Some(false) {
                continue;
            }
            let Some((record, status)) = self.retained_status(entry, says_nothing).await? else {
                continue;
            };
            // A retained receipt whose proof the method can't name now, of a record not held
            // live, may credit this settlement, as a live record in that state.
            if named.is_none() {
                if status != crate::receipts::ReceiptBinding::Invalid && !live.contains(&record) {
                    standing.unnamed.push(record);
                }
                continue;
            }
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
        self.with_answers(|a| a.standing.insert(settlement.to_vec(), standing.clone()));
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
        });
    }

    /// Whether `one`'s settlement is credited already to another sender, for good: a record,
    /// held live or by a retained receipt, credits it naming another sender, whatever its key
    /// ([`Verdict::credited_to_other_sender`]). Credited to
    /// `one`'s sender on another record, or to a record this app can't read, `one` is judged
    /// as any proof, and its own record's credit is refused as credited elsewhere, as for any
    /// second proof of a settlement. Read first by every judgement of a proof
    /// ([`Paykit::judge`]) and every pick ([`Paykit::pick_payer`]), before the method is
    /// asked (Paykit spec 8.4, "Who paid").
    async fn credited_to_other(&self, one: &Waiting) -> Result<bool> {
        Ok(self
            .settlement_standing(&one.settlement)
            .await?
            .verdict(&one.record, &one.stored.sender())
            .credited_to_other_sender)
    }

    /// Whether another sender is who paid `one`'s settlement: a record of it is open for
    /// another sender ([`Paykit::settlement_standing`]), or the method states, of another
    /// kept proof of it, that its sender paid. `None` when the method can't answer
    /// now.
    async fn stated_other(&mut self, one: &Waiting, all: &Pending) -> Result<Option<bool>> {
        if self.opened_for_other(one).await? {
            return Ok(Some(true));
        }
        self.method_states_other(&one.settlement, &one.stored.sender(), all)
            .await
    }

    /// Whether the method states, of a kept proof of `settlement` from another sender than
    /// `sender`, that its sender paid: every kept proof is asked, one kept for a record key
    /// the app holds included ([`Waiting::held`]), and one past its 30 days. `None` when the
    /// method can't answer now for some proof, or can't say now which settlement some kept
    /// proof names ([`Pending`]), as that proof may be of this one, and states no other
    /// sender for any. A statement learnt here ends every pick of another sender
    /// than the one stated, there ([`Paykit::end_overruled_picks`]). Asked by every
    /// judgement ([`Paykit::judge`]), every pick and every credit of a record opened without
    /// a request ([`Paykit::confirm_payment`]), so all ask one question (Paykit spec 8.4,
    /// "Who paid").
    pub(crate) async fn method_states_other(
        &mut self,
        settlement: &[u8],
        sender: &[u8; 32],
        all: &Pending,
    ) -> Result<Option<bool>> {
        if !self.rail.declaration().states_payer {
            return Ok(Some(false));
        }
        // A proof the method can't answer for now says nothing either way; the others are
        // still asked, so a statement it can make about one of them is heard. Only when none
        // states another sender does an unanswered one leave the question open.
        let mut unavailable = false;
        for other in all
            .iter()
            .filter(|o| o.settlement == settlement && o.stored.sender() != *sender)
        {
            // A proof past its 30 days opens nothing any more, but what the method states of
            // its payment is still heard: age decides whether a proof can open, never whether
            // the method's statement of who paid is heard (Paykit spec 8.1, 8.4).
            let Some(check) = other.check() else {
                continue;
            };
            // Asked only of a payment the method confirms (`Rail::paid_by`): a proof it
            // doesn't confirm can't open the record, so says nothing of who paid.
            match self.confirms(other, check.clone()).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    unavailable = true;
                    continue;
                }
            }
            match self.states_paid(other, check, other.stored.sender()).await {
                // Learnt here, whichever path asks: every pick of another sender than the
                // one stated ends, for good, there (`Paykit::end_overruled_picks`).
                Ok(true) => {
                    self.end_overruled_picks(other, all).await?;
                    return Ok(Some(true));
                }
                Ok(false) => {}
                Err(_) => unavailable = true,
            }
        }
        // One rule for what the method can't answer now: a proof it can't answer for, and a
        // kept proof whose settlement it can't say now, which may be of this one, each leave
        // the question open, unless it states another sender of a proof it can answer for.
        Ok((!unavailable && !all.in_doubt).then_some(false))
    }

    /// The settlement the method names for `stored`'s proof, `proof` on `endpoint`, asked
    /// once per receive ([`Paykit::settlement_answer_of`]). An answer the method can't give
    /// now names nothing and sets `not_now`.
    fn settlement_named(
        &self,
        stored: &StoredMessage,
        endpoint: &PaymentEndpointIdentifier,
        proof: &serde_json::Map<String, serde_json::Value>,
        not_now: &mut bool,
    ) -> Option<Vec<u8>> {
        match self.settlement_answer_of(stored, endpoint, proof) {
            crate::rail::SettlementAnswer::Named(id) => Some(id),
            crate::rail::SettlementAnswer::NotNow => {
                *not_now = true;
                None
            }
            crate::rail::SettlementAnswer::NoSettlement => None,
        }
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
    ) -> crate::rail::SettlementAnswer {
        let hash = stored.hash();
        if let Some(Some(known)) = self.with_answers(|a| a.settlements.get(&hash).cloned()) {
            return known;
        }
        let answer = self.rail.settlement_answer(endpoint, proof);
        self.with_answers(|a| a.settlements.insert(hash, answer.clone()));
        answer
    }

    /// The settlement ID the method names for `stored`'s proof, `proof` on `endpoint`, from
    /// the one answer of this receive or credit ([`Paykit::settlement_answer_of`]); asked of
    /// the method directly only for a record that holds no proof.
    pub(crate) fn settlement_id_of(
        &self,
        stored: Option<&StoredMessage>,
        endpoint: &PaymentEndpointIdentifier,
        proof: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<Vec<u8>> {
        match stored {
            Some(stored) => match self.settlement_answer_of(stored, endpoint, proof) {
                crate::rail::SettlementAnswer::Named(id) => Some(id),
                _ => None,
            },
            None => self.rail.settlement_id(endpoint, proof),
        }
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

    /// Whether the method states that `sender` paid the payment of `one`'s proof
    /// (`Rail::paid_by`), asked once per receive.
    async fn states_paid(
        &self,
        one: &Waiting,
        check: ProofCheck,
        sender: [u8; 32],
    ) -> std::result::Result<bool, crate::rail::RailError> {
        let at = (one.stored.hash(), sender);
        if let Some(Some(known)) = self.with_answers(|a| a.paid_by.get(&at).copied()) {
            return Ok(known);
        }
        let paid = self.rail.paid_by(check, sender).await?;
        self.with_answers(|a| a.paid_by.insert(at, paid));
        Ok(paid)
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

    /// The retained receipts kept for this receive or call, if read already.
    pub(crate) fn kept_retained(&self) -> Option<Vec<crate::deletions::RetainedEntry>> {
        self.with_answers(|a| a.retained.clone()).flatten()
    }

    /// Keep `index`, the retained receipts just read, for this receive or call.
    pub(crate) fn keep_retained(&self, index: &[crate::deletions::RetainedEntry]) {
        self.with_answers(|a| a.retained = Some(index.to_vec()));
    }

    /// Whether a record of `one`'s settlement other than its own is open for another sender
    /// ([`Paykit::settlement_standing`]).
    async fn opened_for_other(&self, one: &Waiting) -> Result<bool> {
        Ok(self
            .settlement_standing(&one.settlement)
            .await?
            .verdict(&one.record, &one.stored.sender())
            .open_for_other_sender)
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

    /// Why `one` waits, or that it may open its record now, judged anew (Paykit spec 8.4).
    /// Locally it drops the marker of a batch the client applied or dropped, and where the
    /// method states who paid it ends the picks that statement overrules
    /// ([`Paykit::end_overruled_picks`]); it writes nothing shared.
    pub(crate) async fn judge(&mut self, one: &Waiting, all: &Pending) -> Result<ProofWait> {
        // A batch that opens a record of the settlement, kept by the client, decides first,
        // whichever proof it opens it with: that proof's own later write or a receipt's that
        // carries it. A pick stays until its outcome is known, and a marker of a batch the
        // client applied or dropped goes here (Paykit spec 8.4).
        if self.opening_kept(&one.settlement, all).await? {
            return Ok(ProofWait::OpeningPending);
        }
        // A settlement credited to another sender is decided for good, whatever the method
        // or a pick says: read before the method is asked.
        if self.credited_to_other(one).await? {
            return Ok(ProofWait::PaidByOther);
        }
        let sender = one.stored.sender();
        if self.opening_held_for(&sender).await? {
            return Ok(ProofWait::SenderHeld);
        }
        let Some(check) = one.check() else {
            return Ok(ProofWait::NotConfirmed);
        };
        match self.confirms(one, check.clone()).await {
            Ok(true) => {}
            Ok(false) => return Ok(ProofWait::NotConfirmed),
            Err(_) => return Ok(ProofWait::MethodUnavailable),
        }
        // Who paid: the method's statement comes before a pick (Paykit spec 8.4).
        if self.rail.declaration().states_payer {
            match self.states_paid(one, check, sender).await {
                // The method states this sender paid: every pick of another sender ends,
                // for good, there, whichever path judges (`Paykit::end_overruled_picks`).
                Ok(true) => {
                    self.end_overruled_picks(one, all).await?;
                    return Ok(ProofWait::Opens { picked: false });
                }
                Ok(false) => {}
                Err(_) => return Ok(ProofWait::MethodUnavailable),
            }
        }
        match self.stated_other(one, all).await? {
            Some(true) => return Ok(ProofWait::PaidByOther),
            Some(false) => {}
            None => return Ok(ProofWait::MethodUnavailable),
        }
        // A kept proof whose settlement the method can't say now may be another sender's
        // proof of this payment: no pick is offered or taken until it is named, given up or
        // dropped, so the user is never shown one sender where two claim it (Paykit spec 8.4,
        // "Who paid").
        if all.in_doubt {
            return Ok(ProofWait::MethodUnavailable);
        }
        let pick = self
            .local_get::<PayerPick>(&key::payer_pick(&one.record))
            .await?;
        if pick.is_some_and(|p| p.sender == sender && p.msg_id == one.stored.message().msg_id) {
            return Ok(ProofWait::Opens { picked: true });
        }
        let mut senders: Vec<[u8; 32]> = all
            .iter()
            .filter(|o| o.settlement == one.settlement && !o.held)
            .map(|o| o.stored.sender())
            .collect();
        senders.sort_unstable();
        senders.dedup();
        Ok(ProofWait::PayerToPick { senders })
    }

    /// The records of `settlement` on every endpoint a kept proof in `all` names, from the
    /// settlement alone: no answer of the method is asked again, so a proof whose settlement
    /// it can't say now still has its record found (Paykit wire 1.5).
    fn settlement_records(
        &self,
        all: &Pending,
        settlement: &[u8],
    ) -> Result<std::collections::BTreeSet<[u8; 32]>> {
        let mut records = std::collections::BTreeSet::new();
        for stored in &all.seen {
            let Body::PaymentProof(proof) = stored.body() else {
                continue;
            };
            records.insert(self.activity_key(&ActivityTarget::payee(
                natural_key::payee_payment_record(&proof.payment_endpoint_identifier, settlement),
                None,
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
    pub(crate) async fn opening_kept(&mut self, settlement: &[u8], all: &Pending) -> Result<bool> {
        for one in all.iter().filter(|w| w.settlement == settlement) {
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
    /// tell the user of the payments that wait for a pick (Paykit spec 8.4). Run after each
    /// receive's read, never before it: a proof opens only under the lists that read left,
    /// so a block or flag told by the read, or a copy it marks behind, holds the opening
    /// (Paykit spec 8.4, "Opened once verified": the app "asks the method again after each
    /// later receive"). It runs before the kept replies are placed, so a record opened here
    /// takes the later proofs kept for it in the same pass, and before the pool of kept
    /// replies is brought back within its bounds. A stored entry's proof is opened by its own
    /// placement (`stored.rs`), through [`Paykit::may_open`].
    ///
    /// A proof's age decides whether it can open; it never decides whether the method's
    /// statement about the payment is heard. A proof past its 30 days is still judged, so
    /// what the method states of its payment ends any pick of another sender, and every
    /// other judgement, pick and credit of the settlement hears it through
    /// [`Paykit::method_states_other`]; it is never opened or credited itself (Paykit spec
    /// 8.1, 8.4).
    pub(crate) async fn open_waiting_proofs(&mut self) -> Result<()> {
        // The proofs kept with no record yet the method now names are filed under their
        // records by this scan, if no earlier pass of the receive filed them, so the
        // earliest of a record is among those judged for it.
        let waiting = self.waiting().await?;
        // A proof isn't judged on a copy of the lists behind them: one read comes first.
        self.read_lists_if_behind(!waiting.is_empty()).await?;
        self.clear_stale_picks(&waiting).await?;
        let all = waiting;
        // One record of a settlement opens per pass: the others are judged against it at the
        // next.
        let mut decided = std::collections::BTreeSet::new();
        // Whether each record judged still asks the user who paid, decided once all its
        // proofs are judged ([`Paykit::settle_pick_notices`]).
        let mut choices = std::collections::BTreeMap::<[u8; 32], PickChoice>::new();
        for one in all.iter().filter(|w| !w.held) {
            if decided.contains(&one.settlement) {
                continue;
            }
            match self.judge(one, &all).await? {
                ProofWait::Opens { .. } => {
                    // A proof past its 30 days is given up, not opened (Paykit spec 8.1). Its
                    // judgement still heard what the method states of the payment, which
                    // ended any pick of another sender there.
                    if self.past_its_window(one).await? {
                        continue;
                    }
                    // Once a record of the settlement may open, no record of it asks for a
                    // pick. A pick the method overrules ended when the judgement learnt it
                    // (`Paykit::end_overruled_picks`).
                    for other in all.iter().filter(|o| o.settlement == one.settlement) {
                        add_choice(&mut choices, other.record, PickChoice::Stated);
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
                ProofWait::OpeningPending => {
                    decided.insert(one.settlement.clone());
                }
                // Another sender paid: this proof leaves nothing to pick.
                ProofWait::PaidByOther => {
                    self.end_pick_of(one).await?;
                    add_choice(&mut choices, one.record, PickChoice::NoneAsked);
                }
                ProofWait::PayerToPick { .. } => {
                    add_choice(
                        &mut choices,
                        one.record,
                        PickChoice::Asked(one.stored.sender()),
                    );
                }
                // A proof the method doesn't confirm, or whose sender is held, asks for no
                // pick; one the method can't answer for now leaves the record's notice as it
                // is, unless another proof of the record asks.
                ProofWait::NotConfirmed | ProofWait::SenderHeld => {
                    add_choice(&mut choices, one.record, PickChoice::NoneAsked);
                }
                ProofWait::MethodUnavailable => {
                    add_choice(&mut choices, one.record, PickChoice::Unknown);
                }
            }
        }
        self.settle_pick_notices(choices).await
    }

    /// The one place a record's notice that it waits for a pick is raised or cleared, once
    /// every proof of the record this pass judged is judged: it stands while any of them
    /// still asks the user who paid, whatever the order they came in, and goes when none
    /// does, as once the method states who paid the settlement (Paykit spec 8.4, "Who
    /// paid"). A record no proof waits for any more loses it with its pick
    /// ([`Paykit::clear_stale_picks`]).
    async fn settle_pick_notices(
        &mut self,
        choices: std::collections::BTreeMap<[u8; 32], PickChoice>,
    ) -> Result<()> {
        for (record, choice) in choices {
            match choice {
                PickChoice::Asked(sender) => {
                    self.raise_settlement_notice(
                        crate::SettlementSubject::PickNeeded { record },
                        sender,
                    )
                    .await?;
                }
                PickChoice::NoneAsked | PickChoice::Stated => {
                    self.local_delete(&pick_needed(&record)).await?;
                }
                PickChoice::Unknown => {}
            }
        }
        Ok(())
    }

    /// [`Paykit::clear_stale_picks`] on the proofs waiting now: after a step that drops kept
    /// proofs outside the pass that opens them.
    pub(crate) async fn end_stale_picks(&mut self) -> Result<()> {
        let waiting = self.waiting().await?;
        self.clear_stale_picks(&waiting).await
    }

    /// Clear the picks and pick notices of records no proof in `waiting` waits for any more:
    /// opened otherwise, such as by a stored entry's proof or another own app, or whose
    /// proofs all went, given up or dropped (Paykit spec 8.4, "Who paid"). While the method
    /// can't say which settlement a kept proof names, only a pick whose own proof is kept no
    /// more goes, as that proof is gone whatever the method says; any other may be of the
    /// proof the method can't name, and the pick notices stay.
    pub(crate) async fn clear_stale_picks(&mut self, waiting: &Pending) -> Result<()> {
        // A pick names one proof: it goes once that proof no longer waits, or waits behind a
        // record key the app now holds, whatever else waits for the record, so a re-sent copy
        // is never taken as picked. It goes quietly only when the record held names the
        // picked sender (fulfilled); otherwise the host is told in the same commit.
        for (rest, pick) in self.local_scan::<PayerPick>(key::PAYER_PICKS).await? {
            let at = format!("{}{rest}", key::PAYER_PICKS);
            let Some(StateKey::PayerPick(record)) = StateKey::parse(at.as_bytes()) else {
                return Err(PaykitError::corrupt());
            };
            if waiting.iter().any(|w| {
                !w.held
                    && w.record == record
                    && w.stored.sender() == pick.sender
                    && w.stored.message().msg_id == pick.msg_id
            }) {
                continue;
            }
            if waiting.in_doubt
                && waiting
                    .seen
                    .iter()
                    .any(|s| s.sender() == pick.sender && s.message().msg_id == pick.msg_id)
            {
                continue;
            }
            let mut tx = Tx::default();
            if self.held_names(&record).await? == Some(pick.sender) {
                tx.delete(&at);
            } else {
                self.end_pick_in(&mut tx, &record, &pick).await?;
            }
            self.local_commit(tx).await?;
        }
        if waiting.in_doubt {
            return Ok(());
        }
        // The notice that a record waits for a pick goes once it no longer waits.
        let notices = format!("{}pick/", key::SETTLEMENT_NOTICES);
        for (rest, _) in self
            .local_scan::<crate::notices::KeptNotice>(&notices)
            .await?
        {
            let at = format!("{notices}{rest}");
            let Some(StateKey::SettlementNotice(crate::SettlementSubject::PickNeeded { record })) =
                StateKey::parse(at.as_bytes())
            else {
                return Err(PaykitError::corrupt());
            };
            if !waiting.iter().any(|w| w.record == record && !w.held) {
                self.local_delete(&at).await?;
            }
        }
        Ok(())
    }

    /// Open the record `record`, which isn't open, with its earliest waiting proof that may
    /// open it, the proof alone ([`Paykit::verify_payment`]): whether its write applied.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] when no proof waits for it; [`Refusal::HeldForUser`] with
    /// [`crate::HeldForUserReason::PayerToPick`] while the user picks who paid; a store or
    /// client failure.
    pub(crate) async fn open_waiting_at(&mut self, record: &[u8; 32]) -> Result<bool> {
        match self.opening_for(record).await? {
            Ok(one) => match &one.kept_key {
                Some(kept_key) => {
                    Ok(self.open_alone(&one, kept_key).await? == crate::stored::Placed::Done)
                }
                // A stored entry's proof is opened by its own placement, at the next receive.
                None => Ok(false),
            },
            Err(ProofWait::PayerToPick { .. }) => {
                Err(Refusal::HeldForUser(crate::HeldForUserReason::PayerToPick).into())
            }
            Err(_) => Ok(false),
        }
    }

    /// Open `one`'s record with its proof alone, by a write at version 0 that deletes the
    /// kept copy and the record's pick in the same commit (Paykit spec 6, First creation).
    pub(crate) async fn open_alone(
        &mut self,
        one: &Waiting,
        kept_key: &str,
    ) -> Result<crate::stored::Placed> {
        let mut tx = Tx::default();
        tx.delete(kept_key);
        self.end_pick(&mut tx, &one.record, &one.stored, &one.settlement)
            .await?;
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

    /// The one place a pick the method overrules ends: the method states that `one`'s
    /// sender paid its settlement, so, durably and before any batch that opens a record of
    /// the settlement is sent, every record of the settlement stops asking for a pick, and
    /// a pick of another sender on any of them ends, the host told
    /// ([`crate::NoticeKind::PayerPickEnded`], Paykit spec 8.4, "Who paid": "a pick of
    /// another sender ends, the user told"). Called where the statement is learnt, whichever
    /// path asks: the judgement of `one` itself ([`Paykit::judge`]) and of another proof of
    /// the settlement ([`Paykit::stated_other`]), so the pass, a pick, a credit and a
    /// confirmation of any record of the settlement all end it. A batch that is then
    /// refused, or a statement the method later drops, leaves nothing of the overruled pick
    /// to credit: the user picks again.
    ///
    /// No pick of a settlement ends while the client keeps an opening batch of it: the pick
    /// shows as pending until the batch's outcome is known, and the user isn't told it ended
    /// (Paykit spec 8.4, "Who paid"). Every caller still hears the statement, so a credit of
    /// another record of the settlement holds meanwhile. The batch then ends the pick
    /// itself: applied, its own writes delete the picks of the settlement, its sender's
    /// quietly (fulfilled) and any other with its notice; not applied, its marker goes and
    /// the next pass judges every kept proof again, where the statement ends the pick here.
    pub(crate) async fn end_overruled_picks(&mut self, one: &Waiting, all: &Pending) -> Result<()> {
        if self.opening_kept(&one.settlement, all).await? {
            return Ok(());
        }
        // Every record of the settlement, found from the settlement alone, so a pick on one
        // whose proof the method can't name now ends too (`Paykit::settlement_records`).
        let mut records = self.settlement_records(all, &one.settlement)?;
        records.insert(one.record);
        let mut tx = Tx::default();
        for record in records {
            tx.delete(&pick_needed(&record));
            let at = key::payer_pick(&record);
            let Some(pick) = self.local_get::<PayerPick>(&at).await? else {
                continue;
            };
            if pick.sender != one.stored.sender() {
                self.end_pick_in(&mut tx, &record, &pick).await?;
            }
        }
        // One commit: the notices, the picks and the host's notice of each end go together,
        // so no stop between them leaves an overruled pick without what ends it.
        self.local_commit(tx).await
    }

    /// End the pick of `one`'s record when it names `one`, telling the host (Paykit spec
    /// 8.4, "Who paid").
    async fn end_pick_of(&mut self, one: &Waiting) -> Result<()> {
        let mut tx = Tx::default();
        self.end_pick_of_in(&mut tx, one).await?;
        self.local_commit(tx).await
    }

    /// [`Paykit::end_pick_of`], staged in `tx`.
    async fn end_pick_of_in(&mut self, tx: &mut Tx, one: &Waiting) -> Result<()> {
        let at = key::payer_pick(&one.record);
        let Some(pick) = self.local_get::<PayerPick>(&at).await? else {
            return Ok(());
        };
        if !pick.names(one.stored.sender(), &one.stored.message().msg_id) {
            return Ok(());
        }
        self.end_pick_in(tx, &one.record, &pick).await
    }

    /// End the picks of `record`'s settlement in `tx`, the commit or batch that opens
    /// `record` with `opener`: a pick is of the settlement, so the pick on every record of it
    /// goes, and one of another sender, which the method or this opening overruled, tells the
    /// host in the same commit ([`crate::NoticeKind::PayerPickEnded`], Paykit spec 8.4, "Who
    /// paid"). A pick of `opener`'s sender ends quietly, whichever of its proofs opens: that
    /// sender paid. Every path that opens a record of a payment without a request ends its
    /// picks here.
    pub(crate) async fn end_pick(
        &mut self,
        tx: &mut Tx,
        record: &[u8; 32],
        opener: &StoredMessage,
        settlement: &[u8],
    ) -> Result<()> {
        let all = self.waiting().await?;
        let mut records = self.settlement_records(&all, settlement)?;
        records.insert(*record);
        for at_record in records {
            // Nothing is left to pick for any record of the settlement once one opens.
            tx.delete(&pick_needed(&at_record));
            let at = key::payer_pick(&at_record);
            let Some(pick) = self.local_get::<PayerPick>(&at).await? else {
                continue;
            };
            // Fulfilled: the picked sender's own opening, whichever of its proofs opens. It
            // goes quietly; any other goes with its notice ([`Paykit::end_pick_in`]).
            if pick.sender == opener.sender() {
                tx.delete(&at);
                continue;
            }
            self.end_pick_in(tx, &at_record, &pick).await?;
        }
        Ok(())
    }

    /// The sender `record`, a `payee_activity` record this app holds, names, when it reads.
    async fn held_names(&self, record: &[u8; 32]) -> Result<Option<[u8; 32]>> {
        let Some(held) = self.app.shared_record(record).await? else {
            return Ok(None);
        };
        Ok(match self.bound_payee_record(&held) {
            Ok((_, bound)) => Some(bound.counterparty),
            Err(error) if says_nothing(&error) => None,
            Err(error) => return Err(error),
        })
    }

    /// End `pick`, the pick of who paid for `record`, in `tx`, with the host's notice that it
    /// ended ([`crate::NoticeKind::PayerPickEnded`]) in the same commit, unless told already
    /// for this pick: a new pick of the proof removes the earlier pick's notice
    /// ([`Paykit::pick_payer`]).
    /// The one way a pick ends other than by its own sender's opening (fulfilled) or the
    /// user's own later pick (Paykit spec 8.4, "Who paid": "a pick of another sender ends,
    /// the user told"): whoever ends it, a stop after the commit leaves both or neither.
    async fn end_pick_in(
        &mut self,
        tx: &mut Tx,
        record: &[u8; 32],
        pick: &PayerPick,
    ) -> Result<()> {
        tx.delete(&key::payer_pick(record));
        let (at, notice) = pick_ended_notice(record, pick, self.service_time().unwrap_or(0));
        if self.kept_notice(&at).await?.is_none() {
            tx.put(&at, &notice)?;
        }
        Ok(())
    }

    /// Whether `stored`, a stored entry's proof of a payment without a request, may open its
    /// record now: no proof the inbox accepted earlier for that record may, and it may
    /// (Paykit spec 8.1, "Stored entries"; 8.4).
    pub(crate) async fn may_open(&mut self, stored: &StoredMessage) -> Result<Option<Vec<u8>>> {
        let all = self.waiting().await?;
        let msg_id = &stored.message().msg_id;
        let Some(index) = all.iter().position(|w| {
            w.kept_key.is_none()
                && !w.held
                && &w.stored.message().msg_id == msg_id
                && w.stored.sender() == stored.sender()
        }) else {
            return Ok(None);
        };
        let record = all[index].record;
        for (at, one) in all.iter().enumerate().take(index + 1) {
            if one.record != record {
                continue;
            }
            match self.judge(one, &all).await? {
                // A proof past its 30 days is given up, not opened (Paykit spec 8.1).
                ProofWait::Opens { .. } if self.past_its_window(one).await? => {}
                ProofWait::Opens { .. } => {
                    return Ok((at == index).then(|| one.settlement.clone()));
                }
                ProofWait::OpeningPending => return Ok(None),
                _ => {}
            }
        }
        Ok(None)
    }

    /// The earliest proof waiting for `record` that may open it now, with every proof
    /// waiting ([`Paykit::confirm_payment`] on a record not open yet); otherwise why the
    /// earliest of them waits: [`Refusal::NotFound`] when none waits.
    pub(crate) async fn opening_for(
        &mut self,
        record: &[u8; 32],
    ) -> Result<std::result::Result<Waiting, ProofWait>> {
        let all = self.waiting().await?;
        let mut first_wait = None;
        for one in all.iter().filter(|w| w.record == *record && !w.held) {
            match self.judge(one, &all).await? {
                // A proof past its 30 days is given up, not opened (Paykit spec 8.1).
                ProofWait::Opens { .. } if self.past_its_window(one).await? => {}
                ProofWait::Opens { .. } => return Ok(Ok(one.clone())),
                ProofWait::OpeningPending => return Ok(Err(ProofWait::OpeningPending)),
                // The user's pick is what the record waits for, whatever an earlier proof
                // that can't open it waits for.
                wait @ ProofWait::PayerToPick { .. } => first_wait = Some(wait),
                wait => {
                    if !matches!(first_wait, Some(ProofWait::PayerToPick { .. })) {
                        first_wait.get_or_insert(wait);
                    }
                }
            }
        }
        match first_wait {
            Some(wait) => Ok(Err(wait)),
            None => Err(Refusal::NotFound.into()),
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
        assert!(standing.verdict(&record, &carol).credited_to_other_sender);
    }

    #[test]
    fn test_settlement_standing_verdict_names_another_sender_whatever_the_key() {
        let (record, other) = ([1; 32], [2; 32]);
        let (alice, carol) = ([0xa; 32], [0xc; 32]);
        // Credited to alice at carol's own key, as a retained receipt after a loss: carol's
        // copy at the same endpoint is paid by another, and her record's credit refused.
        let standing = super::Standing {
            credited: vec![(record, alice)],
            ..Default::default()
        };
        let verdict = standing.verdict(&record, &carol);
        assert!(verdict.credited_to_other_sender);
        assert!(!verdict.credited_elsewhere);
        // Credited to carol herself on another record: not another sender, but elsewhere.
        let standing = super::Standing {
            credited: vec![(other, carol)],
            ..Default::default()
        };
        let verdict = standing.verdict(&record, &carol);
        assert!(!verdict.credited_to_other_sender);
        assert!(verdict.credited_elsewhere);
    }

    #[test]
    fn test_waiting_proofs_only_a_placed_opening_decides_its_settlement() {
        use crate::stored::Placed;
        assert!(super::decides_settlement(Placed::Done));
        // Refused, or only waiting with nothing sent: the next record is judged.
        assert!(!super::decides_settlement(Placed::Not));
        assert!(!super::decides_settlement(Placed::Waits));
    }

    #[test]
    fn test_settlement_standing_verdict_open_for_another_sender_only() {
        let (record, other) = ([1; 32], [2; 32]);
        let (alice, carol) = ([0xa; 32], [0xc; 32]);
        let standing = super::Standing {
            open: vec![(other, carol), (record, alice)],
            ..Default::default()
        };
        assert!(standing.verdict(&record, &alice).open_for_other_sender);
        let standing = super::Standing {
            open: vec![(other, alice)],
            ..Default::default()
        };
        let verdict = standing.verdict(&record, &alice);
        assert!(!verdict.open_for_other_sender);
        assert!(!verdict.credited_to_other_sender && !verdict.uncertain);
    }
}
