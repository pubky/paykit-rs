//! Which of the payer's records are finished (Paykit spec 6.1, "Which records move").

use std::collections::BTreeMap;

use paykit_lib::allowances::{EntryOutcome, Ledger};
use paykit_lib::bodies::{Body, PaymentProof};
use paykit_lib::collections::Collection;
use paykit_lib::records::{ActivityRecord, ActivitySide, RecordBinding, StoredMessage};
use paykit_lib::{AllowanceId, AttemptId};
use pubky_dispatch_client::app::{AppError, ClaimEvidence, SharedRecord};
use pubky_dispatch_core::claims::{ClaimStatus, ClaimView, Outcome};

use super::{Judgement, Past, Unplaced};
use crate::error::{PaykitError, Result};
use crate::journal::{JournalEntry, Stage};
use crate::loss::LossState;
use crate::pay::{history_vouches, Verdict};
use crate::paykit::Paykit;
use crate::state::key;

/// What judging the payer's records takes, read once for all of them.
#[derive(Default)]
pub(super) struct Payers {
    /// Once this app was found to need no proof here.
    attempts: Option<Attempts>,
    /// Whether none of the others can be judged now.
    pub(super) stopped: bool,
}

/// What this app holds of the attempts on the identity's payments.
#[derive(Default)]
struct Attempts {
    journal: Vec<JournalEntry>,
    ledgers: Vec<HeldLedger>,
}

/// An Allowance's ledger in the write this app holds.
struct HeldLedger {
    ledger: Ledger,
    /// Whether the executor of the Allowance wrote it, at the service the app follows now, and
    /// nothing about it is in doubt. What another one lists is an attempt all the same.
    believed: bool,
    written_at_ms: Option<u64>,
}

/// What a ledger says of an attempt.
enum Counts {
    /// It is listed `done`: no later write of the ledger takes that back (Paykit wire 5.5).
    Paid,
    /// It is listed as open, `unknown` or `failed`: the proof in the payment's record is what
    /// counts it (Paykit spec 8.3, "`failed` releases").
    NotPaid,
    /// It isn't listed.
    Unlisted,
}

impl Paykit {
    /// The payer's record `held` if it is finished: no attempt on it but the one proved can still
    /// turn out paid, which takes a request for its claim.
    pub(super) async fn finished_payer(
        &mut self,
        held: SharedRecord,
        payers: &mut Payers,
        unplaced: &Unplaced,
    ) -> Result<Option<Past>> {
        if payers.stopped {
            return Ok(None);
        }
        let Some(payment) = self.payment_over(held, payers, unplaced).await? else {
            return Ok(None);
        };
        let over = match &payers.attempts {
            _ if self.judged.is_finished(&payment.held) => Ok(true),
            Some(attempts) => self.no_other_can_pay(&payment, attempts).await,
            None => Err(PaykitError::corrupt()),
        };
        match over {
            Ok(true) => {
                self.judged.keep(&payment.held, Judgement::Finished);
                return Ok(Some(payment));
            }
            // A claim that would let it go later isn't asked for again before the app is opened
            // again.
            Ok(false) => self.judged.stays_from(&payment.held, u64::MAX),
            // The service can't be asked now, for the others either.
            Err(PaykitError::Client(error)) if matches!(error.unkept(), AppError::Transport(_)) => {
                payers.stopped = true;
            }
            Err(error) => return Err(error),
        }
        Ok(None)
    }

    /// The payer's record `held` where it holds the payer's proof and nothing this app holds
    /// speaks against moving it. An app that may need every proof here goes on with none.
    async fn payment_over(
        &mut self,
        held: SharedRecord,
        payers: &mut Payers,
        unplaced: &Unplaced,
    ) -> Result<Option<Past>> {
        let Some(payment) = self.past(ActivitySide::Payer, held).await? else {
            return Ok(None);
        };
        let attempts = match payers.attempts.take() {
            Some(attempts) => attempts,
            None if self.needs_every_proof().await => {
                payers.stopped = true;
                return Ok(None);
            }
            None => self.attempts_held().await?,
        };
        let attempts = payers.attempts.insert(attempts);
        let stays = attempts.unfinished(&self.obligation_of(&payment.record)?)
            || !self.counted_without(&payment, attempts).await?
            || self.something_waits(&payment, unplaced).await?;
        Ok((!stays).then_some(payment))
    }

