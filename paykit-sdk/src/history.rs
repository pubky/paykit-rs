//! What a record that isn't at the Dispatch says (Paykit spec 6.1, "Not here"): it was never
//! written, or it may have been moved to the user's Homeserver.
//!
//! One rule for every place that would take an absent record as never written:
//! [`Paykit::absent`], and [`step_absent`] in the receive step. It answers from the device
//! alone, with no request and no commit. A payer's `payer_history` record, and a payee's
//! `payee_history` record under the same label, says that records of its side were moved: while
//! there is none, an absent record is a new one, as everywhere else (Paykit wire 5.11). Once
//! there is one, the index of the history files says whether they have the record, as far as
//! the host had it read ([`HistoryWork`]). After a provider loss that record may be gone with
//! the service, so none counts only once the app found the folder empty (Paykit spec 6.1,
//! "Histories").
//!
//! What a payer pays automatically doesn't go by the history: an old request that nothing shows
//! to be new opens its record for payment by hand only ([`step_opens_by_hand`]).
//!
//! The rule comes after the checks of continuous history (Paykit spec 6, "Continuous
//! history"), which the callers make first: a delete the app hasn't read yet is theirs.
//!
//! A copy the app keeps over a delete ([`SharedRecord::deleted`]) is such a record too
//! ([`over_a_delete`]).
//!
//! A Billing Period's paid record moves only once its request's record, which never moves,
//! notes the period (Paykit spec 6.1, "Paid periods"). So that record decides first: a period it
//! notes is paid, on the payee's side credited, and for one it doesn't note a history record is
//! no sign of a move ([`note_decides`]). Neither asks the Homeserver for anything.

mod copies;
mod filed;
mod finished;
mod join;
mod look_up;
mod put_back;

pub(crate) use copies::{let_go, observe, CopiedRecord, RecordCopy, RestoredCopies};
pub(crate) use copies::{shown_part, signed_copy, with_older};
pub(crate) use filed::{FiledRecords, ShownRecord};
pub(crate) use finished::Judged;
pub(crate) use look_up::Filed;
pub use look_up::{HistoryStep, HistoryStepAnswer, HistoryWork};
pub(crate) use put_back::late_target;

use std::collections::BTreeMap;

use paykit_lib::bodies::Body;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::history::{billing_period_date, kept_by_deadline, old};
use paykit_lib::periods::PeriodRef;
use paykit_lib::records::{ActivityRecord, ActivitySide, OccurrenceKind, StoredMessage};
use paykit_lib::scopes::{PaykitScope, ScopeName};
use paykit_lib::Label;
use pubky_dispatch_client::app::{
    History, HistoryRun, Initiator, KeptReason, Moved, ReceiveContext, RecordContent, RecordRead,
    RecordTarget, SharedRecord,
};
use pubky_dispatch_client::transport::BoxFuture;
use pubky_dispatch_core::ident::Policy;

use crate::activity::{self, ActivityTarget, Role};
use crate::error::{PaykitError, Result};
use crate::heap::on_heap;
use crate::hold::RecordSide;
use crate::journal::JournalEntry;
use crate::paykit::Paykit;
use crate::rail::Settled;
use crate::receive::{
    awaits_named_details, holds_activity, holds_record, kept_request_target, period_or_request,
    Fail,
};
use crate::records::KeptMessage;
use crate::state::key;
use crate::stored::Placed;
use crate::waiting::KeptProof;

/// The date of a subject that has none of its own, such as a payment without a request: it
/// counts as old, and as dated before any provider loss (Paykit spec 6.1, "The date of a
/// subject").
const UNDATED: u64 = 0;

/// What a record that isn't at the Dispatch says (Paykit spec 6.1, "Not here").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Absent {
    /// It was never written.
    New,
    /// Its subject is old and records of its side were moved, but the whole current index doesn't
    /// list it: it was never written. Nothing pays it automatically all the same.
    NotListed,
    /// Its subject is old and records of its side were moved, so it may have been too, with a
    /// payment in it: the index lists it, or the app can't tell.
    MayBeMoved,
    /// As [`Absent::MayBeMoved`], and the app may tell later: at its feed's end, or once the
    /// Homeserver answers.
    Untold,
    /// The app read its delete: there was a record, whatever its date.
    Deleted {
        /// Its subject is old.
        old: bool,
    },
}

/// A proof kept for a payee's record that isn't here, which its user may credit by hand
/// ([`Paykit::credits_by_hand`]).
pub(crate) struct CreditByHand {
    /// The key of the record the credit writes.
    pub(crate) record: [u8; 32],
    pub(crate) target: ActivityTarget,
    /// What the app holds of the record, with the proof in it.
    pub(crate) activity: ActivityRecord,
    pub(crate) kept: KeptProof,
}

impl Absent {
    /// The one rule, for the record of which the client keeps `held`. `moved`: what the index on
    /// the device says of the record, its subject being old ([`old`]); [`Moved::NoHistory`] for
    /// any other. `old`: its subject is old.
    fn of(held: Option<&SharedRecord>, moved: &Moved, old: bool) -> Self {
        // A delete that was read says that there was a record, whatever the index says.
        if held.is_some_and(read_deleted) {
            return Self::Deleted { old };
        }
        match moved {
            Moved::NoHistory => Self::New,
            Moved::NotListed => Self::NotListed,
            Moved::CantTell { later: true } => Self::Untold,
            Moved::Listed(_) | Moved::CantTell { later: false } => Self::MayBeMoved,
        }
    }

    /// Whether its subject is one of those whose records move: a payer never pays it
    /// automatically, whether the index lists it or not.
    pub(crate) fn may_be_moved(self) -> bool {
        self != Self::New
    }

    /// [`Absent::may_be_moved`] for the record that `stored` goes into. A proof opens the record of
    /// a Billing Period that the whole index doesn't list, which never had one (Paykit spec 6.1, "A
    /// late message or payment").
    fn holds_back(self, stored: &StoredMessage) -> bool {
        match self {
            Self::NotListed => !matches!(stored.body(), Body::PaymentProof(_)),
            absent => absent.may_be_moved(),
        }
    }

    /// Whether a payment `by` of its subject goes only over the doubt that it may already be
    /// paid, where the claim holds none against it. By hand a subject whose deadline shows that
    /// its record never moved (`kept`, [`kept_by_deadline`]) is left to its claim, but never one
    /// whose delete the app read; an automatic payment is refused both.
    fn doubtful(self, by: Initiator, kept: bool) -> bool {
        match self {
            Self::New => false,
            Self::NotListed => by == Initiator::Automatic,
            Self::MayBeMoved | Self::Untold => by == Initiator::Automatic || !kept,
            Self::Deleted { .. } => true,
        }
    }

    /// Whether the Private Payment List this is about, dated by its `created_at`, may be older
    /// than the one in the moved record, or its endpoints used there: it isn't used (Paykit
    /// spec 6.1, "Not here"). A list that isn't old is newer than any in a moved record, which
    /// was moved only 30 days after its list's date and its last write (Paykit wire 5.11).
    pub(crate) fn outdates_a_list(self) -> bool {
        matches!(
            self,
            Self::NotListed | Self::MayBeMoved | Self::Untold | Self::Deleted { old: true }
        )
    }
}

/// The client's target of the identity's `payer_history` or `payee_history` record under the
/// policy of `label` (Paykit wire 5.11).
pub(crate) fn history_target(
    own: &[u8; 32],
    history: Collection,
    label: Option<&Label>,
) -> RecordTarget {
    RecordTarget::new(
        activity::dispatch_collection(history, label),
        &natural_key::history(own),
    )
}

/// The history of the records of `collection` under `policy` (Dispatch spec 10.4; Paykit wire
/// 5.11): its record, and the folder of its files, which lies in the one of the role that reads
/// it. `None` for records that never leave the Dispatch, a history record among them.
pub(crate) fn history(own: &[u8; 32], collection: &str, policy: &Policy) -> Option<History> {
    let collection = Collection::from_name(collection)?;
    let label = collection.policy_label(policy)?;
    let history = collection.history()?;
    let ScopeName::Paykit(role) = PaykitScope::classify(&policy.read_scope) else {
        return None;
    };
    Some(History {
        record: history_target(own, history, label.as_ref()),
        folder: format!("{}history/", role.homeserver_folder()?),
    })
}

