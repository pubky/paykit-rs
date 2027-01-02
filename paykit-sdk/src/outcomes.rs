//! Durable payment outcomes (`p/po/<attempt_id>`): each payment outcome is kept until the
//! host explicitly acknowledges it, and kept acknowledged while its journal entry exists so
//! no later call (`pay`, `resume_payments`, `reconcile`, or a background settle) reports the
//! same outcome again (Paykit spec 7.2, "Installed wallet bindings").
//!
//! An outcome counts as reported only once the host acknowledges that exact outcome, never
//! merely when the SDK computes or returns it. A more conclusive outcome for the same attempt
//! (such as [`PayOutcome::Paid`] after [`PayOutcome::Pending`] or [`PayOutcome::Failed`])
//! replaces the earlier record as unacknowledged, and acknowledging an older outcome never
//! hides a newer one.

use std::collections::HashMap;

use paykit_lib::AttemptId;
use pubky_dispatch_client::app::LocalWrite;
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::json::check_uuid_v4;
use serde::{Deserialize, Serialize};

use crate::app_records::PublicAppFailure;
use crate::error::{PaykitError, Refusal, Result};
use crate::pay::{PayOutcome, PayResult};
use crate::paykit::Paykit;
use crate::state::{self, key, StoredEntry, Tx};

/// A payment outcome stored per attempt under `p/po/<attempt_id>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeptPaymentOutcome {
    pub(crate) attempt_id: String,
    pub(crate) outcome: StoredOutcome,
    pub(crate) acknowledged: bool,
}

/// The durable representation of a [`PayOutcome`], without duplicating `attempt_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum StoredOutcome {
    Paid {
        #[serde(deserialize_with = "Option::deserialize")]
        proof_msg_id: Option<String>,
    },
    PaidUnreported,
    Failed {
        reason: String,
    },
    Pending,
    Uncertain,
    PaidOutcomeUnwritten,
    RecordHeld,
    RecordDivergent {
        #[serde(with = "serde_b64")]
        record: [u8; 32],
    },
    Resolved,
}

impl StoredOutcome {
    /// Convert a runtime [`PayOutcome`] into its durable form.
    pub(crate) fn of(outcome: &PayOutcome) -> Self {
        match outcome {
            PayOutcome::Paid { proof_msg_id, .. } => Self::Paid {
                proof_msg_id: proof_msg_id.clone(),
            },
            PayOutcome::PaidUnreported { .. } => Self::PaidUnreported,
            PayOutcome::Failed { reason, .. } => Self::Failed {
                reason: reason.clone(),
            },
            PayOutcome::Pending { .. } => Self::Pending,
            PayOutcome::Uncertain { .. } => Self::Uncertain,
            PayOutcome::PaidOutcomeUnwritten { .. } => Self::PaidOutcomeUnwritten,
            PayOutcome::RecordHeld { .. } => Self::RecordHeld,
            PayOutcome::RecordDivergent { record, .. } => Self::RecordDivergent { record: *record },
            PayOutcome::Resolved { .. } => Self::Resolved,
        }
    }

    /// Rebuild a [`PayOutcome`] for `attempt_id`.
    pub(crate) fn into_pay_outcome(self, attempt_id: AttemptId) -> PayOutcome {
        match self {
            Self::Paid { proof_msg_id } => PayOutcome::Paid {
                attempt_id,
                proof_msg_id,
            },
            Self::PaidUnreported => PayOutcome::PaidUnreported { attempt_id },
            Self::Failed { reason } => PayOutcome::Failed { attempt_id, reason },
            Self::Pending => PayOutcome::Pending { attempt_id },
            Self::Uncertain => PayOutcome::Uncertain { attempt_id },
            Self::PaidOutcomeUnwritten => PayOutcome::PaidOutcomeUnwritten { attempt_id },
            Self::RecordHeld => PayOutcome::RecordHeld { attempt_id },
            Self::RecordDivergent { record } => PayOutcome::RecordDivergent { attempt_id, record },
            Self::Resolved => PayOutcome::Resolved { attempt_id },
        }
    }

