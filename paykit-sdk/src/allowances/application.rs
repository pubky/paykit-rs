//! Match a prepared Allowance reply against the original applied operation batch.

use crate::error::{PaykitError, Result};
use paykit_lib::collections::Collection;
use pubky_dispatch_client::app::{App, KeptOp};
use pubky_dispatch_core::chain::TransitionProof;
use pubky_dispatch_core::enc::hash;
use pubky_dispatch_core::ops::RecordVersion;
use pubky_dispatch_core::ops::{BatchRef, Condition, OpBody, OpKind, SignedOp};
use pubky_dispatch_core::records::IdentityDoc;
use pubky_dispatch_core::sealed::SealedValue;
use std::collections::BTreeMap;

pub(super) type RecordWrite = (Vec<Condition>, OpKind);

/// The client picks the random batch ID during submission. Commit to every other
/// member of each operation, including the random seals and application conditions.
pub(super) fn prepared_member(
    own: [u8; 32],
    app_id: [u8; 16],
    generation: u64,
    count: u64,
    conditions: &[Condition],
    kind: &OpKind,
) -> Result<[u8; 32]> {
    // The native client signs a kept batch again in the generation it sends it in. A single
    // kept deletion keeps its source's generation. A batch of several writes, the
    // acceptance, commits to its ordered writes and every signed guard, not to the
    // generation it is signed in: that is checked apart, in the grant's history after the
    // last provider loss (`applied_applications`; Pubky Dispatch spec, Section 12.5).
    let generation = match kind {
        OpKind::RecordPut(put) if count == 1 && put.value_sealed.looks_like_delete() => {
            put.expected_version.generation
        }
        _ if count > 1 => 0,
        _ => generation,
    };
    let body = OpBody {
        identity: own,
        app_id: Some(app_id),
        generation,
        batch: BatchRef { id: [0; 16], count },
        conditions: conditions.to_vec(),
        kind: kind.clone(),
    };
    Ok(hash(&body.to_json().map_err(|_| PaykitError::corrupt())?))
}

pub(super) fn prepared_application(
    own: [u8; 32],
    app_id: [u8; 16],
    generation: u64,
    operations: &[RecordWrite],
) -> Result<[u8; 32]> {
    let count = operations.len() as u64;
    let mut bytes = Vec::with_capacity(32 * operations.len());
    for (conditions, kind) in operations {
        bytes.extend(prepared_member(
            own, app_id, generation, count, conditions, kind,
        )?);
    }
    Ok(hash(&bytes))
}

pub(super) fn seals(operations: &[RecordWrite]) -> Result<Vec<SealedValue>> {
    operations
        .iter()
        .map(|(_, op)| {
            let OpKind::RecordPut(put) = op else {
                return Err(PaykitError::corrupt());
            };
            Ok(put.value_sealed.clone())
        })
        .collect()
}

/// Rebuild the checked write with its original random sealing, and say whether it could be.
/// Every visible input and the opened value must still match, including the selected pending
/// application. Under a changed epoch, value or condition the saved seals never match again,
/// and `operations` stay as they are.
pub(super) fn restore_seals(
    app: &App,
    operations: &mut [RecordWrite],
    saved: &[SealedValue],
    commitment: [u8; 32],
) -> Result<bool> {
    if operations.len() != saved.len() {
        return Ok(false);
    }
    let mut restored = operations.to_vec();
    for ((_, op), seal) in restored.iter_mut().zip(saved) {
        let OpKind::RecordPut(put) = op else {
            return Err(PaykitError::corrupt());
        };
        if seal.data_epoch != put.value_sealed.data_epoch || seal.scope != put.policy.read_scope {
            return Ok(false);
        }
        let Some(scope) = app.scope_key(seal.data_epoch, &seal.scope) else {
            return Ok(false);
        };
        let open = |value: &SealedValue| {
            value
                .open(&scope, &app.identity(), &put.key)
                .map_err(|_| PaykitError::corrupt())
        };
        if open(seal)? != open(&put.value_sealed)? {
            return Ok(false);
        }
        put.value_sealed = seal.clone();
    }
    let application = prepared_application(
        app.identity(),
        app.app_id(),
        app.own_identity().generation(),
        &restored,
    )?;
    if application != commitment {
        return Ok(false);
    }
    operations.clone_from_slice(&restored);
    Ok(true)
}

