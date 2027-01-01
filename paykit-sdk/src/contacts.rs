//! Calls for several contacts at once. The identity's Dispatch takes up to
//! [`MAX_BATCH_ENTRIES`] operations in one signed batch (Dispatch wire 6.4), so adding or
//! removing many contacts takes a request for each batch instead of one for each contact.
//!
//! A call goes in turns, each with a few batches that are sent at the same time
//! ([`Paykit::peers_turn`]), and whatever else waits for the app goes between two of them. What a
//! turn learns of the Dispatch holds for the rest of the call ([`PeersCall`]), so one that doesn't
//! answer is waited for once.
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
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{OpKind, MAX_BATCH_ENTRIES};

use crate::error::Result;
use crate::paykit::{client_stopped, refuses_app, Paykit};
use crate::receive::LossLists;

/// What a call for several contacts came to for one of them ([`Paykit::peers_turn`]).
#[derive(Clone, Debug, PartialEq)]
pub struct PeerAnswer {
    /// The contact.
    pub peer: [u8; 32],
    /// What the same call for this contact alone would answer: `Ok` once it is done, else why it
    /// isn't known to be. An error that names a kept batch ([`crate::PaykitError::kept_batch`]),
    /// a failure of the store and an alarm can mean that it was applied. With any other it wasn't,
    /// unless an earlier turn of the call was dropped. Call again for the contacts whose change the
    /// user still wants.
    pub answer: Result<()>,
}

/// What a call does for each of its contacts, all in one batch, so it applies as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    /// Keep the contact as a peer.
    Keep,
    /// Remove each reason it is admitted for (Dispatch spec 7).
    Remove,
}

/// The most batches one turn sends at the same time.
const BATCHES_AT_ONCE: usize = 4;

/// The most contacts examined in one turn, bounding local work on sparse removals so other calls
/// waiting for the app are not held up.
const MAX_TURN_CONTACTS: usize = BATCHES_AT_ONCE * MAX_BATCH_ENTRIES;

/// The contacts of one batch.
#[derive(Default)]
struct Group {
    contacts: Vec<[u8; 32]>,
    batch: OpBatch,
    /// The contacts to add that weren't admitted before.
    added: Vec<[u8; 32]>,
    /// The contacts to remove that aren't there, for which the batch holds nothing.
    absent: Vec<[u8; 32]>,
}

/// What a contact can be admitted for (Dispatch spec 7). Each takes an operation to remove.
const REASONS: [PeerReason; 2] = [PeerReason::Kept, PeerReason::Reply];

/// A call that adds or removes many contacts, as after an import or when a profile is deleted:
/// the contacts still to go, and what the turns so far say of the others ([`Paykit::peers_turn`]).
#[derive(Debug)]
pub struct PeersCall {
    change: Change,
    /// The contacts without an answer, in the order the call named them.
    left: VecDeque<[u8; 32]>,
    /// How many of the next contacts a refused batch held: each of them goes alone.
    alone: usize,
    /// A batch is kept without an answer: the later ones are kept behind it at once, with no
    /// request of their own ([`OpBatch::may_wait`]).
    waits: bool,
    /// A removal has read the Dispatch's lists, so the app's copy of them tells what each contact is
    /// there for, also after a call between two turns changed that.
    listed: bool,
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
    /// Nothing is said to the contacts, and none of them is asked.
    ///
    /// With more contacts than one batch holds for both reasons, the call as a rule reads the
    /// Dispatch's lists first and removes only what is there: a batch that removes something which
    /// isn't counts against the Dispatch's control rate, of 60 a minute (Dispatch wire 6.4, 9.2).
    /// It doesn't go by the lists while an earlier batch is kept, or a new service is still owed
    /// them after a provider loss (Dispatch spec 12.6). A grant that another of the identity's apps
    /// writes while the call is made can stay, as one written right after it does.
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
            listed: false,
        }
    }

    /// Whether every contact has its answer.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.left.is_empty()
    }
}

