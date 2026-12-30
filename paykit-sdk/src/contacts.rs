//! Calls for several contacts at once. The identity's Dispatch takes up to
//! [`MAX_BATCH_ENTRIES`] operations in one signed batch (Dispatch wire 6.4), so adding or
//! removing many contacts takes a request for each batch instead of one for each contact.
//!
//! A call goes in turns, each with one batch ([`Paykit::peers_turn`]), and whatever else waits
//! for the app goes between two of them. What a turn learns of the Dispatch holds for the rest
//! of the call ([`PeersCall`]), so one that doesn't answer is waited for once.
//!
//! A batch applies whole or not at all, and each contact still gets its own answer:
//! - refused for what it holds, its contacts go one by one in the next turns, so an entry the
//!   Dispatch refuses keeps no other contact from being written;
//! - kept without an answer, it is kept for all its contacts, and the later batches of the
//!   call are kept behind it at once. If the Dispatch refuses it later, that is for all its
//!   contacts too: the call is over by then, and the host makes it again for them;
//! - not taken, as while a batch of an earlier call goes first and gets no answer, or by a
//!   Dispatch that no longer takes this app, it leaves nothing kept, and every contact left has
//!   the same answer.

use std::collections::{BTreeSet, VecDeque};

use pubky_dispatch_client::app::{AppError, OpBatch, Refusal as ClientRefusal};
use pubky_dispatch_core::admission::PeerReason;
use pubky_dispatch_core::ops::{OpKind, MAX_BATCH_ENTRIES};

use crate::error::Result;
use crate::paykit::{refuses_app, Paykit};

/// What a call for several contacts came to for one of them ([`Paykit::peers_turn`]).
#[derive(Clone, Debug, PartialEq)]
pub struct PeerAnswer {
    /// The contact.
    pub peer: [u8; 32],
    /// What the same call for this contact alone would answer: `Ok` once it is done, else why it
    /// isn't known to be. An error that names a kept batch ([`crate::PaykitError::kept_batch`]),
    /// a failure of the store and an alarm can mean that it was applied. With any other it wasn't.
    /// Call again for the contacts whose change the user still wants.
    pub answer: Result<()>,
}

/// What a call does for each of its contacts, all in one batch, so it applies as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    /// Keep the contact as a peer.
    Keep,
    /// Remove both reasons it is admitted for (Dispatch spec 7), whatever the app's copy of the
    /// lists shows: that copy can be older than the Dispatch's, and a contact left out by
    /// mistake would stay admitted.
    Remove,
}

impl Change {
    fn ops(self, pubky: [u8; 32]) -> Vec<OpKind> {
        let (kept, reply) = (PeerReason::Kept, PeerReason::Reply);
        let remove = |reason| OpKind::AllowDelete { pubky, reason };
        match self {
            Self::Keep => vec![OpKind::AllowPut {
                pubky,
                reason: kept,
            }],
            Self::Remove => vec![remove(kept), remove(reply)],
        }
    }

    /// How many contacts one batch holds.
    fn at_once(self) -> usize {
        match self {
            Self::Keep => MAX_BATCH_ENTRIES,
            Self::Remove => MAX_BATCH_ENTRIES / 2,
        }
    }
}

/// A call that adds or removes many contacts, as after an import or when a profile is deleted:
/// the contacts still to go, and what the turns so far say of the others ([`Paykit::peers_turn`]).
#[derive(Debug)]
pub struct PeersCall {
    change: Change,
    left: VecDeque<[u8; 32]>,
    /// How many of the next contacts a refused batch held: each of them goes alone.
    alone: usize,
    /// A batch is kept without an answer: the later ones are kept behind it at once, with no
    /// request of their own ([`OpBatch::may_wait`]).
    waits: bool,
}

impl PeersCall {
    /// Add each of `contacts`, as [`Paykit::keep_peer`] adds one.
    #[must_use]
    pub fn keep(contacts: &[[u8; 32]]) -> Self {
        Self::new(contacts, Change::Keep)
    }

    /// Remove each of `contacts` for the user: its kept reason and its reply grant, so that its
    /// messages are refused again (`allow.delete`; Dispatch spec 7). A contact on the deny list
    /// stays there, and one that isn't there, or only for one of the reasons, is removed as well.
    /// Nothing is said to the contacts, and none of them is asked. A batch that removes something
    /// which isn't there counts against the Dispatch's control rate, of 60 a minute, once for all
    /// its contacts (Dispatch wire 6.4, 9.2).
    #[must_use]
    pub fn remove(contacts: &[[u8; 32]]) -> Self {
        Self::new(contacts, Change::Remove)
    }

    fn new(contacts: &[[u8; 32]], change: Change) -> Self {
        // Each once for the whole call: a second time in a later turn would undo what the user
        // did about the contact in between.
        let mut named = BTreeSet::new();
        let left = contacts.iter().copied().filter(|one| named.insert(*one));
        Self {
            change,
            left: left.collect(),
            alone: 0,
            waits: false,
        }
    }

