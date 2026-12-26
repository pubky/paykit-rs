//! A removed app's proof, sent by another own app (Paykit spec 7.3, "A removed app's proof").
//!
//! An app the user removes may have paid and recorded its proof without the payee ever taking
//! that proof. Only its signer can send a message, so this app signs a new one with the same
//! `refs` and body. The records are looked through once for each removed app, at the first read
//! that may decide; from then on only the ones still to send are looked at.

use std::collections::BTreeSet;

use paykit_lib::collections::Collection;
use paykit_lib::kinds::Kind;
use paykit_lib::records::{ActivitySide, StoredMessage};
use pubky_dispatch_client::app::{
    RecordContent, ReplyGrantOnRelease, SharedRecord, SENT_RETENTION_MS,
};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::paykit::Paykit;
use crate::records::KeptMessage;
use crate::send_holds::QueuedStop;
use crate::state::{key, Tx};

/// What this app does for the user's removed apps (`rp`).
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemovedAppsProofs {
    /// The removed apps whose payments the records were looked through for.
    apps: BTreeSet<[u8; 16]>,
    /// The payer's records whose proof may still have to go again, each taken off in the commit
    /// that keeps its new proof in `signed`.
    waiting: BTreeSet<[u8; 32]>,
    /// The new proof signed last, until the client holds it: after a stop in between, the same
    /// message is queued, never another.
    #[serde(deserialize_with = "Option::deserialize")]
    signed: Option<ProofAnew>,
}

/// A proof signed in place of a removed app's.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProofAnew {
    #[serde(with = "serde_b64")]
    payee: [u8; 32],
    message: KeptMessage,
    /// The removed app's proof was signed then, which this one's 30 days count from.
    first_ms: u64,
}

/// What a record of the payer's says of a removed app's proof.
enum RemovedProof {
    /// Its payee may lack the proof.
    Owed(Box<StoredMessage>),
    /// It can't tell now.
    Unknown,
    /// No proof is to go again for it.
    None,
}

impl Paykit {
    /// Send a new proof, once, for each payment whose record holds a proof of an app the user
    /// removed and no receipt for it (Paykit spec 7.3). Called once a read may decide by the
    /// records ([`Paykit::held_decisions_open`]). With no app removed in the last 30 days it
    /// reads nothing.
    ///
    /// The payee credits the payment once however many proofs of the attempt come, so another
    /// own app isn't asked whether it sent one.
    ///
    /// # Errors
    ///
    /// The client's errors. What is still to send is tried again at the next read.
    pub(crate) async fn send_removed_apps_proofs(&mut self) -> Result<()> {
        // An app signed its proofs before it was removed, so 30 days after that none goes any
        // more, and nothing is looked for or waited for. Twice the clock tolerance is added:
        // once for a proof its app dated after its removal, and once so that an app forgotten
        // here isn't looked through again when this device's fast clock is corrected.
        let now = self.window_now().saturating_sub(2 * CLOCK_TOLERANCE_MS);
        let listed = &self.app.own_identity().body().removed;
        let removed: BTreeSet<_> = listed
            .iter()
            .filter(|app| now <= app.distrust_from.saturating_add(SENT_RETENTION_MS))
            .map(|app| app.app_id)
            .collect();
        if removed.is_empty() || !self.holds("paykit_pay") {
            return Ok(());
        }
        let mut owed = self
            .local_get::<RemovedAppsProofs>(key::REMOVED_APPS_PROOFS)
            .await?
            .unwrap_or_default();
        self.queue_proof_anew(&mut owed).await?;
        let unseen: BTreeSet<_> = removed.difference(&owed.apps).copied().collect();
        if !unseen.is_empty() {
            for held in self
                .app
                .records_of(Collection::PayerActivity.name())
                .await?
            {
                if !matches!(self.removed_proof(&held, &unseen), RemovedProof::None) {
                    owed.waiting.insert(held.key);
                }
            }
            owed.apps = removed.clone();
            self.local_put(key::REMOVED_APPS_PROOFS, &owed).await?;
        }
        for record in owed.waiting.clone() {
            let proof = match self.app.shared_record(&record).await? {
                Some(held) => self.removed_proof(&held, &removed),
                None => RemovedProof::None,
            };
            let proof = match proof {
                RemovedProof::Owed(proof) => proof,
                RemovedProof::Unknown => continue,
                RemovedProof::None => {
                    owed.waiting.remove(&record);
                    self.local_put(key::REMOVED_APPS_PROOFS, &owed).await?;
                    continue;
                }
            };
            if self.held_record_paused(&record).await? {
                continue;
            }
            let message = proof.message();
            let (refs, body) = (message.refs.clone(), message.body.clone());
            let signed = self.sign(message.to, Kind::PaymentProof, refs, body)?;
            owed.waiting.remove(&record);
            owed.signed = Some(ProofAnew {
                payee: message.to,
                message: KeptMessage::of(&self.own_copy(&signed)?),
                first_ms: message.created_at_ms,
            });
            self.queue_proof_anew(&mut owed).await?;
        }
        Ok(())
    }

    /// Queue the new proof `owed` keeps, if any, which the client does once however often it is
    /// asked. It is queued as a message signed before, not as an original, so a block of its
    /// payee and its 30 days, counted from the removed app's proof, hold it back at every try
    /// too ([`crate::send_holds::held_past_window`]), and it adds no reply grant (Paykit spec 7.3).
    async fn queue_proof_anew(&mut self, owed: &mut RemovedAppsProofs) -> Result<()> {
        let Some(signed) = &owed.signed else {
            return Ok(());
        };
        let stored = signed.message.stored(&signed.payee)?;
        let entry = QueuedStop::proof_anew(&stored, signed.first_ms);
        let mut tx = Tx::default();
        tx.put(key::REMOVED_APPS_PROOFS, owed)?;
        tx.put(&key::queued_stop(&entry.msg_id), &entry)?;
        self.local_commit(tx).await?;
        self.queue_stored_again(&stored, ReplyGrantOnRelease::Withheld)
            .await?;
        owed.signed = None;
        self.local_put(key::REMOVED_APPS_PROOFS, owed).await
    }

    /// The proof of one of the `removed` apps that `held`, a record of the payer's, holds with
    /// no receipt, while a copy of it may still go (Paykit spec 7.3).
    fn removed_proof(&self, held: &SharedRecord, removed: &BTreeSet<[u8; 16]>) -> RemovedProof {
        if crate::records::undecidable(held) {
            return RemovedProof::Unknown;
        }
        if held.content == RecordContent::Deleted {
            return RemovedProof::None;
        }
        let Some(record) = self.bind_held(held, ActivitySide::Payer, None) else {
            return RemovedProof::Unknown;
        };
        match record.proof {
            Some(proof)
                if record.receipt.is_none()
                    && removed.contains(&proof.cert().app_id())
                    && !self.past_replay_window(&proof) =>
            {
                RemovedProof::Owed(Box::new(proof))
            }
            _ => RemovedProof::None,
        }
    }
}
