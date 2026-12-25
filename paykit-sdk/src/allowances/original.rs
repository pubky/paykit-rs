//! Each proposing app keeps its signed proposal and original pending create (Paykit 8.3.1).
//! Only the approving payer keeps the original application for its first grant (wire 5.9).

use super::{
    allowance_record_target, allowance_target, application, named_allowance, Body, Paykit,
    StoredMessage,
};
use crate::divergent::SeenVersion;
use crate::error::{PaykitError, Refusal, Result};
use crate::records::KeptMessage;
use crate::state::{self, key, Binder, StateKey, Tx};
use paykit_lib::{bodies::ProposerRole, AllowanceId, Collection};
use pubky_dispatch_client::app::{App, KeptOp, LocalWrite, RecordApplication, SharedRecord};
use pubky_dispatch_core::chain::TransitionProof;
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::ops::{Condition, OpKind, RecordVersion, SignedOp};
use pubky_dispatch_core::sealed::SealedValue;
use pubky_dispatch_core::shared::ApplicationRef;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod settlement;
mod withdrawal;
pub(super) use settlement::LiveOriginal;
use settlement::LossSettlement;
use withdrawal::{OriginalCreate, RejectedProposal};

/// The same app's complete protected original, read again by its executor against the
/// actual P, Q, selected proposal and all three signed service applications.
pub(crate) struct OriginalAllowanceApplication {
    pub(crate) counterparty: [u8; 32],
    pub(crate) allowance_id: String,
    pub(crate) confirmed_for_execution: bool,
    pub(crate) decision_hash: [u8; 32],
    pub(crate) generation: u64,
    pub(crate) reply_hash: [u8; 32],
    pub(crate) selected: KeptOp,
    pub(crate) selected_condition: Condition,
    pub(crate) permanent: KeptOp,
    pub(crate) ledger: KeptOp,
    pub(crate) deletion: KeptOp,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OriginalAllowance {
    #[serde(with = "serde_b64")]
    peer: [u8; 32],
    decision: KeptMessage,
    confirmed_for_execution: bool,
    generation: u64,
    /// Commitment to this app's original pending create, when it proposed.
    #[serde(deserialize_with = "Option::deserialize")]
    create: Option<[u8; 32]>,
    /// The payer observed this signed original while its own service generation was current.
    create_receipt: Option<OriginalCreate>,
    /// The acceptance reported to the host under this proposal's signed loss boundary.
    reported_after_loss: Option<[u8; 32]>,
    settlement: Option<Box<LossSettlement>>,
    #[serde(deserialize_with = "Option::deserialize")]
    rejected: Option<RejectedProposal>,
    opening: Option<Opening>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Opening {
    selected: KeptOp,
    version: SeenVersion,
    /// The exact installed application in its canonical Dispatch wire encoding when the
    /// deletion names record_current. A recovery upload can install an older signed write.
    current_revision: Option<Vec<u8>>,
    #[serde(with = "serde_b64")]
    reply: [u8; 32],
    #[serde(with = "serde_b64")]
    application: [u8; 32],
    seals: Vec<SealedValue>,
    applied: Option<[KeptOp; 3]>,
}

impl OriginalAllowance {
    pub(super) fn new(
        peer: [u8; 32],
        signed: &StoredMessage,
        generation: u64,
        confirmed: bool,
    ) -> Self {
        Self {
            peer,
            decision: KeptMessage::of(signed),
            confirmed_for_execution: confirmed,
            generation,
            create: None,
            create_receipt: None,
            reported_after_loss: None,
            settlement: None,
            rejected: None,
            opening: None,
        }
    }

    /// The counterparty and Allowance ID of an Allowance this app approved for automatic
    /// execution; `None` for one it didn't.
    pub(crate) fn approved_for_execution(&self) -> Result<Option<([u8; 32], AllowanceId)>> {
        if !self.confirmed_for_execution {
            return Ok(None);
        }
        let decision = self.decision.stored(&self.peer)?;
        let id = named_allowance(decision.body()).ok_or_else(PaykitError::corrupt)?;
        Ok(Some((self.peer, id.clone())))
    }

    /// Whether the acceptance that opened the Allowance was captured here, which a
    /// confirmation needs to grant it ([`Paykit::applied_original_approval`]).
    pub(crate) fn opened(&self) -> bool {
        self.opening.is_some()
    }

    pub(crate) fn check(&self, record: &[u8; 32], binder: &Binder<'_>) -> Result<()> {
        let decision = self.decision.stored(&self.peer)?;
        let id = named_allowance(decision.body()).ok_or_else(PaykitError::corrupt)?;
        if self.generation == 0
            || decision.sender() != *binder.identity()
            || decision.accepted_at().is_some()
            || Some(decision.cert().app_id()) != binder.app_id()
            || binder.record_key(&allowance_target(&self.peer, id))? != *record
        {
            return Err(PaykitError::corrupt());
        }
        let matches_choice = match decision.body() {
            Body::AllowanceProposal(p) => {
                self.create.is_some()
                    && match p.proposer_role {
                        ProposerRole::Allower => {
                            self.confirmed_for_execution && p.allower_generation == self.generation
                        }
                        ProposerRole::Allowee => {
                            !self.confirmed_for_execution && self.opening.is_none()
                        }
                    }
            }
            Body::AllowanceAcceptance(_) => {
                self.confirmed_for_execution
                    && self.create.is_none()
                    && self.rejected.is_none()
                    && self
                        .opening
                        .as_ref()
                        .is_some_and(|o| o.reply == decision.hash())
            }
            _ => false,
        };
        if !matches_choice || !self.pending_lifetimes_are_ordered() {
            return Err(PaykitError::corrupt());
        }
        if self.reported_after_loss.is_some()
            && (!self.confirmed_for_execution || self.create.is_none())
        {
            return Err(PaykitError::corrupt());
        }
        if let Some(receipt) = &self.create_receipt {
            if self.create.is_none() || !self.confirmed_for_execution {
                return Err(PaykitError::corrupt());
            }
            let target = allowance_record_target(Collection::AllowanceProposals, &self.peer, id);
            receipt.verify(
                binder.identity(),
                self.generation,
                &binder.record_key(&target)?,
            )?;
        }
        if let Some(settlement) = &self.settlement {
            let target = allowance_record_target(Collection::AllowanceProposals, &self.peer, id);
            settlement.check(self, &decision, record, &binder.record_key(&target)?)?;
        }
        if let Some(rejected) = &self.rejected {
            rejected.check_answer(&decision)?;
        }
        if let Some(o) = &self.opening {
            if o.current_revision
                .as_deref()
                .is_some_and(|v| ApplicationRef::parse(v).is_err())
                || o.version.record_version().is_none()
                || o.selected.proof.is_none()
                || o.seals.len() != 3
                || o.seals[0].looks_like_delete()
                || o.seals[1].looks_like_delete()
                || !o.seals[2].looks_like_delete()
                || o.applied
                    .as_ref()
                    .is_some_and(|m| m.iter().any(|k| k.proof.is_none()))
            {
                return Err(PaykitError::corrupt());
            }
        }
        Ok(())
    }

    pub(super) fn awaiting_application(&self) -> bool {
        self.opening.as_ref().is_some_and(|o| o.applied.is_none()) || self.needs_rejection_proof()
    }

    /// Match this app's signing key and its commitment to the guarded deletion
    /// or all three ordered acceptance operations.
    fn capture_application(
        &mut self,
        app: &App,
        confirmed: &application::AppliedApplications,
    ) -> Result<bool> {
        let Some(opening) = &mut self.opening else {
            return Ok(self.needs_rejection_proof() && self.capture_rejection(confirmed));
        };
        if opening.applied.is_some() {
            return Ok(false);
        }
        let signer = self.decision.stored(&self.peer)?.cert().signing_key();
        let applied = confirmed.reply(app, signer, opening.application, &opening.seals);
        let Some(batch) = applied else {
            return Ok(false);
        };
        let [a, l, d] = batch.members.as_slice() else {
            return Err(PaykitError::corrupt());
        };
        opening.applied = Some([a.clone(), l.clone(), d.clone()]);
        Ok(true)
    }

    pub(super) fn retains_application(&self, commitment: &[u8; 32], members: &[KeptOp]) -> bool {
        self.opening.as_ref().is_some_and(|opening| {
            &opening.application == commitment
                && opening
                    .applied
                    .as_ref()
                    .is_some_and(|a| a.as_slice() == members)
        })
    }

    fn merge(&mut self, newer: Self) -> Result<()> {
        if self.peer != newer.peer
            || self.generation != newer.generation
            || self.create != newer.create
            || self.confirmed_for_execution != newer.confirmed_for_execution
            || self.decision.stored(&self.peer)?.hash()
                != newer.decision.stored(&newer.peer)?.hash()
        {
            return Err(PaykitError::corrupt());
        }
        self.reported_after_loss = self.reported_after_loss.or(newer.reported_after_loss);
        if let Some(receipt) = newer.create_receipt {
            if self
                .create_receipt
                .as_ref()
                .is_some_and(|known| !known.same_application(&receipt))
            {
                return Err(PaykitError::corrupt());
            }
            self.create_receipt = Some(receipt);
        }
        self.merge_settlement(newer.settlement)?;
        self.merge_rejection(newer.rejected)?;
        match (&mut self.opening, newer.opening) {
            (Some(a), Some(mut b)) => {
                let applied = b.applied.take();
                let previous = a.applied.take();
                if a != &b || previous.is_some() && applied.is_some() && previous != applied {
                    return Err(PaykitError::corrupt());
                }
                a.applied = previous.or(applied);
            }
            (None, b) => self.opening = b,
            _ => (),
        }
        if !self.pending_lifetimes_are_ordered() {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }
}

pub(crate) fn restore_originals(
    restoring: &crate::protocol::Restoring<'_, '_>,
    binder: &Binder<'_>,
    mut kept: BTreeMap<[u8; 32], OriginalAllowance>,
    writes: &mut Vec<LocalWrite>,
) -> Result<()> {
    for value in kept.values_mut() {
        value.hold_imported_withdrawal();
    }
    for (at, v) in restoring.previous_local_scan(key::ORIGINAL_ALLOWANCES.as_bytes())? {
        let Some(StateKey::OriginalAllowance(record)) = StateKey::parse(&at) else {
            return Err(PaykitError::corrupt());
        };
        let mut saved = state::restored::<OriginalAllowance>(&at, &v, binder)?;
        saved.request_installed_withdrawal();
        if let Some(value) = kept.get_mut(&record) {
            value.merge(saved)?;
        } else {
            kept.insert(record, saved);
        }
    }
    for (record, value) in kept {
        value.check(&record, binder)?;
        writes.push(state::local_put(&key::original_allowance(&record), &value)?);
    }
    Ok(())
}

/// The approving wallet's original decision isn't verified, which a restore can lose for good.
fn unconfirmed() -> PaykitError {
    Refusal::HeldForUser(crate::HeldForUserReason::AllowanceExecutionHeld(
        "the approving wallet has no verified original Allowance application",
    ))
    .into()
}

impl Paykit {
    /// Store the original choice and selected signed proposal before submitting A/L/D.
    /// Retry reuses that exact application. A sibling, a different proposal or an older
    /// local choice cannot replace it.
    pub(super) async fn keep_original_selection(
        &mut self,
        selected: &SharedRecord,
        proposal: &StoredMessage,
        reply: &StoredMessage,
        operations: &mut [application::RecordWrite],
        confirmed: Option<bool>,
        tx: &mut Tx,
    ) -> Result<()> {
        if operations.len() != 3 {
            return Ok(());
        } // The seller records only its A and D.
        let Body::AllowanceProposal(p) = proposal.body() else {
            return Err(PaykitError::corrupt());
        };
        let (peer, decision) = match p.proposer_role {
            ProposerRole::Allower => (reply.sender(), proposal),
            ProposerRole::Allowee => (proposal.sender(), reply),
        };
        let id = &p.allowance_id;
        let record = self.app.record_key(&allowance_target(&peer, id))?;
        let at = key::original_allowance(&record);
        if decision.sender() != self.identity()
            || decision.cert().app_id() != self.app_id()
            || !self.holds("paykit_allowance_execute")
        {
            return Err(unconfirmed());
        }
        let mut approval = match self.local_get::<OriginalAllowance>(&at).await? {
            Some(held) => held,
            None if p.proposer_role == ProposerRole::Allowee => {
                let confirmed = confirmed.ok_or_else(unconfirmed)?;
                if confirmed {
                    // Written in an immediate local commit, the approval counts under the
                    // hold it is given under: once a later hold replaces that one, it
                    // authorizes no grant.
                    tx.put(
                        &key::execution_approval(&record, self.current_hold().await?.as_ref()),
                        &true,
                    )?;
                }
                OriginalAllowance::new(peer, decision, p.allower_generation, confirmed)
            }
            None => return Err(unconfirmed()),
        };
        if approval.peer != peer
            || approval.generation != p.allower_generation
            || approval.decision.stored(&peer)?.hash() != decision.hash()
        {
            return Err(unconfirmed());
        }
        let pending = allowance_record_target(Collection::AllowanceProposals, &peer, id);
        let Some(RecordApplication {
            record: current,
            application: revision,
            evidence,
            ..
        }) = self.app.read_record_application(&pending).await?
        else {
            return Err(unconfirmed());
        };
        let (placed, _) = self.selected_pending(&current)?;
        if current.version != selected.version
            || current.content != selected.content
            || placed.conflicted().is_some()
            || placed.proposal().hash() != proposal.hash()
            || placed.counterparty() != &peer
            || placed.allowance_id() != id
        {
            return Err(unconfirmed());
        }
        let own = self.identity();
        let cert = paykit_lib::scopes::verify_certificate(&evidence.cert, &own)
            .map_err(|_| unconfirmed())?;
        let op = SignedOp::verify(
            &evidence.op,
            &cert.signing_key(),
            &own,
            Some(&cert.app_id()),
        )
        .map_err(|_| unconfirmed())?;
        let service = self
            .app
            .own_identity()
            .service_key_of(op.body().generation)
            .ok_or_else(unconfirmed)?;
        let proof = TransitionProof::verify(
            evidence.proof.as_ref().ok_or_else(unconfirmed)?,
            &service,
            &own,
        )
        .map_err(|_| unconfirmed())?;
        let original = proof.record_revision().map_err(|_| unconfirmed())?;
        let version = RecordVersion::new(original.generation, original.seq);
        if proof.check_binds(&op).is_err()
            || version != selected.version
            || !paykit_lib::scopes::certificate_in_force_at_write(
                self.app.own_identity(),
                &cert,
                proof.envelope().server_time,
            )
            || !matches!(&op.body().kind, OpKind::RecordPut(put) if put.key==current.key && put.policy==pending.collection.policy && !put.value_sealed.looks_like_delete())
        {
            return Err(unconfirmed());
        }
        let valid = Condition::RecordVersion {
            key: current.key,
            version,
        };
        let exact = Condition::RecordCurrent {
            key: current.key,
            revision,
            deleted: false,
        };
        let condition = self.app.record_condition(&current.key).await?;
        if (condition != exact && (condition != valid || original != revision))
            || !operations[2].0.contains(&condition)
        {
            return Err(unconfirmed());
        }
        let current_revision = (condition == exact)
            .then(|| revision.to_json())
            .transpose()
            .map_err(|_| unconfirmed())?;
        if let Some(previous) = &approval.opening {
            if previous.selected != evidence
                || previous.current_revision != current_revision
                || previous.reply != reply.hash()
                || previous.applied.is_some()
            {
                return Err(unconfirmed());
            }
            application::restore_seals(
                &self.app,
                operations,
                &previous.seals,
                previous.application,
            )?;
        } else {
            approval.opening = Some(Opening {
                selected: evidence,
                version: version.into(),
                current_revision,
                reply: reply.hash(),
                application: application::prepared_application(
                    own,
                    self.app_id(),
                    self.app.own_identity().generation(),
                    operations,
                )?,
                seals: application::seals(operations)?,
                applied: None,
            });
        }
        if !approval.pending_lifetimes_are_ordered() {
            return Err(unconfirmed());
        }
        tx.put(&at, &approval)?;
        Ok(())
    }

    pub(super) async fn capture_original_approval(
        &mut self,
        at: &str,
        approval: &mut OriginalAllowance,
        confirmed: &application::AppliedApplications,
    ) -> Result<bool> {
        if !approval.capture_application(&self.app, confirmed)? {
            return Ok(false);
        }
        self.local_put(at, approval).await?;
        Ok(true)
    }

    /// Preserve the verified deletion or the three acceptance writes. Only the
    /// latter can supply an original approval to the executor.
    pub(crate) async fn applied_original_approval(
        &mut self,
        record: &[u8; 32],
    ) -> Result<Option<OriginalAllowance>> {
        let at = key::original_allowance(record);
        let Some(mut approval) = self.local_get::<OriginalAllowance>(&at).await? else {
            return Ok(None);
        };
        if approval.awaiting_application() {
            let confirmed = self.confirmed_pending_applications().await?;
            if !self
                .capture_original_approval(&at, &mut approval, &confirmed)
                .await?
            {
                return Ok(None);
            }
        }
        Ok(approval.opening.is_some().then_some(approval))
    }

    /// The original application of the Allowance at `record`, once
    /// [`Paykit::applied_original_approval`] has kept it; `None` until then.
    pub(crate) async fn original_allowance_application(
        &self,
        record: &[u8; 32],
    ) -> Result<Option<OriginalAllowanceApplication>> {
        let Some(approval) = self
            .local_get::<OriginalAllowance>(&key::original_allowance(record))
            .await?
            .filter(|approval| approval.opening.is_some() && !approval.awaiting_application())
        else {
            return Ok(None);
        };
        let decision = approval.decision.stored(&approval.peer)?;
        let id = named_allowance(decision.body()).ok_or_else(PaykitError::corrupt)?;
        let opening = approval.opening.ok_or_else(PaykitError::corrupt)?;
        let [permanent, ledger, deletion] = opening.applied.ok_or_else(PaykitError::corrupt)?;
        let key = self.app.record_key(&allowance_record_target(
            Collection::AllowanceProposals,
            &approval.peer,
            id,
        ))?;
        let version = opening.version.record_version();
        let selected_condition = match opening.current_revision {
            Some(encoded) => Condition::RecordCurrent {
                key,
                revision: ApplicationRef::parse(&encoded).map_err(|_| PaykitError::corrupt())?,
                deleted: false,
            },
            None => Condition::RecordVersion { key, version },
        };
        Ok(Some(OriginalAllowanceApplication {
            counterparty: approval.peer,
            allowance_id: id.as_str().to_owned(),
            confirmed_for_execution: approval.confirmed_for_execution,
            decision_hash: decision.hash(),
            generation: approval.generation,
            reply_hash: opening.reply,
            selected: opening.selected,
            selected_condition,
            permanent,
            ledger,
            deletion,
        }))
    }
}