/// Keep the original operations, certificates and signed service proofs of complete,
/// ordered batches. A missing or superseded member cannot prove the whole application.
pub(super) struct ConfirmedReply {
    pub(super) members: Vec<KeptOp>,
    pub(super) pending_key: [u8; 32],
    pub(super) retirement: RecordVersion,
}

#[derive(Default)]
pub(super) struct AppliedApplications {
    pub(super) replies: BTreeMap<([u8; 32], [u8; 32]), ConfirmedReply>,
    pub(super) pending_creates:
        BTreeMap<([u8; 32], [u8; 32]), (RecordVersion, pubky_dispatch_core::sig::SignedDoc)>,
    /// Single pending proposal writes over a retained delete (`expected_version != NONE`).
    /// Kept separate from `pending_creates` so initial-create recovery still requires `NONE`,
    /// while a withdrawal received before the reopened proposal is placed can close it.
    pub(super) reopened_creates: BTreeMap<([u8; 32], [u8; 32]), RecordVersion>,
    /// Signed original creates whose service key is presently missing. These can
    /// preserve an obligation across a deletion, but cannot authorize its delivery.
    pub(super) undated_creates: BTreeMap<([u8; 32], [u8; 32]), KeptOp>,
}

impl AppliedApplications {
    /// The applied batch of the writes `signer` prepared with `seals` and committed to in
    /// `commitment`. When the Dispatch refuses a batch over a newer data epoch, the client
    /// seals the same values again and sends it once more (Pubky Dispatch spec, Sections 3.5
    /// and 6.4), so what applied can hold other seals than the commitment: it is the batch
    /// prepared where it matches in everything else, and each write holds the same value
    /// sealed at a newer epoch.
    pub(super) fn reply(
        &self,
        app: &App,
        signer: [u8; 32],
        commitment: [u8; 32],
        seals: &[SealedValue],
    ) -> Option<&ConfirmedReply> {
        self.replies.get(&(signer, commitment)).or_else(|| {
            self.replies
                .iter()
                .filter(|((by, _), _)| *by == signer)
                .map(|(_, batch)| batch)
                .find(|batch| sealed_again(app, &batch.members, seals, commitment))
        })
    }
}

/// Whether `members`, a verified applied batch of this app, are the writes `commitment` was
/// made for with `seals`, sealed again ([`AppliedApplications::reply`]).
fn sealed_again(
    app: &App,
    members: &[KeptOp],
    seals: &[SealedValue],
    commitment: [u8; 32],
) -> bool {
    if members.len() != seals.len() {
        return false;
    }
    let own = app.identity();
    let open = |key: &[u8; 32], sealed: &SealedValue| {
        let scope = app.scope_key(sealed.data_epoch, &sealed.scope)?;
        sealed.open(&scope, &own, key).ok()
    };
    let mut bytes = Vec::with_capacity(32 * members.len());
    for (member, seal) in members.iter().zip(seals) {
        let Ok(op) = SignedOp::peek(&member.op) else {
            return false;
        };
        let body = op.body();
        let OpKind::RecordPut(put) = &body.kind else {
            return false;
        };
        let applied = open(&put.key, &put.value_sealed);
        if put.value_sealed.data_epoch <= seal.data_epoch
            || applied.is_none()
            || applied != open(&put.key, seal)
        {
            return false;
        }
        let mut prepared = put.clone();
        prepared.value_sealed = seal.clone();
        let Ok(digest) = prepared_member(
            own,
            app.app_id(),
            body.generation,
            body.batch.count,
            &body.conditions,
            &OpKind::RecordPut(prepared),
        ) else {
            return false;
        };
        bytes.extend(digest);
    }
    hash(&bytes) == commitment
}

