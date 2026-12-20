//! Resuming an Allowance after a restore on its user's confirmation (Paykit spec 8.3,
//! Resuming on confirmation).
//!
//! A restored executor pays nothing automatically under the Allowance until its user confirms
//! the usage the ledger shows, unless it holds no earlier confirmation and Resuming the same
//! executor holds: the wallet's complete history and the ledger's verified continuation
//! (`needs_resume_confirmation`).
//! [`Paykit::allowance_resume`] reads what would be confirmed, or why nothing is offered;
//! [`Paykit::confirm_allowance_resume`] reads everything again and takes the confirmation only
//! if nothing it binds changed. Ending the Allowance and authorizing a new one stays possible
//! throughout.

use paykit_lib::allowances::{check_successor, resume_usage, unsettled_attempts, Usage};
use paykit_lib::records::bind_ledger;
use paykit_lib::{AllowanceId, Body};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_core::enc::hash;
use pubky_dispatch_core::ops::Condition;
use pubky_dispatch_core::shared::ApplicationRef;

use super::checkpoint::{
    ledger_target, needs_resume_confirmation, ExecutorCheckpoint, ExecutorHistory,
};
use super::restore::{ledger_behind_kept, restored_behind};
use super::wallet_history;
use crate::allowances::allowance_target;
use crate::state::{key, Tx};
use crate::{AllowanceRole, AllowanceStatus, Paykit, Refusal, Result};

/// Whether this app can resume an Allowance after a restore on its user's confirmation
/// ([`Paykit::allowance_resume`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AllowanceResume {
    /// The host shows these figures and asks the user to confirm them
    /// ([`Paykit::confirm_allowance_resume`]).
    Offered(Box<AllowanceResumeOffer>),
    /// No confirmation is offered now, for the reason named.
    NotOffered(ResumeUnavailable),
}

/// A resume the user can confirm (Paykit spec 8.3, Resuming on confirmation).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AllowanceResumeOffer {
    /// The Allowance record's key.
    pub record: [u8; 32],
    /// The usage the confirmation accepts: the ledger's, with every attempt it lists that
    /// isn't `done` counted spent in the lifetime amount and in the periods of its own `at`,
    /// and every `totals.failed` item in the lifetime amount. Each of those attempts is
    /// counted spent for good once confirmed, and its obligation is never paid
    /// automatically again.
    pub usage: Usage,
    /// Whether the Allowance also waits for the user's confirmation after a restore that
    /// isn't clean ([`crate::AllowanceView::confirmation_needed`]): the prompt then also
    /// says the backup may be older than an end of the Allowance, and this one confirmation
    /// covers that too (Paykit spec 8.3, Resuming on confirmation; Ends reach the executor).
    pub confirms_allowance: bool,
    /// The Allowance with the hold in force when the offer was read: the confirmation is
    /// taken only under this hold.
    pub hold: crate::AllowanceHold,
    /// What the confirmation checks again; pass the offer back unchanged.
    pub token: AllowanceResumeToken,
}

/// What a confirmation binds, beside the figures shown: the authenticated writes of the
/// Allowance record and of its ledger, each by version and item hash, the last grant entry,
/// the generation of the own `identity.json` read fresh, and the period each figure is for. A confirmation is taken only while all of them are the
/// same (Paykit spec 8.3, Resuming on confirmation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowanceResumeToken {
    allowance: ApplicationRef,
    ledger: ApplicationRef,
    grant_entry: [u8; 32],
    generation: u64,
    /// The start of the period each anchored period limit's figure is for, in order; `None`
    /// for a rolling one, whose figure changes as its entries leave the window.
    periods: Vec<Option<u64>>,
}

