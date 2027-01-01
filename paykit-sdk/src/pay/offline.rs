//! A manually selected public endpoint while the payer's Dispatch is unavailable
//! (Paykit spec 8.4). Only this entry point calls the payment method.

use super::*;
use crate::journal::OfflineRecording;
use pubky_dispatch_client::app::{server_time_in, KeptBatchDrop, ProviderStatus};

struct OfflineHandoffSnapshot {
    read: Option<u64>,
    copy: Option<Vec<[u8; 32]>>,
    changed: Option<Option<bool>>,
}

impl Paykit {
    pub(super) async fn pay_public_offline(
        &mut self,
        mut entry: JournalEntry,
        carrier: Carrier,
        options: &PayOptions,
    ) -> Result<PayOutcome> {
        self.own_identity_confirmed(true).await??;
        let followed = self.app.follow_provider().await;
        self.note_own_record_write(&followed);
        match followed? {
            ProviderStatus::Current => {}
            // The app's own authority ended: a recovery, not a wait (Dispatch spec 12.2, 12.4).
            ProviderStatus::RecoveryRequired { .. } | ProviderStatus::Gone => {
                return Err(Refusal::NotCurrent(
                    "follow the payer's current Dispatch before paying".into(),
                )
                .into());
            }
            // A move waiting, followed or cancelled: the next call reads at the service it
            // follows (Dispatch spec 12.5).
            _ => {
                return Err(Refusal::NotNow(crate::NotNowReason::ReadAgain(
                    "follow the payer's current Dispatch before paying",
                ))
                .into());
            }
        }
        // A record it reads again tightens the entry's read limits, journaled with the entry.
        let mut peer = self
            .check_destination(
                &mut entry,
                &carrier,
                Initiator::User,
                options
                    .unconfirmed_identity_confirmed
                    .map(Confirmation::any),
                true,
            )
            .await??;
        self.end_look_up()?;
        self.own_certificate_current()?;
        self.own_certificate_lasts(self.now())?;
        entry.offline = Some(OfflineRecording::AwaitingRecording);
        entry.keep_carrier(&carrier);
        // From here on the host can't end the call, as online: the method may pay.
        self.begin_write()?;
        self.save(&entry).await?;
        // Complete async local reads and pre-check while still at Stage::Recorded so a crash or
        // cancellation before handoff never leaves an unstarted Paying entry (Paykit spec 7.2).
        let snapshot = match self.offline_handoff_reads(&entry, &mut peer).await {
            Ok(snapshot) => {
                if let Err(error) = self
                    .offline_handoff_check_sync(&entry, &peer, &carrier, options, &snapshot, false)
                {
                    self.set_stage(&mut entry, Stage::Abandoned).await?;
                    return Err(error);
                }
                snapshot
            }
            Err(error) => {
                self.set_stage(&mut entry, Stage::Abandoned).await?;
                return Err(error);
            }
        };
        self.set_stage(&mut entry, Stage::Paying).await?;
        // Zero-await final re-check immediately before rail.pay in case time or state changed
        // across the Stage::Paying commit.
        if let Err(error) =
            self.offline_handoff_check_sync(&entry, &peer, &carrier, options, &snapshot, true)
        {
            self.set_stage(&mut entry, Stage::Abandoned).await?;
            return Err(error);
        }
        let attempt_id = entry.attempt()?;
        let payment = RailPayment {
            payer: self.identity(),
            payee: entry.payee,
            endpoint_id: entry.destination.endpoint_id()?,
            payload: entry.destination.payload()?,
            amount: entry.call_amount()?,
            idempotency_key: attempt_id,
            payment_reference: None,
            user_started: entry.user_started,
            allowance_record_key: None,
            // The attempt was made by this call, and a resume never comes through here.
            first_handoff: true,
        };
        let told = match self.rail.pay(payment).await {
            Ok(outcome) => {
                self.take_outcome(&mut entry, Initiator::User, outcome, None)
                    .await
            }
            // As a first online call refused: nothing was and nothing will be submitted, so
            // no payment started, never the method's failure, whose history the recheck
            // would ask again for nothing (Paykit spec 7.2).
            Err(RailError::Refused(why)) => {
                self.report_refused(&mut entry, Initiator::User, &why).await
            }
            Err(_) => Ok(PayOutcome::Uncertain { attempt_id }),
        };
        self.told_after_the_call(&entry, told).await
    }

    /// The own certificate hasn't expired by the latest service time known without a read, as
    /// at every handoff (Paykit spec 7.2 step 1, "Handoff window"): the payee takes no proof
    /// signed under an expired one, and the Dispatch records no payment under it (Dispatch
    /// spec 3.2).
    fn own_certificate_lasts(&self, now: u64) -> std::result::Result<(), Refusal> {
        if self.cert_expires_at_handoff(now, None) {
            return Err(Refusal::HeldForUser(
                crate::HeldForUserReason::AttemptCheck(CERT_EXPIRES_BEFORE_HANDOFF),
            ));
        }
        Ok(())
    }

