//! Resuming an Allowance after a restore on its user's confirmation (Paykit spec 8.3,
//! Resuming on confirmation).
//!
//! A restored executor whose wallet supplies no complete payment history pays nothing
//! automatically under the Allowance until its user confirms the usage the ledger shows.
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

use super::checkpoint::{ledger_target, ExecutorCheckpoint, ExecutorHistory};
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
    /// What the confirmation checks again; pass the offer back unchanged.
    pub token: AllowanceResumeToken,
}

/// What a confirmation binds: the authenticated writes of the Allowance record and of its
/// ledger, each by version and item hash, the last grant entry and the generation of the
/// own `identity.json` read fresh. A confirmation is taken only while all of them are the
/// same (Paykit spec 8.3, Resuming on confirmation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowanceResumeToken {
    allowance: ApplicationRef,
    ledger: ApplicationRef,
    grant_entry: [u8; 32],
    generation: u64,
}

/// Why no resume is offered (Paykit spec 8.3, Resuming on confirmation). The user can
/// always end the Allowance and authorize a new one, and pay by hand meanwhile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ResumeUnavailable {
    /// Nothing to confirm: the executor's state for the Allowance wasn't restored, the user
    /// confirmed a resume since its last restore, or the wallet's complete history answers
    /// for it.
    #[error("Paykit spec 8.3: no resume to confirm for this Allowance")]
    NotHeld,
    /// This app holds no executor state for the Allowance, or can't verify the grant and
    /// ledger it kept: the user ends the Allowance and authorizes a new one.
    #[error(
        "Paykit spec 8.3: this app holds no verified executor state for the Allowance: end it \
         and authorize a new one"
    )]
    NoExecutorState,
    /// The Allowance isn't active: ended, or not accepted with this app as the Allower's
    /// executor. A new Allowance can be authorized.
    #[error("Paykit spec 8.3: the Allowance isn't active: authorize a new one")]
    Inactive,
    /// The Allowance record changed since the write the backup kept, or its last grant entry
    /// is no longer the one the backup's ledger was bound to: the user ends the Allowance
    /// and authorizes a new one.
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
    /// first, or the user ends the Allowance and authorizes a new one.
    #[error(
        "Paykit spec 8.3: a recovery notice stands: resolve it in the signer, or end the \
         Allowance and authorize a new one"
    )]
    RecoveryNotice,
    /// A rollback alarm stands (Pubky Dispatch spec, Section 10.1): the signer resolves it
    /// first, or the user ends the Allowance and authorizes a new one.
    #[error(
        "Paykit spec 8.3: a rollback alarm stands: resolve it in the signer, or end the \
         Allowance and authorize a new one"
    )]
    RollbackAlarm,
    /// The ledger the service shows is built before the version the backup kept: the user
    /// ends the Allowance and authorizes a new one.
    #[error(
        "Paykit spec 8.3: the ledger shown is behind the backup's: end the Allowance and \
         authorize a new one"
    )]
    LedgerBehind,
    /// The ledger the service shows isn't accepted as built on the version the backup kept
    /// (Paykit spec 8.3, Building on a version accepts it): the user ends the Allowance and
    /// authorizes a new one.
    #[error(
        "Paykit spec 8.3: the ledger shown isn't accepted as built on the backup's: end the \
         Allowance and authorize a new one"
    )]
    LedgerNotAccepted,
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