/// Why no resume is offered (Paykit spec 8.3, Resuming on confirmation). The user can
/// always end the Allowance and authorize a new one, and pay by hand meanwhile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ResumeUnavailable {
    /// Nothing to confirm: the executor's state for the Allowance wasn't restored, the user
    /// confirmed a resume since its last restore and the ledger hasn't moved more than one
    /// write past the version kept then, or, with no confirmation held, the wallet's
    /// complete history and the ledger's verified continuation resume it (Paykit spec 8.3,
    /// Resuming the same executor).
    #[error("Paykit spec 8.3: no resume to confirm for this Allowance")]
    NotHeld,
    /// This app holds no executor state for the Allowance, or can't verify the grant and
    /// ledger it kept: the user ends the Allowance and authorizes a new one.
    #[error(
        "Paykit spec 8.3: this app holds no verified executor state for the Allowance: end it \
         and authorize a new one"
    )]
    NoExecutorState,
    /// The Allowance isn't active: ended, not accepted with this app as the Allower's
    /// executor, or outside its terms' active window, as every automatic payment judges it
    /// (past `expires_at`, or before `active_from`, when it is offered once that comes). A
    /// new Allowance can be authorized.
    #[error("Paykit spec 8.3: the Allowance isn't active: authorize a new one")]
    Inactive,
    /// The Allowance record changed since the write the backup kept, or its last grant entry
    /// is no longer the one the backup's ledger was bound to: the user ends the Allowance
    /// and authorizes a new one. Any later write of the record counts as a change here, also
    /// one that keeps the same last grant entry and would pass Building on a version accepts
    /// it: this release offers a resume only on the exact record write the backup kept,
    /// narrower than the spec allows.
    #[error(
        "Paykit spec 8.3: the Allowance record changed since the backup: end it and \
         authorize a new one"
    )]
    GrantChanged,
    /// A provider loss came since the backup's ledger, judged on the own `identity.json`
    /// read fresh: the user ends the Allowance and authorizes a new one (Paykit spec 8.3,
    /// When complete usage is lost).
    #[error(
        "Paykit spec 8.3: a provider loss came since the backup's ledger: end the Allowance \
         and authorize a new one"
    )]
    ProviderLoss,
    /// A recovery notice stands (Pubky Dispatch spec, Section 12.6): the signer resolves it
    /// first. This app writes nothing until then, an end included; another own app can end
    /// the Allowance meanwhile.
    #[error(
        "Paykit spec 8.3: a recovery notice stands: resolve it in the signer first; this app \
         can't end the Allowance until then"
    )]
    RecoveryNotice,
    /// A rollback alarm stands (Pubky Dispatch spec, Section 10.1): the signer resolves it
    /// first. This app writes nothing until then, an end included; another own app can end
    /// the Allowance meanwhile.
    #[error(
        "Paykit spec 8.3: a rollback alarm stands: resolve it in the signer first; this app \
         can't end the Allowance until then"
    )]
    RollbackAlarm,
    /// The ledger the service shows isn't accepted as built on the version the backup kept
    /// (Paykit spec 8.3, Building on a version accepts it): the user ends the Allowance and
    /// authorizes a new one.
    #[error(
        "Paykit spec 8.3: the ledger shown isn't accepted as built on the backup's: end the \
         Allowance and authorize a new one"
    )]
    LedgerNotAccepted,
    /// The payment method keeps no history of its handoffs, or keeps it only for a time, so
    /// it gives no own lookups: an executor pays nothing automatically with it unless the
    /// wallet supplies a complete history, restored or not, and a confirmation would change
    /// nothing. The user pays by hand, or uses a method or wallet that keeps its history
    /// (Paykit spec 8.3, Own lookups outside a restore).
    #[error(
        "Paykit spec 8.3: the payment method keeps no lasting history, so the Allowance can't \
         pay automatically with it: pay by hand"
    )]
    NoLastingLookups,
    /// The wallet keeps a complete history but can't read it now: the resume waits for it,
    /// and needs no confirmation once it reads; the user can end the Allowance and
    /// authorize a new one meanwhile.
    #[error(
        "Paykit spec 8.3: the wallet's complete history can't be read now: try again, or end \
         the Allowance and authorize a new one"
    )]
    HistoryUnreadable,
}