    /// Monotonic progress rank of this outcome. A lower-rank outcome never overwrites a
    /// higher-rank one; a higher-rank outcome always supersedes a lower-rank one as
    /// unacknowledged so the host learns of the transition (Paykit spec 7.2).
    ///
    /// - `0`: `Pending`
    /// - `10`: `Uncertain`
    /// - `20`: `Failed`, `Resolved` (non-paid terminal)
    /// - `30`: `PaidOutcomeUnwritten`, `PaidUnreported`, `RecordHeld`, `RecordDivergent` (paid by method, record write pending)
    /// - `40`: `Paid` (paid terminal; highest)
    pub(crate) fn rank(&self) -> u8 {
        match self {
            Self::Pending => 0,
            Self::Uncertain => 10,
            Self::Failed { .. } | Self::Resolved => 20,
            Self::PaidOutcomeUnwritten
            | Self::PaidUnreported
            | Self::RecordHeld
            | Self::RecordDivergent { .. } => 30,
            Self::Paid { .. } => 40,
        }
    }

    /// Whether `self` and `other` represent the same reportable payment outcome for an attempt.
    ///
    /// Failure reasons are explanatory text and may differ between the journal write and the
    /// immediate `pay_*` return value (for example, a payment method refusal), so any two
    /// `Failed` outcomes for the same attempt match.
    pub(crate) fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Failed { .. }, Self::Failed { .. }) => true,
            _ => self == other,
        }
    }

    /// Structural validation for values read from durable local state or a backup.
    pub(crate) fn check(&self) -> Result<()> {
        match self {
            Self::Paid {
                proof_msg_id: Some(id),
            } => check_uuid_v4(id).map_err(|_| PaykitError::corrupt()),
            Self::Failed { reason } if reason.is_empty() => Err(PaykitError::corrupt()),
            _ => Ok(()),
        }
    }
}

impl KeptPaymentOutcome {
    /// A new, unacknowledged record for `outcome`.
    pub(crate) fn new(outcome: &PayOutcome) -> Self {
        Self {
            attempt_id: outcome.attempt_id().to_text(),
            outcome: StoredOutcome::of(outcome),
            acknowledged: false,
        }
    }

    /// The attempt ID parsed from `self.attempt_id`.
    pub(crate) fn attempt(&self) -> Result<AttemptId> {
        AttemptId::parse(&self.attempt_id).map_err(|_| PaykitError::corrupt())
    }

    /// Merge a newly computed `next` outcome with the `existing` record, if any.
    ///
    /// Returns `Some(updated)` only when the durable record should change; returns `None` when
    /// the stored outcome is already identical (preserving its `acknowledged` flag) or is more
    /// conclusive than `next`.
    pub(crate) fn merge(existing: Option<&Self>, next: &PayOutcome) -> Option<Self> {
        let next_stored = StoredOutcome::of(next);
        let Some(prev) = existing else {
            return Some(Self::new(next));
        };
        if prev.outcome.matches(&next_stored) {
            return None;
        }
        let prev_rank = prev.outcome.rank();
        let next_rank = next_stored.rank();
        if next_rank < prev_rank {
            return None;
        }
        if next_rank == prev_rank {
            match (&prev.outcome, &next_stored) {
                // Only upgrade `Paid { proof_msg_id: None }` to `Paid { proof_msg_id: Some(_) }`.
                (
                    StoredOutcome::Paid { proof_msg_id: None },
                    StoredOutcome::Paid {
                        proof_msg_id: Some(_),
                    },
                ) => {}
                // Distinct paid-wait reasons (e.g. RecordHeld <-> PaidOutcomeUnwritten <->
                // RecordDivergent) update so the host sees the current reason the write waits.
                (
                    StoredOutcome::PaidOutcomeUnwritten
                    | StoredOutcome::PaidUnreported
                    | StoredOutcome::RecordHeld
                    | StoredOutcome::RecordDivergent { .. },
                    StoredOutcome::PaidOutcomeUnwritten
                    | StoredOutcome::PaidUnreported
                    | StoredOutcome::RecordHeld
                    | StoredOutcome::RecordDivergent { .. },
                ) => {}
                // Paid with a proof already set, or non-paid terminal outcomes (Failed/Resolved),
                // stay fixed at their first recorded value unless superseded by a higher rank.
                _ => return None,
            }
        }
        Some(Self {
            attempt_id: prev.attempt_id.clone(),
            outcome: next_stored,
            acknowledged: false,
        })
    }

