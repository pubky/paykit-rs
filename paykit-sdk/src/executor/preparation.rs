//! Bind the native kept batch to its exact proposed ledger and preceding application.

use paykit_lib::allowances::Ledger;
use pubky_dispatch_client::app::{KeptBatchDrop, KeptBatchStatus, KeptOp, OpBatch};
use pubky_dispatch_core::enc::{b64, hash, serde_b64_vec};
use pubky_dispatch_core::ops::{Condition, OpKind, SignedOp};
use serde::{Deserialize, Serialize};

use super::checkpoint::{ledger_target, AcceptedLedger};
use super::evidence::AppliedRecord;
use super::spend::JournalAllowance;
use crate::state::{self, key, Binder};
use crate::{Paykit, PaykitError, Result};

/// The wallet stages the complete proposal before handing the batch to Dispatch. Only
/// the ID Dispatch commits with its signed batch makes this a submitted preparation.
/// A crash before that commit leaves a proposal that was never sent.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerProposal {
    grant: JournalAllowance,
    before: KeptOp,
    #[serde(with = "serde_b64_vec")]
    result: Vec<u8>,
    standalone: bool,
}

impl LedgerProposal {
    pub(super) fn new(
        grant: &Condition,
        before: KeptOp,
        result: Vec<u8>,
        ledger: &Ledger,
        standalone: bool,
    ) -> Result<Self> {
        let Condition::RecordCurrent {
            revision,
            deleted: false,
            ..
        } = grant
        else {
            return Err(PaykitError::corrupt());
        };
        Ok(Self {
            grant: JournalAllowance::new(&ledger.allowance_id, *revision),
            before,
            result,
            standalone,
        })
    }

    pub(crate) fn bound(&self, binder: &Binder<'_>, record: &[u8; 32], digest: &[u8; 32]) -> bool {
        let verify = || -> Option<()> {
            if hash(&state::encode(self).ok()?) != *digest || !self.grant.valid() {
                return None;
            }
            let ledger = Ledger::from_json(&self.result).ok()?;
            if ledger.allowance_id != self.grant.id().ok()?
                || binder
                    .record_key(&crate::allowances::allowance_target(
                        &ledger.counterparty,
                        &ledger.allowance_id,
                    ))
                    .ok()?
                    != *record
            {
                return None;
            }
            let key = binder
                .record_key(&ledger_target(&ledger.counterparty, &ledger.allowance_id))
                .ok()?;
            let cert = paykit_lib::scopes::verify_certificate(&self.before.cert, binder.identity())
                .ok()?;
            let op = SignedOp::verify_with_cert(&self.before.op, &cert, binder.identity()).ok()?;
            let proof =
                pubky_dispatch_core::chain::TransitionProof::peek(self.before.proof.as_ref()?)
                    .ok()?;
            proof.check_binds(&op).ok()?;
            proof.record_revision().ok()?;
            matches!(&op.body().kind, OpKind::RecordPut(put) if put.key == key).then_some(())
        };
        verify().is_some()
    }

    pub(super) async fn stage(
        self,
        app: &mut Paykit,
        record: &[u8; 32],
        batch: OpBatch,
    ) -> Result<OpBatch> {
        let digest = hash(&state::encode(&self)?);
        let suffix = format!("{}/{}", b64(record), b64(&digest));
        // No operation can leave this wallet between these calls. The native ID is
        // written with the signed batch before transport, including a same-call reseal.
        app.local_put(&format!("{}{suffix}", key::LEDGER_PROPOSALS), &self)
            .await?;
        Ok(batch.keep_id_at(format!("{}{suffix}", key::LEDGER_BATCHES).into_bytes()))
    }
}

