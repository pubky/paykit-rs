//! The executor grant: the first one, conditioned on the original permanent ledger (Paykit
//! spec 8.3), and reading back one written again after a provider loss
//! ([`super::after_loss`]).

use paykit_lib::grant::{grant_fields, EXECUTOR_GRANT_LABEL};
use paykit_lib::records::{AllowanceRecord, GrantEntry, Origin};
use paykit_lib::{Body, ExecutorGrant};
use pubky_dispatch_client::app::{
    KeptBatchStatus, KeptOp, LocalWrite, OpBatch, RecordRead, RecordTarget, SharedRecord,
    UserConfirmed,
};
use pubky_dispatch_core::enc::hash;
use pubky_dispatch_core::ops::Condition;

use super::approval::ApprovedOpening;
use super::checkpoint::{ledger_target, ExecutorCheckpoint, ExecutorHistory, GrantEvidence};
use super::evidence::AppliedRecord;
use super::spend::{standing, Standing};
use crate::allowances::{allowance_target, Consent, ConsentEntry};
use crate::divergent::Pause;
use crate::state::{self, key, Tx};
use crate::{AllowanceRole, AllowanceStatus, Paykit, Refusal, Result};

/// The executor can't establish the original grant and ledger: as after a restore that
/// lost what verifies them, or a paused record, which no read alone mends.
pub(super) fn held() -> Refusal {
    Refusal::HeldForUser(crate::HeldForUserReason::AllowanceExecutionHeld(
        "the executor cannot establish the original Allowance grant and ledger",
    ))
}

/// The record `read` shows now. A read that says nothing of it now decides nothing: it is made
/// again later ([`crate::requests::unread`]). Any other leaves the executor [`held`].
fn shown_now(read: RecordRead) -> Result<SharedRecord> {
    match read {
        RecordRead::Fresh(record) => Ok(record),
        read => Err(crate::requests::unread_record(&read).unwrap_or_else(|| held().into())),
    }
}

impl Paykit {
    /// The current write at `target`, an Allowance's record or its ledger, read afresh, with
    /// what this app keeps of it.
    ///
    /// # Errors
    ///
    /// [`held`] where the Dispatch shows no record or one this app can't verify; a read that
    /// says nothing of the record now, to be made again later.
    pub(super) async fn current_executor_record(
        &mut self,
        target: &RecordTarget,
    ) -> Result<(AppliedRecord, KeptOp)> {
        let read = self.app.read_record_fresh(target).await?;
        self.executor_record_shown(target, read).await
    }

    /// What `read`, a fresh read of `target`, shows of it ([`Self::current_executor_record`]).
    pub(super) async fn executor_record_shown(
        &self,
        target: &RecordTarget,
        read: RecordRead,
    ) -> Result<(AppliedRecord, KeptOp)> {
        let record = shown_now(read)?;
        self.app
            .kept_record_op(&record.key)
            .await?
            .and_then(|op| Some((AppliedRecord::current(&self.app, target, &record, &op)?, op)))
            .ok_or_else(|| held().into())
    }

    /// The record at `target` as the last read of it left the copy held, with no request;
    /// `None` for one this app has no evidence of, or that isn't the Dispatch's current write
    /// ([`AppliedRecord::current`]).
    pub(super) async fn executor_record_as_read(
        &self,
        target: &RecordTarget,
    ) -> Result<Option<AppliedRecord>> {
        let key = self.app.record_key(target)?;
        let Some(held) = self.app.shared_record(&key).await? else {
            return Ok(None);
        };
        if self.record_gone(&key).await? {
            return Ok(None);
        }
        let kept = self.app.kept_record_op(&key).await?;
        Ok(kept.and_then(|op| AppliedRecord::current(&self.app, target, &held, &op)))
    }

