//! Admission, views and replies to current pending Allowance proposals.

use super::{
    allowance_record_target, allowance_target, application, AllowanceId, AllowanceRecord,
    AllowanceStatus, AllowanceView, Body, Paykit, PendingConflict, StoredMessage,
};
use crate::allowances::{AllowanceReply, AppliedReply, EndCause, EndOrigin};
use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::records::KeptMessage;
use crate::state::{self, key};
use crate::stored::{submitted, BoundNote, Placed, StoredNote};
use paykit_lib::collections::Collection;
use paykit_lib::kinds::Kind;
use paykit_lib::records::PendingAllowanceRecord;
use paykit_lib::{allowances::Ledger, bodies::ProposerRole};
use pubky_dispatch_client::app::{
    AppError, Initiator, KeptReason, LocalWrite, OpBatch, RecordContent, RecordRead, RecordTarget,
    ReplyGrantOnRelease, SharedRecord,
};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::ops::{Condition, OpKind, RecordVersion};
use pubky_dispatch_core::sealed::SealedValue;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// An original, signed answer the user already chose for this pending record, with the writes
/// prepared for it. Kept before submission and never changed, each under the commitment of its
/// writes: until the Dispatch shows what applied, any of them may have (Paykit spec 8.3.1). The
/// same answer is prepared anew only once none of its rows can be sent as it is sealed, so
/// beside the first, only a change of the data epoch, the service or the proposal adds one.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreparedPendingReply {
    #[serde(with = "serde_b64")]
    pub(crate) peer: [u8; 32],
    pub(crate) message: KeptMessage,
    /// Commitment to every ordered operation, including its seal and application conditions.
    #[serde(with = "serde_b64")]
    pub(crate) application: [u8; 32],
    pub(crate) source: crate::divergent::SeenVersion,
    /// The generation the writes were prepared in. A withdrawal after a provider loss is
    /// resumed in that one alone.
    pub(crate) prepared_in: u64,
    pub(crate) seals: Vec<SealedValue>,
    /// The received acceptance authorizing this generated pre-loss withdrawal.
    pub(crate) fenced_acceptance: Option<KeptMessage>,
}

impl PreparedPendingReply {
    pub(super) fn fenced_reply(&self, own: &[u8; 32]) -> Result<Option<[u8; 32]>> {
        self.fenced_acceptance
            .as_ref()
            .map(|q| q.stored(own).map(|q| q.hash()))
            .transpose()
    }

    pub(super) fn end_cause(&self) -> EndCause {
        if self.fenced_acceptance.is_some() {
            EndCause::ProviderLoss
        } else {
            EndCause::User
        }
    }
}

/// One kept answer of this app ([`Paykit::prepared_answers`]).
pub(super) struct PreparedAnswer {
    /// Its key.
    row: String,
    /// The answer as signed.
    pub(super) signed: StoredMessage,
    intent: PreparedPendingReply,
}

/// An unplaced signed proposal still belongs to the current pending lifetime
/// unless a verified deletion retired it. Its receipt remains owed until the
/// account record itself reflects it (Paykit spec 8.3.1).
pub(super) fn awaits_competing_proposal(
    own: &[u8; 32],
    pending: &PendingAllowanceRecord,
    end: Option<&super::PendingRetirement>,
    kept: Vec<(String, KeptMessage)>,
    notes: Vec<(String, BoundNote)>,
) -> Result<bool> {
    let competes = |held: &KeptMessage, message: &StoredMessage| {
        message.sender() == *pending.counterparty()
            && matches!(message.body(), paykit_lib::Body::AllowanceProposal(p) if &p.allowance_id == pending.allowance_id())
            && (held.pending_source.is_some() || message.hash() != pending.proposal().hash())
            && !end.is_some_and(|end| {
                end.compare(held.pending_source, held.position(), |a, b| {
                    (a.generation == b.generation).then(|| a.seq.cmp(&b.seq))
                }) == Some(std::cmp::Ordering::Less)
            })
    };
    for (_, held) in kept {
        if competes(&held, &held.stored(own)?) {
            return Ok(true);
        }
    }
    Ok(notes
        .into_iter()
        .any(|(_, bound)| !bound.note.placed && competes(&bound.note.message, &bound.message)))
}

pub(super) enum Acceptance {
    Eligible { ledger: Option<RecordTarget> },
    BeforeLoss,
    MissingExecutionScope,
    Unconfirmed,
    LedgerUnverified(PaykitError),
}

/// The pending proposals [`Paykit::pending_views`] shows, and what it holds beside them.
#[derive(Default)]
pub(super) struct PendingViews {
    pub(super) views: Vec<AllowanceView>,
    /// How many pending records can't be read or verified as current.
    pub(super) left_out: usize,
    /// How many of them can't be used until the record is written again ([`never_opens`]).
    pub(super) never_open: usize,
    /// Whether a pending record waits for its scope key ([`crate::hold::awaits_key`]): the
    /// views are partial until it comes.
    pub(super) awaits_key: bool,
}

impl PendingViews {
    /// Note `held`, a pending record no view shows. One under another policy holds nothing of
    /// Paykit's and is ignored (Paykit spec 6).
    fn leave_out(&mut self, held: &SharedRecord) {
        if held.policy != Collection::AllowanceProposals.fixed_policy() {
            return;
        }
        if crate::hold::awaits_key(&held.content) {
            self.awaits_key = true;
        } else {
            self.left_out += 1;
            self.never_open += usize::from(never_opens(held));
        }
    }
}

/// A pending proposal or Allowance that doesn't verify as current: a later read may show it,
/// or a mismatch kept durably never clears, so it is shown.
pub(super) fn not_current() -> PaykitError {
    Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
        "the current pending proposal and Allowance could not be verified",
    ))
    .into()
}

/// The error of a read that doesn't show what an answer to a proposal needs: to try again
/// later where it says nothing of the record now ([`crate::requests::unread`]), and
/// otherwise [`not_current`].
fn unverified(read: &RecordRead) -> PaykitError {
    match read {
        RecordRead::Kept { reason, .. } => {
            crate::requests::unread(reason).unwrap_or_else(not_current)
        }
        _ => not_current(),
    }
}

pub(super) fn absent(key: [u8; 32]) -> Condition {
    Condition::RecordVersion {
        key,
        version: RecordVersion::NONE,
    }
}

pub(super) fn is_create(op: &OpKind) -> bool {
    matches!(op, OpKind::RecordPut(put) if put.expected_version == RecordVersion::NONE)
}

pub(super) const LIMIT: usize = 8;