/// `record` as read from `held`, the app's copy of it. Over a delete, a payer's request or
/// Billing Period counts as one opened over the place of a moved record (Paykit spec 6.1, "A
/// copy over a delete"): paid only by hand (`manual_only`, Paykit wire 5.3), as is the record
/// that a later write puts back from the copy.
pub(crate) fn over_a_delete(mut record: ActivityRecord, held: &SharedRecord) -> ActivityRecord {
    if is_over_a_delete(held) && record.side == ActivitySide::Payer && record.unrequested.is_none()
    {
        record.manual_only = true;
    }
    record
}

/// Whether the app keeps the copy `held` over the record's delete: one it took, or one it can't
/// take yet, for want of its key or of what shows its certificate in force (Dispatch spec 8.2).
/// Either way the record isn't at the Dispatch, and its file may hold more than the copy, so
/// Paykit treats them alike.
pub(crate) fn is_over_a_delete(held: &SharedRecord) -> bool {
    held.deleted || held.may_be_deleted
}

/// Whether the app may write what a history file holds into the record it holds `held` of (Paykit
/// spec 6.1, "Joining"): only into a record at the Dispatch, never over a write there that it
/// refused, didn't take or doesn't know, which may hold what the app then never sees.
fn takes_from_files(held: &SharedRecord) -> bool {
    !is_over_a_delete(held)
        && !held.flagged
        && !held.not_taken
        && !held.different_write_at_held_version
}

/// Whether the app read a delete of the record it holds `held` of: with a copy it keeps
/// ([`is_over_a_delete`]), or with none.
pub(crate) fn read_deleted(held: &SharedRecord) -> bool {
    is_over_a_delete(held) || held.content == RecordContent::Deleted
}

/// Whether `read`, a read of a record now, shows that the Dispatch holds none: it was never
/// written, or was deleted, also by a delete the app can't take yet ([`is_over_a_delete`]). Not
/// so for a record that is gone while the app holds it live (Paykit spec 6, "A record that
/// disappears"), nor for a newer write the app refused.
pub(crate) fn shows_none(read: &RecordRead) -> bool {
    match read {
        RecordRead::Fresh(held) => read_deleted(held),
        RecordRead::Kept {
            record,
            reason: KeptReason::NotFound,
        } => record.as_ref().is_none_or(read_deleted),
        RecordRead::Kept {
            record: Some(held),
            reason: KeptReason::Refused,
        } => held.may_be_deleted,
        _ => false,
    }
}

/// When the subscription's `request` was sent, if its record, of which the client keeps `parent`,
/// decides for a Billing Period it doesn't note, of whose own record the client keeps `period`: a
/// history record then says nothing of the period, whatever its date (Paykit spec 6.1, "Not
/// here"). `None` while the app doesn't take the current write of the request's record, which may
/// hold the note, or doubts it, and once it read a delete of the period's: only a request's record
/// read after that delete can show the note ([`Paykit::read_note_after_delete`]).
///
/// What puts the request's record itself in doubt still counts for the period: a provider loss
/// since the request was sent, as its record may be an older copy without the note, and a copy of
/// the side's records that may lack some, which [`Paykit::absent`] judges. `manual_only` does too
/// ([`request_decides`]).
pub(crate) fn note_decides(
    request: &StoredMessage,
    parent: Option<&SharedRecord>,
    period: Option<&SharedRecord>,
) -> Option<u64> {
    let current = |parent: &SharedRecord| {
        let refused = parent.flagged || parent.not_taken || parent.different_write_at_held_version;
        let in_doubt = parent.divergent || parent.doubtful;
        parent.content.value().is_some() && !refused && !in_doubt && !read_deleted(parent)
    };
    let decides = parent.is_some_and(current) && !period.is_some_and(read_deleted);
    decides.then_some(request.message().created_at_ms)
}

/// [`note_decides`] for the payer's `record` of the request, read from `parent`. Not so for one
/// with `manual_only`: it may have been opened over the place of a record with the note (Paykit
/// spec 6.1, "Here counts").
pub(crate) fn request_decides(
    record: &ActivityRecord,
    parent: Option<&SharedRecord>,
    period: Option<&SharedRecord>,
) -> Option<u64> {
    let request = record.request.as_ref().filter(|_| !record.manual_only)?;
    note_decides(request, parent, period)
}

/// Whether the payer's record the app holds as `held` was there from the start
/// ([`Paykit::record_may_be_moved`]). Not so with `manual_only`, `None` for a record that doesn't
/// read, nor for one the app read a delete of ([`read_deleted`]).
fn from_the_start(held: Option<&SharedRecord>, manual_only: Option<bool>) -> bool {
    manual_only == Some(false) && held.is_some_and(|held| !read_deleted(held))
}

/// The history record that speaks for the record at `target`, under the same label, with the
/// side whose listing shows it; `None` for a record that never moves.
fn history_of(own: &[u8; 32], target: &RecordTarget) -> Option<(RecordTarget, RecordSide)> {
    let collection = Collection::from_name(&target.collection.name)?;
    let label = collection.policy_label(&target.collection.policy)?;
    let history = collection.history()?;
    let side = match history {
        Collection::PayeeHistory => RecordSide::Payee,
        _ => RecordSide::Payer,
    };
    Some((history_target(own, history, label.as_ref()), side))
}

/// Whether the date of a record's subject may say what `moved`, the index's answer, doesn't:
/// after a provider loss (`lost`), where the Homeserver refuses the app the folder. While no
/// history record is there, a subject dated after the end of the loss's window wasn't moved: it
/// could only have been at the new service, which then shows one (Paykit spec 6.1, "Histories").
/// An app that left its identity gets this answer too, and the client lets it make no payment.
fn left_to_the_date(moved: &Moved, lost: bool) -> bool {
    lost && *moved == Moved::CantTell { later: false }
}

/// [`Paykit::absent`] in the receive step, which has no device clock: the highest service time
/// verified, this read's included, decides alone. A record is deleted at the Dispatch only
/// once its subject is old by that clock (Paykit wire 5.11). `recovery_from` is `identity.json`'s,
/// and `by_note` as there.
pub(crate) fn step_absent(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
    held: Option<&SharedRecord>,
    date_ms: u64,
    recovery_from: Option<u64>,
    by_note: Option<u64>,
) -> std::result::Result<Absent, Fail> {
    let old = old(date_ms, 0, cx.highest_service_time());
    let moved = match history_of(&cx.identity(), target) {
        Some((history, side)) if old => {
            let lost = |at| crate::loss::step_dated_before_a_loss(cx, recovery_from, at);
            let noted = match by_note {
                Some(sent) => !lost(date_ms)? && !lost(sent)?,
                None => false,
            };
            if crate::receive::side_may_lack(cx, side)? {
                Moved::CantTell { later: true }
            } else {
                let RecordTarget { collection, .. } = target;
                let key = cx.record_key(target)?;
                let moved = cx.moved(&collection.name, &collection.policy, &key, date_ms)?;
                // As in [`Paykit::moved`].
                let never = if noted {
                    !matches!(moved, Moved::Listed(_))
                } else {
                    left_to_the_date(&moved, recovery_from.is_some())
                        && cx.record(&history)?.is_none()
                        && !lost(date_ms)?
                };
                if never {
                    Moved::NoHistory
                } else {
                    moved
                }
            }
        }
        _ => Moved::NoHistory,
    };
    Ok(Absent::of(held, &moved, old))
}

/// Whether the payee's record of the Billing Period `stored` names, which isn't at the Dispatch,
/// may have been moved, credited: `target` is its place, `held` what the client keeps of it, and
/// `parent` the same of its request's record, `request` the request in that one, which doesn't
/// note the period.
pub(crate) fn step_period_may_be_moved(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
    held: Option<&SharedRecord>,
    stored: &StoredMessage,
    parent: Option<&SharedRecord>,
    request: Option<&StoredMessage>,
    recovery_from: Option<u64>,
) -> std::result::Result<bool, Fail> {
    Ok(match step_subject_date(stored, request)? {
        Some(date) => {
            let by_note = request.and_then(|request| note_decides(request, parent, held));
            step_absent(cx, target, held, date, recovery_from, by_note)?.holds_back(stored)
        }
        None => false,
    })
}