    /// [`Self::current_executor_record`], with the position of the signed head the read was
    /// verified at (Dispatch wire 6.7, 7.4.9), and the local evidence gathered before the
    /// read: a write this app already holds is matched against it, so nothing is awaited
    /// after the Dispatch answers; only a write new to this app gathers it again. `None`
    /// where the Dispatch confirms the record absent, for the caller to judge.
    pub(super) async fn current_executor_record_at(
        &mut self,
        target: &RecordTarget,
    ) -> Result<
        Option<(
            AppliedRecord,
            KeptOp,
            pubky_dispatch_client::app::FeedPosition,
        )>,
    > {
        let key = self.app.record_key(target)?;
        let held_before = self.app.kept_record_op(&key).await?;
        let (read, head) = self.app.read_record_fresh_with_head(target).await?;
        let record = match read {
            RecordRead::Kept {
                reason: pubky_dispatch_client::app::KeptReason::NotFound,
                ..
            } => return Ok(None),
            read => shown_now(read)?,
        };
        let head = head.ok_or_else(held)?;
        let matched = |op: Option<KeptOp>| {
            op.and_then(|op| Some((AppliedRecord::current(&self.app, target, &record, &op)?, op)))
        };
        if let Some((applied, op)) = matched(held_before) {
            return Ok(Some((applied, op, head)));
        }
        let (applied, op) = matched(self.app.kept_record_op(&key).await?).ok_or_else(held)?;
        Ok(Some((applied, op, head)))
    }

