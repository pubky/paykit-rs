//! Resuming an Allowance after a provider loss on its user's confirmation (Paykit spec 8.3,
//! After provider loss).
//!
//! The executor still holds its own state from before the loss: the last ledger it accepted,
//! the ledger writes it prepared since, and its journal. The user confirms the usage these
//! give, and one batch writes the executor's grant at the current generation and that ledger.
//! The two are the anchor every later payment stands on ([`ExecutorCheckpoint::accepted`]).
//! It goes through the calls of a resume after a restore ([`super::resume`]).

use paykit_lib::allowances::{
    check_successor, merge_for_repair, record_outcomes, resume_usage, unsettled_attempts,
    AllowanceTerms, AttemptEvidence, ClaimState, EntryOutcome, Ledger, LedgerEntry,
};
use paykit_lib::grant::{grant_fields, EXECUTOR_GRANT_LABEL};
use paykit_lib::records::{bind_ledger, AllowanceRecord, GrantEntry, Origin};
use paykit_lib::{AllowanceId, AttemptId, Body, ExecutorGrant};
use pubky_dispatch_client::app::{
    LocalWrite, OpBatch, RecordApplication, RecordContent, RecordTarget,
};
use pubky_dispatch_core::enc::{b64, hash};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{Condition, OpKind};

use super::checkpoint::{
    ledger_target, AcceptedLedger, ConfirmedResume, ConfirmedTotals, ExecutorCheckpoint,
    ExecutorHistory, GrantEvidence,
};
use super::grant::held;
use super::resume::{resume_possible, ResumeUnavailable as Why};
use super::spend::{entry_window, outside_window, standing, Standing};
use super::{AllowanceResume, AllowanceResumeOffer, AllowanceResumeToken};
use crate::allowances::{allowance_target, ConsentState};
use crate::journal::{JournalEntry, Stage};
use crate::state::{self, key};
use crate::{
    AllowanceStatus, AllowanceView, HeldForUserReason, Paykit, PaykitError, Refusal, Result,
};

/// Why the resume waits: a record it writes over isn't read as writing on it needs, as after
/// an unverified or not yet taken write.
const RECORD_WAITS: &str =
    "the Allowance record or its ledger isn't read as writing on it needs yet";

fn record_waits() -> PaykitError {
    Refusal::HeldForUser(HeldForUserReason::AllowanceExecutionHeld(RECORD_WAITS)).into()
}

/// What a confirmation after a loss writes, read with the offer.
pub(super) struct LossResume {
    /// The Allowance record as the service holds it, and its value.
    allowance: RecordApplication,
    record: AllowanceRecord,
    /// The ledger as the service holds it, and the one the figures shown are of.
    shown: RecordApplication,
    ledger: Ledger,
    /// The time the batch lands in, so that one sent again later is refused.
    window: Condition,
    /// What every earlier confirmation counted spent for good, and what this one does.
    resumed: ConfirmedResume,
}