    /// Combine an installation's kept outcome with a backup's at the same attempt during an
    /// in-place restore (Paykit spec 7.2).
    pub(crate) fn merge_restore(installed: &Self, backup: &Self) -> Self {
        if installed.outcome == backup.outcome {
            return Self {
                attempt_id: installed.attempt_id.clone(),
                outcome: installed.outcome.clone(),
                acknowledged: installed.acknowledged || backup.acknowledged,
            };
        }
        let inst_rank = installed.outcome.rank();
        let back_rank = backup.outcome.rank();
        if back_rank > inst_rank {
            return backup.clone();
        }
        if inst_rank > back_rank {
            return installed.clone();
        }
        // Same rank, different value: prefer Paid with a proof message ID, else installation.
        if let (
            StoredOutcome::Paid { proof_msg_id: None },
            StoredOutcome::Paid {
                proof_msg_id: Some(_),
            },
        ) = (&installed.outcome, &backup.outcome)
        {
            return backup.clone();
        }
        installed.clone()
    }
}

impl PayOutcome {
    /// Construct [`PayOutcome::Paid`] for `attempt_id` and its optional proof `msg_id`.
    pub fn paid(attempt_id: AttemptId, proof_msg_id: Option<String>) -> Self {
        Self::Paid {
            attempt_id,
            proof_msg_id,
        }
    }

    /// Construct [`PayOutcome::PaidUnreported`] for `attempt_id`.
    pub fn paid_unreported(attempt_id: AttemptId) -> Self {
        Self::PaidUnreported { attempt_id }
    }

    /// Construct [`PayOutcome::Failed`] for `attempt_id` and its content-free `reason`.
    pub fn failed(attempt_id: AttemptId, reason: String) -> Self {
        Self::Failed { attempt_id, reason }
    }

    /// Construct [`PayOutcome::Pending`] for `attempt_id`.
    pub fn pending(attempt_id: AttemptId) -> Self {
        Self::Pending { attempt_id }
    }

    /// Construct [`PayOutcome::Uncertain`] for `attempt_id`.
    pub fn uncertain(attempt_id: AttemptId) -> Self {
        Self::Uncertain { attempt_id }
    }

    /// Construct [`PayOutcome::PaidOutcomeUnwritten`] for `attempt_id`.
    pub fn paid_outcome_unwritten(attempt_id: AttemptId) -> Self {
        Self::PaidOutcomeUnwritten { attempt_id }
    }

    /// Construct [`PayOutcome::RecordHeld`] for `attempt_id`.
    pub fn record_held(attempt_id: AttemptId) -> Self {
        Self::RecordHeld { attempt_id }
    }

    /// Construct [`PayOutcome::RecordDivergent`] for `attempt_id` and its divergent `record` key.
    pub fn record_divergent(attempt_id: AttemptId, record: [u8; 32]) -> Self {
        Self::RecordDivergent { attempt_id, record }
    }

    /// Construct [`PayOutcome::Resolved`] for `attempt_id`.
    pub fn resolved(attempt_id: AttemptId) -> Self {
        Self::Resolved { attempt_id }
    }
}