/// Whether the request or period details `stored`, the entry at `seq`, open the payer's record,
/// which isn't at the Dispatch, for payment by hand only (`manual_only`, Paykit wire 5.3): the
/// app read a delete of it, of which the client keeps `held`, or its subject is old and the entry
/// doesn't show that it was [`never_moved`]. The history isn't asked: an app that is wrong about
/// it, or a record deleted without a file, must not lead to a second automatic payment (Paykit
/// spec 6.1, "A request that arrives"). `request` is the request period details are about.
pub(crate) fn step_opens_by_hand(
    cx: &ReceiveContext<'_>,
    held: Option<&SharedRecord>,
    stored: &StoredMessage,
    seq: u64,
    request: Option<&StoredMessage>,
) -> std::result::Result<bool, Fail> {
    let date = step_subject_date(stored, request)?;
    Ok(held.is_some_and(read_deleted)
        || date.is_some_and(|date| {
            old(date, 0, cx.highest_service_time())
                && !never_moved(cx.held_cursor(), stored, seq, date)
        }))
}

/// Whether the payer's record at `target` that a receipt names, of which the client keeps
/// `held`, may have been moved ([`step_absent`]), and not where the index doesn't list it: the
/// receipt then names no payment. It alone doesn't date its subject.
pub(crate) fn step_receipt_may_be_moved(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
    held: Option<&SharedRecord>,
    recovery_from: Option<u64>,
) -> std::result::Result<bool, Fail> {
    Ok(matches!(
        step_absent(cx, target, held, UNDATED, recovery_from, None)?,
        Absent::MayBeMoved | Absent::Untold | Absent::Deleted { .. }
    ))
}

/// Whether the request or period details `stored`, the entry at `seq` about a subject dated
/// `date`, open a record that was never written, however late the app reads them (Paykit spec
/// 6.1, "A request that arrives"): the inbox accepted them before the subject was old, and
/// `held_cursor`, the cursor the service holds for the app, hasn't passed them. A record is
/// moved only once its subject is old, so its delete would come after them, and the service
/// keeps a delete until every current app's cursor has passed it: the write that opens the
/// record would fail on it. `None` for an entry from the app's own store, which the cursor has
/// passed.
fn never_moved(held_cursor: Option<u64>, stored: &StoredMessage, seq: u64, date: u64) -> bool {
    matches!(
        stored.body(),
        Body::PaymentRequest(_) | Body::PaymentPeriodDetails(_)
    ) && held_cursor.is_some_and(|held| held < seq)
        && stored.accepted_at().is_some_and(|at| !old(date, at, None))
}

/// [`subject_date`] in the receive step.
fn step_subject_date(
    stored: &StoredMessage,
    request: Option<&StoredMessage>,
) -> std::result::Result<Option<u64>, Fail> {
    subject_date(stored, request)
        .map_err(|_| Fail::Drop("Paykit spec 6.1: a Billing Period without a date".into()))
}

/// The date of what the record `stored` goes into is about (Paykit spec 6.1): the signed
/// `created_at` of a request, or the date of the Billing Period `stored` names, of `request`,
/// the request it is about. `None` for a message that names no period: what it is about is
/// dated by its request, whose record is here.
fn subject_date(stored: &StoredMessage, request: Option<&StoredMessage>) -> Result<Option<u64>> {
    let period = match stored.body() {
        Body::PaymentRequest(_) => return Ok(Some(stored.message().created_at_ms)),
        Body::PaymentPeriodDetails(details) => Some(details.billing_period),
        body => body.billing_period().copied(),
    };
    match (period, request.map(StoredMessage::body)) {
        (Some(period), Some(Body::PaymentRequest(request))) => {
            Ok(Some(billing_period_date(request, &period)?))
        }
        _ => Ok(None),
    }
}

/// What the history record, read again for a call of the host's, says of records by their keys. It
/// stands for the rest of that call, however often it finds a record gone again: one written since
/// can't have been moved, as none moves before 30 days after its last write (Paykit wire 5.11).
#[derive(Default)]
pub(crate) struct Told {
    /// The call, as its delivery operation is numbered.
    call: Option<u64>,
    records: BTreeMap<[u8; 32], Moved>,
}

impl Told {
    fn of(&self, call: Option<u64>, record: &[u8; 32]) -> Option<&Moved> {
        call.filter(|_| call == self.call)
            .and_then(|_| self.records.get(record))
    }

    fn keep(&mut self, call: Option<u64>, record: [u8; 32], moved: Moved) {
        if call != self.call {
            self.call = call;
            self.records.clear();
        }
        self.records.insert(record, moved);
    }
}

impl Paykit {
    /// What the record at `target`, which isn't at the Dispatch, says, its subject dated
    /// `date_ms`, with what the client keeps of it as `held` (Paykit spec 6.1, "Not here"). It
    /// asks nobody. `by_note` is there where the request's record decides for the Billing Period
    /// this is about ([`note_decides`]).
    pub(crate) async fn absent(
        &self,
        target: &RecordTarget,
        held: Option<&SharedRecord>,
        date_ms: u64,
        by_note: Option<u64>,
    ) -> Result<Absent> {
        let moved = self.moved(target, date_ms, by_note).await?;
        let old = old(date_ms, self.now(), self.service_time());
        Ok(Absent::of(held, &moved, old))
    }

    /// What the index on the device says of the record at `target`, its subject dated `date_ms`:
    /// [`Moved::NoHistory`] where it can't have been moved, its subject not being old. A copy of
    /// the side's records that may lack the history record can't tell, nor can one without it
    /// after a provider loss, until the app found the folder empty. Where the Homeserver refuses
    /// it the folder, the date decides ([`left_to_the_date`]; Paykit spec 6.1, "Histories").
    /// Where the request's record decides (`by_note`, [`note_decides`]) the index says only whether
    /// it lists the record, unless a provider loss may have taken the note.
    async fn moved(
        &self,
        target: &RecordTarget,
        date_ms: u64,
        by_note: Option<u64>,
    ) -> Result<Moved> {
        let Some((history, side)) = history_of(&self.identity(), target)
            .filter(|_| old(date_ms, self.now(), self.service_time()))
        else {
            return Ok(Moved::NoHistory);
        };
        if self.side_unlisted(side).await? {
            return Ok(Moved::CantTell { later: true });
        }
        let decided = match by_note {
            Some(sent) => {
                !self.dated_before_a_loss(date_ms).await? && !self.dated_before_a_loss(sent).await?
            }
            None => false,
        };
        let RecordTarget { collection, .. } = target;
        let key = self.app.record_key(target)?;
        let mut moved = self
            .app
            .moved(&collection.name, &collection.policy, &key, date_ms)
            .await?;
        if moved == (Moved::CantTell { later: true }) {
            if let Some(told) = self.told.of(self.protocol.delivery.current(), &key) {
                moved = told.clone();
            }
        }
        // The client lets the delete it read go with the file that accounts for it. That the index
        // lists the record says the same then (Paykit spec 6.1, "Not here").
        if decided && !matches!(moved, Moved::Listed(_)) {
            return Ok(Moved::NoHistory);
        }
        if left_to_the_date(&moved, self.lost_a_provider()) {
            let history = self.app.record_key(&history)?;
            if self.app.shared_record(&history).await?.is_none()
                && !self.dated_before_a_loss(date_ms).await?
            {
                return Ok(Moved::NoHistory);
            }
        }
        Ok(moved)
    }