pub(super) fn applied_applications(
    held: Vec<KeptOp>,
    doc: &IdentityDoc,
    app_id: [u8; 16],
) -> Result<AppliedApplications> {
    let own = doc.identity();
    let mut applied = AppliedApplications::default();
    let mut batches = BTreeMap::new();
    for member in held {
        let Some(signed_proof) = &member.proof else {
            continue;
        };
        let Ok(cert) = paykit_lib::scopes::verify_certificate(&member.cert, &own) else {
            continue;
        };
        if cert.app_id() != app_id {
            continue;
        }
        let Ok(op) = SignedOp::verify(&member.op, &cert.signing_key(), &own, Some(&app_id)) else {
            continue;
        };
        let body = op.body();
        let OpKind::RecordPut(put) = &body.kind else {
            continue;
        };
        if !(1..=3).contains(&body.batch.count)
            // A batch applied in an earlier generation of the same history, after the last
            // provider loss, is still its own evidence (Paykit spec 8.3; Pubky Dispatch spec,
            // Section 12.5).
            || (body.batch.count > 1
                && !crate::executor::in_grant_history(
                    body.generation,
                    doc.generation(),
                    doc.body().recovery_from,
                ))
            || !put
                .policy
                .write_scopes
                .iter()
                .any(|scope| cert.holds_scope(scope))
        {
            continue;
        }
        let pending = put.policy == Collection::AllowanceProposals.fixed_policy();
        let create = pending
            && body.batch.count == 1
            && put.expected_version == RecordVersion::NONE
            && !put.value_sealed.looks_like_delete();
        let reopened = pending
            && body.batch.count == 1
            && put.expected_version != RecordVersion::NONE
            && !put.value_sealed.looks_like_delete();
        let commitment = prepared_member(
            own,
            app_id,
            body.generation,
            body.batch.count,
            &body.conditions,
            &body.kind,
        )?;
        let Some(service) = doc.service_key_of(body.generation) else {
            if create {
                applied
                    .undated_creates
                    .insert((put.key, commitment), member);
            }
            continue;
        };
        let Ok(proof) = TransitionProof::verify(signed_proof, &service, &own) else {
            continue;
        };
        let env = proof.envelope();
        if proof.check_binds(&op).is_err()
            || !paykit_lib::scopes::certificate_in_force_at_write(doc, &cert, env.server_time)
        {
            continue;
        }
        let Ok(revision) = proof.record_revision() else {
            continue;
        };
        let version = RecordVersion::new(revision.generation, revision.seq);
        let retirement =
            (pending && put.value_sealed.looks_like_delete()).then_some((put.key, version));
        if create {
            // A single create supplies a source receipt, never a batch ending in deletion.
            applied.pending_creates.insert(
                (put.key, commitment),
                (version, member.proof.ok_or_else(PaykitError::corrupt)?),
            );
            continue;
        }
        if reopened {
            applied
                .reopened_creates
                .insert((put.key, commitment), version);
            continue;
        }
        batches
            .entry((
                body.generation,
                cert.hash(),
                cert.signing_key(),
                body.batch.id,
                body.batch.count,
            ))
            .or_insert_with(BTreeMap::new)
            .insert(env.seq, (commitment, member, retirement));
    }
    for ((_, _, signing_key, _, count), members) in batches {
        if members.len() != count as usize {
            continue;
        }
        let Some((&first, _)) = members.first_key_value() else {
            continue;
        };
        if !members
            .keys()
            .enumerate()
            .all(|(i, seq)| first.checked_add(i as u64) == Some(*seq))
        {
            continue;
        }
        let Some((pending_key, retirement)) =
            members.last_key_value().and_then(|(_, entry)| entry.2)
        else {
            continue;
        };
        let mut bytes = Vec::with_capacity(32 * members.len());
        let mut kept = Vec::with_capacity(members.len());
        for (digest, member, _) in members.into_values() {
            bytes.extend(digest);
            kept.push(member);
        }
        applied.replies.insert(
            (signing_key, hash(&bytes)),
            ConfirmedReply {
                members: kept,
                pending_key,
                retirement,
            },
        );
    }
    Ok(applied)
}