    /// Whether this app may need every proof of the identity's payments here: it executes
    /// Allowances, and its payment method gives the payer's complete history or can't say
    /// whether it does. The executor then looks each payment of that history up in the payer's
    /// records, those made by hand included, and pays nothing while it can't tell whose one is
    /// (Paykit spec 8.3).
    async fn needs_every_proof(&mut self) -> bool {
        self.holds("paykit_allowance_execute")
            && (self.complete_history_answer == Some(true)
                || !matches!(self.read_wallet_history().await, Some(None)))
    }

    async fn attempts_held(&self) -> Result<Attempts> {
        let journal = self.journal_with_facts().await?;
        let mut ledgers = Vec::new();
        for held in self
            .app
            .records_of(Collection::AllowanceLedgers.name())
            .await?
        {
            let Some(Ok(ledger)) = held.content.value().map(Ledger::from_json) else {
                continue;
            };
            let (counterparty, id) = (&ledger.counterparty, &ledger.allowance_id);
            let believed = Box::pin(self.believed_copy(counterparty, id)).await?;
            ledgers.push(HeldLedger {
                believed: believed.as_ref() == Some(&ledger),
                ledger,
                written_at_ms: held.written_at_ms,
            });
        }
        Ok(Attempts {
            journal: journal.into_iter().map(|(entry, _)| entry).collect(),
            ledgers,
        })
    }

    /// The obligation the attempts on `record` are for (Paykit wire 1.5).
    fn obligation_of(&self, record: &ActivityRecord) -> Result<[u8; 32]> {
        let payee = &record.counterparty;
        Ok(match record.binding()? {
            RecordBinding::Request { request_hash } => self.obligation(payee, &request_hash, 0),
            RecordBinding::Period {
                request_hash,
                billing_period,
            } => self.obligation(payee, &request_hash, billing_period.start_secs()),
            RecordBinding::Unrequested => {
                self.payment_obligation(&record.attempt_id.ok_or_else(PaykitError::corrupt)?)
            }
        })
    }