    /// Whether the payer's record of `request`, or of its Billing Period `period`, may have
    /// been moved, for a payment `by`: a payment, a rejection or a cancellation may be in it
    /// (Paykit spec 6.1, "Not here"). `held` is what the client keeps of the record, and
    /// `manual_only` its mark, `None` for a record that doesn't read. `by_note` as in
    /// [`Paykit::absent`], for a Billing Period.
    ///
    /// Not so for a record that was there from the start. A recurring request decides for its
    /// Billing Periods, whatever their own records, dates and deadlines. One with the mark may
    /// have been opened over the place of a moved one, as the record of an old request sent again
    /// is, or written back by an app that couldn't tell what was moved, also with an acceptance
    /// (Paykit spec 6.1, "Here counts"). A payment by hand sets the mark too, so an occurrence
    /// one left unpaid counts as not here as well, which is the safe side. So does a copy over a
    /// delete ([`over_a_delete`]).
    pub(crate) async fn record_may_be_moved(
        &self,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        held: Option<&SharedRecord>,
        manual_only: Option<bool>,
        by: Initiator,
        by_note: Option<u64>,
    ) -> Result<bool> {
        if from_the_start(held, manual_only) {
            return Ok(false);
        }
        let Body::PaymentRequest(body) = request.body() else {
            return Err(PaykitError::corrupt());
        };
        let date = occurrence_date(request, period)?;
        let named = period
            .map(|period| body.named_period(&period))
            .transpose()?;
        let target = occurrence_target(request, period);
        let target = target.record_target();
        let absent = self.absent(&target, held, date, by_note).await?;
        let deadline = match named {
            None if body.is_recurring() => body.acceptance_end(),
            named => body.attempt_deadline(named.as_ref())?,
        };
        let kept = kept_by_deadline(deadline, self.now(), self.service_time());
        Ok(absent.doubtful(by, kept))
    }

    /// [`Paykit::record_may_be_moved`] by hand, as a view shows it: as of what the app has read.
    /// While it knows no history record, none of the side's records moved as far as that goes. A
    /// payment first reads that record again where it may be behind
    /// ([`Paykit::record_moved_for_payment`]), as it always is for a record this app has just
    /// opened. A delete it read still counts, and so does a provider loss, which the history record
    /// may have gone with.
    ///
    /// `unpaid`: the history files show that nobody paid the request, all of them, with no loss
    /// since its date ([`crate::history::filed::FiledRecords::unpaid`]). That answers what the
    /// history record says, and none of the other doubts: a delete may have replaced a write that no
    /// file has, and records not listed yet may have more.
    pub(crate) async fn record_shown_as_moved(
        &self,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        held: Option<&SharedRecord>,
        manual_only: Option<bool>,
        by_note: Option<u64>,
        unpaid: bool,
    ) -> Result<bool> {
        let by = Initiator::User;
        let moved = self.record_may_be_moved(request, period, held, manual_only, by, by_note);
        if !moved.await? {
            return Ok(false);
        }
        if held.is_some_and(read_deleted) || self.side_unlisted(RecordSide::Payer).await? {
            return Ok(true);
        }
        if unpaid {
            return Ok(false);
        }
        if self.lost_a_provider() {
            return Ok(true);
        }
        let history = history_target(&self.identity(), Collection::PayerHistory, None);
        let history = self.app.record_key(&history)?;
        Ok(self.app.shared_record(&history).await?.is_some())
    }

    /// Whether the Billing Period `period` of `request`, attempted and with no record the app can
    /// read, may have been paid by a record that was moved. A view shows it for that doubt alone,
    /// so each counts that a payment of it by hand would have, also one that
    /// [`Paykit::record_shown_as_moved`] leaves out: while the history record isn't answered, the
    /// period may be paid already, and doesn't leave the list. The client keeps `parent` of the
    /// request's record, with its `manual_only`, and `held` of the period's. `by_note` as in
    /// [`Paykit::record_may_be_moved`].
    pub(crate) async fn attempt_may_be_moved(
        &self,
        request: &StoredMessage,
        (parent, manual_only): (Option<&SharedRecord>, bool),
        period: PeriodRef,
        held: Option<&SharedRecord>,
        by_note: Option<u64>,
    ) -> Result<bool> {
        let (by, manual_only) = (Initiator::User, Some(manual_only));
        let request_moved = self.record_may_be_moved(request, None, parent, manual_only, by, None);
        Ok(request_moved.await?
            || self
                .record_may_be_moved(request, Some(period), held, None, by, by_note)
                .await?)
    }

    /// [`Paykit::record_may_be_moved`] for a payment about to be made or a step of it, once the
    /// history record is read again where that may tell ([`Paykit::read_history_again`]).
    pub(crate) async fn record_moved_for_payment(
        &mut self,
        request: &StoredMessage,
        period: Option<PeriodRef>,
        held: Option<&SharedRecord>,
        manual_only: Option<bool>,
        by: Initiator,
        by_note: Option<u64>,
    ) -> Result<bool> {
        if !self
            .record_may_be_moved(request, period, held, manual_only, by, by_note)
            .await?
        {
            return Ok(false);
        }
        let target = occurrence_target(request, period).record_target();
        let date = occurrence_date(request, period)?;
        self.read_history_again(&target, date, by_note).await?;
        self.record_may_be_moved(request, period, held, manual_only, by, by_note)
            .await
    }