    /// Whether every contact has its answer.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.left.is_empty()
    }
}

/// Whether `error`, of a batch that isn't kept, refuses what the batch holds: nothing of it
/// applied, and it isn't sent again. One entry can be the reason, so the others are written
/// without it.
pub(crate) fn refuses_the_batch(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Dispatch(_) | AppError::Refused(ClientRefusal::Usage(_))
    )
}

/// Whether `error`, of a batch that isn't kept, says that the Dispatch takes no write of the app
/// now, so that the next batch of the call would come to the same: it gave no answer, a batch
/// kept from an earlier call goes first and still can't, or it no longer takes this app.
pub(crate) fn none_goes_now(error: &AppError) -> bool {
    matches!(error, AppError::Ahead { .. } | AppError::Transport(_))
        || error.kept_batch().is_none() && refuses_app(&error.clone().into())
}

impl Paykit {
    /// Make the next turn of `call`: one batch, in one request, with up to eight contacts to add
    /// or up to four to remove (Dispatch wire 6.4), so 200 contacts take 25 requests or 50. Call
    /// it again until `call` is done, and let whatever else waits for the app go first each
    /// time: so a payment and a read wait for one turn, and not for a whole import. A turn may
    /// send one earlier batch again before its own.
    ///
    /// ```
    /// # use paykit_sdk::{Paykit, PeerAnswer, PeersCall};
    /// # async fn add(app: &futures_util::lock::Mutex<Paykit>, contacts: &[[u8; 32]])
    /// # -> paykit_sdk::Result<Vec<PeerAnswer>> {
    /// let (mut call, mut answers) = (PeersCall::keep(contacts), Vec::new());
    /// while !call.is_done() {
    ///     answers.extend(app.lock().await.peers_turn(&mut call).await?);
    /// }
    /// # Ok(answers)
    /// # }
    /// ```
    ///
    /// Returns the answers of the contacts it decided, in the order given, one for each contact,
    /// however often the call names it. It can decide none: after a batch the Dispatch refused,
    /// its contacts go one by one in the next turns, so one that can't be written keeps no other
    /// from it. Making a call again with the same contacts repeats nothing wrongly. A call that
    /// is dropped leaves undone what its turns didn't hold.
    ///
    /// A restored wallet completes its required first read first (Dispatch spec 12.4).
    ///
    /// # Errors
    ///
    /// For the turn, with nothing written and `call` as it was: [`crate::Refusal::ScopeMissing`]
    /// without `paykit_manage_contacts`, [`crate::Refusal::AppRemoved`], and the first read's
    /// failure. For a contact, in its answer: the Dispatch client's, such as a full limit of kept
    /// peers. A change without an answer may have been applied, and otherwise stays kept and goes
    /// again by itself ([`crate::PaykitError::kept_batch`]). Refused then, as a full limit
    /// refuses it, it is lost for all the contacts of its batch, also for those there was room
    /// for ([`pubky_dispatch_client::app::AppEvent::BatchRefused`]): make a call for them again.
    pub async fn peers_turn(&mut self, call: &mut PeersCall) -> Result<Vec<PeerAnswer>> {
        // A delivery operation for the whole turn (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // A renewal that comes with the first read may change the scopes.
        Box::pin(self.first_read_before_writing()).await?;
        self.require_manage_contacts()?;
        let at_once = match call.alone {
            0 => call.change.at_once(),
            _ => 1,
        };
        let group: Vec<_> = call.left.iter().take(at_once).copied().collect();
        if group.is_empty() {
            return Ok(Vec::new());
        }
        let (mut batch, mut added) = (OpBatch::new(), Vec::new());
        for contact in &group {
            for op in call.change.ops(*contact) {
                batch = batch.op(op);
            }
            // Nothing of a contact admitted already was refused.
            if call.change == Change::Keep && matches!(self.app.admits(contact).await, Ok(false)) {
                added.push(*contact);
            }
        }
        if call.waits {
            batch = batch.may_wait();
        }
        let written = Box::pin(self.submit(batch)).await.map(drop);
        let mut decided = group.len();
        if let Err(error) = &written {
            call.waits |= error.kept_batch().is_some();
            if none_goes_now(error) {
                decided = call.left.len();
            } else if group.len() > 1 && refuses_the_batch(error) {
                call.alone = group.len();
                return Ok(Vec::new());
            }
        }
        call.alone = call.alone.saturating_sub(1);
        self.ask_once_added(&added, &written).await;
        let answer = match written {
            Ok(()) => Ok(()),
            Err(error) => Err(self.told_if_removed(error.into()).await),
        };
        let decided = call.left.drain(..decided);
        Ok(decided
            .map(|peer| PeerAnswer {
                peer,
                answer: answer.clone(),
            })
            .collect())
    }
}
