//! Whether a ledger this app is shown may be believed (Paykit spec 8.3, Who wrote it, Last
//! ledger version; Paykit wire 5.5): one judgement for the payment read, the resume read, the
//! kept checkpoint and the amounts an Allowance's view shows.

use std::collections::HashMap;

use paykit_lib::allowances::Ledger;
use paykit_lib::records::{bind_ledger, AllowanceRecord};
use paykit_lib::AllowanceId;
use pubky_dispatch_client::app::{App, KeptOp, RecordTarget};
use pubky_dispatch_core::ops::{Condition, OpKind, RecordVersion, SignedOp};
use pubky_dispatch_core::shared::ApplicationRef;

use super::checkpoint::ledger_target;
use super::evidence::AppliedRecord;
use super::restore::ledger_behind_kept;
use super::ExecutorHistory;
use crate::allowances::allowance_target;
use crate::state::key;
use crate::{Paykit, Result};

/// Why a ledger shown isn't believed.
pub(super) enum Doubt {
    /// Built before the version this app kept: the reason of the rollback alarm it raises.
    Behind(&'static str),
    /// It isn't this Allowance's ledger, or its writer may not write it.
    NotAccepted,
}

/// The ledger `shown` at `target`, where it may be believed for the Allowance `record`, at
/// `permanent_key`:
///
/// - it is that Allowance's, by its key, its members and the signed acceptance (Paykit wire
///   5.5);
/// - it isn't built before `kept`, the write this app accepted last, if it accepted one
///   (Paykit spec 8.3, Last ledger version);
/// - its writer may write it: the first write is the acceptance's, which states nothing paid,
///   and every later one is of the executor whose grant the Allowance record held at the
///   version the write was conditioned on (Paykit spec 8.3, Who wrote it).
pub(super) fn believed_ledger(
    app: &App,
    target: &RecordTarget,
    permanent_key: &[u8; 32],
    record: &AllowanceRecord,
    shown: &AppliedRecord,
    kept: Option<ApplicationRef>,
) -> std::result::Result<Ledger, Doubt> {
    let own = app.identity();
    let ledger = app
        .record_key(target)
        .ok()
        .and_then(|key| bind_ledger(&shown.value, &own, app.naming_key(), &key, record).ok())
        .ok_or(Doubt::NotAccepted)?;
    if let Some(reason) =
        kept.and_then(|kept| ledger_behind_kept(Some((shown.revision, shown.expected)), kept))
    {
        return Err(Doubt::Behind(reason));
    }
    let written = if shown.expected == RecordVersion::NONE {
        shown.cert.holds_scope("paykit_allowance")
            && shown.value
                == Ledger::initial_value(
                    &record.counterparty,
                    &record.allowance_id,
                    &ledger.acceptance,
                )
    } else {
        shown.cert.holds_scope("paykit_allowance_execute")
            && built_on(permanent_key, &shown.op.body().conditions)
                .and_then(|at| record.executor_at(&own, at).ok()?)
                .is_some_and(|executor| shown.op.body().app_id == Some(executor))
    };
    written.then_some(ledger).ok_or(Doubt::NotAccepted)
}

/// The version of the Allowance record at `permanent_key` that a write on `conditions` names:
/// its `record_version`, or without one the position its `record_current` names, which is the
/// version unless a recovery upload brought that write (Paykit wire 5.4, The executor at a
/// version).
fn built_on(permanent_key: &[u8; 32], conditions: &[Condition]) -> Option<RecordVersion> {
    let named = conditions.iter().find_map(|condition| match condition {
        Condition::RecordVersion { key, version } if key == permanent_key => Some(*version),
        _ => None,
    });
    named.or_else(|| {
        conditions.iter().find_map(|condition| match condition {
            Condition::RecordCurrent {
                key,
                revision,
                deleted: false,
            } if key == permanent_key => {
                Some(RecordVersion::new(revision.generation, revision.seq))
            }
            _ => None,
        })
    })
}

/// The record writes this app holds, by record key, read once for every view of a list.
pub(crate) struct HeldWrites(HashMap<[u8; 32], KeptOp>);

impl HeldWrites {
    pub(crate) fn of(ops: Vec<KeptOp>) -> Self {
        let keyed = |kept: KeptOp| match &SignedOp::peek(&kept.op).ok()?.body().kind {
            OpKind::RecordPut(put) => Some((put.key, kept)),
            _ => None,
        };
        Self(ops.into_iter().filter_map(keyed).collect())
    }
}

impl Paykit {
    /// The ledger of the Allowance `id` with `counterparty` as this app's copy shows it, where
    /// it may be believed ([`believed_ledger`]), for its views: from local state alone, by the
    /// checks of the executor's own read. The executor also holds it against the last write it
    /// accepted; any other app has accepted none.
    pub(crate) async fn believed_copy(
        &self,
        counterparty: &[u8; 32],
        id: &AllowanceId,
        writes: &HeldWrites,
    ) -> Result<Option<Ledger>> {
        let permanent = allowance_target(counterparty, id);
        let target = ledger_target(counterparty, id);
        let (Some(allowance), Some(shown)) = (
            Box::pin(self.applied_copy(&permanent, writes)).await?,
            Box::pin(self.applied_copy(&target, writes)).await?,
        ) else {
            return Ok(None);
        };
        let key = self.app.record_key(&permanent)?;
        // A copy of the Allowance record older than the one the ledger was built on can't say
        // who the executor was there.
        let built_on = built_on(&key, &shown.op.body().conditions);
        if built_on.is_some_and(|at| at > allowance.version()) {
            return Ok(None);
        }
        let own = self.identity();
        let Ok(record) = AllowanceRecord::bind(&allowance.value, &own, self.app.naming_key(), &key)
        else {
            return Ok(None);
        };
        let mut kept = None;
        let history = self
            .local_get::<ExecutorHistory>(&key::executor_checkpoint(&key))
            .await?;
        for later in history
            .iter()
            .flat_map(|history| &history.0)
            .filter_map(|copy| copy.later.as_ref())
        {
            let Some(accepted) = AppliedRecord::established(&self.app, &target, later) else {
                return Ok(None);
            };
            kept = kept.max(Some(accepted.revision));
        }
        Ok(believed_ledger(&self.app, &target, &key, &record, &shown, kept).ok())
    }

