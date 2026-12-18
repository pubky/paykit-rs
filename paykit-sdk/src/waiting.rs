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
use pubky_dispatch_client::app::UserConfirmed;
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
    /// The record that credits the settlement and the sender it names; `None` when no record
    /// this app's copy can read credits it.
    credited: Option<([u8; 32], [u8; 32])>,
    /// Each record of the settlement opened by a proof without a request, with its sender.
    open: Vec<([u8; 32], [u8; 32])>,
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

/// The method's answers about the kept proofs of payments without a request, kept for one
/// receive: the pass before the read and the one after it judge every proof, and ask the
/// method once per proof between them. Errors aren't kept: they are asked again.
#[derive(Default)]
pub(crate) struct MethodAnswers {
    /// By proof hash: the settlement the method names, `None` for none.
    settlements: std::collections::BTreeMap<[u8; 32], Option<Vec<u8>>>,
    /// By proof hash: whether the method confirms the payment.
    confirmed: std::collections::BTreeMap<[u8; 32], bool>,
    /// By proof hash and sender: whether the method states that sender paid.
    paid_by: std::collections::BTreeMap<([u8; 32], [u8; 32]), bool>,
    /// By settlement: who it stands for ([`Standing`]), cleared whenever this app opens a
    /// record.
    standing: std::collections::BTreeMap<Vec<u8>, Standing>,
    /// This app's copy of the `payee_activity` records, bound ([`Paykit::payee_rows`]),
    /// cleared with the standing.
    rows: Option<Vec<PayeeRow>>,
}

/// One readable `payee_activity` record, as the standing of a settlement reads it
/// ([`Paykit::settlement_standing`]).
#[derive(Clone)]
pub(crate) struct PayeeRow {
    key: [u8; 32],
    counterparty: [u8; 32],
    /// With a receipt: the record's occurrence tag, and the settlement the method names for
    /// its proof.
    credit: Option<(
        [u8; paykit_lib::derive::OCCURRENCE_TAG_LEN],
        Option<Vec<u8>>,
    )>,
    /// For a proof without a request: its endpoint and the record's natural key.
    unrequested: Option<(PaymentEndpointIdentifier, Vec<u8>)>,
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
    settlement: impl Fn(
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
    /// nothing.
    ///
    /// # Errors
    ///
    /// A store failure. The method's errors aren't errors here: the proof shows
    /// [`ProofWait::MethodUnavailable`].
    pub async fn waiting_proofs(&mut self) -> Result<Vec<WaitingProof>> {
        let all = self.waiting().await?;
        let mut out = Vec::with_capacity(all.len());
        for one in &all {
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
            w.record == *record
                && w.stored.sender() == *sender
                && w.stored.message().msg_id == msg_id
        }) else {
            return Err(Refusal::NotFound.into());
        };
        // A proof past its 30 days is given up, never picked (Paykit spec 8.1).
        if self.past_its_window(one).await? {
            return Err(Refusal::NotFound.into());
        }
        // A settlement credited to another sender is decided for good.
        if self.credited_to_other(one).await? {
            return Err(Refusal::Rejected.into());
        }
        // A kept batch that opens a record of the settlement decides first: no pick
        // replaces it.
        if self.opening_kept(&one.settlement, &all).await? {
            return Err(Refusal::NotNow(crate::NotNowReason::CallAgain(
                "a batch that opens a record of this settlement is kept",
            ))
            .into());
        }
        if self.stated_other(one, &all).await? == Some(true) {
            return Err(Refusal::Rejected.into());
        }
        let pick = PayerPick {
            sender: one.stored.sender(),
            msg_id: msg_id.to_owned(),
        };
        // A pick is of the settlement: it replaces a pick on any of its records.
        let mut tx = Tx::default();
        for other in all
            .iter()
            .filter(|w| w.settlement == one.settlement && w.record != *record)
        {
            tx.delete(&key::payer_pick(&other.record));
        }
        tx.put(&key::payer_pick(record), &pick)?;
        self.local_commit(tx).await?;
        // The pick may let its proof open: the next pass before a read runs.
        self.proofs_waiting = None;
        Ok(())
    }

