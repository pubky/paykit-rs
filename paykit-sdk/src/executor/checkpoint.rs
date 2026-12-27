//! The restored executor's own previously accepted grant and complete ledger.

use paykit_lib::allowances::{check_successor, Ledger};
use paykit_lib::derive::natural_key;
use paykit_lib::records::AllowanceRecord;
use paykit_lib::{AllowanceId, AttemptId, Body, Collection};
use pubky_dispatch_client::app::{App, KeptOp, RecordTarget};
use pubky_dispatch_core::chain::TransitionProof;
use pubky_dispatch_core::enc::{hash, serde_b64};
use pubky_dispatch_core::ops::{Condition, RecordVersion, SignedOp};
use pubky_dispatch_core::sig::SignedDoc;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use super::approval::ApprovedOpening;
use super::believed::believed_ledger;
use super::evidence::AppliedRecord;
use crate::activity::dispatch_collection;
use crate::allowances::allowance_target;

/// Signed originals the executor accepted before the backup. The grant names the initial
/// ledger application. A later accepted checkpoint keeps its complete signed value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutorCheckpoint {
    /// Set by the restore transaction. A first-use grant or subsequent signed service
    /// observations alone cannot clear the need for independent wallet history.
    pub(crate) restored: bool,
    #[serde(with = "serde_b64")]
    pub(crate) counterparty: [u8; 32],
    pub(crate) allowance_id: String,
    pub(super) grant: GrantEvidence,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) later: Option<KeptOp>,
    pub(super) signers: ReservationSigners,
    /// The user's confirmed resumes of the Allowance after a restore (Paykit spec 8.3,
    /// Resuming on confirmation). Absent in a checkpoint never resumed.
    pub(crate) resumed: Option<ConfirmedResume>,
    /// Reconciled in full since the last restore: a read took the wallet's complete history,
    /// every entry's claim included, and verified the ledger's continuation from this
    /// checkpoint (Paykit spec 8.3, Resuming the same executor). With no confirmation held it
    /// says that none is needed ([`crate::AllowanceView::resume_needed`]); beside a resume
    /// confirmed since the restore, only that later reads may skip settled entries
    /// ([`Self::read_in_full`]). It holds only while a read still verifies that: every restore
    /// clears it, and so does a read that no longer establishes the ledger, in its own commit.
    /// A read that says nothing of the records now verifies nothing and clears nothing, and
    /// this alone never lets a payment go: each verifies the ledger by a read of its own.
    /// Absent means not.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) same_executor: bool,
}

/// Whether a restored executor needs its user's resume confirmation before it pays
/// automatically again, whatever else it needs (Paykit spec 8.3, Resuming on confirmation):
/// never for one not restored; for one confirmed since its last restore, only once the
/// ledger's continuation from the version it kept no longer verifies (`continues`); always
/// for one whose restored state holds an earlier confirmation, complete history or not,
/// which keeps what that confirmation counted spent; and for one that holds none, unless
/// Resuming the same executor holds: the wallet's complete history (`complete`) and the
/// ledger's verified continuation from its checkpoint. A restore that isn't clean also needs
/// the Allowance's own confirmation in every case (Ends reach the executor), which the
/// consent list holds apart from this.
pub(crate) fn needs_resume_confirmation(
    checkpoint: &ExecutorCheckpoint,
    complete: bool,
    continues: bool,
) -> bool {
    if !checkpoint.restored {
        return false;
    }
    match &checkpoint.resumed {
        Some(resumed) if resumed.current => !continues,
        Some(_) => true,
        None => !(complete && continues),
    }
}

/// What the user's confirmations of a resume after a restore keep (Paykit spec 8.3, Resuming
/// on confirmation). `spent` only grows: each confirmation adds every attempt its ledger
/// listed that wasn't `done` and every `totals.failed` item, and no read or restore takes
/// one away.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfirmedResume {
    /// Each attempt counted spent for good, with its obligation, which is never paid
    /// automatically again; sorted by attempt, each once.
    pub(super) spent: Vec<ResumedAttempt>,
    /// Confirmed since the last restore: only then do the executor's own lookups answer, and
    /// only for the attempts this installation journals after the confirmation. A restore
    /// clears it, and the user is asked again.
    pub(crate) current: bool,
    /// What the last confirmation's ledger had compacted into its totals that no compaction
    /// receipt this installation held then accounts for, such as a compaction the
    /// installation a backup came from wrote after it: the totals the user confirmed stand in
    /// for those receipts (Paykit spec 8.3, Resuming on confirmation; Paykit wire 5.5).
    pub(super) uncovered: ConfirmedTotals,
}

