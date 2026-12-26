//! Verified outcomes shown to the executor of an Allowance (Paykit spec 8.3).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use paykit_lib::allowances::{record_outcomes, AttemptEvidence, ClaimState, EntryOutcome, Ledger};
use paykit_lib::records::{ActivityRecord, RecordBinding};
use paykit_lib::{AttemptId, Body, Decimal};
use pubky_dispatch_client::app::{KeptOp, OpBatch, RecordRead, RecordTarget};
use pubky_dispatch_core::claims::Outcome;
use pubky_dispatch_core::ops::Condition;

use super::evidence::AppliedRecord;
use super::restore::LedgerRead;
use super::ReservationClaim;
use crate::activity::ActivityTarget;
use crate::{Paykit, Result};

/// The payer history read by one ledger reconciliation, bound at the expected record keys.
#[derive(Default)]
pub(super) struct PayerHistory {
    records: Option<Vec<BoundPayerRecord>>,
    indices: HashMap<[u8; 32], usize>,
    reads: HashMap<[u8; 32], Arc<RecordRead>>,
}

struct BoundPayerRecord {
    key: [u8; 32],
    activity: Option<Arc<ActivityRecord>>,
}

impl PayerHistory {
    pub(super) async fn activities(
        &mut self,
        paykit: &Paykit,
    ) -> Result<Vec<([u8; 32], Arc<ActivityRecord>)>> {
        if self.records.is_none() {
            let records: Vec<_> = paykit
                .payer_records_with_keys()
                .await?
                .into_iter()
                .map(|(key, activity)| BoundPayerRecord {
                    key,
                    activity: Some(Arc::new(activity)),
                })
                .collect();
            self.indices = records
                .iter()
                .enumerate()
                .map(|(index, bound)| (bound.key, index))
                .collect();
            self.records = Some(records);
        }
        Ok(self
            .records
            .iter()
            .flatten()
            .filter_map(|bound| {
                bound
                    .activity
                    .as_ref()
                    .map(|activity| (bound.key, Arc::clone(activity)))
            })
            .collect())
    }

    fn activity(&self, expected: [u8; 32]) -> Option<Arc<ActivityRecord>> {
        self.records
            .as_ref()?
            .get(*self.indices.get(&expected)?)?
            .activity
            .as_ref()
            .map(Arc::clone)
    }

    fn replace(&mut self, expected: [u8; 32], activity: Option<ActivityRecord>) {
        if let Some(bound) = self
            .indices
            .get(&expected)
            .and_then(|index| self.records.as_mut()?.get_mut(*index))
        {
            bound.activity = activity.map(Arc::new);
        }
    }

    pub(super) async fn read(
        &mut self,
        paykit: &mut Paykit,
        target: &ActivityTarget,
        expected: [u8; 32],
    ) -> Result<Arc<RecordRead>> {
        if let Some(read) = self.reads.get(&expected) {
            return Ok(Arc::clone(read));
        }
        let read = Arc::new(
            paykit
                .app
                .read_record_fresh(&target.record_target())
                .await?,
        );
        if let RecordRead::Fresh(fresh) = read.as_ref() {
            let activity = paykit.read_activity(target, Some(fresh));
            self.replace(expected, activity);
        }
        self.reads.insert(expected, Arc::clone(&read));
        Ok(read)
    }
}

impl Paykit {
    /// The entries this app keeps of the claims of `obligations`, for
    /// [`super::evidence::ClaimResults`].
    pub(super) async fn claim_ops(
        &self,
        obligations: impl IntoIterator<Item = [u8; 32]>,
    ) -> Result<Vec<KeptOp>> {
        let mut ops = Vec::new();
        for obligation in obligations.into_iter().collect::<BTreeSet<_>>() {
            ops.extend(self.app.kept_claim_ops(&obligation).await?);
        }
        Ok(ops)
    }

    async fn submit_outcomes(
        &mut self,
        record: &[u8; 32],
        checked: super::restore::ReconciledLedger,
    ) -> Result<()> {
        let Condition::RecordCurrent { key: ledger, .. } = checked.current else {
            return Err(crate::PaykitError::corrupt());
        };
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
        let prepared = checked.stage(self, batch, Vec::new(), true).await?;
        let applied = self.submit(prepared).await?;
        let name = pubky_dispatch_core::enc::b64(&ledger);
        let revision = applied
            .proofs
            .iter()
            .find(|p| p.body().object == name)
            .and_then(|p| p.record_revision().ok())
            .ok_or_else(super::preparation::written_unverified)?;
        Box::pin(self.executor_base(record, LedgerRead::Applied(revision)))
            .await?
            .ok_or_else(super::preparation::written_unverified)?;
        Ok(())
    }

    /// Copy outcomes from authenticated claims and payer records after receive and resume.
    pub(crate) async fn record_ledger_outcomes(&mut self) -> Result<()> {
        if !self.holds("paykit_allowance_execute") {
            return Ok(());
        }
        for (_, history) in self
            .local_scan::<super::ExecutorHistory>(crate::state::key::EXECUTOR_CHECKPOINTS)
            .await?
        {
            let first = history.0.first().ok_or_else(crate::PaykitError::corrupt)?;
            let id = paykit_lib::AllowanceId::parse(&first.allowance_id)?;
            let record = self.app.record_key(&crate::allowances::allowance_target(
                &first.counterparty,
                &id,
            ))?;
            let target = super::checkpoint::ledger_target(&first.counterparty, &id);
            let result = async {
                if self.nothing_to_copy(&record, &target, &history).await? {
                    return Ok(());
                }
                let Some(mut checked) =
                    Box::pin(self.executor_from_history(&record, LedgerRead::Inventory, history))
                        .await?
                else {
                    return Ok(());
                };
                if let Some(next) =
                    record_outcomes(&checked.terms, &checked.ledger, &checked.facts)?
                {
                    checked.ledger = next;
                    Box::pin(self.submit_outcomes(&record, checked)).await?;
                }
                Ok(())
            }
            .await;
            let result: Result<()> = result;
            if let Err(error) = result {
                crate::pay::unless_stop(error)?;
            }
        }
        Ok(())
    }