impl Paykit {
    /// How many proposals pending with `peer` in one direction the identity holds at most, for
    /// the admission of a new one: a current record this app can't read counts as one with
    /// every counterparty in each direction (Paykit spec 8.3.1). A refusal while the records
    /// aren't listed, or while those unread alone bring the count to [`LIMIT`].
    pub(crate) async fn pending_count(
        &mut self,
        report: Option<&pubky_dispatch_client::app::ReceiveReport>,
        peer: &[u8; 32],
        outgoing: bool,
    ) -> Result<std::result::Result<usize, Refusal>> {
        // Not listed yet: a receive lists the records.
        let unlisted = || Refusal::NotNow(crate::NotNowReason::RecordsNotListed);
        let Some(report) = report else {
            return Ok(Err(unlisted()));
        };
        let family = crate::activity::family(Collection::AllowanceProposals);
        let Some(current) = self.app.current_collection(&family, report).await? else {
            return Ok(Err(unlisted()));
        };
        // A member that is only divergent counts as its current write says, which the app
        // takes as any other (Paykit spec 6): a conflicting upload is of the same key, so of
        // the same counterparty and Allowance ID, and changes no count.
        let mut live = current.live;
        let mut unsettled = Vec::new();
        for key in &current.uncertain_keys {
            match self.app.shared_record(key).await? {
                Some(held) if solely_divergent(&held) => {
                    if held.content.value().is_some()
                        && held.policy == Collection::AllowanceProposals.fixed_policy()
                    {
                        live.push(held);
                    }
                }
                held => unsettled.push(held),
            }
        }
        // How many proposals are the counterparty's, and how many can't be read: any of those
        // may be another one of its (Paykit spec 8.3.1, "Admission of a new pending proposal").
        let (mut count, mut unread) = (0, unsettled.len());
        for held in live {
            let proposal = match self.pending_where(&held, super::replies::qualified_confirmed) {
                Ok((proposal, _)) => proposal,
                Err(error @ PaykitError::Client(_)) => return Err(error),
                Err(_) => {
                    unread += 1;
                    continue;
                }
            };
            if proposal.counterparty() == peer
                && (proposal.proposal().sender() == self.identity()) == outgoing
            {
                count += 1;
            }
        }
        if count >= LIMIT || count + unread < LIMIT {
            return Ok(Ok(count + unread));
        }
        // Only those not read fill it. Where enough of them can't be used until they are written
        // again, that is the user's to see. Otherwise the others are waited for: where each
        // needs nothing but a scope key the app doesn't hold yet, for the key (Dispatch spec
        // 3.5), and else for another read.
        let later: Vec<_> = unsettled
            .iter()
            .filter(|held| !held.as_ref().is_some_and(never_opens))
            .collect();
        Ok(Err(if count + unread - later.len() >= LIMIT {
            Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(
                "too many pending proposals don't read",
            ))
        } else if later
            .iter()
            .all(|held| held.as_ref().is_some_and(solely_awaits_key))
        {
            Refusal::NotNow(crate::NotNowReason::ValueAwaitsKey)
        } else {
            Refusal::NotNow(crate::NotNowReason::ReadAgain(
                "the current pending proposals have not been read",
            ))
        }))
    }

    /// Place the withdrawals received from `peer` over the pending proposals the app holds. One
    /// that can't be placed now stays kept, and an end that names no proposal held costs no read
    /// (Paykit spec 8.3.1).
    async fn place_withdrawals(&mut self, peer: &[u8; 32]) -> Result<()> {
        for (rest, kept) in self.local_scan::<KeptMessage>(key::ALLOWANCE_ENDS).await? {
            let end = kept.stored(&self.identity())?;
            let id = super::named_allowance(end.body()).ok_or_else(PaykitError::corrupt)?;
            let target = allowance_record_target(Collection::AllowanceProposals, &end.sender(), id);
            let key = self.app.record_key(&target)?;
            if self.app.shared_record(&key).await?.is_some_and(|held| {
                self.selected_pending(&held).is_ok_and(|(pending, _)| {
                    let p = pending.proposal();
                    p.sender() == *peer && end.message().refs[..] == [p.hash()]
                })
            }) {
                let stop = format!("{}{rest}", key::ALLOWANCE_ENDS);
                Box::pin(self.remove_withdrawn_proposal(&end, &kept, &stop)).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn absent_record(&mut self, target: &RecordTarget) -> Result<()> {
        match self.app.read_record_fresh(target).await? {
            RecordRead::Kept {
                reason: KeptReason::NotFound,
                record: None,
            } => Ok(()),
            read => Err(unverified(&read)),
        }
    }

    pub(super) async fn acceptance(
        &mut self,
        p: &StoredMessage,
        q: &StoredMessage,
        peer: &[u8; 32],
        id: &AllowanceId,
    ) -> Result<Acceptance> {
        let Body::AllowanceProposal(proposal) = p.body() else {
            return Err(PaykitError::corrupt());
        };
        let allower = match proposal.proposer_role {
            ProposerRole::Allower => p.sender() == self.identity(),
            ProposerRole::Allowee => p.message().to == self.identity(),
        };
        if !allower {
            return Ok(Acceptance::Eligible { ledger: None });
        }
        let approving = match proposal.proposer_role {
            ProposerRole::Allower => p,
            ProposerRole::Allowee => q,
        };
        if approving.sender() != self.identity() || approving.cert().app_id() != self.app_id() {
            return Ok(Acceptance::Unconfirmed);
        }
        if !self.holds("paykit_allowance_execute") {
            return Ok(Acceptance::MissingExecutionScope);
        }
        let doc = self.app.own_identity();
        let generation = proposal.allower_generation;
        if doc
            .body()
            .recovery_from
            .is_some_and(|lost| generation <= lost)
        {
            return Ok(Acceptance::BeforeLoss);
        }
        if generation > doc.generation() {
            return Ok(Acceptance::Unconfirmed);
        }
        let ledger = allowance_record_target(Collection::AllowanceLedgers, peer, id);
        Ok(match self.app.read_record_fresh(&ledger).await? {
            RecordRead::Kept {
                reason: KeptReason::NotFound,
                record: None,
            } => Acceptance::Eligible {
                ledger: Some(ledger),
            },
            read => Acceptance::LedgerUnverified(unverified(&read)),
        })
    }

    pub(super) async fn acceptance_records(
        &mut self,
        p: &StoredMessage,
        q: &StoredMessage,
        peer: &[u8; 32],
        id: &AllowanceId,
        ledger: Option<RecordTarget>,
    ) -> Result<Option<Vec<application::RecordWrite>>> {
        let permanent = allowance_target(peer, id);
        let accepted = AllowanceRecord {
            counterparty: *peer,
            allowance_id: id.clone(),
            proposal: p.clone(),
            response: Some(q.clone()),
            end: None,
            conflicted: None,
            grant: None,
            grants: Vec::new(),
            ledger_handoff: None,
            ledger_handoff_unread: None,
            msg_ids: Vec::new(),
            unknown: Default::default(),
        };
        let put = self
            .app
            .record_op(&permanent, Some(&accepted.to_json()?), Vec::new())
            .await?;
        if !is_create(&put.1) {
            return Ok(None);
        }
        let mut operations = vec![put];
        if let Some(ledger) = ledger {
            let value = Ledger::initial_value(peer, id, &q.hash());
            let put = self
                .app
                .record_op(&ledger, Some(&value), Vec::new())
                .await?;
            if !is_create(&put.1) {
                return Ok(None);
            }
            operations.push(put);
        }
        Ok(Some(operations))
    }

    pub(super) fn selected_pending(
        &self,
        held: &SharedRecord,
    ) -> Result<(PendingAllowanceRecord, RecordTarget)> {
        self.pending_where(held, super::replies::qualified_at)
    }

    /// As [`Paykit::selected_pending`], for the user's view of the proposal and the user's
    /// rejection, withdrawal or discard of it: also a record shown divergent, once the user
    /// has confirmed it in this app ([`Paykit::confirm_divergent`], Paykit spec 6).
    async fn confirmed_pending(
        &self,
        held: &SharedRecord,
    ) -> Result<(PendingAllowanceRecord, RecordTarget)> {
        if held.divergent && !self.pause_seen(&held.key).await?.write_waits() {
            return self.pending_where(held, super::replies::qualified_confirmed);
        }
        self.selected_pending(held)
    }

    /// The pending proposal of `held` and its target, where `qualified` takes the record.
    fn pending_where(
        &self,
        held: &SharedRecord,
        qualified: fn(&SharedRecord, &RecordTarget, &[u8; 32]) -> bool,
    ) -> Result<(PendingAllowanceRecord, RecordTarget)> {
        let own = self.identity();
        let value = held.content.value().ok_or_else(not_current)?;
        let pending = PendingAllowanceRecord::read(value, &own)?;
        let target = allowance_record_target(
            Collection::AllowanceProposals,
            pending.counterparty(),
            pending.allowance_id(),
        );
        let key = self.app.record_key(&target)?;
        if !qualified(held, &target, &key) {
            return Err(not_current());
        }
        Ok((pending, target))
    }

    pub(super) async fn competing_proposal_owed(
        &self,
        pending: &PendingAllowanceRecord,
        pending_key: &[u8; 32],
        permanent_key: &[u8; 32],
    ) -> Result<bool> {
        if self.unresolved_allowance(pending_key).await?
            || self.unresolved_allowance(permanent_key).await?
        {
            return Ok(true);
        }
        let peer = pending.counterparty();
        let end = self
            .local_get::<super::PendingRetirement>(&key::pending_retirement(pending_key))
            .await?;
        let kept = self
            .local_scan(&key::kept_reply(peer, permanent_key, ""))
            .await?;
        let notes = self.local_scan(&key::stored_notes_of(peer)).await?;
        awaits_competing_proposal(&self.identity(), pending, end.as_ref(), kept, notes)
    }

    /// Locate the pending key from the same canonical Allowance key every wallet method accepts.
    pub(super) async fn pending_by_allowance_key(
        &self,
        record: &[u8; 32],
    ) -> Result<Option<(SharedRecord, RecordTarget)>> {
        let mut unresolved = false;
        for held in self
            .app
            .records_of(Collection::AllowanceProposals.name())
            .await?
        {
            if matches!(held.content, RecordContent::Deleted) {
                continue;
            }
            let Ok((pending, target)) = self.confirmed_pending(&held).await else {
                unresolved = true;
                continue;
            };
            if self.app.record_key(&allowance_target(
                pending.counterparty(),
                pending.allowance_id(),
            ))? == *record
            {
                return Ok(Some((held, target)));
            }
        }
        if unresolved {
            return Err(not_current());
        }
        Ok(None)
    }

    /// Project a verified pending proposal at its canonical Allowance key. A retained
    /// conflict still shows the original terms until its pending lifetime ends. The records
    /// no view shows are told beside the views ([`PendingViews`]).
    /// `stops` holds the stops where a list read them.
    pub(super) async fn pending_views(
        &self,
        wanted: Option<&[u8; 32]>,
        stops: Option<&super::AllowanceStops>,
    ) -> Result<PendingViews> {
        let mut by_key = BTreeMap::new();
        for (_, stop) in self
            .local_scan::<PendingConflict>(key::PENDING_CONFLICTS)
            .await?
        {
            let pending = stop.original(&self.identity())?;
            let target = allowance_record_target(
                Collection::AllowanceProposals,
                pending.counterparty(),
                pending.allowance_id(),
            );
            by_key.insert(self.app.record_key(&target)?, (pending, true));
        }
        let mut out = PendingViews::default();
        for held in self
            .app
            .records_of(Collection::AllowanceProposals.name())
            .await?
        {
            if by_key.contains_key(&held.key) || matches!(held.content, RecordContent::Deleted) {
                continue;
            }
            match self.confirmed_pending(&held).await {
                Ok((pending, _)) => {
                    let conflicted = pending.conflicted().is_some();
                    by_key.insert(held.key, (pending, conflicted));
                }
                Err(_) => out.leave_out(&held),
            }
        }
        for (pending_key, (pending, conflicted)) in by_key {
            let permanent = self.app.record_key(&allowance_target(
                pending.counterparty(),
                pending.allowance_id(),
            ))?;
            if wanted.is_some_and(|key| *key != permanent)
                || self.app.shared_record(&permanent).await?.is_some()
            {
                continue;
            }
            let unresolved = self.unresolved_allowance(&pending_key).await?
                || self.unresolved_allowance(&permanent).await?;
            let status = if conflicted
                || self.conflict_kept_with(stops, &permanent).await?
                || (!unresolved
                    && self
                        .competing_proposal_owed(&pending, &pending_key, &permanent)
                        .await?)
            {
                AllowanceStatus::Conflicted
            } else if self.allowance_stopped_with(stops, &permanent).await? {
                AllowanceStatus::Ended
            } else {
                AllowanceStatus::Proposed
            };
            let status = super::shown_status(status, unresolved);
            out.views
                .push(Box::pin(self.proposal_view(permanent, pending.proposal(), status)).await?);
        }
        Ok(out)
    }

    pub(super) async fn confirmed_pending_applications(
        &self,
    ) -> Result<application::AppliedApplications> {
        application::applied_applications(
            self.app.shared_evidence().await?.ops,
            self.app.own_identity(),
            self.app_id(),
        )
    }

    /// Restore a prepared reply only from the signed operation and the complete service
    /// result for its exact delete. A retained tombstone or a hosted absence alone cannot
    /// tell whether this app's write applied.
    pub(crate) async fn recover_pending_replies(&mut self) -> Result<()> {
        let intents = self
            .local_scan::<PreparedPendingReply>(key::PENDING_REPLIES)
            .await?;
        on_heap(|| self.recover_pending_applications(intents, true)).await
    }

    /// Reopen from the local store alone. An incoming acceptance has no outgoing
    /// reply intent, but the payer still needs the applied batch before a grant.
    pub(crate) async fn recover_original_approvals(&mut self) -> Result<()> {
        self.recover_pending_applications(Vec::new(), false).await
    }

    async fn recover_pending_applications(
        &mut self,
        intents: Vec<(String, PreparedPendingReply)>,
        allow_delivery: bool,
    ) -> Result<()> {
        let mut approvals = Vec::new();
        let mut withdrawals = Vec::new();
        for (record, approval) in self
            .local_scan::<super::OriginalAllowance>(key::ORIGINAL_ALLOWANCES)
            .await?
        {
            if let Some(kept) = approval.received_loss_return().filter(|_| allow_delivery) {
                on_heap(|| self.resume_loss_return(kept)).await?;
            } else if approval.awaiting_application()
                || approval.awaiting_original_create(self.app.own_identity().generation())
            {
                approvals.push((record, approval));
            } else if allow_delivery && approval.withdrawal_owed() {
                withdrawals.push((record, approval));
            }
        }
        for (record, approval) in withdrawals {
            let at = format!("{}{record}", key::ORIGINAL_ALLOWANCES);
            on_heap(|| self.withdraw_rejected_proposal(&at, approval)).await?;
        }
        if intents.is_empty() && approvals.is_empty() {
            return Ok(());
        }
        let confirmed = on_heap(|| self.confirmed_pending_applications()).await?;
        for (record, mut approval) in approvals {
            let at = format!("{}{record}", key::ORIGINAL_ALLOWANCES);
            if approval.awaiting_original_create(self.app.own_identity().generation()) {
                on_heap(|| self.recover_original_create(&at, &mut approval, &confirmed)).await?;
            }
            if self
                .capture_original_approval(&at, &mut approval, &confirmed)
                .await?
                && allow_delivery
                && approval.withdrawal_owed()
            {
                on_heap(|| self.withdraw_rejected_proposal(&at, approval)).await?;
            }
        }
        let mut settled = BTreeSet::new();
        for (at, intent) in intents {
            // Another row of the same answer, or of the same proposal, settled this one.
            if settled.contains(&format!("{}{at}", key::PENDING_REPLIES)) {
                continue;
            }
            let msg = intent.message.stored(&intent.peer)?;
            let id = super::named_allowance(msg.body()).ok_or_else(PaykitError::corrupt)?;
            let pending = allowance_record_target(Collection::AllowanceProposals, &intent.peer, id);
            let pending_key = self.app.record_key(&pending)?;
            let signer = msg.cert().signing_key();
            // A withdrawal after a provider loss keeps its proof with the settlement, which
            // knows the deletion by its first seal alone.
            let applied = match &intent.fenced_acceptance {
                Some(_) => confirmed.replies.get(&(signer, intent.application)),
                None => confirmed.reply(&self.app, signer, intent.application, &intent.seals),
            }
            .filter(|batch| batch.pending_key == pending_key);
            let saved = if applied.is_none() && intent.fenced_acceptance.is_some() {
                let record = self.app.record_key(&allowance_target(&intent.peer, id))?;
                match self
                    .local_get::<super::OriginalAllowance>(&key::original_allowance(&record))
                    .await?
                {
                    Some(original) => {
                        original.saved_loss_application(pending_key, &msg, intent.application)?
                    }
                    None => None,
                }
            } else {
                None
            };
            let applied = applied.or(saved.as_ref());
            let record = self.app.record_key(&allowance_target(&intent.peer, id))?;
            let rows = self
                .settled_rows(&record, &msg, applied.map(|_| intent.source))
                .await?;
            let mut writes: Vec<_> = rows
                .iter()
                .map(|row| LocalWrite::Delete {
                    key: row.clone().into_bytes(),
                })
                .collect();
            let queued = if let Some(batch) = applied {
                if batch.members.len() == 3
                    && !self
                        .local_get::<super::OriginalAllowance>(&key::original_allowance(&record))
                        .await?
                        .is_some_and(|a| a.retains_application(&batch.members))
                {
                    continue;
                }
                if intent.fenced_acceptance.is_some() {
                    let Some(protected) =
                        on_heap(|| self.capture_loss_deletion(&record, &intent, batch)).await?
                    else {
                        continue;
                    };
                    self.app
                        .protocol_commit(crate::protocol::BACKUP_NAME, &[protected])
                        .await?;
                }
                // Queue first. A stop before the local release still leaves the identical
                // signed original recoverable from the applied delete.
                let queued = self.queue_from_record(&msg, ReplyGrantOnRelease::IfOwed);
                match queued.await {
                    Ok(id) => Some((id, batch.retirement)),
                    Err(pubky_dispatch_client::app::AppError::Refused(
                        pubky_dispatch_client::app::Refusal::WontDeliver(_),
                    )) => None,
                    Err(error) => return Err(error.into()),
                }
            } else {
                if intent.fenced_acceptance.is_some() || !self.past_replay_window(&msg) {
                    continue;
                }
                match self.app.delivery(&msg.message().msg_id).await? {
                    Some(pubky_dispatch_client::app::Delivery::Accepted { .. }) => {
                        self.app
                            .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                            .await?;
                        continue;
                    }
                    Some(
                        pubky_dispatch_client::app::Delivery::Kept { .. }
                        | pubky_dispatch_client::app::Delivery::Queued { .. },
                    ) => continue,
                    _ if on_heap(|| self.held_write_kept(&msg)).await? => continue,
                    _ => None,
                }
            };
            settled.extend(rows);
            let Some((msg_id, version)) = queued else {
                let msg_id = &msg.message().msg_id;
                let notice_key = key::message_notice(&intent.peer, msg_id);
                if on_heap(|| self.kept_notice(&notice_key)).await?.is_none() {
                    let notice = crate::notices::KeptNotice::given_up(
                        intent.peer,
                        msg_id,
                        None,
                        self.service_time().unwrap_or(0),
                        crate::notices::GivenUpFrom::Origin(
                            crate::notices::GivenUpOrigin::HeldAnswer,
                        ),
                    );
                    writes.push(state::local_put(&notice_key, &notice)?);
                }
                self.app
                    .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                    .await?;
                continue;
            };
            writes.push(state::local_put(
                &key::applied_reply(&msg.hash()),
                &AppliedReply::new(&msg, version),
            )?);
            self.app
                .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                .await?;
            if allow_delivery {
                on_heap(|| self.delivered(&msg_id, Initiator::Automatic)).await;
            }
        }
        Ok(())
    }

    /// Resume the previously signed reply before interpreting a missing or changed record.
    /// The submitter's batch or outbox retains the original message while its answer is owed.
    ///
    /// An answer is signed once: given again, it is the same message, whose writes are
    /// prepared anew where the earlier ones can't be sent as they are
    /// ([`Paykit::retry_prepared_answer`]). A different one waits while an earlier one is on
    /// its way, and is otherwise signed beside it (`None`). The first to apply is the answer
    /// ([`Paykit::recover_pending_applications`]).
    pub(super) async fn resume_pending_answer(
        &mut self,
        key: &[u8; 32],
        kind: Kind,
        execution: Option<&crate::UserConfirmed>,
        by: Initiator,
    ) -> Result<Option<String>> {
        let mut same = Vec::new();
        let mut others = Vec::new();
        for answer in self.prepared_answers(key).await? {
            let id =
                super::named_allowance(answer.signed.body()).ok_or_else(PaykitError::corrupt)?;
            let peer = &answer.intent.peer;
            let target = allowance_record_target(Collection::AllowanceProposals, peer, id);
            let pending = self.app.record_key(&target)?;
            if self
                .local_get::<super::PendingRetirement>(&key::pending_retirement(&pending))
                .await?
                .is_some_and(|end| end.retires(answer.intent.source))
            {
                continue;
            }
            if self.unresolved_allowance(&pending).await? || self.unresolved_allowance(key).await? {
                return Err(not_current());
            }
            if answer.signed.body().kind() == kind {
                same.push(answer);
            } else {
                others.push(answer);
            }
        }
        for other in &others {
            if other.intent.fenced_acceptance.is_some()
                || on_heap(|| self.answer_on_its_way(&other.signed)).await?
            {
                return Err(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
                    "an earlier answer to this proposal is awaiting settlement",
                ))
                .into());
            }
        }
        // A second message of one kind is signed only once the first was given up.
        let Some(previous) = same
            .iter()
            .map(|answer| &answer.signed)
            .max_by_key(|signed| signed.message().created_at_ms)
            .cloned()
        else {
            return Ok(None);
        };
        same.retain(|answer| answer.signed.hash() == previous.hash());
        // It is saved already and may go out now.
        self.begin_write()?;
        if execution.is_some() {
            on_heap(|| self.approve_opening_again(key)).await?;
        }
        let msg_id = &previous.message().msg_id;
        // A failed try leaves an answer already queued, or kept to be, on its way.
        let delivery = match self.send_message(msg_id, by).await {
            Ok(delivery) => delivery,
            Err(error) => match self.app.delivery(msg_id).await {
                Ok(Some(delivery)) => Some(delivery),
                _ => return Err(error.into()),
            },
        };
        match delivery {
            Some(
                pubky_dispatch_client::app::Delivery::Kept { .. }
                | pubky_dispatch_client::app::Delivery::Queued { .. }
                | pubky_dispatch_client::app::Delivery::Accepted { .. },
            ) => return Ok(Some(msg_id.clone())),
            None => (),
            // Its delivery failed after its writes applied, or the batch that would have
            // queued it was dropped. Every write of it deletes the proposal, so where that
            // still stands, it can be answered.
            Some(_) => {
                let stands = on_heap(|| self.pending_by_allowance_key(key)).await?;
                if stands.is_none() || same.iter().any(|a| a.intent.fenced_acceptance.is_some()) {
                    return Err(Refusal::HeldForUser(
                        crate::HeldForUserReason::AnswerOutcomeUnknown,
                    )
                    .into());
                }
            }
        }
        if !on_heap(|| self.held_write_kept(&previous)).await? {
            on_heap(|| self.retry_prepared_answer(key, &previous, execution)).await?;
        }
        Ok(Some(msg_id.clone()))
    }

    /// Whether `answer` may still apply or be delivered with nothing more done: the client
    /// keeps a batch of its writes, or holds the message.
    async fn answer_on_its_way(&mut self, answer: &StoredMessage) -> Result<bool> {
        Ok(self.held_write_kept(answer).await?
            || matches!(
                self.app.delivery(&answer.message().msg_id).await?,
                Some(
                    pubky_dispatch_client::app::Delivery::Kept { .. }
                        | pubky_dispatch_client::app::Delivery::Queued { .. }
                        | pubky_dispatch_client::app::Delivery::Accepted { .. }
                )
            ))
    }

    /// Resume the signed `original` that has no outbox item. A successful delete is reconciled
    /// first. Its writes go exactly as they were sealed while they still can, against the same
    /// application. Once they can't, as after a change of the data epoch, they are prepared
    /// anew beside the earlier ones, which may yet apply: a batch whose outcome isn't known
    /// here can have reached the Dispatch (Paykit spec 8.3.1).
    async fn retry_prepared_answer(
        &mut self,
        key: &[u8; 32],
        original: &StoredMessage,
        execution: Option<&crate::UserConfirmed>,
    ) -> Result<()> {
        Box::pin(self.recover_pending_replies()).await?;
        if self.answer_on_its_way(original).await? {
            return Ok(());
        }
        // Reconciliation can finish an undeliverable original and record its give-up.
        // Such an answer cannot be submitted again, even if the proposal reappears.
        let mut prepared = self.prepared_answers(key).await?;
        prepared.retain(|answer| answer.signed.hash() == original.hash());
        if prepared.is_empty() {
            return Err(not_current());
        }
        let Some((selected, _)) = self.pending_by_allowance_key(key).await? else {
            return Err(not_current());
        };
        let kind = original.body().kind();
        let (pending, permanent, mut delete) =
            Box::pin(self.checked_pending_answer(&selected, kind)).await?;
        if permanent != *key
            || original.message().refs != [pending.proposal().hash()]
            || original.cert().signing_key() != self.app.cert().signing_key()
        {
            return Err(not_current());
        }
        let fenced = prepared
            .iter()
            .find_map(|a| Some((&a.intent, a.intent.fenced_acceptance.as_ref()?)));
        if let Some((intent, q)) = fenced {
            let reply = q.stored(&self.identity())?;
            if self.app.own_identity().generation() != intent.prepared_in
                || selected.version != intent.source.record_version()
                || !self.allowance_end_send_permitted(&intent.peer).await?
            {
                return Err(not_current());
            }
            let selected =
                Box::pin(self.live_original_after_loss(&selected, pending.proposal(), &reply))
                    .await?
                    .ok_or_else(not_current)?;
            selected.bind_deletion(&mut delete)?;
        }
        let mut operations = self.answer_writes(&pending, original, delete).await?;
        let mut as_sealed = false;
        for PreparedAnswer { intent, .. } in &prepared {
            as_sealed = application::restore_seals(
                &self.app,
                &mut operations,
                &intent.seals,
                intent.application,
            )?;
            if as_sealed {
                break;
            }
        }
        if !as_sealed && fenced.is_some() {
            // The settlement after a provider loss names this one write.
            return Err(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
                "the original Allowance write is not current",
            ))
            .into());
        }
        let mut prepare = state::Tx::default();
        Box::pin(self.keep_original_selection(
            &selected,
            pending.proposal(),
            original,
            &mut operations,
            execution.is_some(),
            &mut prepare,
        ))
        .await?;
        if !as_sealed {
            let anew = self.prepared_reply(&selected, original, &operations, None)?;
            prepare.put(
                &key::pending_reply(key, &original.hash(), &anew.application),
                &anew,
            )?;
        }
        self.local_commit(prepare).await?;
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
        for op in operations {
            batch = batch.entry(op);
        }
        // The message isn't queued with this batch, so the client names the batch it keeps at
        // the answer's marker (`crate::stored::holding`): it is on its way until that ends.
        match self.submit_holding(batch, original).await {
            Ok(_) => Box::pin(self.recover_pending_replies()).await,
            Err(error) if error.kept_batch().is_some() => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// The row that keeps `reply` with the writes prepared for it against `selected`.
    fn prepared_reply(
        &self,
        selected: &SharedRecord,
        reply: &StoredMessage,
        operations: &[application::RecordWrite],
        fenced: Option<&StoredMessage>,
    ) -> Result<PreparedPendingReply> {
        let generation = self.app.own_identity().generation();
        Ok(PreparedPendingReply {
            peer: reply.message().to,
            message: KeptMessage::of(reply),
            application: application::prepared_application(
                self.identity(),
                self.app_id(),
                generation,
                operations,
            )?,
            source: selected.version.into(),
            prepared_in: generation,
            fenced_acceptance: fenced.map(KeptMessage::of),
            seals: application::seals(operations)?,
        })
    }

    /// The user rejects or withdraws the proposal of the Allowance at `record`: an approval
    /// of automatic payments given with an earlier answer, or with the proposal, counts no
    /// more, whatever becomes of this one. Should an acceptance apply all the same, nothing is
    /// paid under the Allowance by itself until the user confirms it. Kept as `false`, which
    /// a restore in place from an older backup takes over.
    pub(super) async fn take_back_execution_approval(&mut self, record: &[u8; 32]) -> Result<()> {
        let restored = key::restore_approval(record);
        if !self.execution_approved(record).await?
            && self.local_get::<bool>(&restored).await?.is_none()
        {
            return Ok(());
        }
        let hold = self.current_hold().await?;
        let mut tx = state::Tx::default();
        tx.put(&key::execution_approval(record, hold.as_ref()), &false)?
            .delete(&restored);
        self.local_commit(tx).await
    }

    /// The payer accepts the Allowance at `record` again, for automatic payments, while its
    /// earlier acceptance is kept: their last word counts.
    async fn approve_opening_again(&mut self, record: &[u8; 32]) -> Result<()> {
        if self.execution_approved(record).await?
            || !self
                .local_get::<super::OriginalAllowance>(&key::original_allowance(record))
                .await?
                .is_some_and(|original| original.opened())
        {
            return Ok(());
        }
        let hold = self.current_hold().await?;
        self.local_put(&key::execution_approval(record, hold.as_ref()), &true)
            .await
    }

    /// Every answer of this app kept for the Allowance at `record`, a row for each sealing of
    /// its writes. None of them counts over another here: the one whose writes the Dispatch
    /// applied does ([`application::AppliedApplications::reply`]).
    pub(super) async fn prepared_answers(&self, record: &[u8; 32]) -> Result<Vec<PreparedAnswer>> {
        let prefix = key::pending_replies(record);
        self.local_scan::<PreparedPendingReply>(&prefix)
            .await?
            .into_iter()
            .map(|(rest, intent)| {
                Ok(PreparedAnswer {
                    row: format!("{prefix}{rest}"),
                    signed: intent.message.stored(&intent.peer)?,
                    intent,
                })
            })
            .collect()
    }

    /// The rows that end with `answer` for the Allowance at `record`: its own, and once it
    /// `applied`, those of every other answer prepared for the same write of the proposal.
    /// That write is deleted now, so none of them can apply. One prepared for an earlier write
    /// keeps its row until its replay window is over: the proposal may have ended and come
    /// again since, and nothing kept here tells whether that answer ended it. The openings
    /// prepared for an acceptance go with them where it wasn't an acceptance that applied.
    async fn settled_rows(
        &self,
        record: &[u8; 32],
        answer: &StoredMessage,
        applied: Option<crate::divergent::SeenVersion>,
    ) -> Result<Vec<String>> {
        let kept = self.prepared_answers(record).await?.into_iter();
        let mut rows: Vec<_> = kept
            .filter(|a| applied == Some(a.intent.source) || a.signed.hash() == answer.hash())
            .map(|a| a.row)
            .collect();
        let original = key::original_allowance(record);
        if let Some(source) = applied {
            if self
                .local_get::<super::OriginalAllowance>(&original)
                .await?
                .is_some_and(|kept| kept.never_opens(source))
            {
                rows.push(original);
            }
        }
        Ok(rows)
    }

    /// Select the original pending write and recheck every condition that authorizes this answer.
    async fn checked_pending_answer(
        &mut self,
        selected: &SharedRecord,
        kind: Kind,
    ) -> Result<(PendingAllowanceRecord, [u8; 32], (Vec<Condition>, OpKind))> {
        // An acceptance opens an Allowance on the proposal, and takes no divergent record. A
        // rejection or a withdrawal closes it, also over one its user has confirmed.
        let accepting = kind == Kind::AllowanceAcceptance;
        let (chosen, target) = if accepting {
            self.selected_pending(selected)?
        } else {
            self.confirmed_pending(selected).await?
        };
        let id = chosen.allowance_id();
        let peer = chosen.counterparty();
        let condition = self.app.record_condition(&selected.key).await?;
        let held = match self.app.read_record_fresh(&target).await? {
            RecordRead::Fresh(held) => held,
            read => return Err(unverified(&read)),
        };
        let (pending, _) = if accepting {
            self.selected_pending(&held)?
        } else {
            self.confirmed_pending(&held).await?
        };
        if held.content != selected.content
            || self.app.record_condition(&held.key).await? != condition
        {
            return Err(not_current());
        }
        let permanent = allowance_target(peer, id);
        self.absent_record(&permanent).await?;
        let permanent_key = self.app.record_key(&permanent)?;
        self.refresh_own()?;
        self.require_allowance_send(kind)?;
        if pending.conflicted().is_some()
            || self
                .competing_proposal_owed(&pending, &selected.key, &permanent_key)
                .await?
            || self.conflict_kept(&permanent_key).await?
            || self
                .local_get::<super::PendingConflict>(&key::pending_conflict(&selected.key))
                .await?
                .is_some()
        {
            return Err(Refusal::AllowanceConflicted.into());
        }
        if self.allowance_stopped(&permanent_key).await? {
            return Err(Refusal::AllowanceEnded.into());
        }
        let p = pending.proposal();
        if (kind == Kind::AllowanceEnd) != (p.sender() == self.identity()) {
            return Err(Refusal::Usage(
                "only the proposer withdraws a pending Allowance and only its recipient answers it"
                    .into(),
            )
            .into());
        }
        if kind != Kind::AllowanceEnd {
            self.refuse_while_sends_held(peer).await?;
        }
        let mut conditions = vec![condition];
        if accepting {
            self.refuse_while_paused(&[selected.key]).await?;
        } else {
            conditions.push(absent(permanent_key));
        }
        // The same guarded write serves a fresh decision and its exact signed retry.
        let delete = self.app.record_op(&target, None, conditions).await?;
        Ok((pending, permanent_key, delete))
    }

    async fn answer_writes(
        &mut self,
        pending: &PendingAllowanceRecord,
        reply: &StoredMessage,
        delete: application::RecordWrite,
    ) -> Result<Vec<application::RecordWrite>> {
        let mut operations = Vec::new();
        if reply.body().kind() == Kind::AllowanceAcceptance {
            let p = pending.proposal();
            let peer = pending.counterparty();
            let id = pending.allowance_id();
            let ledger = match self.acceptance(p, reply, peer, id).await? {
                Acceptance::Eligible { ledger } => ledger,
                Acceptance::BeforeLoss => {
                    // A proposal from before the Allower's provider loss is never accepted:
                    // only a new proposal goes on (Paykit spec 7.3, 8.3).
                    return Err(Refusal::AllowanceEnded.into());
                }
                Acceptance::MissingExecutionScope => {
                    return Err(Refusal::ScopeMissing("paykit_allowance_execute".into()).into());
                }
                Acceptance::Unconfirmed => return Err(not_current()),
                Acceptance::LedgerUnverified(error) => return Err(error),
            };
            operations = self
                .acceptance_records(p, reply, peer, id, ledger)
                .await?
                .ok_or_else(not_current)?;
        }
        operations.push(delete);
        Ok(operations)
    }

    /// Only the identical generated withdrawal may resume an already prepared decision.
    pub(super) async fn withdraw_fenced_pending(
        &mut self,
        selected: &SharedRecord,
        record: &[u8; 32],
        acceptance: &StoredMessage,
        original: super::original::LiveOriginal,
    ) -> Result<bool> {
        let kept = self.prepared_answers(record).await?;
        let id = match kept.as_slice() {
            [] => Some(
                Box::pin(self.answer_pending(
                    selected,
                    Kind::AllowanceEnd,
                    None,
                    Some((acceptance, original)),
                ))
                .await?,
            ),
            [one] if one.intent.fenced_reply(&self.identity())? == Some(acceptance.hash()) => {
                Box::pin(self.resume_pending_answer(
                    record,
                    Kind::AllowanceEnd,
                    None,
                    Initiator::Automatic,
                ))
                .await?
            }
            _ => None,
        };
        let Some(id) = id else {
            return Ok(false);
        };
        let Some(origin) = self.local_get::<EndOrigin>(&key::end_origin(&id)).await? else {
            return Ok(false);
        };
        Ok(self
            .local_get::<AppliedReply>(&key::applied_reply(&origin.message_hash))
            .await?
            .is_some())
    }

    /// Open only the current pending value at the user's selected key, followed by its
    /// permanent record. The cached value supplies the natural key for the first read.
    pub(super) async fn answer_pending(
        &mut self,
        selected: &SharedRecord,
        kind: Kind,
        execution: Option<crate::UserConfirmed>,
        fenced: Option<(&StoredMessage, super::original::LiveOriginal)>,
    ) -> Result<String> {
        let (pending, permanent_key, mut delete) =
            on_heap(|| self.checked_pending_answer(selected, kind)).await?;
        if let Some((_, original)) = &fenced {
            original.bind_deletion(&mut delete)?;
        }
        let p = pending.proposal();
        let peer = pending.counterparty();
        let id = pending.allowance_id();
        if kind == Kind::AllowanceAcceptance {
            let Body::AllowanceProposal(proposal) = p.body() else {
                return Err(PaykitError::corrupt());
            };
            if proposal.proposer_role == ProposerRole::Allowee {
                self.require_payer_choice(execution.as_ref())?;
            } else if execution.is_some() {
                return Err(
                    Refusal::Usage("only the payer can approve automatic payment".into()).into(),
                );
            }
        }
        let body = AllowanceReply {
            allowance_id: id.clone(),
            executor_app_id: None,
        }
        .to_body(kind)?;
        let reply = self.sign(*peer, kind, vec![p.hash()], body)?;
        let q = self.own_copy(&reply)?;
        let mut operations = on_heap(|| self.answer_writes(&pending, &q, delete)).await?;
        let mut prepare = state::Tx::default();
        on_heap(|| {
            self.keep_original_selection(
                selected,
                p,
                &q,
                &mut operations,
                execution.is_some(),
                &mut prepare,
            )
        })
        .await?;
        let intent =
            self.prepared_reply(selected, &q, &operations, fenced.as_ref().map(|f| f.0))?;
        let application = intent.application;
        let source = intent.source;
        let intent_key = key::pending_reply(&permanent_key, &q.hash(), &application);
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
        for operation in operations {
            batch = batch.entry(operation);
        }
        let msg_id = reply.msg_id().to_owned();
        prepare.put(&intent_key, &intent)?;
        let is_fenced = fenced.is_some();
        if let Some((acceptance, create)) = fenced {
            on_heap(|| {
                self.prepare_loss_settlement(
                    &permanent_key,
                    create,
                    acceptance,
                    &q,
                    application,
                    &mut prepare,
                )
            })
            .await?;
        }
        if kind == Kind::AllowanceEnd {
            prepare.put(
                &key::end_origin(&msg_id),
                &EndOrigin::of(
                    permanent_key,
                    p,
                    None,
                    &q,
                    if is_fenced {
                        EndCause::ProviderLoss
                    } else {
                        EndCause::User
                    },
                )?,
            )?;
        }
        self.begin_write()?;
        self.local_commit(prepare).await?;
        let batch = if is_fenced { batch } else { batch.queue(reply) };
        match on_heap(|| self.submit(batch)).await {
            Ok(submitted) => {
                if is_fenced {
                    let intent = self
                        .local_get::<PreparedPendingReply>(&intent_key)
                        .await?
                        .ok_or_else(PaykitError::corrupt)?;
                    let at = intent_key
                        .strip_prefix(key::PENDING_REPLIES)
                        .ok_or_else(PaykitError::corrupt)?;
                    Box::pin(
                        self.recover_pending_applications(vec![(at.to_owned(), intent)], false),
                    )
                    .await?;
                } else if kind == Kind::AllowanceAcceptance {
                    on_heap(|| self.recover_pending_replies()).await?;
                } else {
                    let [proof] = submitted.proofs.as_slice() else {
                        return Err(PaykitError::corrupt());
                    };
                    let at = proof
                        .record_revision()
                        .map_err(|_| PaykitError::corrupt())?;
                    let mut writes = state::Tx::default();
                    writes.put(
                        &key::applied_reply(&q.hash()),
                        &AppliedReply::new(&q, RecordVersion::new(at.generation, at.seq)),
                    )?;
                    for row in self.settled_rows(&permanent_key, &q, Some(source)).await? {
                        writes.delete(&row);
                    }
                    self.local_commit(writes).await?;
                }
                if !is_fenced {
                    on_heap(|| self.delivered(&msg_id, Initiator::User)).await;
                }
            }
            Err(error) if error.kept_batch().is_some() => (),
            Err(error) => {
                // An earlier batch can fail before this one is signed. These local
                // refusals likewise mean it was never kept or sent. An unreadable
                // store leaves its outcome unknown, so the original stays prepared.
                // An acceptance also owns the exact sealed opening and its prior user
                // choice. A later retry must always return to that signed answer.
                if kind != Kind::AllowanceAcceptance
                    && !is_fenced
                    && (matches!(error, AppError::Ahead { .. } | AppError::Refused(_))
                        || error.code() == Some(pubky_dispatch_core::http::ErrorCode::Conflict))
                {
                    self.local_delete(&intent_key).await?;
                }
                return Err(error.into());
            }
        }
        Ok(msg_id)
    }

    /// Admit the signed original only after the read establishes this counterparty's
    /// incoming count. A record retained by another wallet keeps its ordinary
    /// competing-proposal rule (Paykit spec 8.3.1).
    pub(super) async fn place_incoming_proposal(
        &mut self,
        message: &super::StoredMessage,
        evidence: &KeptMessage,
        stored_id: Option<u64>,
        report: Option<&pubky_dispatch_client::app::ReceiveReport>,
    ) -> Result<Option<Placed>> {
        // While the client keeps a batch of this proposal's write, which may still land, it
        // is neither written again, which would keep another batch behind it, nor given up
        // (Paykit spec 8.1, Stored entries, Kept batch).
        if self.held_write_kept(message).await? {
            return Ok(Some(Placed::Waits));
        }
        let own = self.identity();
        let peer = message.sender();
        let id = super::named_allowance(message.body()).ok_or_else(PaykitError::corrupt)?;
        let pending = allowance_record_target(Collection::AllowanceProposals, &peer, id);
        let permanent = allowance_target(&peer, id);
        let p_key = self.app.record_key(&pending)?;
        let a_key = self.app.record_key(&permanent)?;
        let p_read = self.app.read_record_fresh(&pending).await?;
        let a_read = self.app.read_record_fresh(&permanent).await?;
        let (Some(p), Some(a)) = (
            super::delivery::current(&pending, &p_key, &p_read, true),
            super::delivery::current(&permanent, &a_key, &a_read, false),
        ) else {
            return Ok(Some(Placed::Waits));
        };
        if a.is_some() {
            return Ok(p.is_some().then_some(Placed::Waits));
        }
        let original = message.message().msg_id.as_str();
        let mut effects = state::Tx::default();
        let held = if let Some(stored_id) = stored_id {
            let note_key = key::stored_note(&peer, original);
            let Some(mut note) = self.local_get::<StoredNote>(&note_key).await? else {
                return Ok(Some(Placed::Done));
            };
            if note.placed || note.stored_id != stored_id {
                return Ok(Some(Placed::Done));
            }
            note.placed = true;
            effects.put(&note_key, &note)?;
            note.message
        } else {
            let kept_key = key::kept_reply(&peer, &a_key, original);
            let Some(held) = self.local_get::<KeptMessage>(&kept_key).await? else {
                return Ok(Some(Placed::Done));
            };
            effects.delete(&kept_key);
            held
        };
        let position = evidence.position().ok_or_else(PaykitError::corrupt)?;
        if held.position() != Some(position) || held.stored(&own)?.hash() != message.hash() {
            return Ok(Some(Placed::Waits));
        }
        if let Some(end) = self
            .local_get::<super::PendingRetirement>(&key::pending_retirement(&p_key))
            .await?
        {
            match end.compare(held.pending_source, Some(position), |a, b| {
                self.app.received_order(a, b)
            }) {
                Some(std::cmp::Ordering::Greater) => (),
                Some(std::cmp::Ordering::Less) => return Ok(Some(Placed::Done)),
                _ => return Ok(Some(Placed::Waits)),
            }
        }
        if p.is_some() {
            return self.place_received_second(message, &held, stored_id).await;
        }
        let retained_delete = match &p_read {
            RecordRead::Fresh(record)
            | RecordRead::Kept {
                record: Some(record),
                ..
            } => Some(record),
            _ => None,
        };
        if let Some(deleted) = retained_delete {
            let delete_at = pubky_dispatch_client::app::FeedPosition {
                generation: deleted.version.generation,
                seq: deleted.version.version,
            };
            match self.app.received_order(position, delete_at) {
                Some(std::cmp::Ordering::Greater) => (),
                Some(std::cmp::Ordering::Less) => return Ok(Some(Placed::Done)),
                _ => return Ok(Some(Placed::Waits)),
            }
        }
        // A proposal first received over a live original is owed for that
        // lifetime. Its absence from a new installation cannot admit it again.
        if held.pending_source.is_some() {
            return Ok(Some(Placed::Waits));
        }
        let mut counted = self.pending_count(report, &peer, false).await?;
        if counted.as_ref().is_ok_and(|count| *count >= LIMIT) {
            self.place_withdrawals(&peer).await?;
            counted = self.pending_count(report, &peer, false).await?;
        }
        let Ok(count) = counted else {
            return Ok(Some(Placed::Waits));
        };
        if count >= LIMIT {
            let at = key::message_notice(&peer, original);
            if self.kept_notice(&at).await?.is_none() {
                let notice = crate::stored::given_up_notice(
                    message,
                    self.service_time().unwrap_or_default(),
                    crate::notices::GivenUpOrigin::KeptReply,
                );
                effects.put(&at, &notice)?;
            }
            self.local_commit(effects).await?;
            return Ok(Some(Placed::Done));
        }
        if self
            .app
            .scope_key(self.app.data_epoch(), &pending.collection.policy.read_scope)
            .is_none()
        {
            return Ok(Some(Placed::Not));
        }
        let record = PendingAllowanceRecord::new(&own, message.clone())?;
        let mut conditions = vec![absent(a_key)];
        if retained_delete.is_some() {
            conditions.push(self.app.record_condition(&p_key).await?);
        }
        let put = self
            .app
            .record_op(&pending, Some(&record.to_json()?), conditions)
            .await?;
        if retained_delete.is_none() && !is_create(&put.1) {
            return Ok(Some(Placed::Waits));
        }
        // A withdrawal may already be in the inbox when its proposal is first placed.
        // Carry the exact prepared operation on that withdrawal only if the create applies.
        for (_, mut stop) in self
            .local_scan::<KeptMessage>(&key::allowance_ends(&a_key))
            .await?
        {
            let end = stop.stored(&own)?;
            if end.sender() == peer
                && end.message().refs.as_slice() == [message.hash()]
                && stop.position().is_some_and(|at| {
                    self.app.received_order(position, at) == Some(std::cmp::Ordering::Less)
                })
            {
                stop.pending_create = Some(crate::records::PendingCreate {
                    proposal_at: position,
                    operation: application::prepared_member(
                        own,
                        self.app_id(),
                        self.app.own_identity().generation(),
                        1,
                        &put.0,
                        &put.1,
                    )?,
                });
                effects.put(&key::allowance_end(&a_key, &end.message().msg_id), &stop)?;
            }
        }
        // The client names the batch it keeps of this write at the proposal's marker
        // (`crate::stored::holding`), so its give-up waits on it.
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .entry(put)
            .locals(effects.into_writes());
        Ok(Some(submitted(self.submit_holding(batch, message).await)?))
    }

    /// A received withdrawal closes only the pending write to which it applies.
    pub(super) async fn remove_withdrawn_proposal(
        &mut self,
        reply: &super::StoredMessage,
        evidence: &KeptMessage,
        kept_key: &str,
    ) -> Result<Option<Placed>> {
        let peer = reply.sender();
        let id = super::named_allowance(reply.body()).ok_or_else(PaykitError::corrupt)?;
        let target = allowance_record_target(Collection::AllowanceProposals, &peer, id);
        let permanent = allowance_target(&peer, id);
        let key = self.app.record_key(&target)?;
        let permanent_key = self.app.record_key(&permanent)?;
        let p_read = self.app.read_record_fresh(&target).await?;
        let a_read = self.app.read_record_fresh(&permanent).await?;
        let (Some(p), Some(a)) = (
            super::delivery::current(&target, &key, &p_read, true),
            super::delivery::current(&permanent, &permanent_key, &a_read, false),
        ) else {
            return Ok(Some(Placed::Waits));
        };
        if a.is_some() || p.is_none() {
            return Ok((a.is_some() && p.is_some()).then_some(Placed::Waits));
        }
        let RecordRead::Fresh(selected) = &p_read else {
            return Ok(Some(Placed::Waits));
        };
        let (proposal, _) = self.selected_pending(selected)?;
        let original = proposal.proposal();
        if proposal.counterparty() != &peer
            || proposal.allowance_id() != id
            || reply.message().refs.as_slice() != [original.hash()]
        {
            return Ok(Some(Placed::Done));
        }
        let Some(held) = self.local_get::<KeptMessage>(kept_key).await? else {
            return Ok(Some(Placed::Done));
        };
        if held.stored(&self.identity())?.hash() != reply.hash()
            || held.position() != evidence.position()
        {
            return Ok(Some(Placed::Waits));
        }
        if reply.body().kind() != Kind::AllowanceEnd
            || original.sender() != peer
            || proposal.conflicted().is_some()
        {
            return Ok(Some(Placed::Done));
        }
        if self
            .competing_proposal_owed(&proposal, &key, &permanent_key)
            .await?
        {
            return Ok(Some(Placed::Waits));
        }
        let current = self.app.record_condition(&key).await?;
        if let Some(end) = self
            .local_get::<super::PendingRetirement>(&key::pending_retirement(&key))
            .await?
        {
            match end.compare(evidence.pending_source, evidence.position(), |a, b| {
                self.app.received_order(a, b)
            }) {
                Some(std::cmp::Ordering::Less) => return Ok(Some(Placed::Done)),
                Some(std::cmp::Ordering::Greater) => (),
                _ => return Ok(Some(Placed::Waits)),
            }
        }
        let Some(position) = evidence.position() else {
            return Ok(Some(Placed::Waits));
        };
        if !super::replies::precedes_reply(selected.version, position, |a, b| {
            self.app.received_order(a, b)
        }) {
            let Some(create) = &held.pending_create else {
                return Ok(Some(Placed::Waits));
            };
            if self.app.received_order(create.proposal_at, position)
                != Some(std::cmp::Ordering::Less)
            {
                return Ok(Some(Placed::Waits));
            }
            let confirmed = self.confirmed_pending_applications().await?;
            let created_version = confirmed
                .pending_creates
                .get(&(key, create.operation))
                .map(|(version, _)| *version)
                .or_else(|| {
                    confirmed
                        .reopened_creates
                        .get(&(key, create.operation))
                        .copied()
                });
            if created_version.is_none_or(|version| {
                version != selected.version
                    || !super::delivery::deletion_continues(
                        version.generation,
                        self.app.own_identity().body().recovery_from,
                    )
            }) {
                return Ok(Some(Placed::Waits));
            }
        }
        if self
            .local_get::<super::PendingConflict>(&key::pending_conflict(&key))
            .await?
            .is_some()
        {
            return Ok(Some(Placed::Done));
        }
        let delete = self
            .app
            .record_op(&target, None, vec![current, absent(permanent_key)])
            .await?;
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .entry(delete)
            .local(LocalWrite::Delete {
                key: kept_key.as_bytes().to_vec(),
            });
        Ok(Some(submitted(self.submit(batch).await)?))
    }

    /// Discard a conflicted pending proposal or one received from a blocked counterparty.
    /// This removes exactly the selected pending write and sends no message (Paykit spec 8.3.1).
    ///
    /// # Errors
    ///
    /// A changed proposal or an uncertain read leaves the pending record in place.
    pub async fn discard_pending_allowance(&mut self, record: &[u8; 32]) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        self.first_read_before_writing().await?;
        self.refresh_own()?;
        self.require_allowance()?;
        self.records_known().await?;
        let (selected, target) = Box::pin(self.pending_by_allowance_key(record))
            .await?
            .ok_or(Refusal::NotFound)?;
        let condition = self.app.record_condition(&selected.key).await?;
        let held = match self.app.read_record_fresh(&target).await? {
            RecordRead::Fresh(held) => held,
            read => return Err(unverified(&read)),
        };
        let (current, _) = self.confirmed_pending(&held).await?;
        if held.content != selected.content
            || self.app.record_condition(&held.key).await? != condition
        {
            return Err(not_current());
        }
        let peer = current.counterparty();
        self.absent_record(&allowance_target(peer, current.allowance_id()))
            .await?;
        let stop = self
            .local_get::<PendingConflict>(&key::pending_conflict(&held.key))
            .await?;
        let local_conflict = stop
            .as_ref()
            .map(|s| s.stops(&self.identity(), &current))
            .transpose()?
            .unwrap_or(false);
        if current.conflicted().is_none()
            && !local_conflict
            && !self
                .may_discard_with_evidence(&target, &held, &current)
                .await?
            && (current.proposal().sender() != *peer || !self.denied(peer).await?)
        {
            return Err(Refusal::Usage("only a conflicted proposal or a blocked counterparty's received proposal may be discarded".into()).into());
        }
        let conditions = vec![
            condition,
            Condition::RecordVersion {
                key: *record,
                version: RecordVersion::NONE,
            },
        ];
        let delete = self.app.record_op(&target, None, conditions).await?;
        self.submit(OpBatch::for_protocol(crate::protocol::BACKUP_NAME).entry(delete))
            .await?;
        Ok(())
    }
}

