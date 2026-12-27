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
use paykit_lib::{AllowanceId, AttemptId, Body, ExecutorGrant, PaymentAmount};
use pubky_dispatch_client::app::{
    LocalWrite, OpBatch, RecordApplication, RecordContent, RecordTarget, SharedRecord,
};
use pubky_dispatch_core::enc::{b64, hash};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{Condition, OpKind, RecordVersion};
use pubky_dispatch_core::time::MAX_TIME_MS;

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
        // A grant whose reading back the loss interrupted is read back first.
        let own = match Box::pin(self.finish_executor_grant(record, own, &opening)).await {
            Err(error) if matches!(error.refusal(), Some(Refusal::HeldForUser(_))) => {
                return no(Why::NoExecutorState)
            }
            read => read?,
        };
        // Another copy was resumed after an earlier loss. Its grant is signed, so it says so
        // whatever else the record waits for.
        let confirmed = Box::pin(self.confirmed_generation(record)).await?;
        if confirmed.is_some_and(|generation| own.granted_before(generation)) {
            return no(Why::GrantChanged);
        }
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
        // The ledger needs no version or date of its own: whoever wrote or uploaded it, it only
        // adds, unless it is this executor's own later version (`own_version_time`).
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
        let Some((known, unlisted)) = self
            .usage_before_loss(record, &view, (&own, &accepted), &terms, at)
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
        let dated = own_version_time(
            &shown.record,
            self.app_id(),
            accepted.grant.version(),
            self.app.own_identity().body().recovery_from,
        );
        let Some(ledger) = with_shown(
            &terms,
            (&accepted.ledger, accepted.application.at_ms),
            (&known, &unlisted),
            (&held, dated),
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

    /// [`Paykit::resume_needed`] for the Allowance `view` shows, granted before the last
    /// provider loss, with this app's own state `history` for it: not where that state and the
    /// record this app holds already say that [`Self::loss_resume_read`] offers none for good.
    pub(super) async fn loss_resume_needed(
        &self,
        view: &AllowanceView,
        history: &ExecutorHistory,
    ) -> Result<bool> {
        let record = &view.record;
        let consent = Box::pin(self.consent_state(record)).await?;
        if matches!(standing(self, view, consent), Standing::Final(_)) {
            return Ok(false);
        }
        let confirmed = Box::pin(self.confirmed_generation(record)).await?;
        let shown = Box::pin(self.app.shared_record(record)).await?;
        for copy in &history.0 {
            let Some(copy) = Box::pin(self.grant_before_loss(copy)).await? else {
                continue;
            };
            // The grant in force is another copy's, or its record was written again since.
            let replaced = confirmed.is_some_and(|generation| copy.granted_before(generation))
                || shown.as_ref().is_some_and(|shown| {
                    shown.authenticated && copy.grant_version() != Some(shown.version)
                });
            if copy.followed() && !replaced {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The generation the grant in force on the Allowance at `record`, as this app holds it,
    /// was confirmed in.
    async fn confirmed_generation(&self, record: &[u8; 32]) -> Result<Option<u64>> {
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
    /// refused for now while it isn't the write this app takes, while it is paused as divergent
    /// until its user confirms it, also once its view has cleared, and while messages kept over
    /// it wait to be written (Paykit spec 6, 8.3, After provider loss, Records).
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
            || self.pause_at(key).await?.blocks_by_hand()
        {
            return Err(record_waits());
        }
        Ok(read)
    }

    /// The usage this app's own state gives for the Allowance `view` shows at service time
    /// `at` (Paykit spec 8.3, After provider loss, Figures): the ledger it accepted last with
    /// every write it prepared since that may have applied, and every attempt its journal shows
    /// it may have handed off that none of these lists. `None` where it can't be told.
    async fn usage_before_loss(
        &self,
        record: &[u8; 32],
        view: &AllowanceView,
        (own, accepted): (&ExecutorCheckpoint, &AcceptedLedger),
        terms: &AllowanceTerms,
        at: u64,
    ) -> Result<Option<(Ledger, Vec<LedgerEntry>)>> {
        let prepared = self.undecided_ledgers(record, accepted).await?;
        let base = (&accepted.ledger, accepted.application.at_ms);
        let Some(known) = with_prepared(terms, base, &prepared, at) else {
            return Ok(None);
        };
        // What an earlier confirmation counted spent is in the ledger it wrote, and once
        // compacted in the totals alone.
        let counted = match &own.resumed {
            Some(resumed) => resumed.attempts().ok_or_else(PaykitError::corrupt)?,
            None => Vec::new(),
        };
        let accounted = std::iter::once(&accepted.ledger)
            .chain(prepared.iter().map(|(ledger, _)| ledger))
            .flat_map(super::restore::ledger_attempts)
            .chain(counted)
            .map(|(attempt, _)| attempt)
            .collect();
        let journal = self.journal().await?;
        let of = (&view.counterparty, &view.allowance_id, terms);
        Ok(unlisted_handoffs(&journal, of, &accounted)?.map(|unlisted| (known, unlisted)))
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
        self.begin_write()?;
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
        // The resume is kept: the host can end what is only read from here on.
        let reads = self.begin_reads_after_write();
        let read = Box::pin(async {
            let opening = Box::pin(self.approved_opening(&offer.record))
                .await?
                .ok_or_else(held)?;
            Box::pin(self.finish_executor_grant(&offer.record, checkpoint, &opening)).await
        });
        reads.told_after_write(read.await)?;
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

/// The ledger `accepted` last, with the service time of its write, and each ledger write
/// `prepared` since that may have applied taken in, `true` for one prepared on that ledger
/// (Paykit wire 5.5, After a provider loss). That one is a later version of it, whenever it
/// applied, and takes its place. Any other has no time that says so and is merged in, which
/// may count an attempt twice, never less. `None` where one can't be.
fn with_prepared(
    terms: &AllowanceTerms,
    accepted: (&Ledger, u64),
    prepared: &[(Ledger, bool)],
    at: u64,
) -> Option<Ledger> {
    let mut known = accepted.0.clone();
    for (ledger, on_accepted) in prepared {
        let later = *on_accepted
            && known == *accepted.0
            && check_successor(terms, accepted.0, accepted.1, ledger, at).is_ok();
        known = match later {
            true => ledger.clone(),
            false => merge_for_repair(terms, &known, Some(ledger), &[], &[], at).ok()?,
        };
    }
    Some(known)
}

/// The service time of the ledger write `shown`, where `executor` wrote it under the grant that
/// applied at `granted`, before the loss of the generation `lost` (Paykit wire 5.5, After a
/// provider loss). Only such a write is a version of the same ledger as the one accepted last.
/// `None` for any other, whatever its time: another own app's totals may be of other payments,
/// and so may those of a write from before the grant. The version and the time are the ones the
/// write's own proof or stub gave, which it keeps where a recovery upload moved it.
fn own_version_time(
    shown: &SharedRecord,
    executor: [u8; 16],
    granted: RecordVersion,
    lost: Option<u64>,
) -> Option<u64> {
    let own = shown.authenticated && !shown.doubtful && shown.writer == executor;
    let under_the_grant =
        shown.version > granted && lost.is_some_and(|lost| shown.version.generation <= lost);
    shown.written_at_ms.filter(|_| own && under_the_grant)
}

/// `known`, made from the ledger `accepted` last, with the journal's `unlisted` attempts and
/// the ledger `shown` at the new service taken in (Paykit wire 5.5, After a provider loss).
/// `accepted` comes with the service time of its write, and `shown` with its own where it is a
/// version of the same ledger ([`own_version_time`]). `None` where they can't be merged.
///
/// Only a later version takes an attempt another ledger lists into its totals. Of these two,
/// one is that only where both are dated, it isn't the earlier, and it passes the checks from
/// one version to the next at these times. Otherwise both count, the attempt and the totals.
/// An `unlisted` attempt was in no ledger, so it is in no totals and stays an entry.
fn with_shown(
    terms: &AllowanceTerms,
    accepted: (&Ledger, u64),
    (known, unlisted): (&Ledger, &[LedgerEntry]),
    shown: (&Ledger, Option<u64>),
    at: u64,
) -> Option<Ledger> {
    let later = |newer: (&Ledger, u64), held: (&Ledger, u64)| {
        held.1 <= newer.1 && check_successor(terms, held.0, held.1, newer.0, newer.1).is_ok()
    };
    let (shown, dated) = (shown.0, shown.1.map(|time| (shown.0, time)));
    // `known` was made from the ledger accepted, and counts no less than it.
    let (kept, taken) = if dated.is_some_and(|shown| later(accepted, shown)) {
        (known, None)
    } else if known == accepted.0
        && dated.is_some_and(|shown| later(shown, accepted))
        && !super::restore::ledger_attempts(shown)
            .iter()
            .any(|(attempt, _)| unlisted.iter().any(|entry| entry.attempt_id == *attempt))
    {
        (shown, None)
    } else {
        (known, Some(shown))
    };
    merge_for_repair(terms, kept, taken, unlisted, &[], at).ok()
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

/// The attempts under the Allowance `id` with `counterparty` on `terms` that `journal` shows
/// may have moved money and that aren't `accounted` for, as entries. One finished and not
/// listed was compacted into the totals. `None` where the amount transferred isn't known, or
/// the attempt can't be one of these terms.
fn unlisted_handoffs(
    journal: &[JournalEntry],
    (counterparty, id, terms): (&[u8; 32], &AllowanceId, &AllowanceTerms),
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
        let of_the_terms = |amount: &PaymentAmount| {
            amount.asset == terms.asset && entry.journaled_at_ms <= MAX_TIME_MS
        };
        let Some(amount) = entry.paid_amount()?.filter(of_the_terms) else {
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
    use paykit_lib::{Asset, Collection, Decimal};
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

    /// A ledger that lists nothing and holds the totals of one payment of `value`.
    fn totals(value: &str) -> Ledger {
        Ledger {
            spent: Some(Decimal::new(value).unwrap()),
            count: 1,
            ..ledger(&[])
        }
    }

    /// An open attempt of 5 made at `at`.
    fn open_at(at: u64) -> Ledger {
        let mut ledger = ledger(&[(2, "5", None)]);
        ledger.entries[0].at = at;
        ledger
    }

    #[test]
    fn test_shown_ledger_counts_no_less_than_either() {
        // The later of the two is taken, whichever side it comes from, and two that went
        // apart are merged (Paykit spec 8.3, After provider loss, Figures).
        let done = Some(EntryOutcome::Done);
        let base = ledger(&[(1, "2", done)]);
        let more = ledger(&[(1, "2", done), (2, "3", None)]);
        let other = ledger(&[(1, "2", done), (5, "4", None)]);
        // An attempt failed on one side stays counted.
        let failed = ledger(&[(1, "2", done), (2, "3", Some(EntryOutcome::Failed))]);
        for (known, shown, counted) in [
            (&base, &base, "2"),
            (&base, &more, "5"),
            (&more, &base, "5"),
            (&more, &other, "9"),
            (&other, &more, "9"),
            (&more, &failed, "5"),
        ] {
            for dated in [Some(NOW), None] {
                let accepted = (known, NOW);
                let made = with_shown(&terms(), accepted, (known, &[]), (shown, dated), NOW);
                assert_eq!(lifetime(&made.unwrap()), counted);
            }
        }
    }

    #[test]
    fn test_shown_ledger_takes_an_attempt_into_totals_only_at_its_own_time() {
        // An attempt of 5 on one side, and the total of another payment of 5 on the other. Only
        // a ledger dated after the one that lists the attempt, and written once the attempt was
        // old enough to compact, can hold it in its totals. Everywhere else both count, whatever
        // the time of the resume (Paykit wire 5.5, From one version to the next, After a
        // provider loss).
        let (open, paid) = (open_at(90_000), totals("5"));
        let at = |time| Some(time);
        for (accepted, shown, counted) in [
            // The attempt in the ledger shown, too new for either ledger's time to compact it.
            ((&paid, 100_000), (&open, at(105_000)), "10"),
            // The same, the ledger accepted last dated once it was old enough.
            ((&paid, 160_000), (&open, at(105_000)), "5"),
            // Shown as written after the ledger accepted last, which so isn't a version after it.
            ((&paid, 160_000), (&open, at(170_000)), "10"),
            // The attempt in the ledger accepted last.
            ((&open, 100_000), (&paid, at(105_000)), "10"),
            ((&open, 100_000), (&paid, at(160_000)), "5"),
            // A ledger from before the attempt was accepted, which nothing brought into it.
            ((&open, 200_000), (&paid, at(160_000)), "10"),
            // The ledger shown isn't this executor's own version, or nothing dates it.
            ((&paid, 160_000), (&open, None), "10"),
            ((&open, 100_000), (&paid, None), "10"),
        ] {
            let made = with_shown(&terms(), accepted, (accepted.0, &[]), shown, NOW).unwrap();
            assert_eq!(lifetime(&made), counted, "{accepted:?} {shown:?}");
        }
    }

    #[test]
    fn test_own_version_time_is_of_the_executors_writes_under_its_grant_alone() {
        // Granted in generation 2 at 10, and the generation 3 lost: a write of the executor's
        // from between the two has a time that orders it, wherever an upload put it (Paykit
        // wire 5.5, After a provider loss).
        const APP: [u8; 16] = [1; 16];
        let written = |generation, seq| SharedRecord {
            deleted: false,
            key: [4; 32],
            collection: Collection::AllowanceLedgers.name().into(),
            policy: Collection::AllowanceLedgers.fixed_policy(),
            version: RecordVersion::new(generation, seq),
            authenticated: true,
            writer: APP,
            written_at_ms: Some(NOW),
            content: RecordContent::Deleted,
            doubtful: false,
            flagged: false,
            not_taken: false,
            may_be_deleted: false,
            deleted_as_held: false,
            different_write_at_held_version: false,
            divergent: false,
        };
        let time = |shown: &SharedRecord, lost| {
            own_version_time(shown, APP, RecordVersion::new(2, 10), lost)
        };
        for (generation, seq, dated) in [
            (2, 11, true),
            (3, 1, true),
            // From before the grant, in its generation or before an earlier loss.
            (2, 9, false),
            (1, 20, false),
            // From after the loss.
            (4, 1, false),
        ] {
            let of = time(&written(generation, seq), Some(3));
            assert_eq!(of, dated.then_some(NOW), "{generation}, {seq}");
        }
        let own = written(2, 11);
        for other in [
            SharedRecord {
                writer: [9; 16],
                ..own.clone()
            },
            SharedRecord {
                authenticated: false,
                ..own.clone()
            },
            SharedRecord {
                doubtful: true,
                ..own.clone()
            },
            SharedRecord {
                written_at_ms: None,
                ..own.clone()
            },
        ] {
            assert_eq!(time(&other, Some(3)), None, "{other:?}");
        }
        assert_eq!(time(&own, None), None);
    }

    #[test]
    fn test_shown_ledger_takes_no_journaled_attempt_into_its_totals() {
        // An attempt only the journal shows was in no ledger, so it is in no totals, however old
        // it is and whatever dates the ledger shown (Paykit wire 5.5, The journal's attempts).
        let (accepted, shown) = (ledger(&[]), totals("5"));
        let unlisted = open_at(90_000).entries;
        for dated in [Some(105_000), Some(NOW), None] {
            let made = with_shown(
                &terms(),
                (&accepted, 100_000),
                (&accepted, &unlisted),
                (&shown, dated),
                NOW,
            );
            assert_eq!(lifetime(&made.unwrap()), "10", "{dated:?}");
        }
        // Beside a later version of the ledger accepted, which compacted a payment of 2, that
        // payment counts once and the attempt stays an entry.
        let accepted = ledger(&[(1, "2", Some(EntryOutcome::Done))]);
        let base = (&accepted, 100_000);
        let shown = (&totals("2"), Some(NOW));
        let made = with_shown(&terms(), base, (&accepted, &unlisted), shown, NOW).unwrap();
        assert_eq!((lifetime(&made).as_str(), made.entries.len()), ("7", 1));
        // Listed by the ledger shown too, it counts once, at the larger of the two amounts.
        let accepted = ledger(&[]);
        for (shown, counted) in [("4", "5"), ("6", "6")] {
            let listed = ledger(&[(2, shown, None)]);
            for dated in [Some(NOW), None] {
                let made = with_shown(
                    &terms(),
                    (&accepted, 100_000),
                    (&accepted, &unlisted),
                    (&listed, dated),
                    NOW,
                );
                assert_eq!(lifetime(&made.unwrap()), counted);
            }
        }
    }

    #[test]
    fn test_prepared_ledger_replaces_only_the_one_it_was_prepared_on() {
        // The ledger accepted last lists a payment, and a write whose result is unknown holds a
        // total of the same amount. Prepared on that ledger, it compacted that payment, which
        // counts once, also beside the accepted ledger the new service shows again. Prepared on
        // any other, both count (Paykit wire 5.5, After a provider loss).
        let done = Some(EntryOutcome::Done);
        let accepted = ledger(&[(1, "5", done)]);
        let compacted = totals("5");
        let base = (&accepted, 100_000);
        for (on_accepted, counted) in [(true, "5"), (false, "10")] {
            let prepared = [(compacted.clone(), on_accepted)];
            let known = with_prepared(&terms(), base, &prepared, NOW).unwrap();
            assert_eq!(lifetime(&known), counted);
            let shown = (&accepted, Some(100_000));
            let made = with_shown(&terms(), base, (&known, &[]), shown, NOW);
            assert_eq!(lifetime(&made.unwrap()), counted);
        }
        // Two prepared on it are no versions of each other, and either may have applied: both
        // count.
        let empty = ledger(&[]);
        let base = (&empty, 100_000);
        let prepared = [(2, "5"), (3, "4")].map(|(n, value)| (ledger(&[(n, value, None)]), true));
        let known = with_prepared(&terms(), base, &prepared, NOW).unwrap();
        assert_eq!(lifetime(&known), "9");
        // Prepared on one ledger, it is no later version of another: what the ledger shown lists
        // counts beside its totals.
        let known = with_prepared(&terms(), base, &[(totals("5"), true)], NOW).unwrap();
        let open = open_at(90_000);
        let shown = (&open, Some(105_000));
        let made = with_shown(&terms(), base, (&known, &[]), shown, NOW).unwrap();
        assert_eq!(lifetime(&made), "10");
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
        // counts, unless it is accounted for; one the amount isn't known of refuses, and so
        // does one of another asset or at a time no ledger can hold.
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
            unlisted_handoffs(journal, (&SHOP, &id(), &terms()), &accounted)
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
        // Nor does one these terms can't have made: it never passes as nothing spent.
        let late = JournalEntry {
            journaled_at_ms: MAX_TIME_MS + 1,
            ..entry(2, Stage::Paying)
        };
        assert_eq!(found(&[late]), None);
        let dollars = AllowanceTerms {
            asset: Asset::new("usd").unwrap(),
            ..terms()
        };
        let of = (&SHOP, &id(), &dollars);
        let other = unlisted_handoffs(&[entry(2, Stage::Paying)], of, &accounted).unwrap();
        assert_eq!(other, None);
    }
}