/// The outcome of [`Paykit::confirm_allowance_resume`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResumeOutcome {
    /// Taken: the Allowance pays automatically again under every other check.
    Resumed,
    /// Refused, nothing kept: something the offer binds changed, or a condition no longer
    /// holds. The host shows what stands now and asks the user again, if it is an offer.
    Changed(AllowanceResume),
}

/// How many times [`Paykit::settled_resume_read`] reads before writes that keep landing
/// between its two reads refuse it for now.
const RESUME_READS: usize = 3;

/// What a confirmation keeps, read with the offer.
struct Prepared {
    checkpoint: ExecutorCheckpoint,
    /// Whether the record and the ledger were read at one signed head, nothing written
    /// between them: only then does the confirmation commit.
    settled: bool,
}

impl Paykit {
    /// Whether this app, restored from a backup, can resume automatic payment under the
    /// Allowance at `record` on its user's confirmation, with the figures to show (Paykit
    /// spec 8.3, Resuming on confirmation). It reads the own `identity.json`, the Allowance
    /// record and its ledger afresh.
    ///
    /// # Errors
    ///
    /// [`Refusal::IdentityUnavailable`] when the own `identity.json` can't be confirmed
    /// now, [`Refusal::NotNow`] without a service time yet; reading the store or the
    /// service can fail too.
    pub async fn allowance_resume(&mut self, record: &[u8; 32]) -> Result<AllowanceResume> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        Ok(Box::pin(self.settled_resume_read(record)).await?.0)
    }

    /// Take the user's confirmation of `offer` (Paykit spec 8.3, Resuming on confirmation):
    /// every condition is checked again on fresh reads of the own `identity.json`, the
    /// Allowance record and its ledger, and the confirmation is taken only while everything
    /// `offer` shows and binds is the same: its figures, for the same periods, included. Then
    /// this app keeps that ledger write as its kept version and counts every attempt it lists
    /// that isn't `done`, and every `totals.failed` item, spent for good; their obligations
    /// are never paid automatically again. It writes no ledger and settles no attempt.
    ///
    /// The confirmation is a local commit bound to the grant entry, the ledger version and
    /// the service time of its last read, the ledger read at the same signed head as the
    /// Allowance record. A change landing after that read, such as an end, a ledger write by
    /// another installation or an expiry, is refused at the payment, which carries its own
    /// conditions.
    ///
    /// Where [`AllowanceResumeOffer::confirms_allowance`] is set, the same confirmation then
    /// lifts the Allowance's hold after the restore, as
    /// [`Paykit::confirm_allowance_executor`] does under [`AllowanceResumeOffer::hold`]
    /// (Paykit spec 8.3, Resuming on confirmation; Ends reach the executor).
    ///
    /// # Errors
    ///
    /// As [`Paykit::allowance_resume`]. A changed write, hold or condition isn't an error: it
    /// is [`ResumeOutcome::Changed`], with nothing kept. Where the Allowance's own
    /// confirmation is then refused, as [`Paykit::confirm_allowance_executor`] refuses, the
    /// resume itself stays kept: the Allowance's view still shows `confirmation_needed`, and
    /// [`Paykit::confirm_allowance_executor`] takes it.
    pub async fn confirm_allowance_resume(
        &mut self,
        offer: &AllowanceResumeOffer,
        _confirmed: UserConfirmed,
    ) -> Result<ResumeOutcome> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let (now, prepared) = Box::pin(self.settled_resume_read(&offer.record)).await?;
        let (AllowanceResume::Offered(shown), Some(prepared)) = (&now, prepared) else {
            return Ok(ResumeOutcome::Changed(now));
        };
        // The user confirmed the figures shown, for their periods: any difference, the
        // figures included, refuses it with what stands now, read at one head.
        if **shown != *offer {
            return Ok(ResumeOutcome::Changed(now));
        }
        let mut tx = Tx::default();
        tx.put(
            &key::executor_checkpoint(&offer.record),
            &ExecutorHistory(vec![prepared.checkpoint]),
        )?;
        self.local_commit(tx).await?;
        // The Allowance's own hold after a restore that isn't clean: lifted on the same
        // confirmation, with every check of the executor's confirmation, once the resume is
        // kept, since those checks read the usage it gives.
        if offer.confirms_allowance {
            Box::pin(self.apply_executor_grant(&offer.record, Some(&offer.hold))).await?;
        }
        Ok(ResumeOutcome::Resumed)
    }

    /// Whether this app executes the Allowance `view` shows and was restored without a
    /// resume confirmed since, with a method that gives lasting own lookups
    /// ([`crate::AllowanceView::resume_needed`]), from local state and the method's
    /// declaration alone.
    pub(crate) async fn resume_needed(&self, view: &crate::AllowanceView) -> Result<bool> {
        if !lasting_lookups(&self.rail.declaration()) {
            return Ok(false);
        }
        if view.role != Some(AllowanceRole::Allower)
            || view.status != AllowanceStatus::Accepted
            || view.executor_app_id != Some(self.app_id())
        {
            return Ok(false);
        }
        // Resuming the same executor, kept by the read that verified it, holds only while
        // the method's history survives a restore (`wallet_history`).
        let survives = self.rail.declaration().history_survives_restore;
        Ok(self
            .local_get::<ExecutorHistory>(&key::executor_checkpoint(&view.record))
            .await?
            .is_some_and(|history| {
                history.0.iter().any(|c| {
                    // Locally, a resume confirmed since the restore, or Resuming the same
                    // executor kept by the read that verified it, still continues.
                    let continues =
                        c.same_executor || c.resumed.as_ref().is_some_and(|r| r.current);
                    needs_resume_confirmation(c, survives, continues)
                })
            }))
    }

    /// [`Self::resume_read`] at one signed head: something written between the Allowance
    /// record's read and the ledger's, an end or a ledger write included, is read again, so
    /// what is offered or refused is what stands now (Paykit spec 8.3, Resuming on
    /// confirmation: it "refuses and shows the new figures"). A read that nothing changes
    /// between its two reads is taken; writes that keep landing between them, after
    /// [`RESUME_READS`] reads, refuse with [`Refusal::NotNow`], to be called again.
    async fn settled_resume_read(
        &mut self,
        record: &[u8; 32],
    ) -> Result<(AllowanceResume, Option<Prepared>)> {
        for _ in 0..RESUME_READS {
            let (now, prepared) = Box::pin(self.resume_read(record)).await?;
            if prepared.as_ref().is_some_and(|prepared| !prepared.settled) {
                continue;
            }
            return Ok((now, prepared));
        }
        Err(Refusal::NotNow(crate::NotNowReason::ReadAgain(
            "Paykit spec 8.3: the Allowance record or its ledger changed during each read",
        ))
        .into())
    }

    /// The resume the Allowance at `record` stands at now, and what a confirmation of it
    /// keeps. Every read is fresh, so the offer and the confirmation decide alike.
    async fn resume_read(
        &mut self,
        record: &[u8; 32],
    ) -> Result<(AllowanceResume, Option<Prepared>)> {
        use ResumeUnavailable as Why;
        let no = |why| Ok((AllowanceResume::NotOffered(why), None));
        // An alarm or a notice stops the app's own reads, so they are named first.
        if self.app.alarm().is_some() {
            return no(Why::RollbackAlarm);
        }
        if self.app.recovery_required().is_some() {
            return no(Why::RecoveryNotice);
        }
        self.refresh_own()?;
        if let Err(refusal) = Box::pin(self.own_identity_read_now()).await? {
            return Err(refusal.into());
        }
        // The read can adopt a renewed certificate, a provider loss or a recovery notice:
        // the Paykit checks and the stops are judged again on what it read.
        self.refresh_own()?;
        if self.app.alarm().is_some() {
            return no(Why::RollbackAlarm);
        }
        if self.app.recovery_required().is_some() {
            return no(Why::RecoveryNotice);
        }
        let Some(history) = self
            .local_get::<ExecutorHistory>(&key::executor_checkpoint(record))
            .await?
        else {
            return no(Why::NoExecutorState);
        };
        // A copy never restored needs nothing, whatever the history and the continuation.
        if history
            .0
            .iter()
            .all(|copy| !needs_resume_confirmation(copy, false, false))
        {
            return no(Why::NotHeld);
        }
        // Judged on the record and the own identity.json first: after a provider loss the
        // grant of the lost generation may no longer verify at all.
        let view = Box::pin(self.allowance_inner(record)).await?;
        if view.role != Some(AllowanceRole::Allower) || view.status != AllowanceStatus::Accepted {
            return no(Why::Inactive);
        }
        if view.granted_before_loss {
            return no(Why::ProviderLoss);
        }
        let Some(opening) = Box::pin(self.approved_opening(record)).await? else {
            return no(Why::NoExecutorState);
        };
        let Some(source) = history.selected(&self.app, record, &opening) else {
            return no(Why::NoExecutorState);
        };
        let checkpoint = Box::pin(self.finish_executor_grant(record, source, &opening)).await?;
        // Whether a confirmation is needed is `needs_resume_confirmation`'s answer alone, on
        // one read of the wallet's history: a complete history it supplies but can't read
        // offers none (Paykit spec 8.3, Resuming on confirmation).
        let complete = match wallet_history(&*self.rail, self.identity()).await {
            Some(Some(complete)) => Some(complete),
            None => return no(Why::HistoryUnreadable),
            Some(None) => None,
        };
        let has_complete = complete.is_some();
        // With no confirmation held, whether the continuation verifies is what an ordinary
        // read on that same history finds, as a payment would; nothing more is asked of the
        // method. A resume confirmed since the restore is judged on the ledger read below.
        let same_executor = match complete {
            Some(complete) if checkpoint.restored && checkpoint.resumed.is_none() => {
                Box::pin(self.executor_base_on_history(record, complete))
                    .await?
                    .is_some()
            }
            _ => false,
        };
        let confirmed_since = checkpoint.resumed.as_ref().is_some_and(|r| r.current);
        if !confirmed_since && !needs_resume_confirmation(&checkpoint, has_complete, same_executor)
        {
            return no(Why::NotHeld);
        }
        if !lasting_lookups(&self.rail.declaration()) {
            return no(Why::NoLastingLookups);
        }
        let Some(accepted) = checkpoint.accepted(&self.app, record, &opening) else {
            return no(Why::NoExecutorState);
        };
        // A provider loss since the backup's ledger, on the own identity.json just read.
        let lost = self.app.own_identity().body().recovery_from;
        if lost.is_some_and(|lost| lost >= accepted.application.revision.generation) {
            return no(Why::ProviderLoss);
        }
        let id = AllowanceId::parse(&checkpoint.allowance_id)?;
        let allow = allowance_target(&checkpoint.counterparty, &id);
        // Two reads, each dated by the signed head it was verified at: the Allowance record,
        // then the ledger as the last network step. Equal heads mean nothing was written
        // between them, so both answers hold at the last read.
        let Some((fresh, _, record_head)) =
            Box::pin(self.current_executor_record_at(&allow)).await?
        else {
            return Err(super::grant::held().into());
        };
        // The record write the backup kept, whose last grant entry the ledger is bound to:
        // any later write of the record, a grant, a handoff or an end, changes that.
        let Some(entry) = accepted.record.grants.last() else {
            return no(Why::GrantChanged);
        };
        if fresh.revision != accepted.grant.revision {
            return no(Why::GrantChanged);
        }
        let mut grant_entry = entry.grant.sig.to_vec();
        grant_entry.extend(entry.built_on.generation.to_be_bytes());
        grant_entry.extend(entry.built_on.version.to_be_bytes());
        let led = ledger_target(&checkpoint.counterparty, &id);
        let ledger_key = self.app.record_key(&led)?;
        // The local compaction receipts, gathered before the last read: nothing but the
        // commit is awaited after its answer.
        let receipts: Vec<_> = self
            .local_scan::<super::compaction::LedgerCompaction>(&key::ledger_compactions(
                &ledger_key,
            ))
            .await?
            .into_iter()
            .map(|(_, row)| (row, super::evidence::Purpose::Established))
            .collect();
        #[cfg(feature = "test-support")]
        pause_point().await;
        let shown = Box::pin(self.current_executor_record_at(&led)).await?;
        // The ledger shown against the version kept, by the one judgement the payment read
        // takes: in a history uninterrupted since that version (no provider loss, above), a
        // confirmed absence or a write built before it raises the rollback alarm (Paykit spec
        // 8.3, Last ledger version; Paykit wire 5.5).
        if let Some(reason) = ledger_behind_kept(
            shown
                .as_ref()
                .map(|(current, _, _)| (current.revision, current.expected)),
            accepted.application.revision,
        ) {
            return Err(self.ledger_rollback(reason).await);
        }
        let Some((current, kept, ledger_head)) = shown else {
            return Err(crate::PaykitError::corrupt());
        };
        let settled =
            self.app.received_order(record_head, ledger_head) == Some(std::cmp::Ordering::Equal);
        // Service time is the highest the app has verified, so taken now it is at least the
        // time of the last read's verified answer: the active window, the periods and the
        // rolling usage are judged at it, and nothing is awaited between them and the commit
        // but the commit.
        let at = self
            .service_time()
            .ok_or(Refusal::NotNow(crate::NotNowReason::NoServiceTime(
                "Paykit spec 8.3: the resume's figures",
            )))?;
        let Body::AllowanceProposal(proposed) = accepted.record.proposal.body() else {
            return no(Why::NoExecutorState);
        };
        let terms = proposed.terms.clone();
        // Active as every automatic payment judges it, at the offer and at the confirmation.
        if super::spend::outside_window(&terms, at).is_some() {
            return no(Why::Inactive);
        }
        let exact_grant = Condition::RecordCurrent {
            key: *record,
            revision: accepted.grant.revision,
            deleted: false,
        };
        let own = |op: &pubky_dispatch_core::ops::OpBody| {
            op.app_id == Some(self.app_id()) && op.conditions.contains(&exact_grant)
        };
        // Confirmed since the last restore: the continuation from the version kept then
        // fails only where the ledger moved more than one own write past it, which the read
        // can't check step by step (`restored_behind`).
        let continues = !restored_behind(true, &current, &accepted.application, own);
        if confirmed_since && !needs_resume_confirmation(&checkpoint, has_complete, continues) {
            return no(Why::NotHeld);
        }
        let ledger = if current.revision == accepted.application.revision {
            accepted.ledger.clone()
        } else {
            // The kept write, or one this executor signed as built on it or a later version,
            // under the same grant, that passes the ledger's successor checks from it
            // (Paykit spec 8.3, Last ledger version; Building on a version accepts it). One
            // built before it raised the alarm above.
            let Ok(next) = bind_ledger(
                &current.value,
                &self.identity(),
                self.app.naming_key(),
                &ledger_key,
                &accepted.record,
            ) else {
                return no(Why::LedgerNotAccepted);
            };
            if !current.cert.holds_scope("paykit_allowance_execute")
                || current.op.body().app_id != Some(self.app_id())
                || !current.op.body().conditions.contains(&exact_grant)
                || current.at_ms < accepted.application.at_ms
                || check_successor(
                    &terms,
                    &accepted.ledger,
                    accepted.application.at_ms,
                    &next,
                    current.at_ms,
                )
                .is_err()
            {
                return no(Why::LedgerNotAccepted);
            }
            next
        };
        // What the confirmation keeps, checked as every later read checks it.
        let mut kept_checkpoint = checkpoint.clone();
        if current.revision != opening.ledger.revision {
            kept_checkpoint.later = Some(kept);
        }
        kept_checkpoint.signers.retain(&ledger);
        let resumed = kept_checkpoint.resumed.get_or_insert_with(Default::default);
        resumed.add(unsettled_attempts(&ledger));
        resumed.current = true;
        // The compacted totals no receipt held here accounts for, such as a compaction the
        // installation the backup came from wrote after it: the confirmed totals stand for
        // them (Paykit spec 8.3, Resuming on confirmation; Paykit wire 5.5).
        let read = super::compaction::CompactionRead {
            target: &led,
            key: ledger_key,
            accepted: &accepted,
            grant: exact_grant,
            current: &current,
            ledger: &ledger,
        };
        let Some((count, spent)) = read.uncovered(&self.app, &receipts) else {
            return no(Why::LedgerNotAccepted);
        };
        resumed.uncovered = super::checkpoint::ConfirmedTotals::new(count, spent);
        if kept_checkpoint
            .accepted(&self.app, record, &opening)
            .is_none_or(|kept| kept.application.revision != current.revision)
        {
            return no(Why::LedgerNotAccepted);
        }
        let Ok(usage) = resume_usage(&terms, &ledger, at) else {
            return no(Why::LedgerNotAccepted);
        };
        let offer = AllowanceResumeOffer {
            record: *record,
            usage,
            confirms_allowance: view.confirmation_needed,
            hold: view.hold,
            token: AllowanceResumeToken {
                allowance: fresh.revision,
                ledger: current.revision,
                grant_entry: hash(&grant_entry),
                generation: self.app.own_identity().generation(),
                periods: terms
                    .period_limits
                    .iter()
                    .map(|limit| match &limit.period {
                        paykit_lib::allowances::LimitPeriod::Anchored(anchored) => {
                            anchored.rule().containing(at).ok().map(|p| p.starts_at)
                        }
                        paykit_lib::allowances::LimitPeriod::Rolling { .. } => None,
                    })
                    .collect(),
            },
        };
        Ok((
            AllowanceResume::Offered(Box::new(offer)),
            Some(Prepared {
                checkpoint: kept_checkpoint,
                settled,
            }),
        ))
    }
}