    /// Whether the copies this app holds already show that a full read of the ledger at
    /// `target`, of the Allowance at `record`, would copy no outcome into it (Paykit spec 8.3,
    /// Outcomes in the ledger). The feed's read has just updated them. A ledger whose every
    /// attempt is `done` has nothing to copy. Any other is left unread only where all of these
    /// hold; whatever the copies can't answer is read:
    ///
    /// - the executor holds one checkpoint, followed its ledger up to now, and no provider
    ///   loss ended the grant's history;
    /// - the ledger held is the write it accepted last, with no doubt about it;
    /// - the kept claim of each attempt without an outcome still shows it open or unknown,
    ///   and that of each failed one shows it `failed`;
    /// - no payer record held has a proof of one of them;
    /// - the payment method would say nothing of them that the resume doesn't ask for
    ///   ([`Self::resume_learns`]).
    ///
    /// This never authorizes a write or a payment. A copy that lags delays only the copying of
    /// an outcome: the read before a reservation takes every claim, payer record and answer
    /// of the method again.
    async fn nothing_to_copy(
        &self,
        record: &[u8; 32],
        target: &RecordTarget,
        history: &super::ExecutorHistory,
    ) -> Result<bool> {
        let batches = crate::state::key::ledger_batches(record);
        let batches = self
            .local_scan::<crate::state::LedgerBatchIds>(&batches)
            .await?;
        let held = self
            .app
            .shared_record(&self.app.record_key(target)?)
            .await?;
        let Some(held) = held.filter(|_| batches.is_empty()) else {
            return Ok(false);
        };
        let Some(ledger) = held.content.value().and_then(|v| Ledger::from_json(v).ok()) else {
            return Ok(false);
        };
        let failed = ledger.failed.iter().map(|item| {
            let outcome = Some(EntryOutcome::Failed);
            (item.attempt_id, item.obligation, outcome)
        });
        let undone: Vec<_> = ledger
            .entries
            .iter()
            .filter(|entry| entry.outcome != Some(EntryOutcome::Done))
            .map(|entry| (entry.attempt_id, entry.obligation, entry.outcome))
            .chain(failed)
            .collect();
        if undone.is_empty() {
            return Ok(true);
        }
        let [checkpoint] = history.0.as_slice() else {
            return Ok(false);
        };
        let accepted = checkpoint
            .later
            .as_ref()
            .and_then(|kept| AppliedRecord::current(&self.app, target, &held, kept));
        if !checkpoint.followed() || checkpoint.lost(&self.app) || accepted.is_none() {
            return Ok(false);
        }
        let counted = match &checkpoint.resumed {
            Some(resumed) => resumed
                .attempts()
                .ok_or_else(crate::PaykitError::corrupt)?
                .into_iter()
                .map(|(id, _)| id)
                .collect(),
            None => HashSet::new(),
        };
        for (attempt, obligation, outcome) in &undone {
            let Some(claim) = self.app.claim_evidence(obligation).await? else {
                return Ok(false);
            };
            let shown = claim.view.attempt(&attempt.to_bytes()).map(|a| a.outcome);
            let unchanged = match outcome {
                None => matches!(shown, Some(Outcome::Open | Outcome::Unknown)),
                Some(_) => shown == Some(Outcome::Failed),
            };
            if !unchanged
                || claim.view.rebuilt
                || claim.view.divergent
                || !self.resume_learns(attempt, obligation, &counted).await?
            {
                return Ok(false);
            }
        }
        for (_, activity) in self.payer_records_with_keys().await? {
            let proven = self.allowance_proof(&activity, &ledger)?;
            if proven.is_some_and(|(id, _)| undone.iter().any(|(undone, ..)| *undone == id)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether leaving `attempt` of `obligation`, which the ledger doesn't hold `done`, out of a
    /// receive's read loses no answer of the payment method: every answer that read would get
    /// is one the resume still asks for, or one that can't come. This installation's journal
    /// must hold the attempt, since the resume asks only for what is journaled, and:
    ///
    /// - the resume still asks and can be answered: the entry is open, or finished with the
    ///   method's history still to be asked, and that history still covers it
    ///   ([`crate::pay::history_covers`]; Paykit spec 7.2, "What a payment method declares");
    /// - or no payment started for it, so the method has none to show;
    /// - or the method gives no complete history, and that read's own lookups ask nothing of
    ///   it: a confirmed resume counted it spent (`counted`; Paykit spec 8.3, Resuming on
    ///   confirmation), or the method keeps no history or one with a retention
    ///   ([`Paykit::own_attempts_inventory`]).
    ///
    /// A complete history can show an attempt paid after the lookups' retention passed, and one
    /// a confirmed resume counted. Those, another installation's attempts and those made after
    /// the backup a restore took are learned paid only by that read, which is what shows
    /// their request paid.
    async fn resume_learns(
        &self,
        attempt: &AttemptId,
        obligation: &[u8; 32],
        counted: &HashSet<AttemptId>,
    ) -> Result<bool> {
        let Some(entry) = self.journal_entry_on(attempt, obligation).await? else {
            return Ok(false);
        };
        let declared = self.rail.declaration();
        let own_lookups = declared.history && declared.history_retention_ms.is_none();
        let read_asks = super::declares_complete_history(&declared)
            || own_lookups && !counted.contains(attempt);
        // A rebuilt entry holds no handoff time, so nothing says that a history with a
        // retention still covers it ([`crate::journal::JournalEntry::handoff_journaled_at`]).
        let covered = crate::pay::history_covers(&declared, &entry, self.now())
            && (declared.history_retention_ms.is_none() || entry.handoff_journaled_at().is_some());
        let resume_asks = covered && (entry.open() || entry.failed_by_method || entry.ask_method);
        Ok(!read_asks || resume_asks || entry.no_payment_started())
    }

    /// The obligation of the activity's own request or occurrence with the ledger's
    /// counterparty, whether or not the record holds a proof yet.
    fn activity_obligation(
        &self,
        activity: &ActivityRecord,
        ledger: &Ledger,
    ) -> Result<Option<[u8; 32]>> {
        if activity.counterparty != ledger.counterparty {
            return Ok(None);
        }
        let (request, period) = match activity.binding()? {
            RecordBinding::Request { request_hash } => (request_hash, None),
            RecordBinding::Period {
                request_hash,
                billing_period,
            } => (request_hash, Some(billing_period)),
            RecordBinding::Unrequested => return Ok(None),
        };
        Ok(Some(self.obligation(
            &activity.counterparty,
            &request,
            period.map_or(0, |p: paykit_lib::periods::PeriodRef| p.start_secs()),
        )))
    }

    /// Bind each signed payer proof to its activity's own request or occurrence and
    /// the original reservation. A payment method result alone cannot be copied.
    fn allowance_proof(
        &self,
        activity: &ActivityRecord,
        ledger: &Ledger,
    ) -> Result<Option<(AttemptId, [u8; 32])>> {
        let Some(proof) = activity.proof.as_ref() else {
            return Ok(None);
        };
        let Body::PaymentProof(paid) = proof.body() else {
            return Ok(None);
        };
        if activity.counterparty != ledger.counterparty
            || proof.sender() != self.identity()
            || paid.allowance_id.as_ref() != Some(&ledger.allowance_id)
        {
            return Ok(None);
        }
        let (request, period) = match activity.binding()? {
            RecordBinding::Request { request_hash } => (request_hash, None),
            RecordBinding::Period {
                request_hash,
                billing_period,
            } => (request_hash, Some(billing_period)),
            RecordBinding::Unrequested => return Ok(None),
        };
        if paid.billing_period != period || proof.message().refs.first() != Some(&request) {
            return Ok(None);
        }
        Ok(Some((
            paid.attempt_id,
            self.obligation(
                &activity.counterparty,
                &request,
                period.map_or(0, |p| p.start_secs()),
            ),
        )))
    }

    /// The attempts among `attempts` a payer proof shows paid: first those whose proof the
    /// current payer record holds in a dated write, which may be copied into the ledger, then
    /// those only this app's copy of the record shows, which can't be dated now. Either is
    /// the payer's own signed proof of the attempt under the Allowance, so both count it
    /// spent (Paykit wire 5.5, Counting); an attempt is never released for a proof that
    /// couldn't be read again.
    async fn dated_allowance_payments(
        &mut self,
        ledger: &Ledger,
        attempts: &HashMap<AttemptId, ([u8; 32], &Decimal)>,
        handed_off: &HashMap<AttemptId, &crate::rail::AllowanceHandoff>,
        before: Option<&AppliedRecord>,
        history: &mut PayerHistory,
    ) -> Result<(Vec<AttemptId>, Vec<AttemptId>)> {
        let mut paid_attempts = Vec::new();
        let mut undated = Vec::new();
        let held_by = |found: Option<(AttemptId, [u8; 32])>| {
            found.filter(|(id, obligation)| {
                attempts.get(id).is_some_and(|(key, _)| key == obligation)
            })
        };
        for (expected, activity) in history.activities(self).await? {
            // Every record of an obligation the ledger still counts is read again, also one
            // whose copy here holds no proof yet: the proof may have reached the record since
            // (Paykit spec 8.3, `failed` releases).
            let Some(obligation) = self.activity_obligation(&activity, ledger)? else {
                continue;
            };
            if !attempts.values().any(|(key, _)| key == &obligation) {
                continue;
            }
            if let Some((id, _)) = held_by(self.allowance_proof(&activity, ledger)?) {
                undated.push(id);
            }
            let target = ActivityTarget::payer(activity.natural_key(&self.identity())?);
            let record = target.record_target();
            let read = history.read(self, &target, expected).await?;
            let RecordRead::Fresh(fresh) = read.as_ref() else {
                continue;
            };
            let Some(current) = history.activity(expected) else {
                continue;
            };
            let Some((id, _)) = held_by(self.allowance_proof(&current, ledger)?) else {
                continue;
            };
            undated.push(id);
            if let Some(proof) = &current.proof {
                let held = self.app.kept_record_op(&expected).await?;
                let dated = held.as_ref().is_some_and(|op| {
                    AppliedRecord::retained(&self.app, &record, op).is_some_and(|write| {
                        write.dates_payment_proof(&self.app, proof)
                            // The sequence continues across an orderly generation change.
                            && before.is_none_or(|limit| {
                                write.revision.generation <= limit.revision.generation
                                    && write.revision.seq < limit.revision.seq
                                    && write.at_ms <= limit.at_ms
                            })
                    })
                });
                let current_write = held.as_ref().is_some_and(|op| {
                    AppliedRecord::current(&self.app, &record, fresh, op).is_some()
                });
                // A proof the method's history shows paid must be that payment's. A history
                // showing the attempt failed, pending or not at all doesn't refute the payer's
                // own signed proof, which counts the attempt spent (Paykit spec 8.3, `failed`
                // releases).
                let matches_method = match handed_off.get(&id).map(|d| &d.outcome) {
                    Some(crate::rail::RailOutcome::Paid(method)) => matches!(proof.body(),
                        Body::PaymentProof(paid) if paid.proof == method.proof),
                    Some(crate::rail::RailOutcome::Failed | crate::rail::RailOutcome::Pending)
                    | None => true,
                };
                if current_write && dated && matches_method {
                    paid_attempts.push(id);
                }
            }
        }
        let mut once = HashSet::new();
        undated.retain(|id| !paid_attempts.contains(id) && once.insert(*id));
        Ok((paid_attempts, undated))
    }

    /// Reconstruct one copied successor from an already accepted predecessor. A
    /// restored wallet may lack the live wallet's preparation. Only independently
    /// proved outcomes already present before the signed successor can explain it.
    /// This reads each changed attempt's claim again, and [`successor_from_reads`] decides
    /// from that read.
    // Each input is a separate piece of evidence the check must see, as for
    // `reconciled_usage`: bundling them would hide which one a caller lacks.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn copied_successor(
        &mut self,
        accepted: &super::checkpoint::AcceptedLedger,
        signers: &super::checkpoint::ReservationSigners,
        current: &AppliedRecord,
        ledger: &Ledger,
        grant: &Condition,
        counted: &HashSet<paykit_lib::AttemptId>,
        history: &mut PayerHistory,
    ) -> Result<bool> {
        let before = &accepted.ledger;
        let Body::AllowanceProposal(proposed) = accepted.record.proposal.body() else {
            return Ok(false);
        };
        let Some(copied) = copied_attempts(before, ledger) else {
            return Ok(false);
        };
        let mut second = HashMap::new();
        // An attempt a confirmed resume counted spent needs no claim and no proof
        // ([`needs_no_claim`]); every other attempt reads its claim for itself, so an uncounted
        // attempt of the same obligation needs a read that reaches the claim.
        for (attempt, _) in &copied {
            if needs_no_claim(&attempt.id, counted) {
                continue;
            }
            if let Some(Some(read)) = self.claim_read_counted(&attempt.obligation, false).await? {
                second.insert(attempt.obligation, read);
            }
        }
        let payments: HashMap<_, _> = copied
            .iter()
            .filter(|(attempt, _)| {
                attempt.outcome == EntryOutcome::Done && !needs_no_claim(&attempt.id, counted)
            })
            .map(|(attempt, value)| (attempt.id, (attempt.obligation, *value)))
            .collect();
        let dated: HashSet<_> = if payments.is_empty() {
            HashSet::new()
        } else {
            Box::pin(self.dated_allowance_payments(
                before,
                &payments,
                &HashMap::new(),
                Some(current),
                history,
            ))
            .await?
            .0
            .into_iter()
            .collect()
        };
        let evidence = self
            .claim_ops(copied.iter().map(|(attempt, _)| attempt.obligation))
            .await?;
        let results =
            super::evidence::ClaimResults::new(&self.app, &evidence, signers, accepted, current);
        let copied: Vec<_> = copied.into_iter().map(|(attempt, _)| attempt).collect();
        successor_from_reads(
            &SuccessorReads {
                terms: &proposed.terms,
                before,
                successor: &current.value,
                copied: &copied,
                second: &second,
                dated: &dated,
                counted,
            },
            |attempt, read| {
                evidence.iter().find_map(|op| {
                    let original = signers.original(attempt.id, op)?;
                    let (_, seq) = accepted.application.opening(
                        &self.app,
                        &original,
                        &attempt.obligation,
                        attempt.id,
                        read,
                        Some((grant, attempt.at)),
                    )?;
                    Some(seq)
                })
            },
            |id, claim, opened| results.confirms(id, claim, opened, Some(current)),
        )
    }

    /// The verified evidence for each attempt the ledger counts (Paykit spec 8.3): its
    /// authenticated claim, and whether a dated payer proof bound to the Allowance shows it
    /// paid; with the attempts only this app's copy of a payer record shows paid, which
    /// count spent but aren't copied into the ledger. A failure counts only from a verified
    /// claim or a recorded outcome, never from this installation's own journal. The payer
    /// records of the `done` entries in `settled` aren't read: those already count as
    /// sighted, whatever a record shows (Paykit spec 8.3, Outcomes in the ledger). Those of
    /// the attempts a confirmed resume counted spent are read as any other: a dated proof of
    /// one is copied into the ledger, though it counts spent whatever a proof shows.
    pub(super) async fn allowance_outcomes(
        &mut self,
        ledger: &Ledger,
        claims: &HashMap<AttemptId, ReservationClaim>,
        handed_off: &HashMap<AttemptId, &crate::rail::AllowanceHandoff>,
        settled: &HashSet<AttemptId>,
        history: &mut PayerHistory,
    ) -> Result<(HashMap<AttemptId, AttemptEvidence>, Vec<AttemptId>)> {
        let mut facts: HashMap<_, _> = claims
            .iter()
            .map(|(&id, claim)| (id, AttemptEvidence::from(claim.state)))
            .collect();
        let attempts: HashMap<_, _> = ledger
            .entries
            .iter()
            .filter(|e| {
                e.outcome != Some(EntryOutcome::Done)
                    || handed_off.contains_key(&e.attempt_id)
                        && !claims.contains_key(&e.attempt_id)
                        && !settled.contains(&e.attempt_id)
            })
            .map(|e| (e.attempt_id, (e.obligation, &e.value)))
            .chain(
                ledger
                    .failed
                    .iter()
                    .filter(|e| !settled.contains(&e.attempt_id))
                    .map(|e| (e.attempt_id, (e.obligation, &e.value))),
            )
            .collect();
        if attempts.is_empty() {
            return Ok((facts, Vec::new()));
        }
        let (dated, undated) =
            Box::pin(self.dated_allowance_payments(ledger, &attempts, handed_off, None, history))
                .await?;
        for id in dated {
            facts.entry(id).or_default().paid = true;
        }
        Ok((facts, undated))
    }
}

/// One attempt a copied successor changed: the outcome it copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Copied {
    pub(super) id: AttemptId,
    pub(super) obligation: [u8; 32],
    /// When the attempt was reserved; 0 for a compacted failure.
    pub(super) at: u64,
    pub(super) outcome: EntryOutcome,
}

/// The attempts `ledger` changes from `before`, with their values: entries whose outcome
/// it sets, and compacted failures it moves into the paid totals. `None` where the two
/// don't list the same entries.
fn copied_attempts<'a>(before: &'a Ledger, ledger: &Ledger) -> Option<Vec<(Copied, &'a Decimal)>> {
    if before.entries.len() != ledger.entries.len() {
        return None;
    }
    let retained: HashSet<_> = ledger.failed.iter().map(|e| e.attempt_id).collect();
    let entries = before
        .entries
        .iter()
        .zip(&ledger.entries)
        .filter_map(|(old, new)| {
            let outcome = new.outcome?;
            (old.outcome != Some(outcome)).then_some((
                Copied {
                    id: old.attempt_id,
                    obligation: old.obligation,
                    at: old.at,
                    outcome,
                },
                &old.value,
            ))
        });
    let promoted = before
        .failed
        .iter()
        .filter(|e| !retained.contains(&e.attempt_id))
        .map(|e| {
            (
                Copied {
                    id: e.attempt_id,
                    obligation: e.obligation,
                    at: 0,
                    outcome: EntryOutcome::Done,
                },
                &e.value,
            )
        });
    Some(entries.chain(promoted).collect())
}