/// What a confirmation keeps, read with the offer.
struct Prepared {
    checkpoint: ExecutorCheckpoint,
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
        Ok(Box::pin(self.resume_read(record)).await?.0)
    }

    /// Take the user's confirmation of `offer` (Paykit spec 8.3, Resuming on confirmation):
    /// every condition is checked again on fresh reads of the own `identity.json`, the
    /// Allowance record and its ledger, and the confirmation is taken only while everything
    /// `offer.token` binds is the same. Then this app keeps that ledger write as its kept
    /// version and counts every attempt it lists that isn't `done`, and every `totals.failed`
    /// item, spent for good; their obligations are never paid automatically again. It
    /// writes no ledger and settles no attempt.
    ///
    /// # Errors
    ///
    /// As [`Paykit::allowance_resume`]. A changed write or condition isn't an error: it is
    /// [`ResumeOutcome::Changed`], with nothing kept.
    pub async fn confirm_allowance_resume(
        &mut self,
        offer: &AllowanceResumeOffer,
        _confirmed: UserConfirmed,
    ) -> Result<ResumeOutcome> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let (now, prepared) = Box::pin(self.resume_read(&offer.record)).await?;
        let (AllowanceResume::Offered(shown), Some(prepared)) = (&now, prepared) else {
            return Ok(ResumeOutcome::Changed(now));
        };
        if shown.token != offer.token {
            return Ok(ResumeOutcome::Changed(now));
        }
        let mut tx = Tx::default();
        tx.put(
            &key::executor_checkpoint(&offer.record),
            &ExecutorHistory(vec![prepared.checkpoint]),
        )?;
        self.local_commit(tx).await?;
        Ok(ResumeOutcome::Resumed)
    }

    /// The resume the Allowance at `record` stands at now, and what a confirmation of it
    /// keeps. Every read is fresh, so the offer and the confirmation decide alike.
    async fn resume_read(
        &mut self,
        record: &[u8; 32],
    ) -> Result<(AllowanceResume, Option<Prepared>)> {
        use ResumeUnavailable as Why;
        let no = |why| Ok((AllowanceResume::NotOffered(why), None));
        self.refresh_own()?;
        if let Err(refusal) = Box::pin(self.own_identity_confirmed(true)).await? {
            return Err(refusal.into());
        }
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
        let Some(opening) = Box::pin(self.approved_opening(record)).await? else {
            return no(Why::NoExecutorState);
        };
        let Some(source) = history.selected(&self.app, record, &opening) else {
            return no(Why::NoExecutorState);
        };
        let checkpoint = Box::pin(self.finish_executor_grant(record, source, &opening)).await?;
        if !checkpoint.restored || checkpoint.resumed.as_ref().is_some_and(|r| r.current) {
            return no(Why::NotHeld);
        }
        // Offered only where the wallet supplies no complete history: one it supplies but
        // can't read offers none, and one it reads answers without a confirmation.
        match wallet_history(&*self.rail, self.identity()).await {
            Some(Some(_)) => return no(Why::NotHeld),
            None => return no(Why::HistoryUnreadable),
            Some(None) => {}
        }
        let view = self.allowance(record).await?;
        if view.role != Some(AllowanceRole::Allower) || view.status != AllowanceStatus::Accepted {
            return no(Why::Inactive);
        }
        let Some(accepted) = checkpoint.accepted(&self.app, record, &opening) else {
            return no(Why::NoExecutorState);
        };
        // A provider loss since the backup's ledger, on the own identity.json just read.
        let lost = self.app.own_identity().body().recovery_from;
        if view.granted_before_loss
            || lost.is_some_and(|lost| lost >= accepted.application.revision.generation)
        {
            return no(Why::ProviderLoss);
        }
        let id = AllowanceId::parse(&checkpoint.allowance_id)?;
        let allow = allowance_target(&checkpoint.counterparty, &id);
        let (fresh, _) = Box::pin(self.current_executor_record(&allow)).await?;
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
        let (current, kept) = Box::pin(self.current_executor_record(&led)).await?;
        let Body::AllowanceProposal(proposed) = accepted.record.proposal.body() else {
            return no(Why::NoExecutorState);
        };
        let terms = proposed.terms.clone();
        let ledger = if current.revision == accepted.application.revision {
            accepted.ledger.clone()
        } else {
            // The kept write, or one this executor signed as built on it or a later version,
            // under the same grant, that passes the ledger's successor checks from it
            // (Paykit spec 8.3, Last ledger version; Building on a version accepts it).
            if current.expected < accepted.application.version() {
                return no(Why::LedgerBehind);
            }
            let exact_grant = Condition::RecordCurrent {
                key: *record,
                revision: accepted.grant.revision,
                deleted: false,
            };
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
        if kept_checkpoint
            .accepted(&self.app, record, &opening)
            .is_none_or(|kept| kept.application.revision != current.revision)
        {
            return no(Why::LedgerNotAccepted);
        }
        let at = self
            .service_time()
            .ok_or(Refusal::NotNow(crate::NotNowReason::NoServiceTime(
                "Paykit spec 8.3: the resume's figures",
            )))?;
        let Ok(usage) = resume_usage(&terms, &ledger, at) else {
            return no(Why::LedgerNotAccepted);
        };
        let offer = AllowanceResumeOffer {
            record: *record,
            usage,
            token: AllowanceResumeToken {
                allowance: fresh.revision,
                ledger: current.revision,
                grant_entry: hash(&grant_entry),
                generation: self.app.own_identity().generation(),
            },
        };
        Ok((
            AllowanceResume::Offered(Box::new(offer)),
            Some(Prepared {
                checkpoint: kept_checkpoint,
            }),
        ))
    }
}