/// `answer` for each of `contacts`.
fn answers_of<'a>(
    contacts: impl IntoIterator<Item = [u8; 32]> + 'a,
    answer: &'a Result<()>,
) -> impl Iterator<Item = PeerAnswer> + 'a {
    let one = |peer| PeerAnswer {
        peer,
        answer: answer.clone(),
    };
    contacts.into_iter().map(one)
}

/// Whether `error`, of a batch that isn't kept, refuses what the batch holds: nothing of it
/// applied, and it isn't sent again. One entry can be the reason, so the others are written
/// without it, unless [`none_goes_now`].
pub(crate) fn refuses_the_batch(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Dispatch(_) | AppError::Refused(ClientRefusal::Usage(_))
    )
}

/// Whether `error`, of a batch that isn't kept, says that no write of the app goes now, so that the
/// next batch of the call would come to the same:
/// - the Dispatch gave no answer, or a batch kept from an earlier call goes first and still can't;
/// - the client is stopped or paused;
/// - the Dispatch refuses the caller, whatever a batch holds (Dispatch wire 7.6). For a missing
///   permission too: the batches of a call need the same one.
pub(crate) fn none_goes_now(error: &AppError) -> bool {
    if error.kept_batch().is_some() {
        return false;
    }
    let refuses_the_caller = matches!(
        error.code(),
        Some(ErrorCode::BadSignature | ErrorCode::NotAdmitted | ErrorCode::PermissionMissing)
    );
    let of_the_client = crate::PaykitError::from(error.clone());
    matches!(
        error,
        AppError::Ahead { .. } | AppError::Transport(_) | AppError::Alarm(_)
    ) || refuses_the_caller
        || client_stopped(&of_the_client)
        || refuses_app(&of_the_client)
}