impl super::restore::ReconciledLedger {
    /// Stage the proposed plaintext and its verified base, then give Dispatch the key
    /// where it records the actual batch ID with the sealed and signed operations.
    pub(super) async fn stage(
        self,
        app: &mut Paykit,
        batch: OpBatch,
        extra: Vec<Condition>,
        standalone: bool,
    ) -> Result<OpBatch> {
        let Condition::RecordCurrent { key, .. } = self.grant else {
            return Err(PaykitError::corrupt());
        };
        // What this installation keeps beside an attempt the write drops isn't in the batch:
        // a kept batch applied after a later commit would put an older snapshot back. The
        // accepted read that no longer lists the attempt changes it (`Paykit::ledger_dropped`).
        let target = ledger_target(&self.ledger.counterparty, &self.ledger.allowance_id);
        let value = self.ledger.to_json()?;
        let mut conditions = vec![self.grant, self.current];
        conditions.extend(extra);
        let op = app.app.record_op(&target, Some(&value), conditions).await?;
        LedgerProposal::new(&self.grant, self.evidence, value, &self.ledger, standalone)?
            .stage(app, &key, batch.entry(op))
            .await
    }
}

#[derive(Default)]
pub(super) struct AppliedProposals {
    pub(super) suffixes: Vec<String>,
    // Only a proposal for the service's current write can describe how it was submitted.
    pub(super) current_standalone: Option<bool>,
}

impl Paykit {
    /// The ledger of every write this app prepared for the Allowance at `record` that may have
    /// applied: each one submitted that wasn't definitively refused, and wasn't dropped before
    /// any of it was sent (Paykit spec 8.3, After provider loss, Figures); with whether it was
    /// prepared on the ledger `accepted` last.
    pub(super) async fn undecided_ledgers(
        &self,
        record: &[u8; 32],
        accepted: &AcceptedLedger,
    ) -> Result<Vec<(Ledger, bool)>> {
        let prefix = format!("{}{}/", key::LEDGER_PROPOSALS, b64(record));
        let markers: std::collections::HashMap<_, _> = self
            .local_scan::<state::LedgerBatchIds>(&key::ledger_batches(record))
            .await?
            .into_iter()
            .collect();
        let mut undecided = Vec::new();
        for (digest, proposal) in self.local_scan::<LedgerProposal>(&prefix).await? {
            // One without a batch was never handed to the client.
            for id in markers.get(&digest).cloned().into_iter().flatten() {
                if !matches!(
                    self.app.kept_batch(id).await?,
                    Some(KeptBatchStatus::Dropped {
                        reason: KeptBatchDrop::Refused { .. } | KeptBatchDrop::Unsent,
                        ..
                    })
                ) {
                    let ledger = Ledger::from_json(&proposal.result)?;
                    let target = ledger_target(&ledger.counterparty, &ledger.allowance_id);
                    let on_accepted =
                        AppliedRecord::established(&self.app, &target, &proposal.before)
                            .is_some_and(|base| base.revision == accepted.application.revision);
                    undecided.push((ledger, on_accepted));
                    break;
                }
            }
        }
        Ok(undecided)
    }