    /// Read the history record of the record at `target`, dated `date_ms`, again, where that is
    /// all the app lacks to say whether it was moved: a read ahead of the feed found it gone
    /// later than the app knows the history record, so it may have moved in between (Dispatch
    /// spec 10.4). One request to the Dispatch at most, none for a subject that isn't old, and
    /// none to the Homeserver. A call of the host's goes by the first answer for a record to its
    /// end ([`Told`]). A Dispatch that doesn't answer leaves it untold.
    ///
    /// Its future's type is erased: inside those of the steps that lead here the compiler gives
    /// up on whether a host may send them between threads.
    pub(crate) fn read_history_again<'a>(
        &'a mut self,
        target: &'a RecordTarget,
        date_ms: u64,
        by_note: Option<u64>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.moved(target, date_ms, by_note).await? != (Moved::CantTell { later: true }) {
                return Ok(());
            }
            let wanted = self.to_look_up(target.clone(), date_ms)?;
            // The client reads the record at the start of the run, where it is behind. What the
            // run would read at the Homeserver next is the host's ([`HistoryWork`]).
            let mut run = HistoryRun::index_of(&[wanted]);
            self.app.next_history_task(&mut run).await?;
            let moved = self.moved(target, date_ms, by_note).await?;
            let key = self.app.record_key(target)?;
            self.told.keep(self.protocol.delivery.current(), key, moved);
            Ok(())
        })
    }

    /// Read the record of a subscription's request at `parent` again, where the app read a delete
    /// of the record at `period`, of one of its Billing Periods (Paykit spec 6.1, "Not here"). An
    /// app notes a paid period before it moves its record, so this read shows the note of a delete
    /// the app read ahead of the feed. So it does where the client let that delete go and the index
    /// lists the record ([`Paykit::moved`]). `Ok(None)` where there is nothing to read again: no
    /// delete was read, the record held notes the period already, or the Dispatch holds none.
    ///
    /// # Errors
    ///
    /// A read that shows nothing of the record now: whether the period was paid can't be told
    /// until it does.
    pub(crate) async fn read_note_after_delete(
        &mut self,
        parent: &ActivityTarget,
        period: &ActivityTarget,
        named: PeriodRef,
    ) -> Result<Option<ActivityRecord>> {
        let deleted = match self.app.shared_record(&self.activity_key(period)?).await? {
            Some(held) => read_deleted(&held),
            None => {
                let moved = self.moved(&period.record_target(), UNDATED, None).await?;
                matches!(moved, Moved::Listed(_))
            }
        };
        if !deleted || self.notes_paid(parent, named).await? {
            return Ok(None);
        }
        Box::pin(self.activity_now(parent)).await
    }

    /// The record of the request at `parent`, held as `record`, to judge the kept message
    /// `stored` by: read again where it names a Billing Period whose record was deleted
    /// ([`Paykit::read_note_after_delete`]). `None` while that read shows nothing of the record:
    /// the message waits.
    ///
    /// # Errors
    ///
    /// A wallet-wide stop, or a store failure.
    pub(crate) async fn request_to_judge_by(
        &mut self,
        parent: &ActivityTarget,
        record: ActivityRecord,
        stored: &StoredMessage,
        request: &[u8; 32],
    ) -> Result<Option<ActivityRecord>> {
        let into = period_or_request(&self.identity(), parent, &record, stored, request);
        let period = into.filter(|into| into != parent);
        let (Some(period), Some(named)) = (period, stored.body().billing_period().copied()) else {
            return Ok(Some(record));
        };
        let read = self.read_note_after_delete(parent, &period, named).await;
        match read {
            Ok(read) => Ok(Some(read.unwrap_or(record))),
            Err(error) => crate::pay::unless_stop(error).map(|()| None),
        }
    }

    /// Whether the Billing Period `stored` names, whose own record is the one at `period`, is noted
    /// by its request's record, `request`, and its own isn't at the Dispatch (Paykit spec 6.1).
    pub(crate) async fn noted_and_not_here(
        &self,
        request: &ActivityRecord,
        period: &ActivityTarget,
        stored: &StoredMessage,
    ) -> Result<bool> {
        let named = stored.body().billing_period();
        if !named.is_some_and(|named| request.paid_periods.notes(named.start_secs())) {
            return Ok(false);
        }
        let held = self.app.shared_record(&self.activity_key(period)?).await?;
        Ok(held.as_ref().is_none_or(read_deleted))
    }

    /// Take the proof `stored` of the Billing Period at `period`, which its request's record
    /// notes as credited while the period's own record isn't here (Paykit spec 6.1, "A late
    /// message or payment"): it credits nothing again. The user is told of a second payment,
    /// unless the proof is of the payment credited, which the copy kept over the delete shows, or
    /// the mark of its settlement. While neither can be told, the proof stays kept.
    pub(crate) async fn take_proof_of_noted(
        &mut self,
        period: &ActivityTarget,
        stored: &StoredMessage,
    ) -> Result<Placed> {
        let Body::PaymentProof(proof) = stored.body() else {
            return Err(PaykitError::corrupt());
        };
        let copy = self.held_activity(period).await?;
        let Some(copy) = copy.filter(ActivityRecord::shows_paid) else {
            let endpoint = &proof.payment_endpoint_identifier;
            let settlement = self.settlement_answer_of(stored, endpoint, &proof.proof);
            return self
                .tell_second_payment(period, settlement, stored.sender())
                .await;
        };
        if activity::shows_duplicate_payment(period, &copy, stored) {
            self.raise_second_payment(period, stored.sender()).await?;
        }
        Ok(Placed::Done)
    }

    /// Tell the user that `payer` paid the credited Billing Period at `period` a second time, by
    /// a payment of `settlement`, unless the mark of that settlement credits it to this period:
    /// it is the payment credited then. A credit whose method names no settlement has no mark,
    /// and its record never moves, so a proof of one is of another payment. Nothing is told while
    /// the method can't name the settlement, or its bucket can't be read.
    pub(crate) async fn tell_second_payment(
        &mut self,
        period: &ActivityTarget,
        settlement: Settled,
        payer: [u8; 32],
    ) -> Result<Placed> {
        if let Settled::NotNow = settlement {
            return Ok(Placed::Not);
        }
        if let Settled::Named(id) = settlement {
            match on_heap(|| self.credited_to_period(id.as_bytes(), period)).await? {
                Some(true) => return Ok(Placed::Done),
                Some(false) => {}
                None => return Ok(Placed::Waits),
            }
        }
        self.raise_second_payment(period, payer).await?;
        Ok(Placed::Done)
    }

    async fn raise_second_payment(
        &mut self,
        period: &ActivityTarget,
        payer: [u8; 32],
    ) -> Result<()> {
        let record = self.activity_key(period)?;
        let subject = crate::SettlementSubject::DuplicateProof { record };
        self.raise_settlement_notice(subject, payer).await
    }

    /// Whether the request's record at `parent`, as this app holds it, notes its Billing Period
    /// `period` as paid (Paykit spec 6.1, "Paid periods"). A note is never taken back, so one in
    /// a copy that isn't current counts too.
    pub(crate) async fn notes_paid(
        &self,
        parent: &ActivityTarget,
        period: PeriodRef,
    ) -> Result<bool> {
        let record = self.held_activity(parent).await?;
        Ok(record.is_some_and(|record| record.paid_periods.notes(period.start_secs())))
    }

    /// What the request's record says of the Billing Period `entry` pays, whose own record isn't
    /// here: whether it notes the period, and whether it decides for one it doesn't note
    /// ([`request_decides`]).
    async fn note_for(&self, entry: &JournalEntry) -> Result<(bool, Option<u64>)> {
        let (Some(period), Some(parent)) = (entry.period()?, entry.request_record()?) else {
            return Ok((false, None));
        };
        let parent = ActivityTarget::payer(parent);
        let held = self.app.shared_record(&self.activity_key(&parent)?).await?;
        let Some(record) = self.read_activity(&parent, held.as_ref()) else {
            return Ok((false, None));
        };
        Ok((
            record.paid_periods.notes(period.start_secs()),
            request_decides(&record, held.as_ref(), None),
        ))
    }

    /// Whether the record `held` at `target`, of the payment `entry` this app made, was moved, or
    /// may have been: over a delete, or with none held once records of its side were moved and
    /// its subject is old. Of a Billing Period the request's record says it ([`Paykit::note_for`]).
    /// The outcome of the payment then writes nothing into it (Paykit spec 6.1, "A late message
    /// or payment"). A payment without a request has no date of its own;
    /// its record was written no earlier than its handoff was journaled, and no record moves
    /// before 30 days after its last write (Paykit wire 5.11). One whose handoff this app didn't
    /// journal has none, nor has one with no `entry`, an attempt of another app or from a store
    /// lost since ([`UNDATED`]).
    pub(crate) async fn payment_record_moved(
        &mut self,
        entry: Option<&JournalEntry>,
        target: &ActivityTarget,
        held: Option<&SharedRecord>,
    ) -> Result<bool> {
        if let Some(held) = held {
            return Ok(read_deleted(held));
        }
        let (noted, by_note) = match entry {
            Some(entry) => self.note_for(entry).await?,
            None => (false, None),
        };
        if noted {
            return Ok(true);
        }
        let date = match entry.map(|entry| (entry, &entry.request)) {
            None => UNDATED,
            Some((entry, None)) => entry.handoff_journaled_at().unwrap_or(UNDATED),
            Some((entry, Some(kept))) => {
                occurrence_date(&kept.stored(&self.identity())?, entry.period()?)?
            }
        };
        self.read_history_again(&target.record_target(), date, by_note)
            .await?;
        self.side_moved(target, date, by_note).await
    }

    /// Whether the record at `target`, dated `date_ms`, isn't here while records of its side were
    /// moved, or may have been, in a copy of that side that lacks none. `by_note` as in
    /// [`Paykit::absent`].
    async fn side_moved(
        &self,
        target: &ActivityTarget,
        date_ms: u64,
        by_note: Option<u64>,
    ) -> Result<bool> {
        let target = target.record_target();
        let Some((_, side)) = history_of(&self.identity(), &target) else {
            return Ok(false);
        };
        Ok(!self.side_unlisted(side).await?
            && self.moved(&target, date_ms, by_note).await? != Moved::NoHistory)
    }

    /// [`Paykit::side_moved`] for the payer's side, of a payment no record at hand names: the
    /// history record is there, or may have gone with a lost service.
    pub(crate) async fn payer_records_moved(&self) -> Result<bool> {
        let history = history_target(&self.identity(), Collection::PayerHistory, None);
        let history = self.app.record_key(&history)?;
        Ok(!self.side_unlisted(RecordSide::Payer).await?
            && (self.app.shared_record(&history).await?.is_some()
                || self.dated_before_a_loss(UNDATED).await?))
    }

    /// Whether the payment of `kind` at `target`, a payee's record, was credited and its record
    /// moved: the app read its delete, or it isn't here while records of its side were moved, or
    /// may have been, and a mark this app has seen credits its settlement `id` to it (Paykit spec
    /// 6.1, "Not here"). For a payment without a request, which has no date, the mark alone
    /// decides.
    pub(crate) async fn credited_then_moved(
        &self,
        id: &[u8],
        kind: OccurrenceKind,
        target: &ActivityTarget,
    ) -> Result<bool> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        let moved = match &held {
            Some(held) if read_deleted(held) => true,
            held if holds_activity(held.as_ref()) => false,
            _ => self.side_moved(target, UNDATED, None).await?,
        };
        Ok(moved && self.marked_as_credited(id, kind, target).await?)
    }

    /// Whether what the app holds at `target` is a copy it keeps over a delete. An attempt by
    /// hand then writes the record back, so none exists without its mark (Paykit spec 8.3,
    /// "Manual only").
    pub(crate) async fn kept_over_a_delete(&self, target: &ActivityTarget) -> Result<bool> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        Ok(held.as_ref().is_some_and(is_over_a_delete))
    }

    /// The kept proofs whose record may have been moved, credited already: the earliest of
    /// each record this app keeps a copy of over a delete, or of a Billing Period that isn't
    /// here. Its user may credit one by hand, once shown that ([`crate::Refusal::MaybeCredited`];
    /// Paykit spec 6.1, "A late message or payment"). A proof whose signed request the app
    /// doesn't hold, or that names period details it doesn't hold, isn't one, nor is one of a
    /// Billing Period that request's record notes: it is credited.
    ///
    /// # Errors
    ///
    /// A store failure, or a kept message that doesn't read.
    pub(crate) async fn credits_by_hand(&self) -> Result<Vec<CreditByHand>> {
        let own = self.identity();
        let mut proofs = Vec::new();
        for (rest, kept) in self.local_scan::<KeptMessage>(key::KEPT_REPLIES).await? {
            let stored = kept.stored(&own)?;
            let request = stored.message().refs.first().copied();
            if let (Body::PaymentProof(_), Some(request)) = (stored.body(), request) {
                let kept_key = format!("{}{rest}", key::KEPT_REPLIES);
                let order = kept.order()?;
                let kept = KeptProof {
                    kept_key,
                    stored,
                    order,
                };
                proofs.push((request, kept));
            }
        }
        proofs.sort_by(|(_, a), (_, b)| (a.order, &a.kept_key).cmp(&(b.order, &b.kept_key)));
        let mut out: Vec<CreditByHand> = Vec::new();
        for (request, kept) in proofs {
            let proof = &kept.stored;
            let parent = kept_request_target(&own, proof, &request);
            let Some(signed) = self
                .held_activity(&parent)
                .await?
                .filter(|record| record.counterparty == proof.sender())
            else {
                continue;
            };
            let Some(target) = period_or_request(&own, &parent, &signed, proof, &request) else {
                continue;
            };
            let named = proof.body().billing_period();
            if named.is_some_and(|period| signed.paid_periods.notes(period.start_secs())) {
                continue;
            }
            let record = self.activity_key(&target)?;
            if out.iter().any(|earlier| earlier.record == record) {
                continue;
            }
            let held = self.app.shared_record(&record).await?;
            let mut activity = match self.read_activity(&target, held.as_ref()) {
                Some(copy) if held.as_ref().is_some_and(is_over_a_delete) => copy,
                Some(_) => continue,
                None => {
                    // One with another upload is here too: the credit waits for its user to
                    // confirm that (`refuse_credit_while_paused`).
                    if holds_record(held.as_ref().map(|held| &held.content))
                        || !self
                            .period_may_be_moved(&parent, &target, proof, signed.request.as_ref())
                            .await?
                    {
                        continue;
                    }
                    activity::opened(&target, proof.sender())
                }
            };
            if awaits_named_details(Some(&activity), ActivitySide::Payee, proof)
                || !activity::place(&mut activity, Role::Proof, proof.clone())
                || self.credited_after(&target, &activity).await?
            {
                continue;
            }
            out.push(CreditByHand {
                record,
                target,
                activity,
                kept,
            });
        }
        Ok(out)
    }

    /// [`step_period_may_be_moved`] outside the receive step, for a message the cursor has passed:
    /// `parent` is the place of the request's record, and `period` that of the period's.
    pub(crate) async fn period_may_be_moved(
        &self,
        parent: &ActivityTarget,
        period: &ActivityTarget,
        stored: &StoredMessage,
        request: Option<&StoredMessage>,
    ) -> Result<bool> {
        let parent = self.app.shared_record(&self.activity_key(parent)?).await?;
        let held = self.app.shared_record(&self.activity_key(period)?).await?;
        Ok(match subject_date(stored, request)? {
            Some(date) => {
                let by_note = request
                    .and_then(|request| note_decides(request, parent.as_ref(), held.as_ref()));
                let target = period.record_target();
                let absent = self.absent(&target, held.as_ref(), date, by_note);
                absent.await?.holds_back(stored)
            }
            None => false,
        })
    }

    /// [`step_opens_by_hand`] outside the receive step, for `stored`, a request or period details
    /// whose later write opens the payer's record at `target`. The cursor has passed its entry,
    /// so nothing shows that the record of an old subject was never moved.
    pub(crate) async fn opens_by_hand(
        &self,
        target: &ActivityTarget,
        stored: &StoredMessage,
    ) -> Result<bool> {
        let parent = match (stored.body(), stored.message().refs.first()) {
            (Body::PaymentPeriodDetails(_), Some(request)) => {
                let parent = kept_request_target(&self.identity(), stored, request);
                self.held_activity(&parent).await?
            }
            _ => None,
        };
        let request = parent.as_ref().and_then(|record| record.request.as_ref());
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        Ok(held.as_ref().is_some_and(read_deleted)
            || subject_date(stored, request)?
                .is_some_and(|date| old(date, self.now(), self.service_time())))
    }
}