    /// Every proof waiting for its record ([`Waiting`]): kept before it (`pr/`), and stored
    /// entries' not placed (`se/`), whose record key, as the method reads the proof now,
    /// is the one it was kept for and the app holds nothing at. Sorted by the order the
    /// inbox accepted them.
    pub(crate) async fn waiting(&self) -> Result<Vec<Waiting>> {
        let own = self.identity();
        let mut out = Vec::new();
        for (rest, kept) in self.local_scan::<KeptMessage>(key::KEPT_REPLIES).await? {
            let kept_key = format!("{}{rest}", key::KEPT_REPLIES);
            let Some(StateKey::KeptReply { record, .. }) = StateKey::parse(kept_key.as_bytes())
            else {
                return Err(PaykitError::corrupt());
            };
            let stored = kept.stored(&own)?;
            if let Some(one) = self
                .waiting_one(Some(kept_key), stored, kept.order()?, Some(record))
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
                .waiting_one(None, message, note.message.order()?, None)
                .await?
            {
                out.push(one);
            }
        }
        out.sort_by(|a, b| {
            (a.order, &a.stored.message().msg_id).cmp(&(b.order, &b.stored.message().msg_id))
        });
        Ok(out)
    }

    async fn waiting_one(
        &self,
        kept_key: Option<String>,
        stored: StoredMessage,
        order: KeptOrder,
        kept_for: Option<[u8; 32]>,
    ) -> Result<Option<Waiting>> {
        let Some((target, settlement)) =
            unrequested_target(&stored, |e, p| self.settlement_named(&stored, e, p))
        else {
            return Ok(None);
        };
        let record = self.activity_key(&target)?;
        if kept_for.is_some_and(|kept| kept != record) {
            return Ok(None);
        }
        let held = self.app.shared_record(&record).await?;
        if crate::receive::holds_activity(held.as_ref()) {
            return Ok(None);
        }
        Ok(Some(Waiting {
            kept_key,
            stored,
            order,
            record,
            target,
            settlement,
        }))
    }

    /// Who `settlement` stands for ([`Standing`]), read from shared state: its mark, from
    /// this app's copy of the bucket and the marks it has seen (Paykit wire 5.7), and this
    /// app's copy of the `payee_activity` records ([`Paykit::payee_rows`]). A record with a
    /// receipt credits the settlement when the mark's occurrence tag is the record's, or,
    /// marked or not, when the method names the settlement for the record's proof, as for a
    /// credit the user confirmed without a mark. A record of the settlement opened without a
    /// request is found by the key its own proof's endpoint and the settlement give. Kept for
    /// the rest of a receive's pass, until this app opens a record.
    pub(crate) async fn settlement_standing(&self, settlement: &[u8]) -> Result<Standing> {
        if let Some(Some(known)) = self.with_answers(|a| a.standing.get(settlement).cloned()) {
            return Ok(known);
        }
        let mark = self.known_settlement_mark(settlement).await?;
        let mut standing = Standing::default();
        for row in self.payee_rows().await? {
            if let Some((occurrence, named)) = &row.credit {
                if mark.as_ref().is_some_and(|m| m.occurrence == *occurrence)
                    || named.as_deref() == Some(settlement)
                {
                    standing.credited = Some((row.key, row.counterparty));
                }
            }
            if let Some((endpoint, natural_key)) = &row.unrequested {
                if *natural_key == natural_key::payee_payment_record(endpoint, settlement) {
                    standing.open.push((row.key, row.counterparty));
                }
            }
        }
        self.with_answers(|a| a.standing.insert(settlement.to_vec(), standing.clone()));
        Ok(standing)
    }

