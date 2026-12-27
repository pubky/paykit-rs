//! Resuming an Allowance after a restore on its user's confirmation (Paykit spec 8.3,
//! Resuming on confirmation).
//!
//! A restored executor pays nothing automatically under the Allowance until its user confirms
//! the usage the ledger shows, unless it holds no earlier confirmation and Resuming the same
//! executor holds: the wallet's complete history and the ledger's verified continuation
//! (`needs_resume_confirmation`).
//! [`Paykit::allowance_resume`] reads what would be confirmed, or why nothing is offered;
//! [`Paykit::confirm_allowance_resume`] reads everything again and takes the confirmation only
//! if nothing it binds changed. After a provider loss the same two calls resume an executor
//! that still holds its own state ([`super::after_loss`]). Ending the Allowance and
//! authorizing a new one stays possible throughout.

use paykit_lib::allowances::{
    check_successor, resume_usage, unsettled_attempts, AllowanceTerms, LimitPeriod, Usage,
};
use paykit_lib::records::GrantEntry;
use paykit_lib::{AllowanceId, Body};
use pubky_dispatch_client::app::UserConfirmed;
use pubky_dispatch_core::enc::hash;
use pubky_dispatch_core::ops::Condition;
use pubky_dispatch_core::shared::ApplicationRef;

use super::after_loss::LossResume;
use super::believed::believed_ledger;
use super::checkpoint::{
    ledger_target, needs_resume_confirmation, ExecutorCheckpoint, ExecutorHistory,
};
use super::restore::{ledger_behind_kept, restored_behind};
use crate::allowances::allowance_target;
use crate::state::{key, Tx};
use crate::{AllowanceRole, AllowanceStatus, Paykit, Refusal, Result};

/// Whether this app can resume an Allowance after a restore or a provider loss on its user's
/// confirmation ([`Paykit::allowance_resume`]).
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
    /// The usage the confirmation accepts: the ledger's, or after a provider loss that of
    /// this app's own state and the service's ledger together, with every attempt listed that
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

impl AllowanceResumeToken {
    /// The token of figures given at service time `at`, from the Allowance record's write
    /// `allowance`, whose last grant entry is `entry`, and the ledger's write `ledger`, in the
    /// own `generation`.
    pub(super) fn new(
        (allowance, entry): (ApplicationRef, &GrantEntry),
        ledger: ApplicationRef,
        generation: u64,
        terms: &AllowanceTerms,
        at: u64,
    ) -> Self {
        let mut grant_entry = entry.grant.sig.to_vec();
        grant_entry.extend(entry.built_on.generation.to_be_bytes());
        grant_entry.extend(entry.built_on.version.to_be_bytes());
        Self {
            allowance,
            ledger,
            grant_entry: hash(&grant_entry),
            generation,
            periods: terms
                .period_limits
                .iter()
                .map(|limit| match &limit.period {
                    LimitPeriod::Anchored(anchored) => {
                        anchored.rule().containing(at).ok().map(|p| p.starts_at)
                    }
                    LimitPeriod::Rolling { .. } => None,
                })
                .collect(),
        }
    }

    /// The Allowance record write the figures were read with.
    pub(super) fn allowance(&self) -> ApplicationRef {
        self.allowance
    }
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
    /// (past `expires_at`, or before `active_from`, when it is offered once that comes); or
    /// this app's certificate no longer holds `paykit_allowance_execute`, so it executes no
    /// Allowance. A new Allowance can be authorized.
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
    /// A provider loss came, judged on the own `identity.json` read fresh, and this copy can't
    /// tell what was spent before it: it was restored and not resumed before the loss, or the
    /// Allowance was resumed since by another copy of this app, or after the backup this one
    /// was restored from. The user ends the Allowance and authorizes a new one (Paykit spec
    /// 8.3, When complete usage is lost).
    #[error(
        "Paykit spec 8.3: a provider loss came and this copy's ledger can't stand for what was \
         spent before it: end the Allowance and authorize a new one"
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
    /// it gives no own lookups, and the wallet supplies no complete history that survives a
    /// restore: an executor pays nothing automatically with it, restored or not, and a
    /// confirmation would change nothing. The user pays by hand, or uses a method or wallet
    /// that keeps its history (Paykit spec 8.3, Own lookups outside a restore).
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
    /// Usage can't be established now, so a confirmation would leave it unknown: the
    /// wallet's complete history and the ledger don't reconcile (a handoff the history lists
    /// that the ledger and the receipts here don't account for, a transfer that differs from
    /// its amount, a record read the service can't answer now), or a ledger write this
    /// installation prepared before the backup is neither matched to the ledger nor refused.
    /// Only a ledger behind the version kept, which a confirmation takes on, offers a resume
    /// beside a complete history. The user pays by hand, tries again later, or ends the
    /// Allowance and authorizes a new one (Paykit spec 8.3, Resuming the same executor;
    /// Resuming on confirmation).
    #[error(
        "Paykit spec 8.3: the Allowance's usage can't be established now: try again later, \
         or end the Allowance and authorize a new one"
    )]
    UsageNotEstablished,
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