/// Whether a successor's outcome for `attempt` needs no claim to explain it: any outcome,
/// `failed` or `done`, written for an attempt a confirmed resume counted spent for good.
/// That attempt counts spent once whatever its outcome or its claim, and its obligation is
/// never paid automatically again, so the outcome changes no figure: a failure releases
/// nothing, and a payment counts no more (Paykit spec 8.3, Resuming on confirmation:
/// counted spent for good "whether or not its claim is still there"). Each entry a
/// successor changes is judged by it on its own.
pub(super) fn needs_no_claim(attempt: &AttemptId, counted: &HashSet<AttemptId>) -> bool {
    counted.contains(attempt)
}

/// What a copied successor is decided on.
pub(super) struct SuccessorReads<'a> {
    pub(super) terms: &'a paykit_lib::allowances::AllowanceTerms,
    /// The accepted ledger the successor follows.
    pub(super) before: &'a Ledger,
    /// The successor's value as written.
    pub(super) successor: &'a [u8],
    pub(super) copied: &'a [Copied],
    /// The claim reads made to check it, by obligation; a claim that couldn't be read is
    /// absent.
    pub(super) second: &'a HashMap<[u8; 32], pubky_dispatch_client::app::ClaimRead>,
    /// The copied payments a dated payer proof shows paid.
    pub(super) dated: &'a HashSet<AttemptId>,
    /// The attempts a confirmed resume counted spent for good ([`needs_no_claim`]).
    pub(super) counted: &'a HashSet<AttemptId>,
}