impl Paykit {
    /// List payment outcomes that the host has not yet acknowledged, across `pay_*`,
    /// `resume_payments`, `reconcile`, cancelled calls, background settles, and restarts
    /// (Paykit spec 7.2, "Installed wallet bindings").
    ///
    /// Reading does not acknowledge any outcome. After durably handling an outcome, pass it
    /// to [`Paykit::acknowledge_payment_outcome`].
    ///
    /// # Errors
    ///
    /// Returns a store error if local state cannot be read or fails key binding.
    pub async fn payment_outcomes(&self) -> Result<Vec<PayOutcome>> {
        let mut out = Vec::new();
        for (_, kept) in self
            .local_scan::<KeptPaymentOutcome>(key::PAYMENT_OUTCOMES)
            .await?
        {
            let attempt_id = kept.attempt()?;
            if let Some(resolved) = self.resolved_open_outcome(attempt_id, &kept).await? {
                out.push(resolved);
            } else if !kept.acknowledged {
                out.push(kept.outcome.into_pay_outcome(attempt_id));
            }
        }
        Ok(out)
    }

    /// The outcome kept for `attempt_id`, acknowledged or not, `None` when none is kept: for a
    /// call that waited for the payment while the wallet went on (Paykit spec 7.2, "Installed
    /// wallet bindings").
    ///
    /// # Errors
    ///
    /// Returns a store error if local state cannot be read or fails key binding.
    pub async fn payment_outcome(&self, attempt_id: &AttemptId) -> Result<Option<PayOutcome>> {
        let kept = self
            .local_get::<KeptPaymentOutcome>(&key::payment_outcome(attempt_id))
            .await?;
        let Some(kept) = kept else {
            return Ok(None);
        };
        if let Some(resolved) = self.resolved_open_outcome(*attempt_id, &kept).await? {
            return Ok(Some(resolved));
        }
        Ok(Some(kept.outcome.into_pay_outcome(*attempt_id)))
    }

    /// When a kept `Pending` or `Uncertain` outcome has already been finished by a user
    /// resolution batch applied asynchronously (for example via `send_kept` or `receive`),
    /// derive its terminal outcome from the bound journal entry (with payment facts overlaid)
    /// instead of surfacing stale `Pending`/`Uncertain`. A payment whose method proof was
    /// recorded takes precedence over an older replayed user resolution (Paykit spec 7.2).
    pub(crate) fn resolved_open_outcome_from_entry(
        attempt_id: AttemptId,
        entry: &crate::journal::JournalEntry,
        kept: &KeptPaymentOutcome,
    ) -> Option<PayOutcome> {
        if !matches!(
            kept.outcome,
            StoredOutcome::Pending | StoredOutcome::Uncertain
        ) {
            return None;
        }
        if entry.stage != crate::journal::Stage::Finished || entry.shows_paid() {
            return None;
        }
        let resolved = entry.user_resolved?;
        Some(match resolved {
            crate::journal::UserResolution::Done | crate::journal::UserResolution::Unknown => {
                PayOutcome::Resolved { attempt_id }
            }
            crate::journal::UserResolution::Failed if entry.failed_by_method => {
                PayOutcome::Failed {
                    attempt_id,
                    reason: "the payment method reported a failure".into(),
                }
            }
            crate::journal::UserResolution::Failed => PayOutcome::Failed {
                attempt_id,
                reason: "the user resolved it as failed".into(),
            },
        })
    }

    async fn resolved_open_outcome(
        &self,
        attempt_id: AttemptId,
        kept: &KeptPaymentOutcome,
    ) -> Result<Option<PayOutcome>> {
        if !matches!(
            kept.outcome,
            StoredOutcome::Pending | StoredOutcome::Uncertain
        ) {
            return Ok(None);
        }
        let Some(entry) = self.journal_entry(&attempt_id).await? else {
            return Ok(None);
        };
        Ok(Self::resolved_open_outcome_from_entry(
            attempt_id, &entry, kept,
        ))
    }