/// Whether the record can't be used until it is written again: the app read its current write
/// and refused it, as one whose value doesn't open with its key or isn't of this record. An
/// older value held under it shows nothing of that write. A write the app didn't take on the
/// service's word only is read again, but its own one that it refused is marked so too.
pub(super) fn never_opens(held: &SharedRecord) -> bool {
    use pubky_dispatch_client::app::Unopened;
    let sealed_wrong = held.content == RecordContent::Unreadable(Unopened::DoesNotOpen);
    held.flagged || (sealed_wrong && !held.not_taken)
}

/// Whether an Allowance record that binds to no Allowance can't be used until it is written
/// again ([`never_opens`]): so is one whose current value opens. A newer write the app didn't
/// take yet may still bind.
pub(super) fn never_binds(held: &SharedRecord) -> bool {
    never_opens(held) || (held.content.value().is_some() && !held.not_taken)
}

/// Whether the record's current value needs nothing but its scope key to be read: the app
/// took the write, with nothing in doubt about it, and its value is sealed under a key the
/// app doesn't hold yet. A newer write the client follows without taking it, or one it
/// flagged, leaves the member unverified for another reason, and the value held under it
/// is an older one: the signer's key wouldn't settle that, a later read does.
fn solely_awaits_key(held: &SharedRecord) -> bool {
    crate::hold::awaits_key(&held.content) && !held.divergent && undisputed(held)
}