    /// Only a native definitive refusal in uninterrupted history, the verified applied
    /// write of the proposal, or another verified write in the only place it could apply at
    /// resolves a submitted preparation (Paykit spec 8.3).
    /// The preparations named in `resolved` are taken as resolved already: a resume read
    /// matched them to the version it keeps, and the confirmation deletes them in the commit
    /// that keeps it, so the read of the checkpoint that commit keeps leaves them out
    /// ([`super::resume::Prepared`]). The preparations found refused or never sent are
    /// deleted, unless `keep_store` is set: a read that keeps nothing passes over them as
    /// deleted and writes nothing.
    pub(super) async fn prepared_ledger(
        &mut self,
        record: &[u8; 32],
        installed: &AcceptedLedger,
        current: &AppliedRecord,
        grant: &Condition,
        resolved: &[String],
        keep_store: bool,
    ) -> Result<Option<AppliedProposals>> {
        let prefix = format!("{}{}/", key::LEDGER_PROPOSALS, b64(record));
        let proposals = self.local_scan::<LedgerProposal>(&prefix).await?;
        let mut markers: std::collections::HashMap<_, _> = self
            .local_scan::<state::LedgerBatchIds>(&key::ledger_batches(record))
            .await?
            .into_iter()
            .collect();
        let mut applied = AppliedProposals::default();
        let mut applied_writes = std::collections::HashSet::new();
        let mut discarded = state::Tx::default();
        for (digest, proposal) in proposals {
            let suffix = format!("{}/{}", b64(record), digest);
            let marker = format!("{}{suffix}", key::LEDGER_BATCHES);
            let ids = markers.remove(&digest);
            if resolved.contains(&suffix) {
                continue;
            }
            let mut matched = false;
            if let Some(ids) = ids {
                let revision = proposal.grant.revision();
                let same_history = self
                    .app
                    .own_identity()
                    .body()
                    .recovery_from
                    .is_none_or(|lost| revision.generation > lost);
                for id in ids {
                    if !same_history {
                        return Ok(None);
                    }
                    let ledger = Ledger::from_json(&proposal.result)?;
                    let target = ledger_target(&ledger.counterparty, &ledger.allowance_id);
                    // Staging retained the verified base. A signed write of this proposal
                    // still pins its exact revision after key retirement (Dispatch spec 4.3).
                    let base = AppliedRecord::established(&self.app, &target, &proposal.before);
                    let after_base =
                        |write: &AppliedRecord| base.as_ref().is_some_and(|b| write.follows(b));
                    let is_proposed = |write: &AppliedRecord| {
                        write.op.body().app_id == Some(self.app_id())
                            && write.cert.holds_scope("paykit_allowance_execute")
                            && write.op.body().conditions.contains(grant)
                            && matches!(grant, Condition::RecordCurrent { revision: r, .. } if *r == revision)
                            // Written at the grant's generation or a later one of the
                            // same history: an orderly change or a cooperative move carries
                            // the grant it is conditioned on (Pubky Dispatch spec, Section 12.5).
                            && write.revision.generation >= revision.generation
                            && write.value == proposal.result
                            && after_base(write)
                    };
                    // An imported marker can name the installed wallet's accepted
                    // application even after the service has advanced. The caller
                    // verifies that continuation before committing this cleanup.
                    let writes = [current, &installed.application];
                    let write = if let Some(named) =
                        writes.into_iter().find(|w| w.op.body().batch.id == id)
                    {
                        if !is_proposed(named) {
                            return Ok(None);
                        }
                        Some(named)
                    } else {
                        let status = self.app.kept_batch(id).await?;
                        let refused = matches!(
                            status,
                            Some(KeptBatchStatus::Dropped {
                                reason: KeptBatchDrop::Refused { .. } | KeptBatchDrop::Unsent,
                                ..
                            })
                        );
                        // A batch the client signs again, as one unsent at a change of the
                        // identity's Dispatch, is kept under its first ID and applied under
                        // another (Pubky Dispatch spec, Section 12.5). What applied tells it:
                        // the proposal's own value, written on its base under its grant.
                        let applied = writes.into_iter().find(|w| !refused && is_proposed(w));
                        // Where another write took the place after the base, the only one the
                        // proposal could apply at, it didn't apply, and can't any more. One
                        // still kept waits for its answer.
                        let displaced = !matches!(status, Some(KeptBatchStatus::Kept { .. }))
                            && writes.into_iter().any(after_base);
                        if applied.is_none() && !refused && !displaced {
                            return Ok(None);
                        }
                        applied
                    };
                    if let Some(write) = write {
                        if !applied_writes.insert(write.revision) {
                            return Ok(None);
                        }
                        if write.revision == current.revision {
                            applied.current_standalone = Some(proposal.standalone);
                        }
                        matched = true;
                    }
                }
            }
            if matched {
                applied.suffixes.push(suffix);
            } else {
                discarded.delete(&format!("{}{suffix}", key::LEDGER_PROPOSALS));
                discarded.delete(&marker);
            }
        }
        if !markers.is_empty() {
            return Err(PaykitError::corrupt());
        }
        let writes = discarded.into_writes();
        if !keep_store && !writes.is_empty() {
            self.app
                .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                .await?;
        }
        Ok(Some(applied))
    }
}

/// The ledger write was applied, but the Dispatch's proof doesn't show the ledger at the
/// revision written: an answer that breaks a rule, never a refusal, which would say nothing
/// was written. The write stands; a later read shows the ledger.
pub(super) fn written_unverified() -> PaykitError {
    PaykitError::Lib(paykit_lib::Error::Invalid(
        "Paykit spec 8.3: the Allowance ledger write was applied, but its proof doesn't show \
         the ledger written"
            .into(),
    ))
}
