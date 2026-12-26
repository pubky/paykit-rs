//! Each proposing app keeps its signed proposal and original pending create (Paykit 8.3.1).
//! Only the approving payer keeps the original application for its first grant (wire 5.9).

use super::{
    allowance_record_target, allowance_target, application, named_allowance, AppliedReply, Body,
    Paykit, StoredMessage,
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
    /// This app's signed proposal, when it proposed. An app that accepts the counterparty's
    /// proposal keeps its acceptance with each opening ([`Opening::accepted`]).
    #[serde(deserialize_with = "Option::deserialize")]
    proposal: Option<KeptMessage>,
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
    /// The writes prepared to open the Allowance, each kept as it was first prepared under
    /// its own commitment: writes that can't be sent again are prepared anew beside them,
    /// since the earlier may still apply (Paykit spec 8.3.1). All name the version of the
    /// proposal they answer, so the Dispatch applies one at most: once one is found applied,
    /// it alone is kept, and once the proposal is written again, those before go. Writes that
    /// can be sent again as they are sealed are, so beside the first, only a change of the data
    /// epoch or the service adds one.
    openings: Vec<Opening>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Opening {
    /// The acceptance, where this app signed it; `None` for the counterparty's.
    #[serde(deserialize_with = "Option::deserialize")]
    accepted: Option<KeptMessage>,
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

impl Opening {
    /// Whether `other` is this opening, as each was prepared, applied or not.
    fn same_prepared(&self, other: &Self) -> bool {
        self.application == other.application
            && self.reply == other.reply
            && self.selected == other.selected
            && self.version == other.version
            && self.current_revision == other.current_revision
            && self.seals == other.seals
    }
}

impl OriginalAllowance {
    /// The approval this app gives with its own `proposal`.
    pub(super) fn proposed(
        peer: [u8; 32],
        proposal: &StoredMessage,
        generation: u64,
        confirmed: bool,
    ) -> Self {
        Self {
            proposal: Some(KeptMessage::of(proposal)),
            confirmed_for_execution: confirmed,
            ..Self::accepting(peer, generation)
        }
    }

    /// The approval this app gives by accepting a proposal of `peer`, before its first opening.
    fn accepting(peer: [u8; 32], generation: u64) -> Self {
        Self {
            peer,
            proposal: None,
            confirmed_for_execution: true,
            generation,
            create: None,
            create_receipt: None,
            reported_after_loss: None,
            settlement: None,
            rejected: None,
            openings: Vec::new(),
        }
    }

    /// This app's own signed proposal.
    fn proposal(&self) -> Result<StoredMessage> {
        self.proposal
            .as_ref()
            .ok_or_else(PaykitError::corrupt)?
            .stored(&self.peer)
    }

    /// The signed decision `opening` rests on: this app's proposal, or its acceptance.
    fn decision(&self, opening: &Opening) -> Result<StoredMessage> {
        match &opening.accepted {
            Some(accepted) => accepted.stored(&self.peer),
            None => self.proposal(),
        }
    }

    /// The Allowance ID this app's own proposal or its first acceptance names.
    fn allowance_id(&self) -> Result<AllowanceId> {
        let signed = match self.openings.first() {
            Some(opening) => self.decision(opening)?,
            None => self.proposal()?,
        };
        named_allowance(signed.body())
            .cloned()
            .ok_or_else(PaykitError::corrupt)
    }

    /// Whether this app only prepared to accept a proposal, and its write at `source`, deleted
    /// since by another answer, was the last any opening here was prepared for: none can apply.
    pub(super) fn never_opens(&self, source: SeenVersion) -> bool {
        self.proposal.is_none()
            && self
                .openings
                .iter()
                .all(|o| o.applied.is_none() && o.version <= source)
    }

    /// Leave out the openings of acceptances that another answer `applied` instead of. Returns
    /// whether anything is left to keep.
    fn leave_out_overtaken(&mut self, applied: &[AppliedReply]) -> Result<bool> {
        let peer = self.peer;
        let mut left = Vec::new();
        for opening in std::mem::take(&mut self.openings) {
            let overtaken = match &opening.accepted {
                Some(accepted) if opening.applied.is_none() => {
                    let accepted = accepted.stored(&peer)?;
                    applied
                        .iter()
                        .any(|answer| answer.overtook(&accepted, opening.version))
                }
                _ => false,
            };
            if !overtaken {
                left.push(opening);
            }
        }
        self.openings = left;
        Ok(self.proposal.is_some() || !self.openings.is_empty())
    }

    fn applied_opening(&self) -> Option<&Opening> {
        self.openings.iter().find(|o| o.applied.is_some())
    }

    /// The counterparty and Allowance ID of an Allowance this app approved for automatic
    /// execution; `None` for one it didn't.
    pub(crate) fn approved_for_execution(&self) -> Result<Option<([u8; 32], AllowanceId)>> {
        if !self.confirmed_for_execution {
            return Ok(None);
        }
        Ok(Some((self.peer, self.allowance_id()?)))
    }

    /// Whether the acceptance that opened the Allowance was captured here, which a
    /// confirmation needs to grant it ([`Paykit::applied_original_approval`]).
    pub(crate) fn opened(&self) -> bool {
        !self.openings.is_empty()
    }

    pub(crate) fn check(&self, record: &[u8; 32], binder: &Binder<'_>) -> Result<()> {
        let id = &self.allowance_id()?;
        if self.generation == 0 || binder.record_key(&allowance_target(&self.peer, id))? != *record
        {
            return Err(PaykitError::corrupt());
        }
        let signed_here = |decision: &StoredMessage| {
            decision.sender() == *binder.identity()
                && decision.accepted_at().is_none()
                && Some(decision.cert().app_id()) == binder.app_id()
                && named_allowance(decision.body()) == Some(id)
        };
        let matches_choice = if self.proposal.is_some() {
            let proposal = self.proposal()?;
            let Body::AllowanceProposal(p) = proposal.body() else {
                return Err(PaykitError::corrupt());
            };
            signed_here(&proposal)
                && self.create.is_some()
                && self.openings.iter().all(|o| o.accepted.is_none())
                && match p.proposer_role {
                    ProposerRole::Allower => {
                        self.confirmed_for_execution && p.allower_generation == self.generation
                    }
                    ProposerRole::Allowee => {
                        !self.confirmed_for_execution && self.openings.is_empty()
                    }
                }
        } else {
            for opening in &self.openings {
                let accepted = opening.accepted.as_ref().ok_or_else(PaykitError::corrupt)?;
                let accepted = accepted.stored(&self.peer)?;
                if !matches!(accepted.body(), Body::AllowanceAcceptance(_))
                    || !signed_here(&accepted)
                    || accepted.hash() != opening.reply
                {
                    return Err(PaykitError::corrupt());
                }
            }
            self.confirmed_for_execution && self.create.is_none() && self.rejected.is_none()
        };
        let mut prepared = std::collections::BTreeSet::new();
        if !matches_choice
            || !self.pending_lifetimes_are_ordered()
            || !self.openings.iter().all(|o| prepared.insert(o.application))
            || (self.applied_opening().is_some() && self.openings.len() != 1)
        {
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
            let proposal = self.proposal()?;
            settlement.check(self, &proposal, record, &binder.record_key(&target)?)?;
        }
        if let Some(rejected) = &self.rejected {
            rejected.check_answer(&self.proposal()?)?;
        }
        for o in &self.openings {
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
        (self.opened() && self.applied_opening().is_none()) || self.needs_rejection_proof()
    }

    /// Match this app's signing key and its commitment to the guarded deletion
    /// or all three ordered acceptance operations. No other opening can then apply: each
    /// creates the same record.
    fn capture_application(
        &mut self,
        app: &App,
        confirmed: &application::AppliedApplications,
    ) -> Result<bool> {
        if self.openings.is_empty() {
            return Ok(self.needs_rejection_proof() && self.capture_rejection(confirmed));
        }
        if self.applied_opening().is_some() {
            return Ok(false);
        }
        // The newest first: what applied is matched to its own sealing before one it could
        // have been sealed again from.
        for opening in self.openings.iter().rev() {
            let signer = self.decision(opening)?.cert().signing_key();
            let applied = confirmed.reply(app, signer, opening.application, &opening.seals);
            let Some(batch) = applied else {
                continue;
            };
            let [a, l, d] = batch.members.as_slice() else {
                return Err(PaykitError::corrupt());
            };
            self.openings = vec![Opening {
                applied: Some([a.clone(), l.clone(), d.clone()]),
                ..opening.clone()
            }];
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn retains_application(&self, members: &[KeptOp]) -> bool {
        self.applied_opening()
            .and_then(|opening| opening.applied.as_ref())
            .is_some_and(|applied| applied.as_slice() == members)
    }

    /// Take what `newer`, the installation's own copy, holds beside this one, a backup's.
    /// The openings of both are kept, each once: either copy can hold one prepared after the
    /// other was made, and whichever applied opened the Allowance.
    fn merge(&mut self, newer: Self) -> Result<()> {
        let proposed = |original: &Self| {
            let signed = original.proposal.as_ref();
            signed
                .map(|p| p.stored(&original.peer).map(|p| p.hash()))
                .transpose()
        };
        if self.peer != newer.peer
            || self.generation != newer.generation
            || self.create != newer.create
            || self.confirmed_for_execution != newer.confirmed_for_execution
            || proposed(self)? != proposed(&newer)?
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
        for opening in newer.openings {
            let known = self
                .openings
                .iter_mut()
                .find(|known| known.application == opening.application);
            match known {
                Some(known) => {
                    if !known.same_prepared(&opening)
                        || matches!((&known.applied, &opening.applied), (Some(a), Some(b)) if a != b)
                    {
                        return Err(PaykitError::corrupt());
                    }
                    known.applied = known.applied.take().or(opening.applied);
                }
                None => self.openings.push(opening),
            }
        }
        if let Some(applied) = self.applied_opening().cloned() {
            if self
                .openings
                .iter()
                .any(|o| o.applied.is_some() && o.applied != applied.applied)
            {
                return Err(PaykitError::corrupt());
            }
            self.openings = vec![applied];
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
    let applied = super::delivery::applied_before_restore(restoring, binder)?;
    for (record, mut value) in kept {
        if !value.leave_out_overtaken(&applied)? {
            continue;
        }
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
    /// Retry reuses that exact application where its writes can still be sent as they were
    /// sealed. Otherwise the same acceptance is prepared anew beside it, and whichever applies
    /// opened the Allowance ([`OriginalAllowance::openings`]). A sibling, a different proposal
    /// or an older local choice cannot replace it.
    pub(super) async fn keep_original_selection(
        &mut self,
        selected: &SharedRecord,
        proposal: &StoredMessage,
        reply: &StoredMessage,
        operations: &mut [application::RecordWrite],
        confirmed: bool,
        tx: &mut Tx,
    ) -> Result<()> {
        if operations.len() != 3 {
            return Ok(());
        } // The seller records only its A and D.
        let Body::AllowanceProposal(p) = proposal.body() else {
            return Err(PaykitError::corrupt());
        };
        let (peer, decision, accepted) = match p.proposer_role {
            ProposerRole::Allower => (reply.sender(), proposal, None),
            ProposerRole::Allowee => (proposal.sender(), reply, Some(KeptMessage::of(reply))),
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
            None if accepted.is_some() && confirmed => {
                OriginalAllowance::accepting(peer, p.allower_generation)
            }
            None => return Err(unconfirmed()),
        };
        if accepted.is_some() && confirmed {
            // Written in an immediate local commit, the approval counts under the hold it is
            // given under: once a later hold replaces that one, it authorizes no grant.
            tx.put(
                &key::execution_approval(&record, self.current_hold().await?.as_ref()),
                &true,
            )?;
        }
        let same_choice = match &approval.proposal {
            Some(kept) => accepted.is_none() && kept.stored(&peer)?.hash() == proposal.hash(),
            None => accepted.is_some(),
        };
        if approval.peer != peer || approval.generation != p.allower_generation || !same_choice {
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
        // One acceptance of one proposal, whoever signed it: a signed write names no time
        // after which it can't apply, so another acceptance waits until the proposal is
        // written again.
        let seen = SeenVersion::from(version);
        if approval.openings.iter().any(|previous| {
            previous.applied.is_some()
                || (previous.version == seen && previous.reply != reply.hash())
        }) {
            return Err(unconfirmed());
        }
        // The deletion each opening ends with names the version it was prepared for: once the
        // proposal stands at another, and no Allowance is open, none of an earlier one can
        // apply any more.
        approval
            .openings
            .retain(|previous| previous.version == seen);
        let generation = self.app.own_identity().generation();
        let commitment = |operations: &[application::RecordWrite]| {
            application::prepared_application(own, self.app_id(), generation, operations)
        };
        let mut application = commitment(operations)?;
        for previous in &approval.openings {
            if previous.reply == reply.hash()
                && previous.application != application
                && application::restore_seals(
                    &self.app,
                    operations,
                    &previous.seals,
                    previous.application,
                )?
            {
                application = previous.application;
                break;
            }
        }
        if !approval
            .openings
            .iter()
            .any(|o| o.application == application)
        {
            approval.openings.push(Opening {
                accepted,
                selected: evidence,
                version: seen,
                current_revision,
                reply: reply.hash(),
                application,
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
        Ok(approval.opened().then_some(approval))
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
        else {
            return Ok(None);
        };
        let Some(opening) = approval.applied_opening().cloned() else {
            return Ok(None);
        };
        let decision = approval.decision(&opening)?;
        let id = named_allowance(decision.body()).ok_or_else(PaykitError::corrupt)?;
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