    /// This app's copy of the `payee_activity` records, read and bound once per receive's
    /// pass, whatever the number of settlements judged in it ([`PayeeRow`]). A record that
    /// doesn't read or bind says nothing.
    async fn payee_rows(&self) -> Result<Vec<PayeeRow>> {
        if let Some(Some(rows)) = self.with_answers(|a| a.rows.clone()) {
            return Ok(rows);
        }
        let mut rows = Vec::new();
        for held in self
            .app
            .records_of(paykit_lib::collections::Collection::PayeeActivity.name())
            .await?
        {
            if paykit_lib::collections::Collection::PayeeActivity
                .policy_label(&held.policy)
                .is_none()
                || !matches!(
                    held.content,
                    pubky_dispatch_client::app::RecordContent::Value(_)
                )
            {
                continue;
            }
            let (target, bound) = match self.bound_payee_record(&held) {
                Ok(bound) => bound,
                Err(PaykitError::Refused(Refusal::NotFound) | PaykitError::Lib(_)) => continue,
                Err(error) => return Err(error),
            };
            let proof = bound.proof.as_ref().and_then(|stored| match stored.body() {
                Body::PaymentProof(proof) => Some((stored, proof)),
                _ => None,
            });
            let credit = bound.receipt.as_ref().map(|_| {
                let occurrence =
                    paykit_lib::derive::occurrence_tag(self.app.naming_key(), &target.natural_key);
                let named = proof.and_then(|(stored, proof)| {
                    self.settlement_named(stored, &proof.payment_endpoint_identifier, &proof.proof)
                });
                (occurrence, named)
            });
            let unrequested = proof
                .filter(|(stored, _)| stored.message().refs.is_empty())
                .map(|(_, proof)| {
                    (
                        proof.payment_endpoint_identifier.clone(),
                        target.natural_key.clone(),
                    )
                });
            rows.push(PayeeRow {
                key: held.key,
                counterparty: bound.counterparty,
                credit,
                unrequested,
            });
        }
        self.with_answers(|a| a.rows = Some(rows.clone()));
        Ok(rows)
    }

    /// Forget every settlement's standing kept for this receive: this app opened a record.
    fn standing_changed(&self) {
        self.with_answers(|a| {
            a.standing.clear();
            a.rows = None;
        });
    }

    /// Whether `one`'s settlement is credited already to another sender, for good: the record
    /// that credits it names another sender ([`Paykit::settlement_standing`]). Credited to
    /// `one`'s sender on another record, or to a record this app can't read, `one` is judged
    /// as any proof, and its own record's credit is refused as credited elsewhere, as for any
    /// second proof of a settlement. Read first by every judgement of a proof
    /// ([`Paykit::judge`]) and every pick ([`Paykit::pick_payer`]), before the method is
    /// asked (Paykit spec 8.4, "Who paid").
    async fn credited_to_other(&self, one: &Waiting) -> Result<bool> {
        Ok(self
            .settlement_standing(&one.settlement)
            .await?
            .credited
            .is_some_and(|(record, sender)| record != one.record && sender != one.stored.sender()))
    }