/// What a confirmation does, read with the offer.
enum Prepared {
    /// After a restore: a local commit.
    Local(Box<KeptResume>),
    /// After a provider loss: the grant and the ledger written again.
    AfterLoss(Box<LossResume>),
}

/// What a confirmation after a restore keeps, read with the offer.
struct KeptResume {
    checkpoint: ExecutorCheckpoint,
    /// The ledger writes this installation prepared that the ledger shown resolves
    /// ([`super::preparation::AppliedProposals::suffixes`]): the confirmation deletes them in
    /// the commit that keeps the ledger shown, since a later read compares preparations only
    /// with the kept version and the current write.
    applied: Vec<String>,
    /// What the read of `checkpoint` verified beside a complete history and kept nothing of
    /// ([`super::restore::ReconciledLedger::unkept`]): the strong sightings, by attempt, and
    /// the attempts of this installation the history listed. The confirmation keeps them, in
    /// the commit that keeps `checkpoint`, so a payment by hand finds an attempt paid, and an
    /// attempt the history listed is never asked of the method again, however the method
    /// answers later (Paykit spec 7.1, No new attempt once paid; 7.2, No second execution;
    /// 8.3, Resuming on confirmation).
    sightings: Vec<crate::pay::KeptSighting>,
    listed: Vec<(paykit_lib::AttemptId, [u8; 32], bool)>,
}