/// Whether a copied successor is the copy the proved outcomes give, decided from the read
/// of each claim it changes made to check it (Paykit spec 8.3): `opened` finds an attempt's
/// opening in it, and `confirms` checks a claim state against the signed outcomes from that
/// opening. A read showing `done` that nothing signed verifies is not kept: it is weak, and
/// counts only while a read shows it ([`crate::journal::PaidSource::is_strong`]).
pub(super) fn successor_from_reads(
    reads: &SuccessorReads<'_>,
    opened: impl Fn(&Copied, &pubky_dispatch_client::app::ClaimRead) -> Option<u64>,
    confirms: impl Fn(AttemptId, ReservationClaim, u64) -> bool,
) -> Result<bool> {
    let mut facts = HashMap::new();
    let mut payments: HashSet<_> = reads
        .copied
        .iter()
        .filter(|attempt| attempt.outcome == EntryOutcome::Done)
        .map(|attempt| attempt.id)
        .collect();
    for attempt in reads.copied {
        if needs_no_claim(&attempt.id, reads.counted) {
            let state = match attempt.outcome {
                EntryOutcome::Done => ClaimState::Done,
                EntryOutcome::Failed => ClaimState::Failed { by_owner: true },
            };
            facts.insert(attempt.id, AttemptEvidence::from(state));
            payments.remove(&attempt.id);
            continue;
        }
        let Some(read) = reads.second.get(&attempt.obligation) else {
            continue;
        };
        let Some(opened) = opened(attempt, read) else {
            continue;
        };
        // A failure copied from the claim may be any own app's (Paykit spec 8.3, `failed`
        // releases): either writer's verified claim confirms it.
        let states: &[ClaimState] = match attempt.outcome {
            EntryOutcome::Done => &[ClaimState::Done],
            EntryOutcome::Failed => &[
                ClaimState::Failed { by_owner: true },
                ClaimState::Failed { by_owner: false },
            ],
        };
        let obligation = attempt.obligation;
        if let Some(&state) = states
            .iter()
            .find(|&&state| confirms(attempt.id, ReservationClaim { obligation, state }, opened))
        {
            facts.insert(attempt.id, AttemptEvidence::from(state));
            payments.remove(&attempt.id);
        }
    }
    // A signed `done` held without the opening it follows explains a copied `done` too,
    // as the count takes it (Paykit spec 8.3, `failed` releases).
    for attempt in reads.copied {
        if !payments.contains(&attempt.id) {
            continue;
        }
        let done = ReservationClaim {
            obligation: attempt.obligation,
            state: ClaimState::Done,
        };
        if confirms(attempt.id, done, 0) {
            facts.insert(attempt.id, AttemptEvidence::from(ClaimState::Done));
            payments.remove(&attempt.id);
        }
    }
    for id in payments {
        if reads.dated.contains(&id) {
            facts.entry(id).or_default().paid = true;
        }
    }
    Ok(match record_outcomes(reads.terms, reads.before, &facts)? {
        Some(expected) => expected.to_json()? == reads.successor,
        None => false,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use paykit_lib::allowances::{AllowanceTerms, ClaimState, EntryOutcome, Ledger, LedgerEntry};
    use paykit_lib::records::{ActivityRecord, ActivitySide};
    use paykit_lib::{AllowanceId, AttemptId, Decimal};
    use pubky_dispatch_client::app::ClaimRead;
    use pubky_dispatch_core::claims::{AttemptView, ClaimStatus, ClaimView, Outcome};

    use super::{successor_from_reads, Copied, PayerHistory, SuccessorReads};

    const ATTEMPT: [u8; 16] = [4; 16];
    const OBLIGATION: [u8; 32] = [6; 32];

    #[tokio::test]
    async fn test_payer_history_wrong_key_kept_preserves_bound_records() {
        use std::sync::Arc;

        use paykit_lib::derive::natural_key;
        use paykit_lib::kinds::Kind;
        use pubky_dispatch_client::app::{KeptReason, RecordRead};
        use pubky_dispatch_core::ops::{IdInputs, OpKind, RecordPut, RecordVersion};
        use pubky_dispatch_core::sealed::SealedValue;
        use serde_json::json;

        use crate::activity::ActivityTarget;
        use crate::testkit::{object, Dispatches};
        use crate::AppScopes;

        let w = Dispatches::new();
        let mut wallet =
            Box::pin(w.join(&w.alice, "wallet", AppScopes::new().pay().build().unwrap())).await;
        let shop =
            Box::pin(w.join(&w.bob, "shop", AppScopes::new().request().build().unwrap())).await;
        let payee = shop.identity();
        let mut targets = Vec::new();
        let mut values = Vec::new();
        for (reference, invoice) in [("order-1", "lnbc1"), ("order-2", "lnbc2")] {
            let signed = shop
                .sign(
                    wallet.identity(),
                    Kind::PaymentRequest,
                    Vec::new(),
                    object(json!({
                        "amount": { "asset": "btc", "value": "1" },
                        "payment_reference": reference,
                        "proposal_expires_at": null,
                        "payment_endpoints": { "btc-lightning-bolt11": invoice }
                    })),
                )
                .unwrap();
            let target = ActivityTarget::payer(natural_key::request_record(&payee, &signed.hash()));
            let mut activity = ActivityRecord::new(ActivitySide::Payer, payee);
            activity.request = Some(shop.own_copy(&signed).unwrap());
            let value = activity.to_json().unwrap();
            wallet
                .app_mut()
                .put_record(&target.record_target(), &value, Vec::new())
                .await
                .unwrap();
            targets.push(target);
            values.push(value);
        }
        let expected = wallet.activity_key(&targets[0]).unwrap();
        let unexpected = wallet.activity_key(&targets[1]).unwrap();
        let mut history = PayerHistory::default();
        let bound = history.activities(&wallet).await.unwrap();
        assert_eq!(bound.len(), 2);
        assert!(bound.iter().any(|(key, _)| *key == expected));
        assert!(bound.iter().any(|(key, _)| *key == unexpected));

        // The first key's read holds the second record's value, which doesn't bind there.
        let target = targets[0].record_target();
        let key = wallet.app().record_key(&target).unwrap();
        let expected_version = w
            .alice
            .dispatch()
            .record(&key)
            .map_or(RecordVersion::NONE, |record| record.state.version);
        let collection = wallet.app().collection_id(&target.collection.name);
        let epoch = wallet.app().data_epoch();
        let scope = target.collection.policy.read_scope.as_str();
        let value_sealed = SealedValue::seal(
            &wallet.app().scope_key(epoch, scope).unwrap(),
            &wallet.identity(),
            epoch,
            scope,
            &key,
            &values[1],
        )
        .unwrap();
        let blinded_key = wallet
            .app()
            .naming_key()
            .record_blind(&collection, &target.natural_key);
        let op = OpKind::RecordPut(RecordPut {
            key,
            collection,
            policy: target.collection.policy.clone(),
            expected_version,
            value_sealed,
            id_inputs: IdInputs { blinded_key },
        });
        w.alice
            .dispatch()
            .app_op(&w.alice.identity().app_keys("wallet"), op)
            .unwrap();
        let first = history
            .read(&mut wallet, &targets[0], expected)
            .await
            .unwrap();
        let RecordRead::Kept { record, reason } = first.as_ref() else {
            panic!("the first read was not kept: {first:?}");
        };
        assert_eq!(record.as_ref().unwrap().key, expected);
        assert!(matches!(reason, KeptReason::Refused));
        assert!(history.activity(expected).is_some());
        assert!(history.activity(unexpected).is_some());

        let memo = history
            .read(&mut wallet, &targets[0], expected)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &memo));
        assert!(matches!(memo.as_ref(), RecordRead::Kept { .. }));
        assert!(history.activity(expected).is_some());
        assert!(history.activity(unexpected).is_some());

        let second = history
            .read(&mut wallet, &targets[1], unexpected)
            .await
            .unwrap();
        let RecordRead::Fresh(fresh) = second.as_ref() else {
            panic!("the second read was not fresh: {second:?}");
        };
        assert_eq!(fresh.key, unexpected);
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(history.activity(expected).is_some());
        assert!(history.activity(unexpected).is_some());
    }

    fn read(outcome: Outcome) -> ClaimRead {
        ClaimRead {
            entries: Vec::new(),
            view: ClaimView {
                claim_key: [2; 32],
                status: ClaimStatus::Settled,
                owner: None,
                attempt_id: None,
                step: 2,
                attempts: vec![AttemptView {
                    attempt_id: ATTEMPT,
                    owner: [7; 16],
                    outcome,
                    opened_at: 1002,
                    orphan_after: 60,
                    orphaned: false,
                    possibly_duplicate: false,
                    duplicate: false,
                    resolved_by: Some([9; 16]),
                }],
                tombstone: true,
                deadline: None,
                divergent: false,
                rebuilt: false,
                next_possibly_duplicate: false,
            },
        }
    }

    /// Whether a successor that copies the attempt's `failed` is explained, where the signed
    /// failure verifies, given the check's read; with what the count of the copied ledger
    /// then gives, the claim gone.
    fn decide(second: Option<Outcome>, signed_failure: bool) -> (bool, String) {
        decide_counted(second, signed_failure, false)
    }

    /// [`decide`], with the attempt counted spent for good by a confirmed resume where
    /// `counted`.
    fn decide_counted(
        second: Option<Outcome>,
        signed_failure: bool,
        counted: bool,
    ) -> (bool, String) {
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset":"btc","lifetime_amount_limit":"100","period_limits":[],
            "per_payment_amount":null,"active_from":null,"expires_at":null,
            "allowed_payment_endpoint_identifiers":null
        }))
        .unwrap();
        let id = AttemptId::from_bytes(ATTEMPT);
        let mut before = Ledger::empty(
            [7; 32],
            AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap(),
            [8; 32],
        );
        before.entries.push(LedgerEntry {
            obligation: OBLIGATION,
            attempt_id: id,
            value: Decimal::new("70").unwrap(),
            asset: terms.asset.clone(),
            at: 1_000,
            outcome: None,
        });
        let mut successor = before.clone();
        successor.entries[0].outcome = Some(EntryOutcome::Failed);
        let copied = [Copied {
            id,
            obligation: OBLIGATION,
            at: 1_000,
            outcome: EntryOutcome::Failed,
        }];
        let second: HashMap<_, _> = second.map(|s| (OBLIGATION, read(s))).into_iter().collect();
        let explained = successor_from_reads(
            &SuccessorReads {
                terms: &terms,
                before: &before,
                successor: &successor.to_json().unwrap(),
                copied: &copied,
                second: &second,
                dated: &HashSet::new(),
                counted: &if counted {
                    HashSet::from([id])
                } else {
                    HashSet::new()
                },
            },
            |_, _| Some(1),
            // Only the signed failure, where held, verifies; nothing signed shows `done`.
            |_, claim, _| {
                signed_failure && matches!(claim.state, ClaimState::Failed { by_owner: false })
            },
        )
        .unwrap();
        // The count of the copied ledger, the claim gone: no read's unsigned `done` is kept.
        let counted = super::super::reconciled_usage(
            Vec::new(),
            &terms,
            &successor,
            &HashMap::new(),
            &HashMap::new(),
            &mut HashMap::new(),
            HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            1_000_000,
        )
        .unwrap()
        .counted;
        (explained, counted.lifetime().as_str().to_owned())
    }

    #[test]
    fn test_outcomes_successor_releases_a_failure_only_an_unsigned_done_shows() {
        // The read shows `done`, but nothing signed verifies it: the signed failure explains
        // the copy, and the weak `done` isn't kept, so the failure releases once the claim is
        // gone (Paykit spec 7.2, "Failed means definitively not paid"; 8.3, `failed`
        // releases).
        assert_eq!(
            decide(Some(Outcome::Done), true),
            (true, "0".to_owned()),
            "a failure only an unsigned read showed paid releases"
        );
    }

    #[test]
    fn test_outcomes_successor_failed_read_releases() {
        assert_eq!(
            decide(Some(Outcome::Failed), true),
            (true, "0".to_owned()),
            "a recorded failure nothing shows paid releases"
        );
    }

    #[test]
    fn test_outcomes_successor_unexplained_when_the_read_cant_be_made() {
        assert!(!decide(None, true).0);
    }

    #[test]
    fn test_outcomes_successor_unexplained_when_the_failure_doesnt_verify() {
        assert!(!decide(Some(Outcome::Failed), false).0);
        assert!(!decide(Some(Outcome::Done), false).0);
    }

    #[test]
    fn test_outcomes_successor_counted_failure_explained_without_its_claim() {
        // A failure for an attempt a confirmed resume counted spent for good needs no claim
        // (Paykit spec 8.3, Resuming on confirmation): no read, or one nothing signed
        // verifies, still explains it.
        assert!(decide_counted(None, false, true).0);
        assert!(decide_counted(Some(Outcome::Failed), false, true).0);
        assert!(decide_counted(Some(Outcome::Failed), true, true).0);
    }

    #[test]
    fn test_outcomes_successor_counted_failure_judged_per_entry() {
        // A successor failing a counted attempt and an uncounted one at once: the counted one
        // needs no claim, the other still needs its verified failure (Paykit spec 8.3).
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset":"btc","lifetime_amount_limit":"100","period_limits":[],
            "per_payment_amount":null,"active_from":null,"expires_at":null,
            "allowed_payment_endpoint_identifiers":null
        }))
        .unwrap();
        let counted_id = AttemptId::from_bytes(ATTEMPT);
        let other_id = AttemptId::from_bytes([0x44; 16]);
        let other_obligation = [0x55; 32];
        let mut before = Ledger::empty(
            [7; 32],
            AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap(),
            [8; 32],
        );
        for (obligation, attempt_id, at) in [
            (OBLIGATION, counted_id, 1_000),
            (other_obligation, other_id, 1_001),
        ] {
            before.entries.push(LedgerEntry {
                obligation,
                attempt_id,
                value: Decimal::new("10").unwrap(),
                asset: terms.asset.clone(),
                at,
                outcome: None,
            });
        }
        let mut successor = before.clone();
        for entry in &mut successor.entries {
            entry.outcome = Some(EntryOutcome::Failed);
        }
        let copied = [
            Copied {
                id: counted_id,
                obligation: OBLIGATION,
                at: 1_000,
                outcome: EntryOutcome::Failed,
            },
            Copied {
                id: other_id,
                obligation: other_obligation,
                at: 1_001,
                outcome: EntryOutcome::Failed,
            },
        ];
        let counted = HashSet::from([counted_id]);
        let explained = |second: &HashMap<[u8; 32], ClaimRead>| {
            successor_from_reads(
                &SuccessorReads {
                    terms: &terms,
                    before: &before,
                    successor: &successor.to_json().unwrap(),
                    copied: &copied,
                    second,
                    dated: &HashSet::new(),
                    counted: &counted,
                },
                |_, _| Some(1),
                |_, claim, _| matches!(claim.state, ClaimState::Failed { by_owner: false }),
            )
            .unwrap()
        };
        // Only the uncounted attempt's claim is read: explained.
        assert!(explained(&HashMap::from([(
            other_obligation,
            read(Outcome::Failed)
        )])));
        // Neither claim read: the uncounted failure is unexplained.
        assert!(!explained(&HashMap::new()));
    }

    /// Whether a successor that copies the attempt's `done` is explained with no claim read,
    /// the attempt counted spent by a confirmed resume where `counted`, and a dated payer
    /// proof showing it paid where `dated`.
    fn decide_done(counted: bool, dated: bool) -> bool {
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset":"btc","lifetime_amount_limit":"100","period_limits":[],
            "per_payment_amount":null,"active_from":null,"expires_at":null,
            "allowed_payment_endpoint_identifiers":null
        }))
        .unwrap();
        let id = AttemptId::from_bytes(ATTEMPT);
        let mut before = Ledger::empty(
            [7; 32],
            AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap(),
            [8; 32],
        );
        before.entries.push(LedgerEntry {
            obligation: OBLIGATION,
            attempt_id: id,
            value: Decimal::new("70").unwrap(),
            asset: terms.asset.clone(),
            at: 1_000,
            outcome: None,
        });
        let mut successor = before.clone();
        successor.entries[0].outcome = Some(EntryOutcome::Done);
        let copied = [Copied {
            id,
            obligation: OBLIGATION,
            at: 1_000,
            outcome: EntryOutcome::Done,
        }];
        let only = |on: bool| {
            if on {
                HashSet::from([id])
            } else {
                HashSet::new()
            }
        };
        successor_from_reads(
            &SuccessorReads {
                terms: &terms,
                before: &before,
                successor: &successor.to_json().unwrap(),
                copied: &copied,
                second: &HashMap::new(),
                dated: &only(dated),
                counted: &only(counted),
            },
            |_, _| None,
            |_, _, _| false,
        )
        .unwrap()
    }

    #[test]
    fn test_outcomes_successor_counted_payment_explained_without_its_claim() {
        // A `done` for an attempt a confirmed resume counted spent changes no figure, so it
        // needs neither its claim nor a dated proof (Paykit spec 8.3, Resuming on
        // confirmation).
        assert!(decide_done(true, false));
    }

    #[test]
    fn test_outcomes_successor_uncounted_payment_needs_its_claim_or_a_dated_proof() {
        // The same `done` for an attempt no confirmation counted: unexplained without its
        // claim or a dated proof, explained by a dated proof (Paykit spec 8.3).
        assert!(!decide_done(false, false));
        assert!(decide_done(false, true));
    }
}