    /// Whether every Allowance keeps its count when the record of `payment` is gone: this app
    /// reads the ledger of each one the record names, and the payment proved counts as spent in
    /// each ledger that the proof names or that lists its attempt.
    async fn counted_without(&self, payment: &Past, attempts: &Attempts) -> Result<bool> {
        let record = &payment.record;
        let Some(paid) = proof_of(record) else {
            return Ok(false);
        };
        let paid_under = paid.allowance_id.as_ref();
        let of = |kept: &HeldLedger, id: &AllowanceId| {
            kept.believed
                && kept.ledger.counterparty == record.counterparty
                && kept.ledger.allowance_id == *id
        };
        // A Billing Period's Allowances are those of its request (Paykit spec 8.3).
        let request = payment.request_record();
        let moved_to = request.reassociations.iter();
        let moved_to = moved_to.map(|moved| &moved.allowance_id);
        let mut named = moved_to.chain(&request.allowance_id).chain(paid_under);
        if !named.all(|id| attempts.ledgers.iter().any(|kept| of(kept, id))) {
            return Ok(false);
        }
        for kept in &attempts.ledgers {
            let counted = match kept.counts(&paid.attempt_id) {
                Counts::Paid => true,
                Counts::NotPaid => false,
                Counts::Unlisted => {
                    !paid_under.is_some_and(|id| of(kept, id))
                        || self.compacted_as_paid(payment, kept).await?
                }
            };
            if !counted {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether only a compaction as paid can have taken the attempt of `payment` out of `kept`,
    /// which doesn't list it: the ledger counts compacted payments, it was written since the
    /// record was, and it isn't a copy from before the attempt that a provider loss brought back,
    /// as it can be while the request may have been paid before the loss (Paykit spec 7.3).
    async fn compacted_as_paid(&self, payment: &Past, kept: &HeldLedger) -> Result<bool> {
        let written_since = kept
            .written_at_ms
            .zip(payment.held.written_at_ms)
            .is_some_and(|(ledger, record)| ledger >= record);
        let request = payment.request_record().request.as_ref();
        let may_be_older = match self.loss_state().await? {
            LossState::None => false,
            LossState::Unverified { .. } => true,
            LossState::Decisive(loss) => loss.boundary.uncertain(request),
        };
        Ok(kept.ledger.count > 0 && written_since && !may_be_older)
    }

    /// Whether no attempt on `payment` but the one proved can still turn out paid. Its claim shows
    /// none open or `unknown`, as a divergent one always does. For each other attempt that the
    /// claim, the journal or a ledger names, this app's payment method answers that the money
    /// didn't move: only the app that made an attempt can ask, so one of another own app keeps
    /// the record here. So does one that a restore may have lost from the journal, unless the
    /// method's history survives a restore ([`history_vouches`]): what another method answers may
    /// be from before it.
    async fn no_other_can_pay(&mut self, payment: &Past, attempts: &Attempts) -> Result<bool> {
        let record = &payment.record;
        let obligation = self.obligation_of(record)?;
        let Some(paid) = proof_of(record).map(|paid| paid.attempt_id) else {
            return Ok(false);
        };
        let mut others = attempts.on(&obligation);
        let claim = self.claim_of(&obligation).await?;
        for attempt in claim.iter().flat_map(|claim| &claim.attempts) {
            let id = AttemptId::from_bytes(attempt.attempt_id);
            match attempt.outcome {
                Outcome::Open | Outcome::Unknown => return Ok(false),
                // Paid as well, and its proof isn't here.
                Outcome::Done if paid != id => return Ok(false),
                Outcome::Done => {}
                Outcome::Failed => {
                    *others.entry(id).or_default() |= attempt.owner == self.app_id();
                }
            }
        }
        others.remove(&paid);
        if others.values().any(|own| !own) {
            return Ok(false);
        }
        let is_restored = self.local_holds(key::RESTORE_HOLD).await?;
        for attempt in others.into_keys() {
            let entry = self.journal_entry_on(&attempt, &obligation).await?;
            let is_lost = is_restored && entry.is_none();
            let vouches = |app: &Self| history_vouches(&app.rail.declaration(), is_lost);
            if !vouches(self) {
                return Ok(false);
            }
            let answer = Box::pin(self.own_verdict(attempt, &obligation)).await?;
            // The method may declare something else by the time it answers.
            if !matches!(answer, Ok((Verdict::NotMade, _))) || !vouches(self) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The claim of `obligation`: as the app keeps it once it is settled and has no attempt open,
    /// since it stays so while the service that showed it holds it, else as the service shows it
    /// now.
    async fn claim_of(&mut self, obligation: &[u8; 32]) -> Result<Option<ClaimView>> {
        let kept = self.app.claim_evidence(obligation).await?;
        if let Some(kept) = kept.filter(stays_settled) {
            return Ok(Some(kept.view));
        }
        Ok(self.read_claim(obligation).await?.map(|read| read.view))
    }
}

/// Whether the claim is as `kept` shows it for as long as it is there: settled, with no attempt
/// open, and shown by the service the app follows now. One that was brought there after a loss
/// can still take attempts from another own app's copy.
fn stays_settled(kept: &ClaimEvidence) -> bool {
    !kept.view_lost
        && !kept.gone
        && !kept.view.rebuilt
        && !kept.view.divergent
        && kept.view.status == ClaimStatus::Settled
        && !has_open_attempt(&kept.view)
}

impl Attempts {
    /// Whether this app is still at an attempt on `obligation`.
    fn unfinished(&self, obligation: &[u8; 32]) -> bool {
        self.journal.iter().any(|entry| {
            entry.obligation == *obligation
                && !matches!(entry.stage, Stage::Finished | Stage::Abandoned)
        })
    }

    /// The attempts on `obligation` that this app's journal has as handed to its payment method,
    /// and those the ledgers list, each with whether this app is known to have made it.
    fn on(&self, obligation: &[u8; 32]) -> BTreeMap<AttemptId, bool> {
        let mut found = BTreeMap::new();
        for HeldLedger { ledger, .. } in &self.ledgers {
            let entries = ledger.entries.iter();
            let entries = entries.map(|entry| (&entry.obligation, entry.attempt_id));
            let failed = ledger.failed.iter();
            let failed = failed.map(|entry| (&entry.obligation, entry.attempt_id));
            let ours = entries.chain(failed).filter(|(of, _)| *of == obligation);
            found.extend(ours.map(|(_, attempt)| (attempt, false)));
        }
        let journal = self.journal.iter();
        let journal =
            journal.filter(|entry| entry.obligation == *obligation && entry.past_staging());
        found.extend(
            journal
                .filter_map(|entry| AttemptId::parse(&entry.attempt_id).ok())
                .map(|attempt| (attempt, true)),
        );
        found
    }
}

impl HeldLedger {
    fn counts(&self, attempt: &AttemptId) -> Counts {
        let Ledger {
            entries, failed, ..
        } = &self.ledger;
        if failed.iter().any(|entry| entry.attempt_id == *attempt) {
            return Counts::NotPaid;
        }
        match entries.iter().find(|entry| entry.attempt_id == *attempt) {
            Some(entry) if entry.outcome == Some(EntryOutcome::Done) => Counts::Paid,
            Some(_) => Counts::NotPaid,
            None => Counts::Unlisted,
        }
    }
}

/// Whether an attempt on `claim` is open or `unknown`.
fn has_open_attempt(claim: &ClaimView) -> bool {
    let mut attempts = claim.attempts.iter();
    attempts.any(|attempt| matches!(attempt.outcome, Outcome::Open | Outcome::Unknown))
}

/// The payer's proof in `record`.
fn proof_of(record: &ActivityRecord) -> Option<&PaymentProof> {
    match record.proof.as_ref().map(StoredMessage::body) {
        Some(Body::PaymentProof(paid)) => Some(paid),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use paykit_lib::allowances::{CompactedFailed, LedgerEntry};
    use paykit_lib::records::UnknownMembers;
    use paykit_lib::{Asset, Decimal};
    use pubky_dispatch_client::clock::Clock;
    use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;

    use super::super::tests::{a_month_after, a_month_passes, asked, past_records, MSG_ID};
    use super::super::RequestHeld;
    use super::*;
    use crate::hold::HeldAnswer;
    use crate::loss::LossBoundary;
    use crate::rail::{Behaviour, FakeRail};
    use crate::testkit::{object, Party};
    use crate::PayOptions;

    const ATTEMPT: [u8; 16] = [7; 16];

    fn allowance() -> AllowanceId {
        AllowanceId::parse("d0efffb7-191b-4709-b6c7-e343af5500b4").unwrap()
    }

    /// The payer's proof of [`ATTEMPT`] for `request`, made under `allowance`, if under one.
    fn proof(request: [u8; 32], allowance: Option<&AllowanceId>) -> StoredMessage {
        let [alice, bob] = [("alice", "paykit_pay"), ("bob", "paykit_request")]
            .map(|(name, scope)| Party::new(name, "app", &[scope, "paykit_contacts"]));
        let mut body = serde_json::json!({
            "attempt_id": AttemptId::from_bytes(ATTEMPT).to_text(),
            "payment_app_id": pubky_dispatch_core::enc::app_id(&bob.keys.signing_public()),
            "payment_endpoint_identifier": "btc-lightning-bolt11",
            "proof": { "rail": "fake", "tx": "t1" },
        });
        if let Some(allowance) = allowance {
            body["allowance_id"] = allowance.as_str().into();
        }
        alice.message(&bob, "paykit.payment_proof", vec![request], object(body))
    }

    /// What a ledger has of [`ATTEMPT`].
    #[derive(Clone, Copy)]
    enum Listed {
        Entry(Option<EntryOutcome>),
        CompactedFailed,
        Not,
    }

    /// The one ledger the app holds, of [`allowance`] with `payee`.
    fn held(payee: [u8; 32], listed: Listed, count: u64, written_at_ms: Option<u64>) -> Attempts {
        let (attempt_id, value) = (AttemptId::from_bytes(ATTEMPT), Decimal::new("1").unwrap());
        let mut ledger = Ledger {
            counterparty: payee,
            allowance_id: allowance(),
            acceptance: [3; 32],
            entries: Vec::new(),
            spent: None,
            count,
            failed: Vec::new(),
            unknown: UnknownMembers::default(),
        };
        match listed {
            Listed::Entry(outcome) => ledger.entries.push(LedgerEntry {
                obligation: [4; 32],
                attempt_id,
                value,
                asset: Asset::new("btc").unwrap(),
                at: 1,
                outcome,
            }),
            Listed::CompactedFailed => ledger.failed.push(CompactedFailed {
                obligation: [4; 32],
                attempt_id,
                value,
            }),
            Listed::Not => {}
        }
        Attempts {
            journal: Vec::new(),
            ledgers: vec![HeldLedger {
                ledger,
                believed: true,
                written_at_ms,
            }],
        }
    }

    /// A proof is needed until every ledger that its Allowance has, or that lists its attempt,
    /// counts the attempt as spent. One that isn't listed counts only where a compaction as paid
    /// alone can have taken it out.
    #[tokio::test]
    async fn test_history_proof_stays_until_the_ledger_counts_it() {
        use EntryOutcome::{Done, Failed};
        use Listed::{Entry, Not};
        let (_w, _shop, mut wallet, _) = a_month_after().await;
        let mut past = past_records(&mut wallet, ActivitySide::Payer).await;
        let mut payment = past.pop().unwrap();
        let payee = payment.record.counterparty;
        let written = payment.held.written_at_ms.unwrap();
        for (named, listed, count, ledger_at, counted) in [
            (true, Entry(Some(Done)), 0, 1, true),
            (true, Entry(Some(Failed)), 0, written, false),
            (true, Entry(None), 0, written, false),
            (true, Listed::CompactedFailed, 1, written, false),
            (true, Not, 1, written, true),
            (true, Not, 1, written - 1, false),
            (true, Not, 0, written, false),
            // The proof names no Allowance, and a ledger lists its attempt all the same.
            (false, Entry(Some(Done)), 0, 1, true),
            (false, Entry(Some(Failed)), 0, written, false),
            (false, Listed::CompactedFailed, 1, written, false),
            (false, Not, 0, 1, true),
        ] {
            payment.record.proof = Some(proof([1; 32], named.then(allowance).as_ref()));
            let attempts = held(payee, listed, count, Some(ledger_at));
            let found = wallet.counted_without(&payment, &attempts).await.unwrap();
            let entry = attempts.ledgers[0].ledger.entries.first();
            assert_eq!(found, counted, "{named} {entry:?} {count} {ledger_at}");
        }
        // Without a date of the ledger's write, or without the ledger.
        payment.record.proof = Some(proof([1; 32], Some(&allowance())));
        for attempts in [held(payee, Not, 1, None), Attempts::default()] {
            assert!(!wallet.counted_without(&payment, &attempts).await.unwrap());
        }
        // A record that names an Allowance waits for its ledger though it was paid by hand.
        payment.record.proof = Some(proof([1; 32], None));
        payment.record.allowance_id = Some(allowance());
        let none = Attempts::default();
        assert!(!wallet.counted_without(&payment, &none).await.unwrap());
        let one = held(payee, Not, 0, None);
        assert!(wallet.counted_without(&payment, &one).await.unwrap());
        // A Billing Period's is named by its request's record.
        let mut request = payment.record.clone();
        payment.record.allowance_id = None;
        for (named, counted) in [(None, true), (Some(allowance()), false)] {
            request.allowance_id = named;
            payment.request = Some(RequestHeld {
                target: payment.target.clone(),
                record: request.clone(),
                held: payment.held.clone(),
                period: 0,
            });
            assert_eq!(
                wallet.counted_without(&payment, &none).await.unwrap(),
                counted
            );
        }
        // One that the app may not believe counts nothing.
        let mut doubted = held(payee, Entry(Some(Done)), 0, Some(written));
        doubted.ledgers[0].believed = false;
        payment.record.proof = Some(proof([1; 32], Some(&allowance())));
        let found = wallet.counted_without(&payment, &doubted).await;
        assert!(!found.unwrap());
        payment.record.proof = Some(proof([1; 32], None));
        // Another counterparty's Allowance of that ID is another one.
        let other = held([9; 32], Not, 0, None);
        assert!(!wallet.counted_without(&payment, &other).await.unwrap());
        payment.request = None;
        // After a provider loss the ledger may be a copy from before the attempt.
        payment.record.proof = Some(proof([1; 32], Some(&allowance())));
        let compacted = held(payee, Not, 1, Some(written));
        let request = payment.record.request.as_ref().unwrap();
        let sent = request.message().created_at_ms;
        for (until_ms, counted) in [
            (sent - CLOCK_TOLERANCE_MS, true),
            (sent - CLOCK_TOLERANCE_MS + 1, false),
        ] {
            let loss = LossBoundary {
                generation: 2,
                declared_at_ms: 1,
                uncertain_until_ms: until_ms,
            };
            wallet.local_put(key::LOSS_BOUNDARY, &loss).await.unwrap();
            let found = wallet.counted_without(&payment, &compacted).await.unwrap();
            assert_eq!(found, counted, "{until_ms}");
        }
        // The payee dated its request later than the inbox took it.
        let request = payment.record.request.as_ref().unwrap();
        let body = request.message().body.clone();
        let [alice, bob] = [("alice", "paykit_pay"), ("bob", "paykit_request")]
            .map(|(name, scope)| Party::new(name, "app", &[scope, "paykit_contacts"]));
        for (accepted_ms, counted) in [(sent, true), (sent - 1, false)] {
            let loss = LossBoundary {
                generation: 2,
                declared_at_ms: 1,
                uncertain_until_ms: sent,
            };
            wallet.local_put(key::LOSS_BOUNDARY, &loss).await.unwrap();
            let request = bob.message_accepted(
                &alice,
                "paykit.payment_request",
                body.clone(),
                sent + CLOCK_TOLERANCE_MS,
                Some(accepted_ms),
            );
            payment.record.request = Some(request);
            let found = wallet.counted_without(&payment, &compacted).await.unwrap();
            assert_eq!(found, counted, "{accepted_ms}");
        }
    }

    /// A claim this app keeps says nothing once its service is lost or deleted it: another own app
    /// may have begun again there.
    #[tokio::test]
    async fn test_history_kept_claim_says_nothing_once_it_may_have_begun_again() {
        let (w, mut shop, mut wallet, request) = asked().await;
        let paid = wallet.pay_request(&request, PayOptions::default()).await;
        paid.outcome.unwrap();
        let obligation = wallet.obligation(&request.payee, &request.request_hash, 0);
        let claim = wallet.claim_of(&obligation).await.unwrap().unwrap();
        assert_eq!(claim.status, ClaimStatus::Settled);
        let kept = wallet.app.claim_evidence(&obligation).await.unwrap();
        let mut kept = kept.unwrap();
        assert!(stays_settled(&kept));
        let doubts: [fn(&mut ClaimEvidence, bool); 3] = [
            |kept, so| kept.view_lost = so,
            |kept, so| kept.view.rebuilt = so,
            |kept, so| kept.view.divergent = so,
        ];
        for doubt in doubts {
            doubt(&mut kept, true);
            assert!(!stays_settled(&kept));
            doubt(&mut kept, false);
        }
        for _ in 0..3 {
            a_month_passes(&w, [&mut wallet, &mut shop]).await;
        }
        assert!(wallet.read_claim(&obligation).await.unwrap().is_none());
        let kept = wallet.app.claim_evidence(&obligation).await.unwrap();
        let kept = kept.unwrap();
        assert!(kept.gone && kept.view.status == ClaimStatus::Settled);
        assert!(wallet.claim_of(&obligation).await.unwrap().is_none());
    }

    /// The claim, this app's journal and the ledgers each show attempts on a payment. It stays
    /// while one of them may have paid and its proof isn't in the record.
    #[tokio::test]
    async fn test_history_payment_waits_for_every_attempt_on_it() {
        let (w, mut shop, mut wallet, request) = asked().await;
        let paid = wallet.pay_request(&request, PayOptions::default()).await;
        paid.outcome.unwrap();
        a_month_passes(&w, [&mut wallet, &mut shop]).await;
        let mut past = past_records(&mut wallet, ActivitySide::Payer).await;
        let mut payment = past.pop().unwrap();
        let none = Attempts::default();
        assert!(wallet.no_other_can_pay(&payment, &none).await.unwrap());
        // The claim shows the attempt `done`, and the record has no proof or another one's.
        let paid = payment.record.proof.clone();
        for shown in [None, Some(proof(request.request_hash, None))] {
            payment.record.proof = shown;
            assert!(!wallet.no_other_can_pay(&payment, &none).await.unwrap());
        }
        payment.record.proof = paid;
        // Another attempt, which the claim doesn't show and the payment method doesn't know.
        let obligation = wallet.obligation_of(&payment.record).unwrap();
        let mut listed = held(request.payee, Listed::CompactedFailed, 1, None);
        listed.ledgers[0].ledger.failed[0].obligation = obligation;
        assert!(!wallet.no_other_can_pay(&payment, &listed).await.unwrap());
        for (stage, over) in [(Stage::Paying, false), (Stage::Recorded, true)] {
            let entry = JournalEntry {
                obligation,
                stage,
                ..crate::journal::tests::paying(request.payee, request.request_hash)
            };
            let journaled = Attempts {
                journal: vec![entry],
                ..Attempts::default()
            };
            let found = wallet.no_other_can_pay(&payment, &journaled).await;
            assert_eq!(found.unwrap(), over, "{stage:?}");
        }
    }

    /// A claim that shows an attempt open keeps the record, whatever proof that holds.
    #[tokio::test]
    async fn test_history_payment_waits_while_its_claim_is_open() {
        let (w, _shop, mut wallet, request) = asked().await;
        let rail = FakeRail::with_clock(Arc::clone(&w.clock) as Arc<dyn Clock>);
        rail.next(Behaviour::Hang);
        wallet.rail = Arc::new(rail);
        let paid = wallet.pay_request(&request, PayOptions::default()).await;
        paid.outcome.unwrap();
        let held = wallet.app.records_of(Collection::PayerActivity.name());
        let held = held.await.unwrap().pop().unwrap();
        let bound = wallet.bound_record(ActivitySide::Payer, &held).unwrap();
        let (target, mut record) = bound.unwrap();
        record.proof = Some(proof(request.request_hash, None));
        let payment = Past {
            held,
            target,
            record,
            request: None,
            since_ms: 0,
        };
        let none = Attempts::default();
        assert!(!wallet.no_other_can_pay(&payment, &none).await.unwrap());
    }

    /// How many records of `wallet` would be judged by their claims, though they fill no file.
    async fn over(wallet: &mut Paykit) -> usize {
        let unplaced = wallet.unplaced_messages().await.unwrap();
        let mut payers = Payers::default();
        let mut over = 0;
        let held = wallet.app.records_of(Collection::PayerActivity.name());
        for held in held.await.unwrap() {
            let payment = wallet.payment_over(held, &mut payers, &unplaced).await;
            over += usize::from(payment.unwrap().is_some());
        }
        over
    }

    /// A payment this app is still at isn't judged, though its record has the proof.
    #[tokio::test]
    async fn test_history_payment_waits_for_the_end_of_its_attempt() {
        let (_w, _shop, mut wallet, _) = a_month_after().await;
        let (paid, _) = wallet.journal_with_facts().await.unwrap().pop().unwrap();
        let unplaced = wallet.unplaced_messages().await.unwrap();
        for (stage, judged) in [(Stage::Finished, true), (Stage::RailPaid, false)] {
            let entry = JournalEntry {
                stage,
                ..paid.clone()
            };
            let mut payers = Payers {
                attempts: Some(Attempts {
                    journal: vec![entry],
                    ..Attempts::default()
                }),
                ..Payers::default()
            };
            let held = wallet.app.records_of(Collection::PayerActivity.name());
            let held = held.await.unwrap().pop().unwrap();
            let payment = wallet.payment_over(held, &mut payers, &unplaced).await;
            assert_eq!(payment.unwrap().is_some(), judged, "{stage:?}");
        }
    }

    /// A request whose answer still waits to be sent isn't judged.
    #[tokio::test]
    async fn test_history_request_waits_for_its_unsent_answer() {
        let (_w, _shop, mut wallet, request) = a_month_after().await;
        assert_eq!(over(&mut wallet).await, 1);
        for (request_hash, judged) in [([9; 32], 1), (request.request_hash, 0)] {
            let answer = HeldAnswer {
                restored: false,
                payee: request.payee,
                msg_id: MSG_ID.into(),
                request_hash,
            };
            let at = key::held_answer(&answer.payee, &answer.msg_id);
            wallet.local_put(&at, &answer).await.unwrap();
            assert_eq!(over(&mut wallet).await, judged);
        }
    }
}