impl Paykit {
    /// Whether this app, restored from a backup, or after a provider loss, can resume automatic
    /// payment under the Allowance at `record` on its user's confirmation, with the figures to
    /// show (Paykit spec 8.3, Resuming on confirmation, After provider loss). It reads the own
    /// `identity.json`, the Allowance record and its ledger afresh.
    ///
    /// Beside a complete history, the read of the checkpoint a confirmation would keep, which
    /// judges as every later read does, keeps nothing of what it judges. The call as a whole
    /// writes only what any read of the Allowance writes: it marks each obligation whose claim
    /// it reads SETTLED (Paykit spec 7.2), deletes this installation's ledger preparations
    /// found refused or never sent, raises the rollback alarm on a rollback it sees, and ends
    /// a resume confirmed since the restore that it finds behind the ledger, read at one
    /// head, so the Allowance's view names a resume needed again. Where it first checks
    /// Resuming the same executor, that check is a recording read of the ledger, and keeps
    /// what such a read keeps.
    ///
    /// # Errors
    ///
    /// [`Refusal::IdentityUnavailable`] when the own `identity.json` can't be confirmed
    /// now, [`Refusal::NotNow`] without a service time yet. Where the offer would also
    /// confirm the Allowance, what refuses [`Paykit::confirm_allowance_executor`] from local
    /// state refuses it too, before anything is offered: a missing scope, or
    /// [`crate::RecoveryReason::PayerPassOwed`] until the first reconcile after the restore.
    /// Reading the store or the service can fail too.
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
    /// are never paid automatically again. In the same commit it keeps the payments that
    /// confirmation's own read of the kept checkpoint saw made, beside a complete history, with
    /// their obligations named paid, so a payment by hand finds them (Paykit spec 7.1, No new
    /// attempt once paid). It writes no ledger and settles no attempt.
    ///
    /// After a provider loss it writes instead: this app's grant at the current generation and
    /// the ledger of the figures shown, in one batch over the exact writes shown. Automatic
    /// payment goes on for requests that come after the loss; one from before it stays paid by
    /// hand (Paykit spec 7.3, 8.3 After provider loss). Where the answer is lost, the call with
    /// the same `offer` again gives it.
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
    /// As [`Paykit::allowance_resume`], checked again before the resume is kept, so what
    /// refuses the Allowance's own confirmation from local state refuses with nothing kept. A
    /// changed write, hold or condition isn't an error: it is [`ResumeOutcome::Changed`],
    /// with nothing kept. The Allowance's own confirmation reads the service again after the
    /// resume is kept, and where that read fails or finds something new, it is refused as
    /// [`Paykit::confirm_allowance_executor`] refuses, and the resume itself stays kept: the
    /// host reads the Allowance's view again before offering anything. Where the Allowance
    /// is unchanged, the view shows `confirmation_needed` and no resume needed, and
    /// [`Paykit::confirm_allowance_executor`] takes it; where an end landed meanwhile, the
    /// Allowance is no longer active, which no confirmation lifts. A host that ends the call
    /// ([`Paykit::calls_give_way_to`]) gets [`Refusal::NotNow`] with
    /// [`crate::NotNowReason::WaitEnded`] before the resume is kept, and after that
    /// [`Refusal::DispatchUnavailable`], as where that read gets no answer.
    pub async fn confirm_allowance_resume(
        &mut self,
        offer: &AllowanceResumeOffer,
        _confirmed: UserConfirmed,
    ) -> Result<ResumeOutcome> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let reads = self.begin_reads();
        let kept = Box::pin(self.take_resume(offer)).await;
        if let Some(now) = reads.told(kept)? {
            return Ok(ResumeOutcome::Changed(now));
        }
        // The Allowance's own hold after a restore that isn't clean, or a `missed` item:
        // lifted on the same confirmation, with every check of the executor's confirmation,
        // once the resume is kept, since those checks read the usage it gives.
        if offer.confirms_allowance {
            // The host can end these reads too.
            let reads = self.begin_reads_after_write();
            let confirming = self.apply_executor_grant(&offer.record, Some(&offer.hold));
            reads.told_after_write(Box::pin(confirming).await)?;
        }
        Ok(ResumeOutcome::Resumed)
    }

    /// Keep the resume the user confirmed with `offer`: `None` once it is kept, or what stands
    /// now where that isn't what `offer` shows, with nothing kept.
    async fn take_resume(
        &mut self,
        offer: &AllowanceResumeOffer,
    ) -> Result<Option<AllowanceResume>> {
        let (now, prepared) = Box::pin(self.settled_resume_read(&offer.record)).await?;
        match (&now, prepared) {
            // The user confirmed the figures shown, for their periods: any difference, the
            // figures included, refuses it with what stands now, read at one head.
            (AllowanceResume::Offered(shown), Some(prepared)) if **shown == *offer => {
                match prepared {
                    Prepared::Local(kept) => {
                        self.begin_write()?;
                        self.keep_resume(offer, *kept).await?;
                    }
                    Prepared::AfterLoss(resume) => {
                        if !Box::pin(self.write_loss_resume(offer, *resume)).await? {
                            // What stands now is the write's own answer: the host can't end this.
                            let (now, _) =
                                Box::pin(self.settled_resume_read(&offer.record)).await?;
                            return Ok(Some(now));
                        }
                    }
                }
            }
            // This very confirmation applied before, its answer lost: the read landed it.
            (AllowanceResume::NotOffered(ResumeUnavailable::NotHeld), _)
                if Box::pin(self.loss_resume_applied(offer)).await? => {}
            _ => {
                // What was read once the host ended the call isn't what stands now.
                self.begin_write()?;
                return Ok(Some(now));
            }
        }
        Ok(None)
    }

    /// Keep what the confirmation of `offer` after a restore keeps, in one local commit.
    async fn keep_resume(
        &mut self,
        offer: &AllowanceResumeOffer,
        prepared: KeptResume,
    ) -> Result<()> {
        let mut tx = Tx::default();
        for suffix in &prepared.applied {
            tx.delete(&format!("{}{suffix}", key::LEDGER_PROPOSALS));
            tx.delete(&format!("{}{suffix}", key::LEDGER_BATCHES));
        }
        tx.put(
            &key::executor_checkpoint(&offer.record),
            &ExecutorHistory(vec![prepared.checkpoint]),
        )?;
        // What the read of that checkpoint saw paid, which it kept nothing of, is kept with it.
        self.stage_kept_reads(&mut tx, &prepared.sightings, &prepared.listed)
            .await?;
        self.local_commit(tx).await
    }

    /// Whether this app executes the Allowance `view` shows and was restored without a
    /// resume confirmed since, or a provider loss came since its grant and it still holds its
    /// own state for the grant in force, with a method that can resume it
    /// ([`resume_possible`]): [`crate::AllowanceView::resume_needed`], from local state and the
    /// method's declaration alone.
    pub(crate) async fn resume_needed(&self, view: &crate::AllowanceView) -> Result<bool> {
        // No history is read here: the wallet's last answer in this session says whether it
        // gives a complete history; before one, a method that declares a complete history
        // surviving a restore is taken to give one.
        // After a provider loss only the lookups answer.
        let declaration = self.rail.declaration();
        let complete = !view.granted_before_loss
            && self
                .complete_history_answer
                .unwrap_or_else(|| super::declares_complete_history(&declaration));
        if !resume_possible(&declaration, complete) {
            return Ok(false);
        }
        // An app that kept the Allowance scope but not the execute scope can't execute it,
        // so no resume is named needed (Paykit spec 3.2).
        if view.role != Some(AllowanceRole::Allower)
            || view.status != AllowanceStatus::Accepted
            || view.executor_app_id != Some(self.app_id())
            || !self.holds("paykit_allowance_execute")
        {
            return Ok(false);
        }
        let Some(history) = self
            .local_get::<ExecutorHistory>(&key::executor_checkpoint(&view.record))
            .await?
        else {
            return Ok(false);
        };
        if view.granted_before_loss {
            return Box::pin(self.loss_resume_needed(view, &history)).await;
        }
        // Another copy of this app was resumed after a loss, so this one is offered none.
        if history.lost(&self.app) {
            return Ok(false);
        }
        // No complete history is used under an Allowance resumed after a loss
        // ([`super::checkpoint::AcceptedLedger::granted_again`]).
        if !resume_possible(&declaration, false)
            && Box::pin(self.held_allowance(&view.record))
                .await?
                .is_some_and(|held| held.grants.len() > 1)
        {
            return Ok(false);
        }
        // Resuming the same executor, kept by the read that verified it, holds only while
        // the wallet gives a complete history (`wallet_history`).
        Ok(history.0.iter().any(|c| {
            // Locally, a resume confirmed since the restore, or Resuming the same
            // executor kept by the read that verified it, still continues.
            let continues = c.same_executor || c.resumed.as_ref().is_some_and(|r| r.current);
            needs_resume_confirmation(c, complete, continues)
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
            let (now, prepared, settled) = Box::pin(self.resume_read(record)).await?;
            if !settled {
                continue;
            }
            // An offer that also confirms the Allowance is refused as that confirmation
            // would refuse from local state, before it is shown or kept.
            if matches!(&now, AllowanceResume::Offered(offer) if offer.confirms_allowance) {
                self.grant_refused_before_reading().await?;
            }
            return Ok((now, prepared));
        }
        Err(Refusal::NotNow(crate::NotNowReason::ReadAgain(
            "Paykit spec 8.3: the Allowance record or its ledger changed during each read",
        ))
        .into())
    }

    /// The resume the Allowance at `record` stands at now, what a confirmation of it keeps,
    /// and whether the answer was read at one signed head: every answer given after the
    /// ledger read says whether the Allowance record and the ledger were read at one head,
    /// one given before it reads one record at most. Every read is fresh, so the offer and
    /// the confirmation decide alike.
    async fn resume_read(
        &mut self,
        record: &[u8; 32],
    ) -> Result<(AllowanceResume, Option<Prepared>, bool)> {
        use ResumeUnavailable as Why;
        let no = |why| Ok((AllowanceResume::NotOffered(why), None, true));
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
        // An Allowance whose record isn't held yet has no view: this app's state is judged first.
        let Some(mut history) = self
            .local_get::<ExecutorHistory>(&key::executor_checkpoint(record))
            .await?
        else {
            return no(Why::NoExecutorState);
        };
        let mut view = Box::pin(self.allowance_inner(record)).await?;
        let mut lost = history.lost(&self.app);
        if view.granted_before_loss || lost {
            // A confirmation whose answer was lost lands first: the grant it wrote can be read
            // back before the state its batch brings is kept here.
            Box::pin(self.land_kept_grant(record)).await?;
            let Some(landed) = self
                .local_get::<ExecutorHistory>(&key::executor_checkpoint(record))
                .await?
            else {
                return no(Why::NoExecutorState);
            };
            history = landed;
            view = Box::pin(self.allowance_inner(record)).await?;
            lost = history.lost(&self.app);
        }
        // A copy never restored needs nothing, whatever the history and the continuation, as
        // long as no provider loss came since the grant it stands on.
        if !view.granted_before_loss
            && !lost
            && history
                .0
                .iter()
                .all(|copy| !needs_resume_confirmation(copy, false, false))
        {
            return no(Why::NotHeld);
        }
        // An app whose certificate no longer holds the execute scope can't pay under any
        // Allowance, so a confirmation would change nothing (Paykit spec 3.2).
        if view.role != Some(AllowanceRole::Allower)
            || view.status != AllowanceStatus::Accepted
            || !self.holds("paykit_allowance_execute")
        {
            return no(Why::Inactive);
        }
        if view.granted_before_loss {
            let (now, resume) = Box::pin(self.loss_resume_read(&view, &history)).await?;
            let resume = resume.map(|resume| Prepared::AfterLoss(Box::new(resume)));
            return Ok((now, resume, true));
        }
        // Granted again since, by another copy of this app or after the backup this one is of.
        if lost {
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
        let Some(accepted) = checkpoint.accepted(&self.app, record, &opening) else {
            return no(Why::NoExecutorState);
        };
        let complete = if accepted.granted_again() {
            None
        } else {
            match self.read_wallet_history().await {
                Some(complete) => complete,
                None => return no(Why::HistoryUnreadable),
            }
        };
        let has_complete = complete.is_some();
        // With no confirmation held, whether the continuation verifies is what an ordinary
        // read on that same history finds, as a payment would; nothing more is asked of the
        // method. A resume confirmed since the restore is judged on the ledger read below.
        // Beside a complete history a resume is offered only where the continuation fails
        // for being behind the ledger, which a confirmation takes on: a history and a ledger
        // that don't reconcile, or a preparation left unmatched, leave usage unknown after
        // any confirmation, so none is offered (Paykit spec 8.3, Resuming the same executor).
        // A base not established is answered only after the record and ledger checks, so a
        // provider loss, a grant change, an inactive Allowance or a ledger not accepted that
        // caused it reports as itself.
        let mut not_established = false;
        let same_executor = match &complete {
            Some(complete) if checkpoint.restored && checkpoint.resumed.is_none() => {
                match Box::pin(self.executor_base_on_history(record, complete.clone())).await? {
                    super::restore::HistoryBase::Verified => true,
                    super::restore::HistoryBase::Behind => false,
                    super::restore::HistoryBase::NotEstablished => {
                        not_established = true;
                        false
                    }
                }
            }
            _ => false,
        };
        let confirmed_since = checkpoint.resumed.as_ref().is_some_and(|r| r.current);
        if !confirmed_since && !needs_resume_confirmation(&checkpoint, has_complete, same_executor)
        {
            return no(Why::NotHeld);
        }
        if !resume_possible(&self.rail.declaration(), has_complete) {
            return no(Why::NoLastingLookups);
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
        // From here every answer, a refusal as much as an offer, carries whether both reads
        // were at one head, so a write landing between them is read again.
        let no = |why| Ok((AllowanceResume::NotOffered(why), None, settled));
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
        // A confirmed resume that no longer continues ends, as at any read, so the views name
        // a resume needed whichever read found it behind; only on the Allowance record and
        // the ledger read at one head, as `executor_ledger` reads them: here, or once the
        // reads after the trial find both at one head.
        let stale = (confirmed_since && !continues && history.0.len() == 1)
            .then(|| ExecutorHistory(vec![checkpoint.clone()]));
        if let Some(kept) = stale.as_ref().filter(|_| settled) {
            Box::pin(self.end_continuation(record, kept, true)).await?;
        }
        // The ledger shown is judged before anything is answered from it: the rollback alarm
        // above, then whether it is accepted as built on the version kept, here. Only then
        // does a resume confirmed since the restore that still continues answer `NotHeld`,
        // so an unauthorized write or one failing the successor checks answers
        // `LedgerNotAccepted` after a confirmation too (Paykit spec 8.3, Last ledger version;
        // Building on a version accepts it).
        let ledger = if current.revision == accepted.application.revision {
            accepted.ledger.clone()
        } else {
            // The kept write, or one this executor signed as built on it or a later version,
            // under the same grant, that passes the ledger's successor checks from it
            // (Paykit spec 8.3, Last ledger version; Building on a version accepts it). One
            // built before it raised the alarm above.
            let Ok(next) = believed_ledger(
                &self.app,
                &led,
                record,
                &accepted.record,
                &current,
                Some(accepted.application.revision),
            ) else {
                return no(Why::LedgerNotAccepted);
            };
            if current.op.body().app_id != Some(self.app_id())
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
        if confirmed_since && !needs_resume_confirmation(&checkpoint, has_complete, continues) {
            return no(Why::NotHeld);
        }
        // A ledger write this installation prepared before the backup, neither matched to the
        // ledger shown nor refused, leaves usage unknown after any confirmation: no resume is
        // offered, with or without a complete history (Paykit spec 8.3, Resuming the same
        // executor). The check reads only local state.
        if not_established {
            return no(Why::UsageNotEstablished);
        }
        let Some(applied) =
            Box::pin(self.prepared_ledger(record, &accepted, &current, &exact_grant, &[], false))
                .await?
        else {
            return no(Why::UsageNotEstablished);
        };
        // What the confirmation keeps, checked as every later read checks it.
        let mut kept_checkpoint = checkpoint.clone();
        // The confirmation reconciles the ledger anew: the read below takes every entry, and
        // only that read ending well lets later ones skip settled entries.
        kept_checkpoint.same_executor = false;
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
        // Beside a complete history, the checkpoint the confirmation would keep is read as
        // every later read reads it, by the same rules, on that same history, with the
        // preparations the confirmation deletes taken as deleted: an offer is made only where
        // that read establishes usage, so no confirmation answers `Resumed` and leaves usage
        // unknown. The read keeps no judgement (Paykit spec 8.3, Resuming on confirmation).
        let (at, settled, unkept) = match complete {
            Some(complete) => {
                let trial = Box::pin(self.restore_executor_ledger(
                    record,
                    &kept_checkpoint,
                    &opening,
                    super::restore::LedgerRead::Inventory,
                    Some(complete),
                    super::restore::ReadFrom::Trial(&applied.suffixes),
                ))
                .await;
                // An error of the trial is returned as itself, never retried as a read that
                // moved: only its answers, usage established or not, depend on what the
                // reads below may find changed.
                let established = match trial.map_err(super::restore::LedgerError::into_error) {
                    Ok(checked) => checked,
                    Err(error)
                        if matches!(error.refusal(), Some(crate::Refusal::HeldForUser(_))) =>
                    {
                        None
                    }
                    Err(error) => return Err(error),
                };
                // The trial reads after the two reads above: the Allowance record and the
                // ledger are read again at one signed head, and any change since the first
                // reads reads everything again. Only then is the trial's answer taken, and the
                // figures judged at the service time after these last reads. Unchanged, the
                // first two reads stand at that one head too.
                let unchanged =
                    Box::pin(self.read_at_one_head(&allow, &led, fresh.revision, current.revision))
                        .await?;
                let moved = established.as_ref().is_some_and(|checked| {
                    checked.current
                        != Condition::RecordCurrent {
                            key: ledger_key,
                            revision: current.revision,
                            deleted: false,
                        }
                });
                if !unchanged || moved {
                    return Ok((
                        AllowanceResume::NotOffered(Why::UsageNotEstablished),
                        None,
                        false,
                    ));
                }
                if let Some(kept) = stale.as_ref().filter(|_| !settled) {
                    Box::pin(self.end_continuation(record, kept, true)).await?;
                }
                let no = |why| Ok((AllowanceResume::NotOffered(why), None, true));
                if established.is_none() {
                    return no(Why::UsageNotEstablished);
                }
                let at = self.service_time().ok_or(Refusal::NotNow(
                    crate::NotNowReason::NoServiceTime("Paykit spec 8.3: the resume's figures"),
                ))?;
                if super::spend::outside_window(&terms, at).is_some() {
                    return no(Why::Inactive);
                }
                let unkept = match established {
                    Some(checked) => {
                        kept_checkpoint.same_executor = checked.same_executor;
                        checked.unkept
                    }
                    None => Default::default(),
                };
                (at, true, unkept)
            }
            None => (at, settled, Default::default()),
        };
        let no = |why| Ok((AllowanceResume::NotOffered(why), None, settled));
        let Ok(usage) = resume_usage(&terms, &ledger, at) else {
            return no(Why::LedgerNotAccepted);
        };
        let offer = AllowanceResumeOffer {
            record: *record,
            usage,
            confirms_allowance: view.confirmation_needed,
            hold: view.hold,
            token: AllowanceResumeToken::new(
                (fresh.revision, entry),
                current.revision,
                self.app.own_identity().generation(),
                &terms,
                at,
            ),
        };
        Ok((
            AllowanceResume::Offered(Box::new(offer)),
            Some(Prepared::Local(Box::new(KeptResume {
                checkpoint: kept_checkpoint,
                applied: applied.suffixes,
                sightings: unkept.sightings.into_values().collect(),
                listed: unkept.listed,
            }))),
            settled,
        ))
    }

    /// Whether the Allowance record at `allow` and its ledger at `led`, read afresh, the
    /// ledger last, are still at `record` and `ledger`, both read at one signed head
    /// ([`Paykit::resume_read`]).
    async fn read_at_one_head(
        &mut self,
        allow: &pubky_dispatch_client::app::RecordTarget,
        led: &pubky_dispatch_client::app::RecordTarget,
        record: ApplicationRef,
        ledger: ApplicationRef,
    ) -> Result<bool> {
        let Some((fresh, _, record_head)) =
            Box::pin(self.current_executor_record_at(allow)).await?
        else {
            return Ok(false);
        };
        let Some((current, _, ledger_head)) =
            Box::pin(self.current_executor_record_at(led)).await?
        else {
            return Ok(false);
        };
        Ok(fresh.revision == record
            && current.revision == ledger
            && self.app.received_order(record_head, ledger_head) == Some(std::cmp::Ordering::Equal))
    }
}

/// Whether a method that declares `declaration` can resume an Allowance after a restore: it
/// gives lasting own lookups, or the wallet supplies a complete history (`complete`), from
/// which the restore read pays whatever the lookups' retention. Without either nothing would
/// pay after a confirmation, as for an executor never restored, so no resume is offered and
/// none is shown as needed (Paykit spec 8.3, Own lookups outside a restore; Resuming the same
/// executor). The one answer the resume read, which passes the history it read, and
/// [`Paykit::resume_needed`] and the Allowance view, which pass what the method declares
/// ([`super::declares_complete_history`]), take.
pub(super) fn resume_possible(declaration: &crate::rail::RailDeclaration, complete: bool) -> bool {
    let lasting_lookups = declaration.history && declaration.history_retention_ms.is_none();
    lasting_lookups || complete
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
pub(super) async fn pause_point() {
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