/// Whether a method that declares `declaration` gives lasting own lookups: without them
/// nothing would pay after a confirmation, as for an executor never restored, so no resume
/// is offered (Paykit spec 8.3, Own lookups outside a restore).
fn lasting_lookups(declaration: &crate::rail::RailDeclaration) -> bool {
    declaration.history && declaration.history_retention_ms.is_none()
}

#[cfg(feature = "test-support")]
tokio::task_local! {
    static PAUSE_BEFORE_LAST_RESUME_READ: std::sync::Arc<std::sync::atomic::AtomicU8>;
}

/// Run `run` with the first resume read in it paused after the Allowance record is read and
/// before the ledger is read, its last network step: `step` goes from 0 to 1 when the pause
/// is reached, and the read goes on once the test sets it to 2.
#[cfg(feature = "test-support")]
pub async fn with_pause_before_last_resume_read<F: std::future::Future>(
    step: std::sync::Arc<std::sync::atomic::AtomicU8>,
    run: F,
) -> F::Output {
    PAUSE_BEFORE_LAST_RESUME_READ.scope(step, run).await
}

/// Wait here while a test holds the read ([`with_pause_before_last_resume_read`]).
#[cfg(feature = "test-support")]
async fn pause_point() {
    use std::sync::atomic::Ordering;
    let Ok(step) = PAUSE_BEFORE_LAST_RESUME_READ.try_with(std::sync::Arc::clone) else {
        return;
    };
    if step
        .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    while step.load(Ordering::SeqCst) != 2 {
        tokio::task::yield_now().await;
    }
}