    /// Record that the host has durably handled `outcome` (Paykit spec 7.2, "Installed wallet
    /// bindings").
    ///
    /// Matches the attempt and exact outcome currently stored. Once acknowledged, no later
    /// call (`payment_outcomes`, `resume_payments`, or `reconcile`) reports that same outcome
    /// again. If a newer, more conclusive outcome has already superseded `outcome` (for
    /// example, a payment found paid after an earlier open or failed outcome), that newer
    /// outcome stays unacknowledged. One the call that returned it couldn't keep is kept now,
    /// acknowledged. Acknowledging an outcome twice succeeds.
    ///
    /// # Errors
    ///
    /// [`Refusal::Usage`], with nothing written, for an `outcome` to keep that no call returns: a
    /// [`PayOutcome::Failed`] with an empty reason. A store error if local state cannot be read or
    /// committed.
    pub async fn acknowledge_payment_outcome(&mut self, outcome: &PayOutcome) -> Result<()> {
        let attempt_id = outcome.attempt_id();
        let outcome_key = key::payment_outcome(&attempt_id);
        let held = self.local_get::<KeptPaymentOutcome>(&outcome_key).await?;
        // A paid outcome is always kept: it is written with the payment's own batch.
        let told = StoredOutcome::of(outcome);
        let unkept = !matches!(told, StoredOutcome::Paid { .. })
            && held
                .as_ref()
                .is_none_or(|kept| kept.outcome.rank() < told.rank());
        let held = if unkept {
            Some(KeptPaymentOutcome::new(outcome))
        } else {
            held
        };
        let Some(mut kept) = held else {
            return Ok(());
        };
        if kept.acknowledged || !kept.outcome.matches(&told) {
            return Ok(());
        }
        let mut tx = Tx::default();
        if self
            .local_get::<StoredEntry>(&key::journal(&attempt_id))
            .await?
            .is_some()
        {
            // The caller's own outcome may be the one kept now. Every list of outcomes would fail
            // on one that doesn't read, so it is refused here, as the caller's input.
            kept.outcome.check().map_err(|_| {
                Refusal::Usage("Paykit spec 7.2: a failed outcome needs its reason".into())
            })?;
            kept.acknowledged = true;
            tx.put(&outcome_key, &kept)?;
        } else {
            tx.delete(&outcome_key);
        }
        self.local_commit(tx).await
    }

    /// Build a [`LocalWrite`] for `outcome` if it advances or initializes the durable outcome
    /// record for its attempt. Used when committing an outcome atomically with a Dispatch
    /// operation batch or a local journal transition.
    pub(crate) async fn outcome_write_for(
        &self,
        outcome: &PayOutcome,
    ) -> Result<Option<LocalWrite>> {
        let attempt_id = outcome.attempt_id();
        let outcome_key = key::payment_outcome(&attempt_id);
        let existing = self.local_get::<KeptPaymentOutcome>(&outcome_key).await?;
        let Some(updated) = KeptPaymentOutcome::merge(existing.as_ref(), outcome) else {
            return Ok(None);
        };
        Ok(Some(state::local_put(&outcome_key, &updated)?))
    }

    /// Durably record `outcomes` in a single atomic commit. Outcomes already identical to or
    /// less conclusive than the stored record leave that record (and its acknowledgement)
    /// untouched.
    pub(crate) async fn record_payment_outcomes(&mut self, outcomes: &[PayOutcome]) -> Result<()> {
        if outcomes.is_empty() {
            return Ok(());
        }
        let mut merged: HashMap<AttemptId, KeptPaymentOutcome> = HashMap::new();
        let mut dirty: Vec<AttemptId> = Vec::new();
        for outcome in outcomes {
            let attempt_id = outcome.attempt_id();
            let current = match merged.get(&attempt_id) {
                Some(entry) => Some(entry.clone()),
                None => {
                    self.local_get::<KeptPaymentOutcome>(&key::payment_outcome(&attempt_id))
                        .await?
                }
            };
            if let Some(updated) = KeptPaymentOutcome::merge(current.as_ref(), outcome) {
                if !dirty.contains(&attempt_id) {
                    dirty.push(attempt_id);
                }
                merged.insert(attempt_id, updated);
            }
        }
        if dirty.is_empty() {
            return Ok(());
        }
        let mut tx = Tx::default();
        for attempt_id in dirty {
            if let Some(record) = merged.get(&attempt_id) {
                tx.put(&key::payment_outcome(&attempt_id), record)?;
            }
        }
        self.local_commit(tx).await
    }

    /// Durably record one outcome.
    pub(crate) async fn record_payment_outcome(&mut self, outcome: &PayOutcome) -> Result<()> {
        self.record_payment_outcomes(std::slice::from_ref(outcome))
            .await
    }