    /// Complete this app's previously authorized first grant after the original reply,
    /// including after reopening, and record the consent once the grant has applied. A grant
    /// whose answer was lost is sent again first, so the host retries this call until it
    /// succeeds, with no read needed in between. An independent later hold requires its own
    /// confirmation. A repeated call requires the same app's current grant and the original
    /// or reconciled ledger.
    ///
    /// # Errors
    ///
    /// Where the Allowance stands first, as a payment under it gets it: for good
    /// [`Refusal::AllowanceEnded`], [`Refusal::AllowanceConflicted`], [`Refusal::Rejected`],
    /// [`Refusal::Usage`] or [`Refusal::NotAutomatic`]; [`Refusal::ScopeMissing`] until the
    /// signer renews this app's certificate with the scope; [`Refusal::AllowanceConfirmationNeeded`]
    /// when the user must confirm it again ([`Paykit::confirm_allowance_executor`]); and
    /// [`Refusal::NotNow`] when the original approval, its complete service application or
    /// current authority is unavailable, or the ledger cannot be reconciled yet.
    /// [`Refusal::DispatchUnavailable`] while a record the grant needs can't be read for now:
    /// the approval stays, and the host calls again later, with no new confirmation. Accessing
    /// the store or service can fail too.
    pub async fn resume_allowance_executor(&mut self, record: &[u8; 32]) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        Box::pin(self.apply_executor_grant(record, None)).await
    }

    /// Confirm this app's previously approved execution again after a consent hold.
    /// The host shows the counterparty, terms and executor. An earlier approval of
    /// automatic execution by this app is required (Paykit spec 8.3). An Allowance granted
    /// before a provider loss is resumed by [`Paykit::confirm_allowance_resume`] instead,
    /// which covers this confirmation too, and is refused here with
    /// [`crate::HeldForUserReason::AllowanceNotResumedAfterRestore`] until then.
    /// This app can renew held consent against its own already incorporated ledger. A later
    /// ledger needs verified usage: the payer's complete wallet history, or, for an executor
    /// never restored, its own method's lookups; a restored executor needs the complete
    /// history (Paykit spec 8.3, Own lookups outside a restore).
    ///
    /// # Errors
    ///
    /// Where the Allowance stands, as [`Paykit::resume_allowance_executor`] says. The
    /// confirmation is the user's for `hold`, the Allowance and the hold in force when it was
    /// shown ([`crate::AllowanceView::hold`], [`Refusal::AllowanceConfirmationNeeded`]): once
    /// a newer restore, `missed` item or provider loss has set another hold, before this call
    /// or during its
    /// read, it is refused with [`Refusal::AllowanceConfirmationNeeded`] naming the hold in
    /// force now, nothing is written, and the host asks the user again. It can still refuse
    /// with [`Refusal::NotNow`] when the original ledger or grant result can't be established
    /// yet, for example while the payment method's history is incomplete after a restore, or
    /// another app changed either record, and with [`Refusal::DispatchUnavailable`] while a
    /// record it needs can't be read for now: the host keeps the user's confirmation with
    /// `hold` and calls again with it later. The service or store can fail too.
    pub async fn confirm_allowance_executor(
        &mut self,
        hold: &crate::AllowanceHold,
        _confirmed: UserConfirmed,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        Box::pin(self.apply_executor_grant(&hold.record(), Some(hold))).await
    }

    /// What refuses the executor's confirmation from local state alone, before anything is
    /// read: a missing scope, or the payer pass a restore owes. A resume offer that also
    /// confirms the Allowance is checked by it before it is offered and again before the
    /// resume is kept, so none of these refuses that confirmation after the resume is kept
    /// (Paykit spec 8.3, Resuming on confirmation).
    pub(super) async fn grant_refused_before_reading(&self) -> Result<()> {
        if !self.holds("paykit_allowance") {
            return Err(Refusal::ScopeMissing("paykit_allowance".into()).into());
        }
        if !self.holds("paykit_allowance_execute") {
            return Err(Refusal::ScopeMissing("paykit_allowance_execute".into()).into());
        }
        self.refuse_while_payer_pass_owed().await
    }

    pub(super) async fn apply_executor_grant(
        &mut self,
        record: &[u8; 32],
        confirmed: Option<&crate::AllowanceHold>,
    ) -> Result<()> {
        self.refresh_own()?;
        Box::pin(self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        self.grant_refused_before_reading().await?;
        // An Allowance already known to have stopped for good refuses so first, kept grant or
        // not: nothing sent again changes it.
        let shown = Box::pin(self.allowance_inner(record)).await?;
        let consent = Box::pin(self.consent_state(record)).await?;
        if let Standing::Final(refusal) = standing(self, &shown, consent) {
            return Err(refusal.into());
        }
        // A first grant whose answer was lost lands next: until its batch is sent, nothing
        // more is decided, and once it applied, its consent is this call's to write.
        Box::pin(self.land_kept_grant(record)).await?;
        // Where the Allowance stands decides then, by the classification a payment under it
        // follows: the user is asked to confirm only where confirming lifts the refusal.
        let shown = Box::pin(self.allowance_inner(record)).await?;
        let consent = Box::pin(self.consent_state(record)).await?;
        let standing = standing(self, &shown, consent);
        match standing {
            Standing::Final(refusal) => return Err(refusal.into()),
            Standing::Temporary(refusal) => return Err(refusal.into()),
            Standing::Confirm | Standing::Payable | Standing::NotTakenUp => {}
        }
        // The user's confirmation counts only under the hold it was given for: a restore or a
        // `missed` item since, the read just made included, sets a hold the user hasn't seen
        // (Paykit spec 7.2, 8.3). Checked after the last read, before anything is written.
        if confirmed.is_some_and(|given| *given != shown.hold)
            || (standing == Standing::Confirm && confirmed.is_none())
        {
            return Err(Refusal::AllowanceConfirmationNeeded { hold: shown.hold }.into());
        }
        let opening = Box::pin(self.approved_opening(record))
            .await?
            .ok_or_else(held)?;
        let key = key::executor_checkpoint(record);
        if let Some(history) = self.local_get::<ExecutorHistory>(&key).await? {
            let checkpoint = history
                .selected(&self.app, record, &opening)
                .ok_or_else(held)?;
            let checkpoint = self
                .finish_executor_grant(record, checkpoint, &opening)
                .await?;
            // Another copy of this app was resumed after the loss: this one's state ended.
            if checkpoint.lost(&self.app) {
                return Err(super::not_resumed().into());
            }
            let accepted = checkpoint
                .accepted(&self.app, record, &opening)
                .ok_or_else(held)?;
            let view = Box::pin(self.allowance_inner(record)).await?;
            let allow = allowance_target(&view.counterparty, &view.allowance_id);
            let (fresh, _) = self.current_executor_record(&allow).await?;
            let ledger = ledger_target(&view.counterparty, &view.allowance_id);
            let (current_ledger, _) = self.current_executor_record(&ledger).await?;
            Box::pin(self.still_standing(record)).await?;
            let original_ledger = current_ledger.revision == opening.ledger.revision
                && accepted.application.revision == opening.ledger.revision;
            if fresh.revision != accepted.grant.revision
                || view.status != AllowanceStatus::Accepted
                || view.blocked != Some(false)
                || self
                    .local_get::<bool>(key::MISSED_CONSENTS)
                    .await?
                    .is_some()
            {
                return Err(held().into());
            }
            // Every check runs before anything is written, so a refused call leaves no
            // approval and no consent behind. The consent kept already stays as it is; with
            // none, the grant applied before its consent was written, and only the user's
            // approval under the current hold, or a confirmation now, consents.
            let kept = self
                .local_get::<ConsentEntry>(&key::consent(record))
                .await?;
            let consent = match kept.clone() {
                Some(entry) => entry,
                None if confirmed.is_some() || self.execution_approved(record).await? => {
                    ConsentEntry::new(
                        view.counterparty,
                        &view.allowance_id,
                        Consent::Held {
                            confirm_again: false,
                        },
                    )
                }
                None => return Err(held().into()),
            };
            if !matches!(consent.consent, Consent::Held { .. }) {
                return Err(held().into());
            }
            // A missed inbox entry can hold an already handed off attempt. The user can
            // renew its consent against the exact ledger this installation incorporated.
            // Every new reservation still needs verified usage: the method's complete history,
            // or, for an executor never restored, its own lookups (Paykit spec 8.3).
            let renews_known_consent = matches!(
                consent.consent,
                Consent::Held {
                    confirm_again: true
                }
            ) && confirmed.is_some()
                && !checkpoint.restored
                && current_ledger.revision == accepted.application.revision;
            if !original_ledger
                && !renews_known_consent
                && Box::pin(self.reconcile_allowance(record)).await?.is_none()
            {
                return Err(held().into());
            }
            let again = matches!(
                consent.consent,
                Consent::Held {
                    confirm_again: true
                }
            );
            if again && confirmed.is_none() {
                return Err(held().into());
            }
            // The approval and the consent are written together, in one local commit.
            let mut tx = Tx::default();
            if confirmed.is_some() {
                let hold = self.current_hold().await?;
                tx.put(&key::execution_approval(record, hold.as_ref()), &true)?;
            }
            if kept.is_none() || again {
                tx.put(
                    &key::consent(record),
                    &consent.with(Consent::Held {
                        confirm_again: false,
                    }),
                )?;
            }
            return self.local_commit(tx).await;
        }
        if self
            .local_get::<bool>(key::MISSED_CONSENTS)
            .await?
            .is_some()
            || self
                .local_get::<ConsentEntry>(&key::consent(record))
                .await?
                .is_some_and(|c| match c.consent {
                    Consent::Removed { .. } => true,
                    Consent::Held { confirm_again } => confirm_again && confirmed.is_none(),
                })
        {
            return Err(held().into());
        }
        // A first grant goes on the user's approval only under the hold it was given under:
        // after a restore that isn't clean or a `missed` item, every Allowance is held until
        // the user confirms it again (Paykit spec 7.2, 8.3). A confirmation now is that, and
        // is written only once every check below has passed.
        if confirmed.is_none() && !self.execution_approved(record).await? {
            return Err(held().into());
        }
        let view = Box::pin(self.allowance_inner(record)).await?;
        if view.role != Some(AllowanceRole::Allower)
            || view.status != AllowanceStatus::Accepted
            || view.blocked != Some(false)
        {
            return Err(held().into());
        }
        let allow = allowance_target(&view.counterparty, &view.allowance_id);
        let led = ledger_target(&view.counterparty, &view.allowance_id);
        let ledger_key = self.app.record_key(&led)?;
        let (a, _) = self.current_executor_record(&allow).await?;
        let (l, _) = self.current_executor_record(&led).await?;
        Box::pin(self.still_standing(record)).await?;
        let pending = Box::pin(self.pending_condition_for_executor(
            &view.counterparty,
            &view.allowance_id,
            opening.deletion,
            &opening.deletion_write,
        ))
        .await?
        .ok_or_else(held)?;
        if a.revision != opening.permanent.revision
            || l.revision != opening.ledger.revision
            || self
                .pauses_at(&[*record, ledger_key])
                .await?
                .into_iter()
                .any(Pause::blocks_automatic)
        {
            return Err(held().into());
        }
        let own = self.identity();
        let mut next = AllowanceRecord::bind(&a.value, &own, self.app.naming_key(), record)?;
        let Body::AllowanceProposal(proposal) = next.proposal.body() else {
            return Err(held().into());
        };
        if !next.grants.is_empty()
            || next.grant.is_some()
            || next.end.is_some()
            || next.conflicted.is_some()
            || !super::in_grant_history(
                proposal.allower_generation,
                self.app.own_identity().generation(),
                self.app.own_identity().body().recovery_from,
            )
        {
            return Err(held().into());
        }
        let terms_hash = next.terms_hash().ok_or_else(held)?;
        let generation = self.app.own_identity().generation();
        let fields = grant_fields(
            &own,
            &view.counterparty,
            &view.allowance_id,
            &terms_hash,
            generation,
            a.version(),
        );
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
            built_on: a.version(),
            grant: grant.clone(),
            origin: Origin::default(),
        });
        next.grant = Some(grant);
        let value = next.to_json()?;
        let conditions = vec![
            Condition::RecordCurrent {
                key: *record,
                revision: a.revision,
                deleted: false,
            },
            Condition::RecordCurrent {
                key: ledger_key,
                revision: l.revision,
                deleted: false,
            },
            pending,
        ];
        let op = self.app.record_op(&allow, Some(&value), conditions).await?;
        let checkpoint = ExecutorCheckpoint {
            restored: false,
            counterparty: view.counterparty,
            allowance_id: view.allowance_id.as_str().into(),
            later: None,
            signers: Default::default(),
            resumed: None,
            same_executor: false,
            grant: GrantEvidence::AwaitingProof {
                value_hash: hash(&value),
            },
        };
        // The consent isn't in the batch: one kept and applied later could bring an Allowance
        // back over a removal, a newer decision or a newer hold. It is written only by
        // `promote_consent`, at once, once the grant applied.
        // Kept to send again, the batch leaves its ID at `gb/`, which it deletes when it
        // applies: a resume lands it first and never builds a second grant over it.
        // The user's approval goes with the batch, keyed by the hold it was given under: a
        // batch refused leaves none, and one kept lands it with the grant.
        let marker = key::grant_batch(record).into_bytes();
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .entry(op)
            .local(state::local_put(&key, &ExecutorHistory(vec![checkpoint]))?)
            .keep_id_at(marker.clone())
            .local(LocalWrite::Delete { key: marker });
        if confirmed.is_some() {
            let hold = self.current_hold().await?;
            batch = batch.local(state::local_put(
                &key::execution_approval(record, hold.as_ref()),
                &true,
            )?);
        }
        self.app.submit_batch(batch).await?;
        let applied = self
            .local_get::<ExecutorHistory>(&key)
            .await?
            .ok_or_else(held)?;
        self.finish_executor_grant(
            record,
            applied
                .selected(&self.app, record, &opening)
                .ok_or_else(held)?,
            &opening,
        )
        .await?;
        self.promote_consent(record, &view.counterparty, &view.allowance_id)
            .await
    }

    /// Refused for good or for now as [`standing`] says, read again after the fresh reads of
    /// the records, which bring the service time up to date: an Allowance that expired
    /// since the last receive refuses as ended before anything is written.
    async fn still_standing(&self, record: &[u8; 32]) -> Result<()> {
        let shown = Box::pin(self.allowance_inner(record)).await?;
        let consent = Box::pin(self.consent_state(record)).await?;
        match standing(self, &shown, consent) {
            Standing::Final(refusal) => Err(refusal.into()),
            Standing::Temporary(refusal) => Err(refusal.into()),
            Standing::Confirm | Standing::Payable | Standing::NotTakenUp => Ok(()),
        }
    }

    /// Land this app's grant of the Allowance at `record`, the first one or one written again
    /// after a provider loss, when the client keeps its
    /// batch from a call whose answer was lost: a read sends kept batches again before the
    /// feed, so a resume or a confirmation retried without the host reading in between
    /// still converges. While the batch stays kept, nothing more is decided now; a batch the
    /// client applied or dropped leaves nothing to land.
    pub(super) async fn land_kept_grant(&mut self, record: &[u8; 32]) -> Result<()> {
        let marker = key::grant_batch(record);
        let Some(id) = self.local_get::<[u8; 16]>(&marker).await? else {
            return Ok(());
        };
        let kept =
            |status: Option<KeptBatchStatus>| matches!(status, Some(KeptBatchStatus::Kept { .. }));
        if kept(self.app.kept_batch(id).await?) {
            // What the read brings is the host's to see at its next receive.
            let summary = Box::pin(self.receive(None)).await?;
            self.remember_read(summary);
            if kept(self.app.kept_batch(id).await?) {
                return Err(Refusal::NotNow(crate::NotNowReason::EarlierWriteUnresolved(
                    "the executor grant's write waits to be sent again",
                ))
                .into());
            }
        }
        self.local_delete(&marker).await
    }

    /// Put the Allowance at `record` on the consent list once its grant applied, by a local
    /// commit made now, never by a batch the client may keep and apply later. It decides from
    /// the state now: a consent entry kept already, a removal or a newer decision, stays; while
    /// a `missed` item's mark waits nothing is consented; and only the user's approval under
    /// the current hold consents (Paykit spec 7.2, 8.3). Otherwise the Allowance waits for the
    /// user to confirm it ([`Paykit::confirm_allowance_executor`]).
    pub(super) async fn promote_consent(
        &mut self,
        record: &[u8; 32],
        counterparty: &[u8; 32],
        allowance_id: &paykit_lib::AllowanceId,
    ) -> Result<()> {
        if self
            .local_get::<ConsentEntry>(&key::consent(record))
            .await?
            .is_some()
            || self
                .local_get::<bool>(key::MISSED_CONSENTS)
                .await?
                .is_some()
            || !self.execution_approved(record).await?
        {
            return Ok(());
        }
        self.local_put(
            &key::consent(record),
            &ConsentEntry::new(
                *counterparty,
                allowance_id,
                Consent::Held {
                    confirm_again: false,
                },
            ),
        )
        .await
    }

    /// `copy` with its grant read back, where the last provider loss ended the history the
    /// grant applied in. The service that applied it is gone, and no read of the new one shows
    /// when it did. The write this app holds does, with the proof of its application: the one
    /// of the exact value the grant's batch wrote, and for a grant written again after an
    /// earlier loss also the ledger of that batch. [`Self::finish_executor_grant`] checks both
    /// as any grant kept. `None` for a grant no loss ended, and for one this app holds no such
    /// write of, which nothing then shows to have applied.
    pub(super) async fn grant_before_loss(
        &self,
        copy: &ExecutorCheckpoint,
    ) -> Result<Option<ExecutorCheckpoint>> {
        let mut copy = copy.clone();
        if let GrantEvidence::AwaitingProof { value_hash } = &copy.grant {
            if self.app.own_identity().body().recovery_from.is_none() {
                return Ok(None);
            }
            let id = paykit_lib::AllowanceId::parse(&copy.allowance_id)?;
            let allowance = allowance_target(&copy.counterparty, &id);
            let held = self.established_write(&allowance).await?;
            let Some((grant, write)) =
                held.filter(|(applied, _)| hash(&applied.value) == *value_hash)
            else {
                return Ok(None);
            };
            if copy.resumed.is_some() {
                let ledger = ledger_target(&copy.counterparty, &id);
                let held = self.established_write(&ledger).await?;
                let Some((_, ledger)) = held.filter(|(applied, _)| applied.in_batch_of(&grant))
                else {
                    return Ok(None);
                };
                copy.later = Some(ledger);
            }
            copy.grant = GrantEvidence::Verified { write };
        }
        Ok(copy.lost(&self.app).then_some(copy))
    }

    /// The write this app holds at `target`, where it is evidence of an established grant
    /// ([`AppliedRecord::established`]).
    async fn established_write(
        &self,
        target: &RecordTarget,
    ) -> Result<Option<(AppliedRecord, KeptOp)>> {
        let kept = self
            .app
            .kept_record_op(&self.app.record_key(target)?)
            .await?;
        Ok(kept.and_then(|op| Some((AppliedRecord::established(&self.app, target, &op)?, op))))
    }

    /// `checkpoint` with its grant read back, and verified again with its ledger.
    ///
    /// # Errors
    ///
    /// [`held`] while the grant can't be shown to have applied, or doesn't verify.
    pub(super) async fn finish_executor_grant(
        &mut self,
        record: &[u8; 32],
        mut checkpoint: ExecutorCheckpoint,
        opening: &ApprovedOpening,
    ) -> Result<ExecutorCheckpoint> {
        let GrantEvidence::AwaitingProof { value_hash } = &checkpoint.grant else {
            checkpoint
                .accepted(&self.app, record, opening)
                .ok_or_else(held)?;
            return Ok(checkpoint);
        };
        if let Some(lost) = self.grant_before_loss(&checkpoint).await? {
            checkpoint = lost;
        } else {
            let id = paykit_lib::AllowanceId::parse(&checkpoint.allowance_id)?;
            let target = allowance_target(&checkpoint.counterparty, &id);
            // One written again after a provider loss came with its ledger, on a confirmed
            // resume.
            let again = checkpoint.resumed.is_some();
            let (grant, write) = self.current_executor_record(&target).await?;
            if !(again || grant.follows(&opening.permanent)) || &hash(&grant.value) != value_hash {
                return Err(held().into());
            }
            if again {
                let ledger = ledger_target(&checkpoint.counterparty, &id);
                checkpoint.later = Some(self.current_executor_record(&ledger).await?.1);
            }
            checkpoint.grant = GrantEvidence::Verified { write };
        }
        checkpoint
            .accepted(&self.app, record, opening)
            .ok_or_else(held)?;
        self.local_put(
            &key::executor_checkpoint(record),
            &ExecutorHistory(vec![checkpoint.clone()]),
        )
        .await?;
        Ok(checkpoint)
    }
}