    async fn offline_handoff_reads(
        &mut self,
        entry: &JournalEntry,
        peer: &mut PeerIdentity,
    ) -> Result<OfflineHandoffSnapshot> {
        if let Some(answer) = self.take_kept_lookup(&entry.payee).await?? {
            *peer = answer;
        }
        let read = self.lists_read_at().await?;
        let copy = self.local_get::<Vec<[u8; 32]>>(key::DENIED).await?;
        let mark = self
            .local_get::<state::OwnBlockMark>(&key::own_block(&entry.payee))
            .await?;
        let changed = match mark {
            Some(mark) => Some(self.own_change(&mark).await?),
            None => None,
        };
        Ok(OfflineHandoffSnapshot {
            read,
            copy,
            changed,
        })
    }

    fn offline_handoff_check_sync(
        &self,
        entry: &JournalEntry,
        peer: &PeerIdentity,
        carrier: &Carrier,
        options: &PayOptions,
        snapshot: &OfflineHandoffSnapshot,
        check_transfer: bool,
    ) -> Result<()> {
        let lookup_answered = self.kept_lookup_answered(&entry.payee);
        self.require_pay()?;
        if check_transfer {
            self.transfer_holds(entry, peer, false)??;
        }
        self.app.may_attempt(false).map_err(may_not_attempt)?;
        let (now, own_fresh) = self.handoff_time();
        let Some((_, denied)) = snapshot
            .read
            .zip(snapshot.copy.as_deref())
            .filter(|(at, _)| crate::receive::lists_read_is_fresh(*at, now))
        else {
            return Err(Refusal::DispatchUnavailable(
                "the current deny list is unavailable".into(),
            )
            .into());
        };
        if snapshot.changed == Some(None) {
            return Err(Refusal::NotNow(crate::NotNowReason::ReadAgain(
                "the deny list must be read again",
            ))
            .into());
        }
        if snapshot
            .changed
            .flatten()
            .unwrap_or_else(|| denied.contains(&entry.payee))
        {
            let amount = entry.paid_amount()?.ok_or_else(|| {
                Refusal::Destination("the blocked payment's transfer amount is unknown".into())
            })?;
            refuse_blocked(
                true,
                BlockedPayment {
                    payee: entry.payee,
                    request: None,
                    period: None,
                    amount,
                },
                options.blocked_confirmed.as_ref(),
            )?;
        }
        if !own_fresh {
            return Err(Refusal::IdentityUnavailable(
                "the payer's identity must be confirmed again".into(),
            )
            .into());
        }
        self.own_certificate_current()?;
        self.own_certificate_lasts(now)?;
        self.destination_valid(
            &entry.payee,
            &entry.destination,
            carrier,
            entry.read_limits,
            None,
            &peer.doc,
            now,
        )?;
        if lookup_answered
            || !self.payee_source_current(
                carrier,
                peer,
                Initiator::User,
                options
                    .unconfirmed_identity_confirmed
                    .map(Confirmation::any),
                now,
            )
        {
            return Err(Refusal::IdentityUnavailable(
                "the payee's identity must be confirmed again".into(),
            )
            .into());
        }
        Ok(())
    }

    /// What the method says at a resume of an offline payment.
    pub(super) async fn offline_method_outcome(
        &mut self,
        entry: &mut JournalEntry,
    ) -> Result<PayOutcome> {
        let attempt_id = entry.attempt()?;
        // Silence on the claim or in a device-local wallet is no evidence of nonpayment: only
        // the method's verdict decides (Paykit spec 7.2; Dispatch spec 12.4).
        let verdict = self
            .verdict(
                attempt_id,
                self.app_id(),
                &entry.obligation,
                entry.restored_for_history(),
                entry.handoff_journaled_at(),
            )
            .await?;
        let outcome = match verdict {
            Verdict::Paid(paid) => RailOutcome::Paid(paid),
            Verdict::Running => RailOutcome::Pending,
            Verdict::NotMade => RailOutcome::Failed,
            Verdict::Refused(why) => {
                return self.report_refused(entry, Initiator::Automatic, &why).await
            }
            Verdict::Doubt | Verdict::NoWord => return Ok(PayOutcome::Uncertain { attempt_id }),
        };
        self.take_outcome(entry, Initiator::Automatic, outcome, None)
            .await
    }