    /// Retire any stale open outcome after `resolve_attempt` completes synchronously, so a
    /// subsequent resume or reconcile does not report an older `Pending` or `Uncertain`
    /// outcome for an attempt the user just resolved (Paykit spec 7.2, 7.3). Never overwrites
    /// a recorded `Paid` outcome.
    pub(crate) async fn mark_user_resolved_outcome(
        &mut self,
        attempt_id: AttemptId,
        resolved: crate::journal::UserResolution,
    ) -> Result<()> {
        if let Some(write) = self
            .user_resolved_outcome_write(attempt_id, resolved)
            .await?
        {
            let mut tx = Tx::default();
            tx.extend(vec![write]);
            self.local_commit(tx).await?;
        }
        Ok(())
    }

    /// The local write that retires any stale open outcome when `resolve_attempt` finishes
    /// `attempt_id`, committed atomically with the journal's `Stage::Finished` write (Paykit
    /// spec 7.2, 7.3). Returns `None` when a recorded `Paid` outcome already outranks it.
    pub(crate) async fn user_resolved_outcome_write(
        &self,
        attempt_id: AttemptId,
        resolved: crate::journal::UserResolution,
    ) -> Result<Option<LocalWrite>> {
        let outcome_key = key::payment_outcome(&attempt_id);
        let existing = self.local_get::<KeptPaymentOutcome>(&outcome_key).await?;
        let outcome = match resolved {
            crate::journal::UserResolution::Failed => StoredOutcome::Failed {
                reason: "the user resolved it as failed".into(),
            },
            crate::journal::UserResolution::Done | crate::journal::UserResolution::Unknown => {
                StoredOutcome::Resolved
            }
        };
        if existing
            .as_ref()
            .is_some_and(|kept| kept.outcome.rank() > outcome.rank())
        {
            return Ok(None);
        }
        Ok(Some(crate::state::local_put(
            &outcome_key,
            &KeptPaymentOutcome {
                attempt_id: attempt_id.to_text(),
                outcome,
                acknowledged: true,
            },
        )?))
    }

