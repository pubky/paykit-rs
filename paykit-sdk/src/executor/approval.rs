//! Original payer-wallet approval and application of its pending proposal (Paykit wire 5.9).

use paykit_lib::allowances::Ledger;
use paykit_lib::bodies::ProposerRole;
use paykit_lib::records::{bind_ledger, AllowanceRecord, PendingAllowanceRecord};
use paykit_lib::{Body, Collection};
use pubky_dispatch_client::app::{App, KeptOp};
use pubky_dispatch_core::ops::{Condition, RecordVersion};
use pubky_dispatch_core::shared::ApplicationRef;

use super::checkpoint::ledger_target;
use super::evidence::{AppliedRecord, Purpose};
use crate::allowances::{allowance_record_target, allowance_target, OriginalAllowanceApplication};
use crate::{Paykit, Result};

/// Reopened from this app's protected local acceptance before any grant or budget use.
pub(super) struct ApprovedOpening {
    pub(super) record: AllowanceRecord,
    pub(super) permanent: AppliedRecord,
    pub(super) ledger: AppliedRecord,
    pub(super) ledger_write: KeptOp,
    pub(super) zero: Ledger,
    pending_key: [u8; 32],
    pub(super) deletion: ApplicationRef,
    /// The deletion, as this app's own write it retains.
    pub(super) deletion_write: super::evidence::OwnWrite,
}

impl ApprovedOpening {
    /// The retained proofs date the original writes. A grant checkpoint records that this
    /// installation verified them before the signer retired their key (Dispatch spec 4.3).
    fn verify(
        app: &App,
        key: &[u8; 32],
        source: OriginalAllowanceApplication,
        established: bool,
    ) -> Option<Self> {
        if !source.confirmed_for_execution {
            return None;
        }
        let id = paykit_lib::AllowanceId::parse(&source.allowance_id).ok()?;
        let target = allowance_target(&source.counterparty, &id);
        if &app.record_key(&target).ok()? != key {
            return None;
        }
        let purpose = if established {
            Purpose::Established
        } else {
            Purpose::Evidence
        };
        let permanent = AppliedRecord::retained_for(app, &target, &source.permanent, purpose)?;
        let own = app.identity();
        let record = AllowanceRecord::bind(&permanent.value, &own, app.naming_key(), key).ok()?;
        let Body::AllowanceProposal(p) = record.proposal.body() else {
            return None;
        };
        let reply = record.response.as_ref()?;
        let approval = match p.proposer_role {
            ProposerRole::Allower => &record.proposal,
            ProposerRole::Allowee => reply,
        };
        if record.counterparty != source.counterparty
            || record.allowance_id != id
            || source.decision_hash != approval.hash()
            || source.reply_hash != reply.hash()
            || source.generation != p.allower_generation
            || approval.sender() != own
            || approval.cert().app_id() != app.app_id()
            || permanent.cert.app_id() != app.app_id()
            || !permanent.cert.holds_scope("paykit_allowance_execute")
            || !record.grants.is_empty()
            || record.grant.is_some()
            || record.end.is_some()
            || record.conflicted.is_some()
        {
            return None;
        }
        let target = ledger_target(&source.counterparty, &id);
        let ledger = AppliedRecord::retained_for(app, &target, &source.ledger, purpose)?;
        let zero = bind_ledger(
            &ledger.value,
            &own,
            app.naming_key(),
            &app.record_key(&target).ok()?,
            &record,
        )
        .ok()?;
        let q = reply.hash();
        if !permanent.created_together(&ledger)
            || ledger.value != Ledger::initial_value(&source.counterparty, &id, &q)
        {
            return None;
        }

        let pending =
            allowance_record_target(Collection::AllowanceProposals, &source.counterparty, &id);
        let selected = AppliedRecord::retained_for(app, &pending, &source.selected, purpose)?;
        let pending_key = app.record_key(&pending).ok()?;
        let placed =
            PendingAllowanceRecord::bind(&selected.value, &own, app.naming_key(), &pending_key)
                .ok()?;
        if placed.conflicted().is_some()
            || placed.proposal().hash() != record.proposal.hash()
            || placed.counterparty() != &source.counterparty
            || placed.allowance_id() != &id
        {
            return None;
        }
        let (deletion, deletion_write) = ledger.original_deletion(
            app,
            &pending,
            &selected,
            &source.selected_condition,
            &source.deletion,
            purpose,
        )?;
        Some(Self {
            record,
            permanent,
            ledger,
            ledger_write: source.ledger,
            zero,
            pending_key,
            deletion,
            deletion_write,
        })
    }

    pub(super) fn grant_pins_pending(&self, grant: &AppliedRecord) -> bool {
        let key = self.pending_key;
        let retained = Condition::RecordCurrent {
            key,
            revision: self.deletion,
            deleted: true,
        };
        let forgotten = Condition::RecordVersion {
            key,
            version: RecordVersion::NONE,
        };
        let conditions = &grant.op.body().conditions;
        conditions.contains(&retained) || conditions.contains(&forgotten)
    }
}

impl Paykit {
    pub(super) async fn approved_opening(
        &mut self,
        record: &[u8; 32],
    ) -> Result<Option<ApprovedOpening>> {
        self.applied_original_approval(record).await?;
        self.approved_opening_held(record).await
    }

    /// [`Self::approved_opening`], with no request: `None` also while the original application
    /// isn't kept yet.
    pub(super) async fn approved_opening_held(
        &self,
        record: &[u8; 32],
    ) -> Result<Option<ApprovedOpening>> {
        let source = self.original_allowance_application(record).await?;
        let established = self
            .local_get::<super::checkpoint::ExecutorHistory>(
                &crate::state::key::executor_checkpoint(record),
            )
            .await?
            .is_some();
        Ok(source.and_then(|s| ApprovedOpening::verify(&self.app, record, s, established)))
    }
}