impl Paykit {
    /// Make the next turn of `call`: up to four batches sent at the same time, each with up to
    /// eight contacts (Dispatch wire 6.4), so 200 contacts take 25 requests in 7 rounds. A contact
    /// to remove that is there for both reasons counts twice, and a removal of more than four as a
    /// rule reads the lists first, in a turn of its own that decides none ([`PeersCall::remove`]).
    /// Call it again until `call` is done, and let whatever else waits for the app go first each
    /// time: so a payment and a read wait for one turn, and not for a whole import. A turn may send
    /// up to four earlier batches again before its own
    /// ([`pubky_dispatch_client::app::KEPT_RESENDS_PER_WRITE`]).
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
    /// Returns the answers of the contacts it decided, one for each contact, however often the call
    /// names it. Match them by [`PeerAnswer::peer`]: contacts to remove that aren't there come first
    /// in their turn, and those of a batch the Dispatch refused go one by one in later turns, so one
    /// that can't be written keeps no other from it. If no write goes any more by then, each has the
    /// refusal of its batch. A turn can decide none, and one that is dropped has decided none: the
    /// next takes the same contacts again, also those the Dispatch had done, and refuses these too
    /// if the app was removed meanwhile. Call again for the contacts whose change the user still
    /// wants. A call that is dropped leaves undone what its turns didn't hold.
    ///
    /// A restored wallet completes its required first read first (Dispatch spec 12.4).
    ///
    /// # Errors
    ///
    /// For the turn, with nothing written and `call` as it was: [`crate::Refusal::ScopeMissing`]
    /// without `paykit_manage_contacts`, [`crate::Refusal::AppRemoved`], and the failure of the
    /// first read or of a removal's read of the lists. For a contact, in its answer: the Dispatch
    /// client's, such as a full limit of kept peers. A change without an answer may have been
    /// applied, and otherwise stays kept and goes again by itself
    /// ([`crate::PaykitError::kept_batch`]). Refused then, as a full limit refuses it, it is lost
    /// for all the contacts of its batch, also for those there was room for
    /// ([`pubky_dispatch_client::app::AppEvent::BatchRefused`]): make a call for them again.
    pub async fn peers_turn(&mut self, call: &mut PeersCall) -> Result<Vec<PeerAnswer>> {
        // A delivery operation for the whole turn (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // A renewal that comes with the first read may change the scopes.
        Box::pin(self.first_read_before_writing()).await?;
        self.require_manage_contacts()?;
        let (mut groups, mut answers) = (Vec::new(), Vec::new());
        let mut placed = 0;
        let had_lists = call.listed;
        let listed = call.change == Change::Remove && self.lists_tell(call).await?;
        if listed && !had_lists {
            // The read was this turn's round: whatever waits for the app goes before the writes.
            return Ok(answers);
        }
        while groups.len() < BATCHES_AT_ONCE
            && placed < call.left.len()
            && placed < MAX_TURN_CONTACTS
        {
            let remaining = MAX_TURN_CONTACTS - placed;
            let mut group = self.next_group(call, placed, remaining, listed).await?;
            let absent = std::mem::take(&mut group.absent);
            placed += group.contacts.len() + absent.len();
            answers.extend(answers_of(absent, &Ok(())));
            if !group.contacts.is_empty() {
                groups.push(group);
            }
        }
        if groups.is_empty() && placed > 0 {
            // Keep pre-write checks (Stopped, Paused, Gone, RecoveryRequired) running on
            // all-absent turns; submit_at_once sends no network request for an empty batch.
            groups.push(Group::default());
        }
        let batches = groups.iter_mut().map(|group| {
            let batch = std::mem::take(&mut group.batch);
            if call.waits {
                batch.may_wait()
            } else {
                batch
            }
        });
        let written = Box::pin(self.submit_at_once(batches.collect())).await;
        let added = groups.iter().map(|group| group.added.as_slice());
        self.ask_once_added(added.zip(&written)).await;
        // Why no batch of the call goes any more: of a refusal of the whole app before others, as
        // the app may have been removed.
        let (mut ends, mut again) = (None, Vec::new());
        for (group, written) in groups.into_iter().zip(written) {
            let error = match written {
                Ok(_) => {
                    answers.extend(answers_of(group.contacts, &Ok(())));
                    continue;
                }
                Err(error) => error,
            };
            let none_goes = none_goes_now(&error);
            if !none_goes && refuses_the_batch(&error) && group.contacts.len() > 1 {
                again.push((group.contacts, Err(error.into())));
                continue;
            }
            call.waits |= error.kept_batch().is_some();
            let error = crate::PaykitError::from(error);
            let asked = ends.as_ref().is_some_and(refuses_app);
            let error = if asked && refuses_app(&error) {
                // The turn asks once whether the app was removed.
                self.refuse_removed().err().unwrap_or(error)
            } else {
                self.told_if_removed(error).await
            };
            if none_goes && (ends.is_none() || refuses_app(&error)) {
                ends = Some(error.clone());
            }
            answers.extend(answers_of(group.contacts, &Err(error)));
        }
        // Nothing is waited for any more, so a turn dropped before has taken no contact.
        call.left.drain(..placed);
        call.alone = call.alone.saturating_sub(placed);
        if let Some(error) = ends {
            for (contacts, refused) in again {
                answers.extend(answers_of(contacts, &refused));
            }
            answers.extend(answers_of(call.left.drain(..), &Err(error)));
        } else if !again.is_empty() {
            call.listed = false;
            let again = again.into_iter().flat_map(|(contacts, _)| contacts);
            let mut left: VecDeque<_> = again.collect();
            call.alone = left.len();
            left.append(&mut call.left);
            call.left = left;
        }
        Ok(answers)
    }