/// The date of `request`, or of its Billing Period `period` (Paykit spec 6.1).
fn occurrence_date(request: &StoredMessage, period: Option<PeriodRef>) -> Result<u64> {
    let Body::PaymentRequest(body) = request.body() else {
        return Err(PaykitError::corrupt());
    };
    Ok(match period {
        None => request.message().created_at_ms,
        Some(period) => billing_period_date(body, &period)?,
    })
}

/// The payer's record of `request`, or of its Billing Period `period`.
fn occurrence_target(request: &StoredMessage, period: Option<PeriodRef>) -> ActivityTarget {
    let (payee, hash) = (request.sender(), request.hash());
    ActivityTarget::payer(match period {
        None => natural_key::request_record(&payee, &hash),
        Some(period) => crate::periods::period_key(&payee, &hash, &period),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{object, Party, NOW};
    use pubky_dispatch_core::ops::RecordVersion;

    const OWN: [u8; 32] = [7; 32];

    /// What the client keeps of a record whose delete the app read: with no copy, with its copy
    /// over the delete, or over one it can't take yet.
    fn read_deletes() -> [SharedRecord; 3] {
        let none = SharedRecord {
            content: RecordContent::Deleted,
            ..held_value()
        };
        let taken = SharedRecord {
            deleted: true,
            ..held_value()
        };
        let not_taken = SharedRecord {
            not_taken: true,
            may_be_deleted: true,
            ..held_value()
        };
        [none, taken, not_taken]
    }

    /// What the client keeps of a record under a write that is no delete, which the app doesn't
    /// take.
    fn under_a_write_not_taken() -> SharedRecord {
        SharedRecord {
            not_taken: true,
            ..held_value()
        }
    }

    /// What the client keeps of a record at the Dispatch.
    fn held_value() -> SharedRecord {
        SharedRecord {
            deleted: false,
            key: [1; 32],
            collection: Collection::PayerActivity.name().to_owned(),
            policy: Collection::PayerActivity.fixed_policy(),
            version: RecordVersion::new(1, 1),
            authenticated: true,
            writer: [5; 16],
            written_at_ms: None,
            content: RecordContent::Value(b"{}".to_vec()),
            doubtful: false,
            flagged: false,
            not_taken: false,
            may_be_deleted: false,
            deleted_as_held: false,
            different_write_at_held_version: false,
            divergent: false,
        }
    }

    /// A request sent at `NOW`, which the inbox accepted at `accepted_at`.
    fn request_accepted(accepted_at: Option<u64>) -> StoredMessage {
        let scopes = ["paykit_pay", "paykit_request", "paykit_contacts"];
        let [alice, bob] = ["alice", "bob"].map(|name| Party::new(name, "app", &scopes));
        let body = object(serde_json::json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": "order-1",
            "proposal_expires_at": null
        }));
        bob.message_accepted(&alice, "paykit.payment_request", body, NOW, accepted_at)
    }

    #[test]
    fn test_history_read_shows_none_of_a_record_deleted_or_never_written() {
        let kept = |record: Option<SharedRecord>, reason| RecordRead::Kept { record, reason };
        let [none, taken, not_taken] = read_deletes();
        for read in [
            RecordRead::Fresh(none.clone()),
            kept(None, KeptReason::NotFound),
            kept(Some(none), KeptReason::NotFound),
            kept(Some(taken.clone()), KeptReason::NotFound),
            kept(Some(not_taken.clone()), KeptReason::Refused),
        ] {
            assert!(shows_none(&read), "{read:?}");
        }
        for read in [
            RecordRead::Fresh(held_value()),
            // Gone, though no delete was read.
            kept(Some(held_value()), KeptReason::NotFound),
            // A newer write, over a delete read before too, may hold anything.
            kept(Some(under_a_write_not_taken()), KeptReason::Refused),
            kept(Some(taken), KeptReason::Refused),
            kept(None, KeptReason::Refused),
            // The answer says nothing of the record now.
            kept(None, KeptReason::Inconclusive),
            kept(Some(not_taken), KeptReason::Inconclusive),
        ] {
            assert!(!shows_none(&read), "{read:?}");
        }
    }

    #[test]
    fn test_history_absent_follows_the_index() {
        for (moved, absent) in [
            (Moved::NoHistory, Absent::New),
            (Moved::NotListed, Absent::NotListed),
            (Moved::Listed(vec![[1; 32]]), Absent::MayBeMoved),
            (Moved::CantTell { later: true }, Absent::Untold),
            (Moved::CantTell { later: false }, Absent::MayBeMoved),
        ] {
            // Nor does a write the app doesn't take, which is no delete, change what it says.
            for held in [None, Some(&held_value()), Some(&under_a_write_not_taken())] {
                for old in [true, false] {
                    assert_eq!(Absent::of(held, &moved, old), absent);
                }
            }
        }
    }

    #[test]
    fn test_history_date_decides_only_after_a_loss_without_the_folder() {
        let refused = Moved::CantTell { later: false };
        assert!(left_to_the_date(&refused, true));
        assert!(!left_to_the_date(&refused, false));
        for moved in [
            Moved::NoHistory,
            Moved::NotListed,
            Moved::Listed(vec![[1; 32]]),
            Moved::CantTell { later: true },
        ] {
            assert!(!left_to_the_date(&moved, true), "{moved:?}");
        }
    }

    #[test]
    fn test_history_absent_after_a_delete_whatever_the_index_and_its_date() {
        for moved in [
            Moved::NoHistory,
            Moved::NotListed,
            Moved::Listed(vec![[1; 32]]),
            Moved::CantTell { later: true },
        ] {
            for old in [true, false] {
                for held in read_deletes() {
                    let absent = Absent::of(Some(&held), &moved, old);
                    assert_eq!(absent, Absent::Deleted { old });
                }
            }
        }
    }

    #[test]
    fn test_history_record_from_the_start_only_without_the_mark_or_a_delete() {
        for held in [held_value(), under_a_write_not_taken()] {
            assert!(from_the_start(Some(&held), Some(false)));
            assert!(!from_the_start(Some(&held), Some(true)));
            assert!(!from_the_start(Some(&held), None));
        }
        for held in read_deletes() {
            assert!(!from_the_start(Some(&held), Some(false)));
        }
        assert!(!from_the_start(None, Some(false)));
    }

    #[test]
    fn test_history_note_decides_only_from_a_request_record_the_app_takes() {
        let request = request_accepted(None);
        let sent = Some(NOW);
        let here = held_value();
        assert_eq!(note_decides(&request, Some(&here), None), sent);
        assert_eq!(note_decides(&request, Some(&here), Some(&here)), sent);
        assert_eq!(note_decides(&request, None, None), None);
        for deleted in read_deletes() {
            assert_eq!(note_decides(&request, Some(&deleted), None), None);
            assert_eq!(note_decides(&request, Some(&here), Some(&deleted)), None);
        }
        let changed: [fn(&mut SharedRecord); 5] = [
            |record| record.flagged = true,
            |record| record.not_taken = true,
            |record| record.different_write_at_held_version = true,
            |record| record.divergent = true,
            |record| record.doubtful = true,
        ];
        for change in changed {
            let mut parent = held_value();
            change(&mut parent);
            assert_eq!(note_decides(&request, Some(&parent), None), None);
        }
    }

    #[test]
    fn test_history_files_join_no_record_that_is_deleted_or_under_an_unknown_write() {
        assert!(takes_from_files(&held_value()));
        let unknown = SharedRecord {
            different_write_at_held_version: true,
            ..held_value()
        };
        let refused = SharedRecord {
            flagged: true,
            ..held_value()
        };
        for held in [unknown, refused, under_a_write_not_taken()] {
            assert!(!takes_from_files(&held));
        }
        assert!(!read_deletes().iter().skip(1).any(takes_from_files));
    }

    #[test]
    fn test_history_absent_outdates_a_list_only_once_old() {
        for (absent, outdates) in [
            (Absent::New, false),
            (Absent::NotListed, true),
            (Absent::MayBeMoved, true),
            (Absent::Untold, true),
            (Absent::Deleted { old: true }, true),
            (Absent::Deleted { old: false }, false),
        ] {
            assert_eq!(absent.outdates_a_list(), outdates, "{absent:?}");
        }
    }

    #[test]
    fn test_history_absent_doubtful_by_hand_only_where_a_payment_may_have_moved() {
        for (absent, kept, doubtful) in [
            (Absent::New, false, false),
            (Absent::NotListed, false, false),
            (Absent::MayBeMoved, true, false),
            (Absent::MayBeMoved, false, true),
            (Absent::Untold, true, false),
            (Absent::Untold, false, true),
            (Absent::Deleted { old: false }, true, true),
            (Absent::Deleted { old: true }, true, true),
        ] {
            assert_eq!(absent.doubtful(Initiator::User, kept), doubtful);
        }
    }

    #[test]
    fn test_history_absent_doubtful_for_every_automatic_payment_but_of_a_new_one() {
        let deleted = Absent::Deleted { old: false };
        for kept in [true, false] {
            assert!(!Absent::New.doubtful(Initiator::Automatic, kept));
            let old = [Absent::NotListed, Absent::MayBeMoved, Absent::Untold];
            for absent in old.into_iter().chain([deleted]) {
                assert!(absent.doubtful(Initiator::Automatic, kept));
            }
        }
    }

    #[test]
    fn test_history_request_read_first_and_accepted_in_time_was_never_moved() {
        let in_time = NOW + paykit_lib::history::MOVED_AFTER_MS - 1;
        for (held_cursor, accepted_at, never) in [
            (Some(6), Some(in_time), true),
            // An install of this app may have read the entry before, and the record have moved
            // since, its delete forgotten.
            (Some(7), Some(in_time), false),
            (None, Some(in_time), false),
            (Some(6), Some(in_time + 1), false),
            (Some(6), None, false),
        ] {
            let stored = request_accepted(accepted_at);
            assert_eq!(never_moved(held_cursor, &stored, 7, NOW), never);
        }
    }

    #[tokio::test]
    async fn test_history_absent_may_be_moved_while_the_records_are_not_listed() {
        use crate::state::Tx;
        use pubky_dispatch_client::clock::Clock;

        // Until the records are listed, the app's copy may lack the history record.
        let w = crate::testkit::Dispatches::new();
        let scopes = crate::AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&w.alice, "wallet", scopes).await;
        let request = natural_key::request_record(&[2; 32], &[3; 32]);
        let target = ActivityTarget::payer(request).record_target();
        let old = w.clock.now_ms() - paykit_lib::history::MOVED_AFTER_MS;
        assert!(!wallet.side_unlisted(RecordSide::Payer).await.unwrap());
        assert_eq!(
            wallet.absent(&target, None, old, None).await.unwrap(),
            Absent::New
        );
        let mut tx = Tx::default();
        tx.put(key::RECORDS_UNLISTED, &true).unwrap();
        wallet.local_commit(tx).await.unwrap();
        for (date, absent) in [(old, Absent::Untold), (old + 60_000, Absent::New)] {
            for by_note in [None, Some(old)] {
                let read = wallet.absent(&target, None, date, by_note).await;
                assert_eq!(read.unwrap(), absent);
            }
        }
    }

    #[tokio::test]
    async fn test_history_record_read_again_tells_for_the_whole_call() {
        use pubky_dispatch_client::clock::Clock;

        let w = crate::testkit::Dispatches::new();
        let scopes = crate::AppScopes::new().pay().manage_contacts();
        let mut wallet = w.join(&w.alice, "wallet", scopes.build().unwrap()).await;
        let request = natural_key::request_record(&[2; 32], &[3; 32]);
        let target = ActivityTarget::payer(request).record_target();
        let old = w.clock.now_ms() - paykit_lib::history::MOVED_AFTER_MS;
        let call = wallet.delivery_operation();
        for (payee, absent) in [(4, Absent::Untold), (5, Absent::New)] {
            // A write moves the feed on: the record is found gone later than the wallet knows the
            // history record.
            wallet.block(&[payee; 32]).await.unwrap();
            wallet.app.read_record_fresh(&target).await.unwrap();
            assert_eq!(
                wallet.absent(&target, None, old, None).await.unwrap(),
                absent
            );
            wallet.read_history_again(&target, old, None).await.unwrap();
            assert_eq!(
                wallet.absent(&target, None, old, None).await.unwrap(),
                Absent::New
            );
            // One answer is enough for the call, and a subject that isn't old needs none.
            let sent = w.router.log().len();
            for date in [old, old + 60_000] {
                wallet.app.read_record_fresh(&target).await.unwrap();
                wallet
                    .read_history_again(&target, date, None)
                    .await
                    .unwrap();
            }
            assert_eq!(w.router.log().len(), sent + 2);
        }
        drop(call);
        assert_eq!(
            wallet.absent(&target, None, old, None).await.unwrap(),
            Absent::Untold
        );
    }

    #[tokio::test]
    async fn test_history_proof_is_credited_by_hand_only_once_its_record_may_be_moved() {
        use crate::state::Tx;
        use paykit_lib::kinds::Kind;
        use paykit_lib::periods::{AnchoredRule, Recurrence, Unit};
        use pubky_dispatch_client::app::FeedPosition;
        use pubky_dispatch_client::clock::Clock;

        let w = crate::testkit::Dispatches::new();
        let scopes = || crate::AppScopes::new();
        let mut shop = w
            .join(&w.bob, "shop", scopes().request().build().unwrap())
            .await;
        let wallet = w
            .join(&w.alice, "wallet", scopes().pay().build().unwrap())
            .await;
        let start = w.clock.now_ms();
        let rule = AnchoredRule::new(start, 1, Unit::Month).unwrap();
        let schedule = Recurrence::new(rule, start, None).unwrap();
        let period = PeriodRef::from(schedule.periods(1).unwrap()[0]);
        // A one-time request and a monthly one, and a proof kept for each.
        for (seq, schedule) in [(1, None), (2, Some(schedule))] {
            let mut endpoints = std::collections::BTreeMap::new();
            let endpoint = paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt11");
            let endpoint = endpoint.unwrap();
            let payload = crate::PaymentEndpointPayload::new("lnbc1invoice").unwrap();
            endpoints.insert(endpoint.clone(), payload);
            let mut draft = crate::RequestDraft::new(
                paykit_lib::PaymentAmount {
                    value: paykit_lib::Decimal::new("1").unwrap(),
                    asset: paykit_lib::Asset::new("btc").unwrap(),
                },
                paykit_lib::PaymentReference::new("order-1").unwrap(),
                crate::RequestDestination::Endpoints(endpoints),
            );
            if let Some(schedule) = schedule {
                draft = draft.with_recurrence(schedule);
            }
            let sent = Box::pin(shop.send_request(wallet.identity(), draft)).await;
            let request = sent.unwrap().request.unwrap();
            let body = paykit_lib::bodies::PaymentProof {
                attempt_id: paykit_lib::AttemptId::from_bytes([9; 16]),
                billing_period: schedule.map(|_| period),
                payment_endpoint_identifier: endpoint,
                payment_app_id: shop.app_id(),
                list_version: None,
                amount: None,
                allowance_id: None,
                label: None,
                payment_reference: None,
                proof: object(serde_json::json!({ "preimage": "00" })),
            }
            .to_body(1)
            .unwrap();
            let refs = vec![request.request_hash];
            let signed = wallet.sign(shop.identity(), Kind::PaymentProof, refs, body);
            let plaintext = signed.unwrap().plaintext().clone();
            let opaque = paykit_lib::kinds::OPAQUE_MEMBERS;
            let message = pubky_dispatch_core::message::Message::parse(plaintext.json(), opaque);
            let proof = StoredMessage::from_received(
                wallet.identity(),
                wallet.app.cert().clone(),
                plaintext,
                message.unwrap(),
                Some(start),
            )
            .unwrap();
            let position = FeedPosition { generation: 1, seq };
            let id = &proof.message().msg_id;
            let of_request = kept_request_target(&shop.identity(), &proof, &request.request_hash);
            let record = shop.activity_key(&of_request).unwrap();
            let kept = key::kept_reply(&wallet.identity(), &record, id);
            let mut tx = Tx::default();
            tx.put(&kept, &KeptMessage::taken_at(&proof, position))
                .unwrap();
            shop.local_commit(tx).await.unwrap();
        }

        // The request's record is here, and the period's was never written.
        assert!(shop.credits_by_hand().await.unwrap().is_empty());
        w.clock
            .set_ms(period.ends_at + paykit_lib::history::MOVED_AFTER_MS);
        assert!(shop.credits_by_hand().await.unwrap().is_empty());
        // Now the period's may have been moved.
        let mut tx = Tx::default();
        tx.put(key::RECORDS_UNLISTED, &true).unwrap();
        shop.local_commit(tx).await.unwrap();
        let by_hand = shop.credits_by_hand().await.unwrap();
        assert_eq!(by_hand.len(), 1);
        let proof = by_hand[0].activity.proof.as_ref().unwrap();
        assert_eq!(proof.body().billing_period(), Some(&period));
    }

    #[test]
    fn test_history_record_of_each_side_and_label() {
        let label = Label::parse("shop1").unwrap();
        let request = natural_key::request_record(&OWN, &[1; 32]);
        for (target, history, label) in [
            (
                ActivityTarget::payer(request.clone()),
                Collection::PayerHistory,
                None,
            ),
            (
                ActivityTarget::payee(request.clone(), None),
                Collection::PayeeHistory,
                None,
            ),
            (
                ActivityTarget::payee(request, Some(&label)),
                Collection::PayeeHistory,
                Some(&label),
            ),
        ] {
            let (record, side) = history_of(&OWN, &target.record_target()).unwrap();
            assert_eq!(record, history_target(&OWN, history, label));
            let payee = history == Collection::PayeeHistory;
            assert_eq!(side == RecordSide::Payee, payee);
        }
        let list = crate::records::list_target(&[2; 32], &[3; 16]);
        let (record, _) = history_of(&OWN, &list).unwrap();
        assert_eq!(record, history_target(&OWN, Collection::PayerHistory, None));
    }

    #[test]
    fn test_history_files_lie_in_the_folder_of_the_side_and_label() {
        let label = Label::parse("shop1").unwrap();
        for (records, label, folder) in [
            (Collection::PayerActivity, None, "payer/history/"),
            (Collection::PaymentLists, None, "payer/history/"),
            (Collection::PayeeActivity, None, "payee/history/"),
            (
                Collection::PayeeActivity,
                Some(&label),
                "payee/labels/shop1/history/",
            ),
        ] {
            let policy = records.policy(label);
            let history = history(&OWN, records.name(), &policy).unwrap();
            assert_eq!(history.folder, format!("/priv/paykit/v1/{folder}"));
        }
    }

    #[test]
    fn test_history_none_for_a_record_that_never_moves() {
        for record in [Collection::PayerHistory, Collection::PayeeHistory] {
            assert!(history(&OWN, record.name(), &record.fixed_policy()).is_none());
        }
        assert!(history_of(&OWN, &crate::floor::floor_target(&OWN)).is_none());
        assert!(history_of(&OWN, &crate::settlement_marks::target(3)).is_none());
    }
}