    /// Whether another sender is who paid `one`'s settlement: a record of it is open for
    /// another sender ([`Paykit::settlement_standing`]), or the method states, of another
    /// kept proof of it, that its sender paid. `None` when the method can't answer
    /// now.
    async fn stated_other(&self, one: &Waiting, all: &[Waiting]) -> Result<Option<bool>> {
        if self.opened_for_other(one).await? {
            return Ok(Some(true));
        }
        if !self.rail.declaration().states_payer {
            return Ok(Some(false));
        }
        for other in all
            .iter()
            .filter(|o| o.settlement == one.settlement && o.stored.sender() != one.stored.sender())
        {
            // A proof past its 30 days opens nothing any more, so says nothing of who paid;
            // none here has a kept batch, which the callers judged first.
            if self.past_its_window(other).await? {
                continue;
            }
            let Some(check) = other.check() else {
                continue;
            };
            // Asked only of a payment the method confirms (`Rail::paid_by`): a proof it
            // doesn't confirm can't open the record, so says nothing of who paid.
            match self.confirms(other, check.clone()).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return Ok(None),
            }
            match self.states_paid(other, check, other.stored.sender()).await {
                Ok(true) => return Ok(Some(true)),
                Ok(false) => {}
                Err(_) => return Ok(None),
            }
        }
        Ok(Some(false))
    }

    /// The settlement the method names for `stored`'s proof, `proof` on `endpoint`, asked
    /// once per receive ([`MethodAnswers`]).
    fn settlement_named(
        &self,
        stored: &StoredMessage,
        endpoint: &PaymentEndpointIdentifier,
        proof: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<Vec<u8>> {
        let hash = stored.hash();
        if let Some(Some(known)) = self.with_answers(|a| a.settlements.get(&hash).cloned()) {
            return known;
        }
        let named = self.rail.settlement_id(endpoint, proof);
        self.with_answers(|a| a.settlements.insert(hash, named.clone()));
        named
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

    /// Begin keeping the method's answers for one receive ([`MethodAnswers`]), until the
    /// returned guard drops: outside a receive the method is asked each time.
    pub(crate) fn begin_method_answers(&self) -> AnswersGuard {
        *self.method_answers.lock() = Some(MethodAnswers::default());
        AnswersGuard(self.method_answers.clone())
    }

    /// Whether a record of `one`'s settlement other than its own is open for another sender
    /// ([`Paykit::settlement_standing`]).
    async fn opened_for_other(&self, one: &Waiting) -> Result<bool> {
        Ok(self
            .settlement_standing(&one.settlement)
            .await?
            .open
            .iter()
            .any(|(record, sender)| *record != one.record && *sender != one.stored.sender()))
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
        if !crate::receive::reads_lists(&self.scopes()) {
            return Ok(false);
        }
        // A copy behind the lists (`lf`) shows no sender's standing ([`Paykit::read_lists_if_behind`]).
        if self.local_get::<bool>(key::FLAGGED_BEHIND).await?.is_some() {
            return Ok(true);
        }
        Ok(match self.local_get::<Vec<[u8; 32]>>(key::FLAGGED).await? {
            Some(flagged) => flagged.contains(sender),
            None => true,
        })
    }

    /// Why `one` waits, or that it may open its record now, judged anew (Paykit spec 8.4).
    /// It writes nothing but the marker of a batch the client applied or dropped.
    pub(crate) async fn judge(&mut self, one: &Waiting, all: &[Waiting]) -> Result<ProofWait> {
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
                Ok(true) => return Ok(ProofWait::Opens { picked: false }),
                Ok(false) => {}
                Err(_) => return Ok(ProofWait::MethodUnavailable),
            }
        }
        match self.stated_other(one, all).await? {
            Some(true) => return Ok(ProofWait::PaidByOther),
            Some(false) => {}
            None => return Ok(ProofWait::MethodUnavailable),
        }
        let pick = self
            .local_get::<PayerPick>(&key::payer_pick(&one.record))
            .await?;
        if pick.is_some_and(|p| p.sender == sender && p.msg_id == one.stored.message().msg_id) {
            return Ok(ProofWait::Opens { picked: true });
        }
        let mut senders: Vec<[u8; 32]> = all
            .iter()
            .filter(|o| o.settlement == one.settlement)
            .map(|o| o.stored.sender())
            .collect();
        senders.sort_unstable();
        senders.dedup();
        Ok(ProofWait::PayerToPick { senders })
    }

    /// Whether the client keeps a batch that opens a record of `settlement` with one of the
    /// proofs waiting in `all`, whatever its endpoint: that proof's own later write (`hw/`) or
    /// a receipt's (`ob/`, [`Paykit::held_write_kept`]).
    pub(crate) async fn opening_kept(
        &mut self,
        settlement: &[u8],
        all: &[Waiting],
    ) -> Result<bool> {
        for one in all.iter().filter(|w| w.settlement == settlement) {
            if self.held_write_kept(&one.stored).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The pass over the waiting proofs a receive makes before it reads the feed
    /// ([`Paykit::open_waiting_proofs`]): not while the payer side waits for its scope keys
    /// or its listing, as after the read.
    pub(crate) async fn open_proofs_before_read(&mut self) -> Result<()> {
        let keys = self.scope_keys_awaited().await?;
        if self.payer_waits(keys).await? {
            return Ok(());
        }
        Box::pin(self.open_waiting_proofs()).await
    }

    /// Open each record whose earliest waiting proof may open it, with that proof alone, and
    /// tell the user of the payments that wait for a pick (Paykit spec 8.4). Run in each
    /// receive before the read, so every proof that can open its record has opened before
    /// the read's steps admit later replies under the bounds, and after the read, before the
    /// kept replies are placed, so a record opened here takes the later proofs kept for it
    /// in the same pass. A stored entry's proof is opened by its own placement
    /// (`stored.rs`), through [`Paykit::may_open`].
    pub(crate) async fn open_waiting_proofs(&mut self) -> Result<()> {
        // The read between two passes may have opened records.
        self.standing_changed();
        let waiting = self.waiting().await?;
        // A proof isn't judged on a copy of the lists behind them: one read comes first.
        self.read_lists_if_behind(!waiting.is_empty()).await?;
        self.proofs_waiting = Some(!waiting.is_empty());
        self.clear_stale_picks(&waiting).await?;
        let all = waiting;
        // One record of a settlement opens per pass: the others are judged against it at the
        // next.
        let mut decided = std::collections::BTreeSet::new();
        for one in &all {
            if decided.contains(&one.settlement) {
                continue;
            }
            match self.judge(one, &all).await? {
                ProofWait::Opens { picked } => {
                    // A proof past its 30 days is given up, not opened (Paykit spec 8.1).
                    if self.past_its_window(one).await? {
                        continue;
                    }
                    decided.insert(one.settlement.clone());
                    // The method states this sender paid: a pick of another sender, on any
                    // record of the settlement, ends.
                    if !picked {
                        for other in all.iter().filter(|o| o.settlement == one.settlement) {
                            if other.stored.sender() != one.stored.sender() {
                                self.end_pick_of(other).await?;
                            }
                        }
                    }
                    let Some(kept_key) = &one.kept_key else {
                        continue;
                    };
                    self.open_alone(one, kept_key).await?;
                }
                ProofWait::OpeningPending => {
                    decided.insert(one.settlement.clone());
                }
                // Another sender paid: nothing is left to pick for this record.
                ProofWait::PaidByOther => {
                    self.end_pick_of(one).await?;
                    self.local_delete(&pick_needed(&one.record)).await?;
                }
                ProofWait::PayerToPick { .. } => {
                    self.raise_settlement_notice(
                        crate::SettlementSubject::PickNeeded { record: one.record },
                        one.stored.sender(),
                    )
                    .await?;
                }
                ProofWait::NotConfirmed | ProofWait::MethodUnavailable | ProofWait::SenderHeld => {}
            }
        }
        Ok(())
    }

    /// Clear the picks and pick notices of records no proof in `waiting` waits for any more:
    /// opened otherwise, such as by a stored entry's proof or another own app, or whose
    /// proofs all went, given up or dropped (Paykit spec 8.4, "Who paid").
    pub(crate) async fn clear_stale_picks(&mut self, waiting: &[Waiting]) -> Result<()> {
        // A pick names one proof: it goes once that proof no longer waits, whatever else
        // waits for the record, so a re-sent copy is never taken as picked.
        for (rest, pick) in self.local_scan::<PayerPick>(key::PAYER_PICKS).await? {
            let at = format!("{}{rest}", key::PAYER_PICKS);
            let Some(StateKey::PayerPick(record)) = StateKey::parse(at.as_bytes()) else {
                return Err(PaykitError::corrupt());
            };
            if !waiting.iter().any(|w| {
                w.record == record
                    && w.stored.sender() == pick.sender
                    && w.stored.message().msg_id == pick.msg_id
            }) {
                self.local_delete(&at).await?;
            }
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
            if !waiting.iter().any(|w| w.record == record) {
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
        self.end_pick(&mut tx, &one.record, &one.stored).await?;
        self.standing_changed();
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

    /// End the pick of `one`'s record when it names `one`, telling the host (Paykit spec
    /// 8.4, "Who paid").
    async fn end_pick_of(&mut self, one: &Waiting) -> Result<()> {
        let at = key::payer_pick(&one.record);
        let Some(pick) = self.local_get::<PayerPick>(&at).await? else {
            return Ok(());
        };
        if pick.sender != one.stored.sender() || pick.msg_id != one.stored.message().msg_id {
            return Ok(());
        }
        let mut tx = Tx::default();
        tx.delete(&at);
        self.pick_ended(&mut tx, &one.record, &one.stored).await?;
        self.local_commit(tx).await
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
    ) -> Result<()> {
        let all = self.waiting().await?;
        let mut records = std::collections::BTreeSet::from([*record]);
        if let Some((_, settlement)) =
            unrequested_target(opener, |e, p| self.rail.settlement_id(e, p))
        {
            records.extend(
                all.iter()
                    .filter(|w| w.settlement == settlement)
                    .map(|w| w.record),
            );
        }
        for at_record in records {
            // Nothing is left to pick for any record of the settlement once one opens.
            tx.delete(&pick_needed(&at_record));
            let at = key::payer_pick(&at_record);
            tx.delete(&at);
            let Some(pick) = self.local_get::<PayerPick>(&at).await? else {
                continue;
            };
            if pick.sender == opener.sender() {
                continue;
            }
            let picked = all.iter().find(|w| {
                w.record == at_record
                    && w.stored.sender() == pick.sender
                    && w.stored.message().msg_id == pick.msg_id
            });
            // A picked proof no longer kept names nothing the host could act on.
            if let Some(picked) = picked {
                self.pick_ended(tx, &at_record, &picked.stored).await?;
            }
        }
        Ok(())
    }

    /// The notice that the pick of `picked`'s sender for `record` ended, put in `tx` unless
    /// kept already.
    async fn pick_ended(
        &mut self,
        tx: &mut Tx,
        record: &[u8; 32],
        picked: &StoredMessage,
    ) -> Result<()> {
        let subject = crate::SettlementSubject::PickEnded {
            record: *record,
            proof: picked.hash(),
        };
        let at = format!("{}{}", key::SETTLEMENT_NOTICES, subject.path());
        if self.kept_notice(&at).await?.is_none() {
            let notice = crate::notices::KeptNotice::settlement(
                subject,
                Some(picked.sender()),
                self.service_time().unwrap_or(0),
            );
            tx.put(&at, &notice)?;
        }
        Ok(())
    }

    /// Whether `stored`, a stored entry's proof of a payment without a request, may open its
    /// record now: no proof the inbox accepted earlier for that record may, and it may
    /// (Paykit spec 8.1, "Stored entries"; 8.4).
    pub(crate) async fn may_open(&mut self, stored: &StoredMessage) -> Result<bool> {
        let all = self.waiting().await?;
        let msg_id = &stored.message().msg_id;
        let Some(index) = all.iter().position(|w| {
            w.kept_key.is_none()
                && &w.stored.message().msg_id == msg_id
                && w.stored.sender() == stored.sender()
        }) else {
            return Ok(false);
        };
        let record = all[index].record;
        for (at, one) in all.iter().enumerate().take(index + 1) {
            if one.record != record {
                continue;
            }
            match self.judge(one, &all).await? {
                // A proof past its 30 days is given up, not opened (Paykit spec 8.1).
                ProofWait::Opens { .. } if self.past_its_window(one).await? => {}
                ProofWait::Opens { .. } => return Ok(at == index),
                ProofWait::OpeningPending => return Ok(false),
                _ => {}
            }
        }
        Ok(false)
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
        for one in all.iter().filter(|w| w.record == *record) {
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