    pub(super) async fn record_offline_attempt(
        &mut self,
        entry: &mut JournalEntry,
    ) -> Result<bool> {
        let attempt = entry.attempt()?;
        let marker = key::offline_batch(&attempt);
        let claim = self.read_claim(&entry.obligation).await?;
        let target = ActivityTarget::payer(entry.natural_key.clone());
        // A checked missing-claim answer can outlive the service's retention. A
        // previously checked view may still establish that the original attempt
        // applied. Its old step cannot authorize a new entry on a forgotten claim.
        let held = if claim.is_none() {
            self.app.claim_evidence(&entry.obligation).await?
        } else {
            None
        };
        let view = claim
            .as_ref()
            .map(|read| &read.view)
            .or_else(|| held.as_ref().map(|evidence| &evidence.view));
        if let Some((view, shown)) =
            view.and_then(|view| view.attempt(&attempt.to_bytes()).map(|shown| (view, shown)))
        {
            if shown.owner != self.app_id() {
                return Ok(false);
            }
            self.app.read_record(&target.record_target()).await?;
            entry.deadline = view.deadline;
            entry.step = (claim.is_some()
                && matches!(shown.outcome, Outcome::Open | Outcome::Unknown))
            .then_some(view.step);
            let failed = shown.outcome == Outcome::Failed;
            entry.failed_on_claim = failed;
            entry.offline = Some(OfflineRecording::Applied);
            // The claim's failure goes into the facts beside the proof, through `learn`, in
            // the commit that journals it and drops the recording marker: that commit names
            // the obligation paid too (Paykit spec 7.1, No new attempt once paid).
            let marker = LocalWrite::Delete {
                key: marker.into_bytes(),
            };
            self.learn_with(entry, Some(marker), |facts| {
                if facts.proof.is_some() {
                    facts.failed_on_claim |= failed;
                }
            })
            .await?;
            return Ok(true);
        }
        if matches!(entry.offline, Some(OfflineRecording::Applied)) {
            // The client's applied-only local write survives even if the claim was forgotten.
            entry.step = None;
            return Ok(true);
        }
        if !entry.awaits_first_recording() || claim.is_some() || self.app.reconcile_mode() {
            return Ok(false);
        }
        if let Some(id) = self.local_get::<[u8; 16]>(&marker).await? {
            let original = ClaimAttempt {
                claim_key: entry.obligation,
                attempt_id: attempt.to_bytes(),
            };
            // A marker outlives the client's status retention. Only a definite drop of
            // this same attempt and batch permits another recording (Paykit spec 8.4).
            match self.app.kept_attempt(original).await? {
                Some(KeptBatch {
                    batch_id,
                    status:
                        KeptBatchStatus::Dropped {
                            reason: KeptBatchDrop::Unsent | KeptBatchDrop::Refused { .. },
                            ..
                        },
                }) if batch_id == id => self.local_delete(&marker).await?,
                _ => return Ok(false),
            }
        }
        // Read the payer record before creating it. Existing or unreadable data cannot
        // establish that a previous recording never applied.
        if self
            .app
            .read_record(&target.record_target())
            .await?
            .is_some()
        {
            return Ok(false);
        }
        let seen =
            self.service_time()
                .ok_or(Refusal::NotNow(crate::NotNowReason::NoServiceTime(
                    "no verified service time",
                )))?;
        let deadline = seen
            .checked_add(UNREQUESTED_DEADLINE_MS)
            .ok_or_else(PaykitError::corrupt)?;
        let orphan_after_s = self.config.orphan_after_s_for(&self.rail.declaration());
        let value = self.rebuilt_record(entry)?.to_json()?;
        let write = self
            .app
            .record_op(&target.record_target(), Some(&value), Vec::new())
            .await?;
        if !matches!(&write.1, OpKind::RecordPut(put) if put.expected_version.is_none()) {
            return Ok(false);
        }
        let mut applied = entry.clone();
        applied.deadline = Some(deadline);
        applied.offline = Some(OfflineRecording::Applied);
        let op = ClaimOp::attempt(
            entry.obligation,
            0,
            attempt.to_bytes(),
            orphan_after_s,
            Some(deadline),
        );
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .op_if(op.kind(), vec![server_time_in(None, Some(deadline))])
            .first_send_before(deadline)
            .obligation_deadline(entry.obligation, ObligationDeadline::At(deadline))
            .entry(write)
            // The original ID and signed operations become durable together (Paykit spec 8.4).
            .keep_id_at(marker.as_bytes().to_vec())
            .locals(self.journal_write(&applied)?)
            .local(LocalWrite::Delete {
                key: marker.into_bytes(),
            });
        let submitted = self.app.submit_batch(batch).await;
        self.note_submitted(&submitted);
        let submitted = submitted?;
        let proof = submitted.proofs.first().ok_or_else(PaykitError::corrupt)?;
        applied.step = proof.body().step;
        applied.attempt_proof = Some(proof.signed().clone());
        self.save(&applied).await?;
        *entry = applied;
        Ok(true)
    }
}