impl Paykit {
    /// The resume the Allowance `view` shows, last confirmed before a provider loss, stands at
    /// now, and what its confirmation writes (Paykit spec 8.3, After provider loss). `history`
    /// is this app's own state for it. Every read is fresh, so the offer and the confirmation
    /// decide alike; the batch is conditioned on both writes read here, so a change after them
    /// refuses it.
    pub(super) async fn loss_resume_read(
        &mut self,
        view: &AllowanceView,
        history: &ExecutorHistory,
    ) -> Result<(AllowanceResume, Option<LossResume>)> {
        let no = |why| Ok((AllowanceResume::NotOffered(why), None));
        let record = &view.record;
        // A known wait comes first: no read or confirmation of a resume lifts it.
        if Box::pin(self.awaits_loss_resume(view)).await?.is_none() {
            return no(Why::Inactive);
        }
        Box::pin(self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        self.grant_refused_before_reading().await?;
        let Some(opening) = Box::pin(self.approved_opening(record)).await? else {
            return no(Why::NoExecutorState);
        };
        // A copy restored and not resumed since may be older than its last use: nothing here
        // tells what it doesn't know.
        let Some(own) = history.selected(&self.app, record, &opening) else {
            return no(Why::NoExecutorState);
        };
        if !own.followed() {
            return no(Why::ProviderLoss);
        }
        // Another copy was resumed after an earlier loss. Its grant is signed, so it says so
        // whatever else the record waits for.
        let confirmed = Box::pin(self.confirmed_generation(record)).await?;
        if confirmed.is_some_and(|generation| own.granted_before(generation)) {
            return no(Why::GrantChanged);
        }
        // A grant whose reading back the loss interrupted is read back first.
        let own = match Box::pin(self.finish_executor_grant(record, own, &opening)).await {
            Err(error) if matches!(error.refusal(), Some(Refusal::HeldForUser(_))) => {
                return no(Why::NoExecutorState)
            }
            read => read?,
        };
        let Some(accepted) = own.accepted(&self.app, record, &opening) else {
            return no(Why::NoExecutorState);
        };
        // Afterwards only the executor's own lookups answer.
        if !resume_possible(&self.rail.declaration(), false) {
            return no(Why::NoLastingLookups);
        }
        let Body::AllowanceProposal(proposed) = accepted.record.proposal.body() else {
            return no(Why::NoExecutorState);
        };
        let terms = proposed.terms.clone();
        let allow = allowance_target(&view.counterparty, &view.allowance_id);
        let led = ledger_target(&view.counterparty, &view.allowance_id);
        let ledger_key = self.app.record_key(&led)?;
        let allowance = self.read_to_write_over(&allow, record).await?;
        // The ledger needs no version or date of its own: whoever uploaded it, it only adds.
        if !allowance.record.authenticated || allowance.record.doubtful {
            return Err(record_waits());
        }
        let shown = self.read_to_write_over(&led, &ledger_key).await?;
        #[cfg(feature = "test-support")]
        super::resume::pause_point().await;
        // The reads can bring an end, an expiry, a block or a newer hold.
        let view = Box::pin(self.allowance_inner(record)).await?;
        let Some(consent) = Box::pin(self.awaits_loss_resume(&view)).await? else {
            // Another copy of this app resumed it meanwhile, or it is over.
            let granted = view.status == AllowanceStatus::Accepted && !view.granted_before_loss;
            return no(if granted {
                Why::ProviderLoss
            } else {
                Why::Inactive
            });
        };
        // The exact record write this app's grant applied in: a recovery upload gives it
        // another position and keeps its item hash (Pubky Dispatch wire 6.3).
        if allowance.application.item_hash != accepted.grant.revision.item_hash {
            return no(Why::GrantChanged);
        }
        let at = self
            .service_time()
            .ok_or(Refusal::NotNow(crate::NotNowReason::NoServiceTime(
                "Paykit spec 8.3: the resume's figures",
            )))?;
        if outside_window(&terms, at).is_some() {
            return no(Why::Inactive);
        }
        let Some(before) = self
            .ledger_before_loss(record, &view, (&own, &accepted), &terms, at)
            .await?
        else {
            return no(Why::UsageNotEstablished);
        };
        // What the new service holds only adds.
        let Some(held) = shown.record.content.value().and_then(|bytes| {
            let naming = self.app.naming_key();
            bind_ledger(
                bytes,
                &self.identity(),
                naming,
                &ledger_key,
                &accepted.record,
            )
            .ok()
        }) else {
            return no(Why::LedgerNotAccepted);
        };
        let held_at = shown.record.written_at_ms.unwrap_or(at);
        let Some(ledger) = joined(
            &terms,
            (&before, accepted.application.at_ms),
            (&held, held_at),
            at,
        ) else {
            return no(Why::LedgerNotAccepted);
        };
        let unsettled = unsettled_attempts(&ledger);
        let Ok(ledger) = closed(&terms, &accepted.ledger, ledger) else {
            return no(Why::LedgerNotAccepted);
        };
        let ledger = super::ledger::fitted(&terms, ledger, at)?;
        let (Ok(usage), Some(entry), Ok(window)) = (
            resume_usage(&terms, &ledger, at),
            accepted.record.grants.last(),
            entry_window(&terms, at),
        ) else {
            return no(Why::LedgerNotAccepted);
        };
        let offer = AllowanceResumeOffer {
            record: *record,
            usage,
            confirms_allowance: consent != ConsentState::Held,
            token: AllowanceResumeToken::new(
                (allowance.application, entry),
                shown.application,
                self.app.own_identity().generation(),
                &terms,
                at,
            ),
            hold: view.hold,
        };
        let mut resumed = own.resumed.unwrap_or_default();
        resumed.add(unsettled);
        resumed.current = true;
        // The receipts of the lost history go: the confirmed totals stand for them.
        let spent = ledger.spent.as_ref().map_or(0, |spent| spent.scaled());
        resumed.uncovered = ConfirmedTotals::new(ledger.count, spent);
        let resume = LossResume {
            allowance,
            record: accepted.record,
            shown,
            ledger,
            window,
            resumed,
        };
        Ok((AllowanceResume::Offered(Box::new(offer)), Some(resume)))
    }

    /// The generation the grant in force on the Allowance at `record`, as this app holds it,
    /// was confirmed in.
    pub(super) async fn confirmed_generation(&self, record: &[u8; 32]) -> Result<Option<u64>> {
        let held = Box::pin(self.held_allowance(record)).await?;
        Ok(held.and_then(|held| {
            let (grant, _) = held.current_grant(&self.identity())?;
            Some(grant.confirmed_generation)
        }))
    }

    /// This app's consent to execute the Allowance `view` shows, where only the resume after
    /// the loss is missing for it to pay; `None` where it pays nothing for good.
    ///
    /// # Errors
    ///
    /// What the Allowance waits for first, which the resume wouldn't lift.
    async fn awaits_loss_resume(&self, view: &AllowanceView) -> Result<Option<ConsentState>> {
        let consent = Box::pin(self.consent_state(&view.record)).await?;
        match standing(self, view, consent.clone()) {
            Standing::Temporary(Refusal::HeldForUser(
                HeldForUserReason::AllowanceNotResumedAfterRestore,
            )) => Ok(Some(consent)),
            Standing::Temporary(refusal) => Err(refusal.into()),
            _ => Ok(None),
        }
    }

    /// The current write at `target`, whose key is `key`, read afresh to write over it:
    /// refused for now while it isn't the write this app takes, or while a write over it
    /// waits (Paykit spec 6).
    async fn read_to_write_over(
        &mut self,
        target: &RecordTarget,
        key: &[u8; 32],
    ) -> Result<RecordApplication> {
        let read = self
            .app
            .read_record_application(target)
            .await?
            .ok_or_else(record_waits)?;
        let held = &read.record;
        if !matches!(held.content, RecordContent::Value(_))
            || held.flagged
            || held.not_taken
            || held.different_write_at_held_version
            || held.key != *key
            || self.pause_at(key).await?.adds_no_stop_waits()
        {
            return Err(record_waits());
        }
        Ok(read)
    }

    /// The ledger this app's own state gives for the Allowance `view` shows at service time
    /// `at`: the one it accepted last, every write it prepared since that may have applied,
    /// and every attempt its journal shows it may have handed off that these don't list
    /// (Paykit spec 8.3, After provider loss, Figures). `None` where an attempt's amount
    /// isn't known.
    async fn ledger_before_loss(
        &self,
        record: &[u8; 32],
        view: &AllowanceView,
        (own, accepted): (&ExecutorCheckpoint, &AcceptedLedger),
        terms: &AllowanceTerms,
        at: u64,
    ) -> Result<Option<Ledger>> {
        let mut known = accepted.ledger.clone();
        let known_at = accepted.application.at_ms;
        for prepared in self.undecided_ledgers(record).await? {
            let Some(next) = joined(terms, (&known, known_at), (&prepared, at), at) else {
                return Ok(None);
            };
            known = next;
        }
        // What an earlier confirmation counted spent is in the ledger it wrote, and once
        // compacted in the totals alone.
        let counted = match &own.resumed {
            Some(resumed) => resumed.attempts().ok_or_else(PaykitError::corrupt)?,
            None => Vec::new(),
        };
        let accounted = super::restore::ledger_attempts(&known)
            .into_iter()
            .chain(counted)
            .map(|(attempt, _)| attempt)
            .collect();
        let journal = self.journal().await?;
        let Some(unlisted) =
            unlisted_handoffs(&journal, &view.counterparty, &view.allowance_id, &accounted)?
        else {
            return Ok(None);
        };
        Ok(merge_for_repair(terms, &known, None, &unlisted, &[], at).ok())
    }

    /// The user's confirmation of `offer`: write the grant at the current generation and
    /// the ledger of the figures shown in one batch, each over the exact write shown, the
    /// ledger also on the Allowance write shown (Paykit spec 8.3, After provider loss). The
    /// executor's new state is committed with the batch's answer. A batch whose answer is lost
    /// stays kept under the marker of a grant, which every later call lands first
    /// ([`Paykit::land_kept_grant`]), so no second one is built. `false` when either record
    /// changed since it was read: nothing was written.
    pub(super) async fn write_loss_resume(
        &mut self,
        offer: &AllowanceResumeOffer,
        resume: LossResume,
    ) -> Result<bool> {
        let LossResume {
            allowance,
            record: mut next,
            shown,
            ledger,
            window,
            resumed,
        } = resume;
        let own = self.identity();
        let (counterparty, id) = (next.counterparty, next.allowance_id.clone());
        let terms_hash = next.terms_hash().ok_or_else(held)?;
        let generation = self.app.own_identity().generation();
        let built_on = allowance.installed_version;
        let fields = grant_fields(&own, &counterparty, &id, &terms_hash, generation, built_on);
        let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
        let grant = ExecutorGrant {
            app_id: self.app_id(),
            terms_hash,
            confirmed_generation: generation,
            cert: self.app.cert().signed().clone(),
            sig: self.app.sign_protocol(EXECUTOR_GRANT_LABEL, &refs)?,
            origin: Origin::default(),
        };
        next.grants.push(GrantEntry {
            built_on,
            grant: grant.clone(),
            origin: Origin::default(),
        });
        next.grant = Some(grant);
        let value = next.to_json()?;
        let on_allowance = Condition::RecordCurrent {
            key: offer.record,
            revision: allowance.application,
            deleted: false,
        };
        let ledger_key = shown.record.key;
        let on_ledger = Condition::RecordCurrent {
            key: ledger_key,
            revision: shown.application,
            deleted: false,
        };
        let allow = allowance_target(&counterparty, &id);
        let led = ledger_target(&counterparty, &id);
        let grant_op = self
            .op_over(&allow, &value, &allowance, vec![on_allowance])
            .await?;
        // An upload's revision isn't its version, by which a reader finds the executor, so the
        // write names both (Paykit wire 5.4, 5.5, Executor batch).
        let at_version = Condition::RecordVersion {
            key: offer.record,
            version: allowance.installed_version,
        };
        let ledger_op = self
            .op_over(
                &led,
                &ledger.to_json()?,
                &shown,
                vec![on_ledger, at_version, on_allowance, window],
            )
            .await?;
        let checkpoint = ExecutorCheckpoint {
            restored: true,
            counterparty,
            allowance_id: id.as_str().into(),
            grant: GrantEvidence::AwaitingProof {
                value_hash: hash(&value),
            },
            later: None,
            signers: Default::default(),
            resumed: Some(resumed),
            same_executor: false,
        };
        // The prepared writes and compaction receipts of the lost history are in the ledger
        // written, so they go with it.
        let ended = [
            format!("{}{}/", key::LEDGER_PROPOSALS, b64(&offer.record)),
            key::ledger_batches(&offer.record),
            key::ledger_compactions(&ledger_key),
        ];
        let marker = key::grant_batch(&offer.record).into_bytes();
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .entry(grant_op)
            .entry(ledger_op)
            .locals(ended.map(|prefix| LocalWrite::DeletePrefix {
                prefix: prefix.into_bytes(),
            }))
            .local(state::local_put(
                &key::executor_checkpoint(&offer.record),
                &ExecutorHistory(vec![checkpoint.clone()]),
            )?)
            .keep_id_at(marker.clone())
            .local(LocalWrite::Delete { key: marker });
        if let Err(error) = self
            .app
            .submit_batch(batch)
            .await
            .map_err(PaykitError::from)
        {
            if error.code() == Some(ErrorCode::Conflict) && error.kept_batch().is_none() {
                return Ok(false);
            }
            return Err(error);
        }
        let opening = Box::pin(self.approved_opening(&offer.record))
            .await?
            .ok_or_else(held)?;
        Box::pin(self.finish_executor_grant(&offer.record, checkpoint, &opening)).await?;
        Ok(true)
    }

    /// Whether the confirmation of `offer` after a provider loss applied already: this app's
    /// grant in force was written over the exact Allowance write `offer` shows.
    pub(super) async fn loss_resume_applied(
        &mut self,
        offer: &AllowanceResumeOffer,
    ) -> Result<bool> {
        let record = &offer.record;
        let Some(history) = self
            .local_get::<ExecutorHistory>(&key::executor_checkpoint(record))
            .await?
        else {
            return Ok(false);
        };
        let Some(opening) = Box::pin(self.approved_opening(record)).await? else {
            return Ok(false);
        };
        let accepted = history
            .selected(&self.app, record, &opening)
            .and_then(|own| own.accepted(&self.app, record, &opening));
        let over = Condition::RecordCurrent {
            key: *record,
            revision: offer.token.allowance(),
            deleted: false,
        };
        Ok(accepted.is_some_and(|accepted| {
            accepted.granted_again() && accepted.grant.op.body().conditions.contains(&over)
        }))
    }

    /// The write of `value` at `target` over `read`, on `conditions`, which name `read`'s exact
    /// application: it builds on the version the service holds that write at, which a recovery
    /// upload can make lower than the version it was first given (Pubky Dispatch wire 6.3,
    /// 7.6).
    async fn op_over(
        &mut self,
        target: &RecordTarget,
        value: &[u8],
        read: &RecordApplication,
        conditions: Vec<Condition>,
    ) -> Result<(Vec<Condition>, OpKind)> {
        let (conditions, mut kind) = self.app.record_op(target, Some(value), conditions).await?;
        let OpKind::RecordPut(put) = &mut kind else {
            return Err(PaykitError::corrupt());
        };
        put.expected_version = read.installed_version;
        Ok((conditions, kind))
    }
}

/// One ledger for `known` and `other`, each with the service time it stood at, of which
/// neither need be the later: the one that follows the other, or else both merged, which may
/// count an attempt twice, never less (Paykit wire 5.5). `None` where they can't be merged.
fn joined(
    terms: &AllowanceTerms,
    known: (&Ledger, u64),
    other: (&Ledger, u64),
    at: u64,
) -> Option<Ledger> {
    let follows = |held: (&Ledger, u64), newer: &Ledger| {
        check_successor(terms, held.0, held.1, newer, at).is_ok()
    };
    if follows(other, known.0) {
        return Some(known.0.clone());
    }
    if follows(known, other.0) {
        return Some(other.0.clone());
    }
    merge_for_repair(terms, known.0, Some(other.0), &[], &[], at).ok()
}

/// `ledger`, made from the ledger `accepted` last, as the confirmation writes it: every
/// attempt that isn't `done`, but those `accepted` holds `failed`, is written `done`. That is
/// its count alone: spent for good, for every reader, whatever its claim shows later. It says
/// nothing of the payment, which only the claim and the proof show (Paykit wire 5.5, After a
/// provider loss).
///
/// # Errors
///
/// As [`record_outcomes`].
fn closed(terms: &AllowanceTerms, accepted: &Ledger, ledger: Ledger) -> paykit_lib::Result<Ledger> {
    let entries = accepted.entries.iter();
    let failed: std::collections::HashSet<_> = entries
        .filter(|entry| entry.outcome == Some(EntryOutcome::Failed))
        .map(|entry| entry.attempt_id)
        .chain(accepted.failed.iter().map(|item| item.attempt_id))
        .collect();
    let spent = unsettled_attempts(&ledger)
        .into_iter()
        .filter(|(attempt, _)| !failed.contains(attempt))
        .map(|(attempt, _)| (attempt, AttemptEvidence::from(ClaimState::Done)))
        .collect();
    Ok(record_outcomes(terms, &ledger, &spent)?.unwrap_or(ledger))
}

/// The attempts under the Allowance `id` with `counterparty` that `journal` shows may have
/// moved money and that aren't `accounted` for, as entries. One finished and not listed was
/// compacted into the totals. `None` where the amount transferred isn't known.
fn unlisted_handoffs(
    journal: &[JournalEntry],
    counterparty: &[u8; 32],
    id: &AllowanceId,
    accounted: &std::collections::HashSet<AttemptId>,
) -> Result<Option<Vec<LedgerEntry>>> {
    let mut unlisted = Vec::new();
    for entry in journal {
        let Some(under) = &entry.allowance else {
            continue;
        };
        let attempt_id = AttemptId::parse(&entry.attempt_id)?;
        if entry.payee != *counterparty
            || under.id()? != *id
            || !matches!(
                entry.stage,
                Stage::Paying | Stage::RailPaid | Stage::RailFailed
            )
            || accounted.contains(&attempt_id)
        {
            continue;
        }
        let Some(amount) = entry.paid_amount()? else {
            return Ok(None);
        };
        unlisted.push(LedgerEntry {
            obligation: entry.obligation,
            attempt_id,
            value: amount.value,
            asset: amount.asset,
            at: entry.journaled_at_ms,
            outcome: None,
        });
    }
    Ok(Some(unlisted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::JournalAllowance;
    use crate::journal::{tests::paying, TransferBound};
    use paykit_lib::allowances::{compact, usage, CompactedFailed};
    use paykit_lib::{Asset, Decimal};
    use pubky_dispatch_core::shared::ApplicationRef;
    use std::collections::HashMap;

    const SHOP: [u8; 32] = [3; 32];
    const NOW: u64 = 1_000_000;

    fn id() -> AllowanceId {
        AllowanceId::new("4b3fb324-091b-47da-a7ad-46b3a07d0409").unwrap()
    }

    fn terms() -> AllowanceTerms {
        AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "10", "period_limits": [],
            "per_payment_amount": null, "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }))
        .unwrap()
    }

    /// A ledger listing each attempt of `paid` as an entry of its amount and outcome.
    fn ledger(paid: &[(u8, &str, Option<EntryOutcome>)]) -> Ledger {
        let mut ledger = Ledger::empty(SHOP, id(), [4; 32]);
        ledger
            .entries
            .extend(paid.iter().map(|(attempt, value, outcome)| LedgerEntry {
                obligation: [*attempt; 32],
                attempt_id: AttemptId::from_bytes([*attempt; 16]),
                value: Decimal::new(value).unwrap(),
                asset: Asset::new("btc").unwrap(),
                at: u64::from(*attempt),
                outcome: *outcome,
            }));
        ledger
    }

    fn lifetime(ledger: &Ledger) -> String {
        let usage = resume_usage(&terms(), ledger, NOW).unwrap();
        usage.lifetime().as_str().to_string()
    }

    #[test]
    fn test_joined_ledger_counts_no_less_than_either() {
        // The later of the two is taken, whichever side it comes from, and two that went
        // apart are merged (Paykit spec 8.3, After provider loss, Figures).
        let done = Some(EntryOutcome::Done);
        let base = ledger(&[(1, "2", done)]);
        let more = ledger(&[(1, "2", done), (2, "3", None)]);
        let other = ledger(&[(1, "2", done), (5, "4", None)]);
        let at = |ledger| (ledger, NOW);
        for (known, shown, counted) in [
            (&base, &base, "2"),
            (&base, &more, "5"),
            (&more, &base, "5"),
            (&more, &other, "9"),
            (&other, &more, "9"),
        ] {
            let joined = joined(&terms(), at(known), at(shown), NOW).unwrap();
            assert_eq!(lifetime(&joined), counted);
        }
        // An attempt failed on one side stays counted.
        let failed = ledger(&[(1, "2", done), (2, "3", Some(EntryOutcome::Failed))]);
        let joined = joined(&terms(), at(&more), at(&failed), NOW).unwrap();
        assert_eq!(lifetime(&joined), "5");
    }

    #[test]
    fn test_closed_ledger_releases_nothing_the_accepted_one_did_not() {
        // Every attempt is written `done` but the ones the ledger accepted last holds
        // `failed`, and a reader that has the ledger alone counts it so whatever a claim
        // shows (Paykit spec 8.3, After provider loss; Paykit wire 5.5).
        let (done, failed) = (Some(EntryOutcome::Done), Some(EntryOutcome::Failed));
        let compacted = |attempt: u8, value| CompactedFailed {
            obligation: [attempt; 32],
            attempt_id: AttemptId::from_bytes([attempt; 16]),
            value: Decimal::new(value).unwrap(),
        };
        let mut accepted = ledger(&[(1, "1", done), (2, "2", failed), (3, "4", None)]);
        accepted.failed.push(compacted(5, "16"));
        let mut made = ledger(&[
            (1, "1", done),
            (2, "2", failed),
            (3, "4", failed),
            (4, "8", None),
        ]);
        made.failed = vec![compacted(5, "16"), compacted(6, "32")];
        let closed = closed(&terms(), &accepted, made).unwrap();
        let outcomes: Vec<_> = closed.entries.iter().map(|entry| entry.outcome).collect();
        assert_eq!(outcomes, [done, failed, done, done]);
        assert_eq!(closed.failed, [compacted(5, "16")]);
        assert_eq!(closed.spent.as_ref().unwrap().as_str(), "32");
        assert_eq!(closed.count, 1);
        let failures: HashMap<_, _> = (1..=6)
            .map(|attempt| {
                let claim = ClaimState::Failed { by_owner: true };
                (AttemptId::from_bytes([attempt; 16]), claim.into())
            })
            .collect();
        let read = usage(&terms(), &closed, &failures, NOW).unwrap();
        assert_eq!(read.lifetime().as_str(), "45");
        let written = record_outcomes(&terms(), &closed, &failures).unwrap();
        assert!(written.is_none(), "{written:?}");
        // Compacted, each `done` one is in the totals and the failed ones are still listed.
        let compacted = compact(&terms(), &closed, NOW).unwrap().unwrap();
        assert!(compacted.entries.is_empty());
        assert_eq!(compacted.spent.as_ref().unwrap().as_str(), "45");
        assert_eq!((compacted.count, compacted.failed.len()), (4, 2));
    }

    #[test]
    fn test_unlisted_handoffs_are_the_ones_that_may_have_paid() {
        // Every attempt of this Allowance recorded before the method's call and not finished
        // counts, unless it is accounted for; one the amount isn't known of refuses.
        let under = |id: &AllowanceId| {
            JournalAllowance::new(
                id,
                ApplicationRef {
                    generation: 1,
                    seq: 1,
                    item_hash: [6; 32],
                },
            )
        };
        let entry = |attempt: u8, stage| JournalEntry {
            allowance: Some(under(&id())),
            attempt_id: AttemptId::from_bytes([attempt; 16]).to_text(),
            obligation: [attempt; 32],
            stage,
            journaled_at_ms: 7,
            transfer_bound: Some(TransferBound::Asked {}),
            ..paying(SHOP, [9; 32])
        };
        let accounted = [AttemptId::from_bytes([1; 16])].into();
        let found = |journal: &[JournalEntry]| {
            unlisted_handoffs(journal, &SHOP, &id(), &accounted)
                .unwrap()
                .map(|found| {
                    found
                        .into_iter()
                        .map(|entry| {
                            assert_eq!((entry.at, entry.value.as_str()), (7, "1"));
                            entry.attempt_id.to_bytes()[0]
                        })
                        .collect::<Vec<_>>()
                })
        };
        let elsewhere = AllowanceId::new("d0efffb7-191b-4709-b6c7-e343af5500b4").unwrap();
        let journal = [
            entry(1, Stage::Paying),
            entry(2, Stage::Paying),
            entry(3, Stage::RailPaid),
            entry(4, Stage::RailFailed),
            entry(5, Stage::Recorded),
            entry(6, Stage::Attempted),
            entry(7, Stage::Finished),
            JournalEntry {
                allowance: None,
                ..entry(8, Stage::Paying)
            },
            JournalEntry {
                allowance: Some(under(&elsewhere)),
                ..entry(9, Stage::Paying)
            },
            JournalEntry {
                payee: [8; 32],
                ..entry(10, Stage::Paying)
            },
        ];
        assert_eq!(found(&journal), Some(vec![2, 3, 4]));
        let unknown = JournalEntry {
            transfer_bound: None,
            ..entry(2, Stage::Paying)
        };
        assert_eq!(found(&[unknown]), None);
    }
}