    /// Record any `Ok(outcome)` durably before returning a [`PayResult`] so cancelled calls
    /// and restarts never lose the outcome (Paykit spec 7.2).
    pub(crate) async fn finish_pay_result(
        &mut self,
        outcome: Result<PayOutcome>,
        public_failures: Vec<PublicAppFailure>,
    ) -> PayResult {
        let outcome = match outcome {
            Ok(outcome) => {
                // A store failure here never replaces the outcome with an error, which would
                // read as "not paid" for money that moved or may have (Paykit spec 7.2). None
                // is lost: `write_outcome` commits a finished one in the outcome's own batch,
                // and a resume tells an open one again from the journal.
                let _ = self.record_payment_outcome(&outcome).await;
                Ok(outcome)
            }
            // A payment that found no destination names every app the call couldn't use, as
            // its public endpoints read does, also when a later check found the selected
            // endpoint withdrawn (Paykit spec 4, 8.4).
            Err(PaykitError::Refused(Refusal::NoDestination(mut text))) => {
                for failure in &public_failures {
                    let failure = failure.to_string();
                    if !text.contains(&failure) {
                        text.push_str("; ");
                        text.push_str(&failure);
                    }
                }
                Err(PaykitError::Refused(Refusal::NoDestination(text)))
            }
            Err(error) => Err(self.told_if_removed(error).await),
        };
        PayResult {
            outcome,
            public_failures,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt() -> AttemptId {
        AttemptId::from_bytes([7; 16])
    }

    #[test]
    fn test_outcome_says_whether_the_payment_was_made() {
        use crate::WasPaid::{Maybe, No, Yes};
        let id = attempt();
        for (outcome, was_paid) in [
            (PayOutcome::paid(id, None), Yes),
            (PayOutcome::paid_unreported(id), Yes),
            (PayOutcome::paid_outcome_unwritten(id), Yes),
            (PayOutcome::record_held(id), Yes),
            (PayOutcome::record_divergent(id, [1; 32]), Yes),
            (PayOutcome::pending(id), Maybe),
            (PayOutcome::uncertain(id), Maybe),
            (PayOutcome::resolved(id), Maybe),
            (PayOutcome::failed(id, "no route".into()), No),
        ] {
            assert_eq!(outcome.was_paid(), was_paid, "{outcome:?}");
            // A payment made replaces every other outcome, and none replaces it.
            let rank = StoredOutcome::of(&outcome).rank();
            assert_eq!(rank >= 30, was_paid == Yes, "{outcome:?}");
        }
    }

    #[test]
    fn test_outcome_merge_preserves_acknowledged_for_same_outcome() {
        let id = attempt();
        let paid = PayOutcome::Paid {
            attempt_id: id,
            proof_msg_id: None,
        };
        let mut kept = KeptPaymentOutcome::new(&paid);
        kept.acknowledged = true;
        assert!(KeptPaymentOutcome::merge(Some(&kept), &paid).is_none());
    }

    #[test]
    fn test_outcome_merge_advances_rank_and_rearms_unacknowledged() {
        let id = attempt();
        let pending = PayOutcome::Pending { attempt_id: id };
        let mut kept = KeptPaymentOutcome::new(&pending);
        kept.acknowledged = true;

        let failed = PayOutcome::Failed {
            attempt_id: id,
            reason: "the payment method reported a failure".into(),
        };
        let mut after_failed =
            KeptPaymentOutcome::merge(Some(&kept), &failed).expect("failed supersedes pending");
        assert!(!after_failed.acknowledged);
        assert_eq!(after_failed.outcome, StoredOutcome::of(&failed));
        after_failed.acknowledged = true;

        let mut after_unwritten = KeptPaymentOutcome::merge(
            Some(&after_failed),
            &PayOutcome::PaidOutcomeUnwritten { attempt_id: id },
        )
        .expect("paid outcome unwritten supersedes failed");
        assert!(!after_unwritten.acknowledged);
        after_unwritten.acknowledged = true;

        let paid = PayOutcome::Paid {
            attempt_id: id,
            proof_msg_id: Some("123e4567-e89b-42d3-a456-426614174000".into()),
        };
        let after_paid = KeptPaymentOutcome::merge(Some(&after_unwritten), &paid)
            .expect("paid supersedes paid outcome unwritten");
        assert!(!after_paid.acknowledged);
        assert_eq!(after_paid.outcome, StoredOutcome::of(&paid));

        // Never downgrades back from Paid to Failed, Resolved, or Pending.
        assert!(KeptPaymentOutcome::merge(Some(&after_paid), &failed).is_none());
        assert!(KeptPaymentOutcome::merge(Some(&after_paid), &pending).is_none());
        assert!(KeptPaymentOutcome::merge(
            Some(&after_paid),
            &PayOutcome::Resolved { attempt_id: id }
        )
        .is_none());
    }

    #[test]
    fn test_outcome_merge_restore_keeps_higher_rank_and_union_ack_on_equal() {
        let id = attempt();
        let pending = KeptPaymentOutcome {
            attempt_id: id.to_text(),
            outcome: StoredOutcome::Pending,
            acknowledged: true,
        };
        let paid_unack = KeptPaymentOutcome {
            attempt_id: id.to_text(),
            outcome: StoredOutcome::Paid { proof_msg_id: None },
            acknowledged: false,
        };
        let paid_ack = KeptPaymentOutcome {
            attempt_id: id.to_text(),
            outcome: StoredOutcome::Paid { proof_msg_id: None },
            acknowledged: true,
        };
        assert_eq!(
            KeptPaymentOutcome::merge_restore(&paid_unack, &pending),
            paid_unack
        );
        assert_eq!(
            KeptPaymentOutcome::merge_restore(&pending, &paid_unack),
            paid_unack
        );
        assert_eq!(
            KeptPaymentOutcome::merge_restore(&paid_unack, &paid_ack),
            paid_ack
        );
    }
}