/// Compacted totals a confirmation stands for: the entry count and the paid amount, as a
/// scaled integer in decimal digits.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfirmedTotals {
    count: u64,
    spent: String,
}

impl Default for ConfirmedTotals {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

impl ConfirmedTotals {
    /// Totals of `count` entries paying `spent`, scaled.
    pub(super) fn new(count: u64, spent: u128) -> Self {
        Self {
            count,
            spent: spent.to_string(),
        }
    }

    /// The entry count and scaled amount; `None` for a stored amount that doesn't parse.
    pub(super) fn get(&self) -> Option<(u64, u128)> {
        let spent: u128 = self.spent.parse().ok()?;
        (spent.to_string() == self.spent).then_some((self.count, spent))
    }
}

/// One attempt a confirmed resume counted spent for good.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResumedAttempt {
    /// The attempt ID, as the wire spells it.
    attempt: String,
    #[serde(with = "serde_b64")]
    obligation: [u8; 32],
}

impl ConfirmedResume {
    /// Add `attempts`, each once: the set only grows.
    pub(super) fn add(&mut self, attempts: impl IntoIterator<Item = (AttemptId, [u8; 32])>) {
        let mut all: BTreeMap<String, [u8; 32]> = self
            .spent
            .drain(..)
            .map(|kept| (kept.attempt, kept.obligation))
            .collect();
        for (attempt, obligation) in attempts {
            all.entry(attempt.to_text()).or_insert(obligation);
        }
        self.spent = all
            .into_iter()
            .map(|(attempt, obligation)| ResumedAttempt {
                attempt,
                obligation,
            })
            .collect();
    }

    /// Every attempt counted spent for good, with its obligation; `None` for a stored one that
    /// doesn't parse.
    pub(super) fn attempts(&self) -> Option<Vec<(AttemptId, [u8; 32])>> {
        self.spent
            .iter()
            .map(|kept| {
                let id = AttemptId::parse(&kept.attempt).ok()?;
                (id.to_text() == kept.attempt).then_some((id, kept.obligation))
            })
            .collect()
    }

    /// Sorted by attempt, each once, and every attempt in its wire form.
    fn bound(&self) -> bool {
        self.attempts().is_some()
            && self.uncovered.get().is_some()
            && self.spent.windows(2).all(|p| p[0].attempt < p[1].attempt)
    }
}

/// Certificates of accepted reservation batches, shared by the openings they signed.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ReservationSigners(Vec<ReservationSigner>);

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReservationSigner {
    cert: SignedDoc,
    /// Attempt ID to the hash of the exact signed opening operation in that batch.
    openings: BTreeMap<String, [u8; 32]>,
}

impl ReservationSigners {
    pub(super) fn certificates(&self) -> impl Iterator<Item = &SignedDoc> {
        self.0.iter().map(|signer| &signer.cert)
    }

    pub(super) fn keep(&mut self, id: String, opening: [u8; 32], cert: &SignedDoc) -> Option<()> {
        for signer in &self.0 {
            if let Some(hash) = signer.openings.get(&id) {
                return (hash == &opening && &signer.cert == cert).then_some(());
            }
        }
        if let Some(signer) = self.0.iter_mut().find(|s| &s.cert == cert) {
            signer.openings.insert(id, opening);
        } else {
            self.0.push(ReservationSigner {
                cert: cert.clone(),
                openings: BTreeMap::from([(id, opening)]),
            });
        }
        Some(())
    }