    /// The write this app holds at `target`, with its proof and nothing in doubt about it,
    /// unless the record is paused until its user confirms it (Paykit spec 6).
    async fn applied_copy(
        &self,
        target: &RecordTarget,
        writes: &HeldWrites,
    ) -> Result<Option<AppliedRecord>> {
        let key = self.app.record_key(target)?;
        let Some(held) = self.app.shared_record(&key).await? else {
            return Ok(None);
        };
        if self.pause_seen_held(&held).await?.paused {
            return Ok(None);
        }
        Ok(writes
            .0
            .get(&key)
            .and_then(|kept| AppliedRecord::current(&self.app, target, &held, kept)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_built_on_takes_the_version_named_before_an_uploads_position() {
        // Over a write a recovery upload brought, the two differ (Paykit wire 5.4).
        let allowance = [1; 32];
        let current = |key| Condition::RecordCurrent {
            key,
            revision: ApplicationRef {
                generation: 2,
                seq: 9,
                item_hash: [3; 32],
            },
            deleted: false,
        };
        let version = |key| Condition::RecordVersion {
            key,
            version: RecordVersion::new(1, 4),
        };
        for (conditions, named) in [
            (vec![current(allowance), version(allowance)], Some((1, 4))),
            (vec![version(allowance), current(allowance)], Some((1, 4))),
            (vec![current(allowance), version([2; 32])], Some((2, 9))),
            (vec![current([2; 32]), version([2; 32])], None),
        ] {
            let named = named.map(|(generation, version)| RecordVersion::new(generation, version));
            assert_eq!(built_on(&allowance, &conditions), named);
        }
    }
}