/// Whether nothing but its divergence leaves the record's current write unverified: the app
/// took it, holds its value or its delete, and has nothing in doubt about it.
fn solely_divergent(held: &SharedRecord) -> bool {
    held.divergent && !matches!(held.content, RecordContent::Unreadable(_)) && undisputed(held)
}

/// Whether the app took the write it holds, whatever its content and view.
fn undisputed(held: &SharedRecord) -> bool {
    held.authenticated
        && !held.doubtful
        && !held.flagged
        && !held.not_taken
        && !held.different_write_at_held_version
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_client::app::{RecordContent, SharedRecord, Unopened};

    use super::*;

    /// A pending record whose value waits for its scope key.
    fn sealed_record() -> SharedRecord {
        SharedRecord {
            deleted: false,
            key: [4; 32],
            collection: Collection::AllowanceProposals.name().into(),
            policy: Collection::AllowanceProposals.fixed_policy(),
            version: pubky_dispatch_core::ops::RecordVersion::new(1, 2),
            authenticated: true,
            writer: [1; 16],
            written_at_ms: Some(10),
            content: RecordContent::Unreadable(Unopened::KeyNotHeld { data_epoch: 2 }),
            doubtful: false,
            flagged: false,
            not_taken: false,
            may_be_deleted: false,
            deleted_as_held: false,
            different_write_at_held_version: false,
            divergent: false,
        }
    }

    #[test]
    fn test_pending_record_under_another_policy_is_not_left_out() {
        let sealed = sealed_record();
        let unread = SharedRecord {
            content: RecordContent::Value(b"{}".to_vec()),
            ..sealed.clone()
        };
        let mut policy = sealed.policy.clone();
        policy.write_scopes.push("another_scope".into());
        for (record, own) in [(sealed, (0, true)), (unread, (1, false))] {
            let mut noted = PendingViews::default();
            noted.leave_out(&record);
            assert_eq!((noted.left_out, noted.awaits_key), own);
            let mut noted = PendingViews::default();
            noted.leave_out(&SharedRecord {
                policy: policy.clone(),
                ..record
            });
            assert_eq!((noted.left_out, noted.awaits_key), (0, false));
        }
    }

    #[test]
    fn test_record_a_later_read_may_show_is_not_out_until_written_again() {
        use Unopened::{DoesNotOpen, KeyNotHeld, Refused};
        let value = || RecordContent::Value(b"{}".to_vec());
        let sealed = RecordContent::Unreadable(KeyNotHeld { data_epoch: 2 });
        let wrong = || RecordContent::Unreadable(DoesNotOpen);
        let refused = RecordContent::Unreadable(Refused);
        // Its content, `flagged` and `not_taken`, then whether it never opens and never binds.
        for (content, flagged, not_taken, expected) in [
            (sealed, false, false, (false, false)),
            (value(), false, false, (false, true)),
            (value(), false, true, (false, false)),
            (value(), true, false, (true, true)),
            (wrong(), true, false, (true, true)),
            (wrong(), false, true, (false, false)),
            (refused, true, true, (true, true)),
        ] {
            let held = SharedRecord {
                content,
                flagged,
                not_taken,
                ..sealed_record()
            };
            assert_eq!(
                (never_opens(&held), never_binds(&held)),
                expected,
                "{held:?}"
            );
        }
    }

    #[test]
    fn test_allowance_under_another_policy_waits_for_no_key() {
        let sealed = SharedRecord {
            collection: Collection::Allowances.name().into(),
            policy: Collection::Allowances.fixed_policy(),
            ..sealed_record()
        };
        assert!(super::super::waits_for_key(&sealed));
        let mut policy = sealed.policy.clone();
        policy.write_scopes.push("another_scope".into());
        assert!(!super::super::waits_for_key(&SharedRecord {
            policy,
            ..sealed
        }));
    }

    #[test]
    fn test_pending_awaits_its_key_only_when_the_current_write_needs_nothing_else() {
        let sealed = sealed_record();
        assert!(solely_awaits_key(&sealed));
        // A newer write the client follows without taking it, over that older sealed value:
        // the key wouldn't settle it.
        let followed = SharedRecord {
            not_taken: true,
            ..sealed.clone()
        };
        assert!(!solely_awaits_key(&followed));
        for unverified in [
            SharedRecord {
                flagged: true,
                ..sealed.clone()
            },
            SharedRecord {
                authenticated: false,
                ..sealed.clone()
            },
            SharedRecord {
                doubtful: true,
                ..sealed.clone()
            },
            SharedRecord {
                different_write_at_held_version: true,
                ..sealed.clone()
            },
            SharedRecord {
                divergent: true,
                ..sealed.clone()
            },
        ] {
            assert!(!solely_awaits_key(&unverified), "{unverified:?}");
        }
        // A value that opens awaits no key.
        let open = SharedRecord {
            content: RecordContent::Value(Vec::new()),
            ..sealed
        };
        assert!(!solely_awaits_key(&open));
    }
}