    pub(super) fn original<'a>(&self, id: AttemptId, op: &'a KeptOp) -> Option<Cow<'a, KeptOp>> {
        let id = id.to_text();
        let Some((cert, hash)) = self
            .0
            .iter()
            .find_map(|s| Some((&s.cert, s.openings.get(&id)?)))
        else {
            return Some(Cow::Borrowed(op));
        };
        if &op.op.doc_hash().ok()? != hash {
            return None;
        }
        if cert == &op.cert {
            return Some(Cow::Borrowed(op));
        }
        Some(Cow::Owned(KeptOp {
            cert: cert.clone(),
            ..op.clone()
        }))
    }

    fn bound(&self, identity: &[u8; 32], executor: [u8; 16]) -> bool {
        let mut seen = HashSet::new();
        self.0.iter().all(|signer| {
            paykit_lib::scopes::verify_certificate(&signer.cert, identity).is_ok_and(|cert| {
                cert.app_id() == executor && cert.holds_scope("paykit_allowance_execute")
            }) && !signer.openings.is_empty()
                && signer.openings.keys().all(|id| {
                    AttemptId::parse(id).is_ok_and(|a| a.to_text() == *id && seen.insert(a))
                })
        })
    }

    pub(super) fn retain(&mut self, ledger: &Ledger) {
        let active: HashSet<_> = ledger
            .entries
            .iter()
            .map(|e| e.attempt_id.to_text())
            .chain(ledger.failed.iter().map(|e| e.attempt_id.to_text()))
            .collect();
        self.0.retain_mut(|signer| {
            signer.openings.retain(|id, _| active.contains(id));
            !signer.openings.is_empty()
        });
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum GrantEvidence {
    /// Installed by the Dispatch client's applied-local transaction for this grant batch.
    AwaitingProof {
        #[serde(with = "serde_b64")]
        value_hash: [u8; 32],
    },
    Verified {
        write: KeptOp,
    },
}

/// The installed and selected backups can retain different accepted writes. Preserve each
/// independently bound history until their exact applications can be ordered.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExecutorHistory(pub(crate) Vec<ExecutorCheckpoint>);

impl ExecutorHistory {
    pub(crate) fn bound(
        &self,
        binder: &crate::state::Binder<'_>,
        record_key: &[u8; 32],
        executor: [u8; 16],
    ) -> bool {
        !self.0.is_empty()
            && self.0.iter().all(|c| {
                let Ok(id) = AllowanceId::parse(&c.allowance_id) else {
                    return false;
                };
                let target = allowance_target(&c.counterparty, &id);
                if binder.record_key(&target).ok().as_ref() != Some(record_key) {
                    return false;
                }
                let Ok(ledger) = binder.record_key(&ledger_target(&c.counterparty, &id)) else {
                    return false;
                };
                let write = |kept: &KeptOp, key: &[u8; 32]| -> Option<()> {
                    let cert =
                        paykit_lib::scopes::verify_certificate(&kept.cert, binder.identity())
                            .ok()?;
                    let op = pubky_dispatch_core::ops::SignedOp::verify_with_cert(
                        &kept.op,
                        &cert,
                        binder.identity(),
                    )
                    .ok()?;
                    let p = TransitionProof::peek(kept.proof.as_ref()?).ok()?;
                    p.check_binds(&op).ok()?;
                    p.record_revision().ok()?;
                    let pubky_dispatch_core::ops::OpKind::RecordPut(put) = &op.body().kind else {
                        return None;
                    };
                    (put.key == *key && cert.app_id() == executor).then_some(())
                };
                let grant = match &c.grant {
                    GrantEvidence::AwaitingProof { .. } => {
                        c.later.is_none() && c.signers.0.is_empty()
                    }
                    GrantEvidence::Verified { write: kept } => write(kept, record_key).is_some(),
                };
                grant
                    && c.resumed.as_ref().is_none_or(ConfirmedResume::bound)
                    && c.signers.bound(binder.identity(), executor)
                    && c.later
                        .as_ref()
                        .is_none_or(|kept| write(kept, &ledger).is_some())
            })
    }

    pub(crate) fn include(&mut self, other: Self) {
        for checkpoint in other.0 {
            if !self.0.contains(&checkpoint) {
                self.0.push(checkpoint);
            }
        }
    }

    /// Whether a provider loss ended the history any copy's grant applied in
    /// ([`ExecutorCheckpoint::lost`]).
    pub(super) fn lost(&self, app: &App) -> bool {
        self.0.iter().any(|copy| copy.lost(app))
    }

    pub(super) fn selected(
        &self,
        app: &App,
        key: &[u8; 32],
        opening: &ApprovedOpening,
    ) -> Option<ExecutorCheckpoint> {
        let first = self.0.first()?;
        let mut verified = Vec::new();
        for source in &self.0 {
            if source.counterparty != first.counterparty
                || source.allowance_id != first.allowance_id
            {
                return None;
            }
            if matches!(source.grant, GrantEvidence::Verified { .. }) {
                verified.push((source, source.accepted(app, key, opening)?));
            }
        }
        let Some((_, original)) = verified.first() else {
            return self
                .0
                .iter()
                .all(|source| source == first && source.later.is_none())
                .then(|| first.clone());
        };
        // The applied-local marker can only match the authenticated original grant.
        // Its backup contains no ledger write to order with the verified checkpoints.
        let value_hash = hash(&original.grant.value);
        if self.0.iter().any(|source| {
            matches!(&source.grant, GrantEvidence::AwaitingProof { value_hash: pending }
                if *pending != value_hash || source.later.is_some())
        }) {
            return None;
        }
        verified.sort_by_key(|(_, accepted)| accepted.application.revision);
        // A copy holding a confirmed resume took the ledger it read then as its kept version,
        // on its user's confirmation rather than by stepping from an earlier copy: the copies
        // ordered before it need not lead to it step by step, and give only what their own
        // confirmations counted spent, below. A restore in place over that installation keeps
        // the confirmation as protective state and asks again (Paykit spec 8.3, Resuming on
        // confirmation; 7.2, What a restore loses).
        //
        // Every pair still passes the rest of the rules from one version to the next: the
        // same grant, one ledger for one revision, and the ledger's successor checks, which
        // allow a jump of several writes. Only the step-by-step continuation is left out
        // before the copy holding the last confirmation (Paykit spec 8.3, From one version to
        // the next).
        let anchor = verified
            .iter()
            .rposition(|(source, _)| source.resumed.is_some())
            .unwrap_or(0);
        for (index, pair) in verified.windows(2).enumerate() {
            let (older, a) = &pair[0];
            let (_, b) = &pair[1];
            let stepwise = index >= anchor;
            let Body::AllowanceProposal(proposed) = a.record.proposal.body() else {
                return None;
            };
            // The grant already pins its original zero. A retained complete checkpoint
            // under that grant can follow a later write. Two noninitial checkpoints
            // still need the exact predecessor between them (Paykit spec 8.3).
            if a.grant.revision != b.grant.revision
                || a.application.revision == b.application.revision && a.ledger != b.ledger
                || (stepwise
                    && a.application.revision != b.application.revision
                    && !(b.application.follows(&a.application)
                        || older.later.is_none() && b.application.pins_write_after(&a.application)))
                || check_successor(
                    &proposed.terms,
                    &a.ledger,
                    a.application.at_ms,
                    &b.ledger,
                    b.application.at_ms,
                )
                .is_err()
            {
                return None;
            }
        }
        let (latest, accepted) = verified.last()?;
        let mut selected = (*latest).clone();
        // Whatever any copy's confirmed resume counted spent stays spent (Paykit spec 8.3,
        // Resuming on confirmation); a copy's confirmation counts only for that copy.
        for (source, _) in &verified {
            if let Some(resumed) = &source.resumed {
                let attempts = resumed.attempts()?;
                selected
                    .resumed
                    .get_or_insert_with(ConfirmedResume::default)
                    .add(attempts);
            }
        }
        if verified.len() > 1 {
            for (source, _) in &verified {
                for signer in &source.signers.0 {
                    for (id, hash) in &signer.openings {
                        selected.signers.keep(id.clone(), *hash, &signer.cert)?;
                    }
                }
            }
            selected.signers.retain(&accepted.ledger);
        }
        Some(selected)
    }
}

pub(super) fn ledger_target(counterparty: &[u8; 32], id: &AllowanceId) -> RecordTarget {
    RecordTarget::new(
        dispatch_collection(Collection::AllowanceLedgers, None),
        &natural_key::allowance(counterparty, id),
    )
}

pub(super) struct AcceptedLedger {
    pub(super) grant: AppliedRecord,
    pub(super) record: AllowanceRecord,
    pub(super) application: AppliedRecord,
    pub(super) ledger: Ledger,
}

impl AcceptedLedger {
    /// Whether the grant was written again after a provider loss. The payments of the lost
    /// history can no longer be dated, so no complete history of the wallet reconciles with
    /// its ledger: the executor's own lookups answer instead, for the attempts made since
    /// (Paykit spec 8.3, After provider loss).
    pub(super) fn granted_again(&self) -> bool {
        self.record.grants.len() > 1
    }
}

impl ExecutorCheckpoint {
    /// Whether this app followed its own ledger up to now: never restored since the state was
    /// written, or resumed since. A restored copy can be older than its last use, and nothing
    /// in it tells.
    pub(super) fn followed(&self) -> bool {
        !self.restored
            || self.same_executor
            || self.resumed.as_ref().is_some_and(|resumed| resumed.current)
    }

    /// Whether every entry of the ledger was reconciled with its claim since the last restore,
    /// so that a read may leave a settled one's claim unread: never restored, or one full read
    /// on the wallet's complete history ended well since (Paykit spec 8.3, Resuming the same
    /// executor). A resume the user confirmed isn't enough: without a complete history no
    /// entry was read for it, and beside one its own read must take every entry first.
    pub(super) fn read_in_full(&self) -> bool {
        !self.restored || self.same_executor
    }

    /// Whether this copy's grant applied before `generation`, so that a grant confirmed in it
    /// is another copy's. `false` for a grant not read back yet.
    pub(super) fn granted_before(&self, generation: u64) -> bool {
        let GrantEvidence::Verified { write } = &self.grant else {
            return false;
        };
        SignedOp::peek(&write.op).is_ok_and(|op| op.body().generation < generation)
    }

    /// The version its proof gives the write this copy's grant applied in; `None` for a grant
    /// not read back yet.
    pub(super) fn grant_version(&self) -> Option<RecordVersion> {
        let GrantEvidence::Verified { write } = &self.grant else {
            return None;
        };
        let proof = TransitionProof::peek(write.proof.as_ref()?).ok()?;
        let applied = proof.record_revision().ok()?;
        Some(RecordVersion::new(applied.generation, applied.seq))
    }

    /// Whether the last provider loss ended the history this copy's grant applied in: no
    /// payment stands on it, and only the resume after that loss reads it on (Paykit spec
    /// 8.3, After provider loss). `false` for a grant not read back yet.
    pub(super) fn lost(&self, app: &App) -> bool {
        let lost = app.own_identity().body().recovery_from;
        lost.is_some_and(|lost| self.granted_before(lost.saturating_add(1)))
    }

    /// The grant and ledger this copy accepted, verified again from its signed originals:
    /// the first grant with its original ledger, or the grant written again after a provider
    /// loss with the ledger of the same batch, and the last ledger accepted since under it
    /// (Paykit spec 8.3, A grant implies a ledger, After provider loss). It says nothing of
    /// a loss since: [`Self::lost`] does.
    pub(super) fn accepted(
        &self,
        app: &App,
        permanent_key: &[u8; 32],
        opening: &ApprovedOpening,
    ) -> Option<AcceptedLedger> {
        let id = AllowanceId::parse(&self.allowance_id).ok()?;
        let target = allowance_target(&self.counterparty, &id);
        let ledger_target = ledger_target(&self.counterparty, &id);
        let ledger_key = app.record_key(&ledger_target).ok()?;
        if app.record_key(&target).ok()? != *permanent_key {
            return None;
        }
        let own = app.identity();
        let GrantEvidence::Verified { write } = &self.grant else {
            return None;
        };
        let grant = AppliedRecord::established(app, &target, write)?;
        let initial = &opening.ledger;
        let original = &opening.record;
        let record =
            AllowanceRecord::bind(&grant.value, &own, app.naming_key(), permanent_key).ok()?;
        let mut without_grant = record.clone();
        without_grant.grant = None;
        without_grant.grants.clear();
        if without_grant.to_json().ok()? != original.to_json().ok()? {
            return None;
        }
        let (signed, _) = record.current_grant(&own)?;
        let Body::AllowanceProposal(proposed) = record.proposal.body() else {
            return None;
        };
        let grant_entry = record.grants.last()?;
        // Written again after a loss, over this app's own earlier grant, on a confirmed resume.
        let again = record.grants.len() > 1;
        let begins = if again {
            self.resumed.is_some()
                && self.later.is_some()
                && record
                    .grants
                    .iter()
                    .all(|entry| entry.grant.app_id == app.app_id())
        } else {
            grant.follows(&opening.permanent)
                && opening.grant_pins_pending(&grant)
                && opening.deletion.seq < grant.revision.seq
                && grant
                    .op
                    .body()
                    .conditions
                    .contains(&Condition::RecordCurrent {
                        key: ledger_key,
                        revision: initial.revision,
                        deleted: false,
                    })
        };
        // No loss lies between a generation and the one the grant applied in.
        let lost = app.own_identity().body().recovery_from;
        let applied = grant.revision.generation;
        let same_history = |generation: u64| {
            generation <= applied && lost.is_none_or(|lost| (generation > lost) == (applied > lost))
        };
        if !begins
            || !initial.cert.holds_scope("paykit_allowance")
            || !grant.cert.holds_scope("paykit_allowance_execute")
            || record.grant.as_ref() != Some(signed)
            || record.end.is_some()
            || record.conflicted.is_some()
            || grant_entry.built_on != grant.expected
            || signed.app_id != app.app_id()
            || grant.op.body().app_id != Some(app.app_id())
            // A grant confirmed in one generation can apply in a later one of the same
            // history, its batch kept and sent again after an orderly change: its
            // `confirmed_generation` stays the user's (Paykit spec 8.3, "After provider loss").
            || signed.confirmed_generation < proposed.allower_generation
            || !same_history(signed.confirmed_generation)
            || !(again || same_history(proposed.allower_generation))
        {
            return None;
        }
        let mut ledger = opening.zero.clone();
        let mut application = initial.clone();
        if let Some(held) = &self.later {
            let newer = AppliedRecord::established(app, &ledger_target, held)?;
            let under_grant = newer
                .op
                .body()
                .conditions
                .contains(&Condition::RecordCurrent {
                    key: *permanent_key,
                    revision: grant.revision,
                    deleted: false,
                })
                || again && newer.in_batch_of(&grant);
            if !under_grant
                || newer.op.body().app_id != Some(app.app_id())
                || newer.revision.seq <= grant.revision.seq
            {
                return None;
            }
            let next =
                believed_ledger(app, &ledger_target, permanent_key, &record, &newer, None).ok()?;
            check_successor(
                &proposed.terms,
                &ledger,
                application.at_ms,
                &next,
                newer.at_ms,
            )
            .ok()?;
            ledger = next;
            application = newer;
        }
        Some(AcceptedLedger {
            grant,
            record,
            application,
            ledger,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkpoint() -> ExecutorCheckpoint {
        ExecutorCheckpoint {
            restored: true,
            counterparty: [1; 32],
            allowance_id: "d0efffb7-191b-4709-b6c7-e343af5500b4".into(),
            grant: GrantEvidence::AwaitingProof {
                value_hash: [2; 32],
            },
            later: None,
            signers: ReservationSigners::default(),
            resumed: None,
            same_executor: false,
        }
    }

    #[test]
    fn test_checkpoint_without_resumed_reads_as_never_resumed() {
        // A checkpoint stored before resumes existed reads as never resumed, which it was
        // (Paykit spec 8.3, Resuming on confirmation); no other shape is accepted.
        let mut value = serde_json::to_value(checkpoint()).unwrap();
        let object = value.as_object_mut().unwrap();
        assert!(object.remove("resumed").is_some());
        let read: ExecutorCheckpoint = serde_json::from_value(value.clone()).unwrap();
        assert!(read.resumed.is_none());
        assert!(read == checkpoint());
        value
            .as_object_mut()
            .unwrap()
            .insert("unknown".into(), serde_json::Value::Bool(true));
        assert!(serde_json::from_value::<ExecutorCheckpoint>(value).is_err());
    }

    #[test]
    fn test_checkpoint_resumed_set_only_grows_and_binds_sorted() {
        let id = |n: u8| AttemptId::from_bytes([n; 16]);
        let mut resumed = ConfirmedResume::default();
        resumed.add([(id(3), [3; 32]), (id(1), [1; 32])]);
        resumed.add([(id(1), [9; 32]), (id(2), [2; 32])]);
        assert_eq!(
            resumed.attempts().unwrap(),
            vec![(id(1), [1; 32]), (id(2), [2; 32]), (id(3), [3; 32])],
            "an attempt keeps the obligation it was first counted with, each once"
        );
        assert!(resumed.bound());
        let mut written = checkpoint();
        written.resumed = Some(resumed.clone());
        let read: ExecutorCheckpoint =
            serde_json::from_slice(&serde_json::to_vec(&written).unwrap()).unwrap();
        assert!(read == written);
        // Out of order, repeated or not in wire form, a stored set doesn't bind.
        let mut unsorted = resumed.clone();
        unsorted.spent.reverse();
        assert!(!unsorted.bound());
        let mut repeated = resumed.clone();
        repeated.spent.push(resumed.spent[2].clone());
        assert!(!repeated.bound());
        let mut totals = resumed.clone();
        totals.uncovered = ConfirmedTotals::new(2, 1_500_000_000);
        assert!(totals.bound());
        assert_eq!(totals.uncovered.get(), Some((2, 1_500_000_000)));
        for spent in ["", "01", "-1", "1.5", "x"] {
            totals.uncovered.spent = spent.into();
            assert!(!totals.bound(), "{spent}");
        }
        let mut garbled = resumed;
        garbled.spent[0].attempt = "not an attempt".into();
        assert!(!garbled.bound());
        assert!(garbled.attempts().is_none());
    }
}