    /// The next batch of `call` after the `placed` contacts that this turn has in others: as many
    /// contacts as fit in one batch up to `max_contacts` when `listed` tells what is there (or
    /// [`MAX_BATCH_ENTRIES`] otherwise), or one that goes alone. `listed` says whether a removal
    /// goes by the lists ([`Self::lists_tell`]).
    async fn next_group(
        &self,
        call: &PeersCall,
        placed: usize,
        max_contacts: usize,
        listed: bool,
    ) -> Result<Group> {
        let limit = if placed < call.alone {
            1
        } else if listed {
            max_contacts
        } else {
            max_contacts.min(MAX_BATCH_ENTRIES)
        };
        let mut group = Group::default();
        for contact in call.left.iter().skip(placed).take(limit).copied() {
            let ops = match call.change {
                Change::Keep => {
                    // Nothing of a contact admitted already was refused.
                    if matches!(self.app.admits(&contact).await, Ok(false)) {
                        group.added.push(contact);
                    }
                    vec![OpKind::AllowPut {
                        pubky: contact,
                        reason: PeerReason::Kept,
                    }]
                }
                Change::Remove => {
                    let there = if listed {
                        self.app.allow_reasons(&contact).await?
                    } else {
                        REASONS.to_vec()
                    };
                    let remove = |reason| OpKind::AllowDelete {
                        pubky: contact,
                        reason,
                    };
                    there.into_iter().map(remove).collect()
                }
            };
            if group.batch.len() + ops.len() > MAX_BATCH_ENTRIES {
                break;
            }
            if ops.is_empty() {
                group.absent.push(contact);
                continue;
            }
            group.contacts.push(contact);
            group.batch = ops.into_iter().fold(group.batch, OpBatch::op);
        }
        Ok(group)
    }

    /// Whether a removal goes by the Dispatch's lists, read now unless `call` has read them. Not
    /// where one batch takes both reasons of every contact left, so that a read would only be one
    /// request more; nor while the lists don't tell what a contact will be there for:
    /// - a batch of an earlier call is kept, which may add it again once it goes;
    /// - a provider loss still owes the new service the lists (Dispatch spec 12.6).
    ///
    /// # Errors
    ///
    /// The read's: nothing is removed on what the app held before.
    async fn lists_tell(&mut self, call: &mut PeersCall) -> Result<bool> {
        if self.app.keeps_batches().await? || self.loss_lists().await? != LossLists::Settled {
            return Ok(false);
        }
        if !call.listed && call.left.len() * REASONS.len() > MAX_BATCH_ENTRIES {
            if let Err(error) = Box::pin(self.allow_list()).await {
                return Err(self.told_if_removed(error).await);
            }
            call.listed = true;
        }
        Ok(call.listed)
    }
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_client::app::Alarm;
    use pubky_dispatch_client::error::{ClientError, TransportError};

    use super::*;

    fn answered(code: ErrorCode) -> AppError {
        AppError::Dispatch(ClientError::Dispatch {
            status: 400,
            code,
            message: String::new(),
            current: serde_json::Value::Null,
            known_version: None,
            retry_after: None,
            head_present: false,
        })
    }

    fn kept(error: AppError) -> AppError {
        let error = Box::new(error);
        AppError::Kept {
            batch_id: [1; 16],
            error,
        }
    }

    #[test]
    fn test_contacts_error_that_refuses_every_write_ends_the_call() {
        for error in [
            AppError::Alarm(Alarm::Equivocation { version: 1 }),
            AppError::Refused(ClientRefusal::Stopped),
            AppError::Refused(ClientRefusal::Paused),
            AppError::Refused(ClientRefusal::Left),
            AppError::Refused(ClientRefusal::Gone),
            AppError::Refused(ClientRefusal::RecoveryRequired { generation: 2 }),
            AppError::Transport(TransportError::Timeout),
            answered(ErrorCode::NotCurrent),
            answered(ErrorCode::CertExpired),
            answered(ErrorCode::BadSignature),
            answered(ErrorCode::NotAdmitted),
            answered(ErrorCode::PermissionMissing),
        ] {
            assert!(none_goes_now(&error), "{error:?}");
            // Kept, the batch goes again by itself, and the later ones are kept behind it.
            assert!(!none_goes_now(&kept(error.clone())), "{error:?}");
        }
    }

    #[test]
    fn test_contacts_error_about_an_entry_ends_no_call() {
        for error in [
            answered(ErrorCode::QuotaExceeded),
            answered(ErrorCode::BadRequest),
            AppError::Refused(ClientRefusal::Usage("an entry".into())),
        ] {
            assert!(!none_goes_now(&error), "{error:?}");
            assert!(refuses_the_batch(&error), "{error:?}");
            assert!(!refuses_the_batch(&kept(error.clone())), "{error:?}");
        }
    }
}
