//! Divergent records (Paykit spec 6, "Divergent records"; 8.1; Dispatch spec 12.6, Dispatch wire
//! 7.4.9, 7.4.14).
//!
//! After a provider loss, an upload that conflicts with a write made at the new service is
//! kept at the Dispatch, and the record's view shows `divergent` until a writer writes a newer
//! version there. The client holds that flag for the latest view it read
//! ([`SharedRecord::divergent`]) and raises `AppEvent::RecordDivergent` once per change; the
//! app takes the current write as any other, but the upload may hold what it lacks, such as
//! a cancellation, a receipt or a newer list. So:
//!
//! - **A pause mark per record** (`p/dv/<record key>`): kept for each record seen divergent,
//!   with the write shown and whether the user confirmed it. It is set the first time a view
//!   the app reads shows the record divergent, and kept until the user confirms
//!   ([`Paykit::confirm_divergent`]), also once a newer write has cleared the view. A
//!   confirmation keeps the version of the write it was given over: the same divergent view
//!   asks nothing again, a later divergent view of another write pauses the record again,
//!   and the confirmed mark goes at the end of the first receive whose view of the record
//!   shows it no longer divergent, once the messages kept over it are written. Confirming a
//!   record no longer held ends its pause and drops the mark. Marks are of any Paykit
//!   collection, so an Allowance's `allowances` and `allowance_ledgers` records take them
//!   the same way.
//! - **No automatic decision that starts or repeats a payment, or accepts a request**, while
//!   a record is paused or its view divergent, confirmed or not
//!   ([`Pause::blocks_automatic`]): today a resume's repeat of a handed off payment, against
//!   its request record or the `payment_lists` record of its destination.
//! - **A payment already handed off is recorded once the user has confirmed**
//!   ([`Pause::handed_off_write_waits`]): its owed acceptance, its outcome and its proof
//!   wait while the record is paused, and go once it is confirmed, also over a view still
//!   divergent, so the payee gets the proof of a payment made.
//! - **By hand only after the user's confirmation** ([`Pause::blocks_by_hand`]): paying a
//!   request, paying to an endpoint of a paused list, single-use or reusable, and a user's
//!   `done` ([`crate::Refusal::Divergent`]). So does the resume of an Allowance after a
//!   provider loss, against its record and its ledger (Paykit spec 8.3).
//! - **A credit only after a confirmation shown for a credit** ([`Pause::blocks_credit`],
//!   Paykit spec 8.1 step 4): a payee app credits no proof while its record, or another
//!   record of the same counterparty, was seen divergent and its user hasn't confirmed it
//!   shown that it may hold a credit of a settlement its current write lacks
//!   ([`DivergentRecord::may_hold_credit`], which only a credit's refusal shows). A plain
//!   confirmation releases payments and writes, not a credit. A credit of a payment without a
//!   request asks for none: it waits, with no refusal, while one of those records holds it.
//! - **The kept messages go first.** Once the user confirms a record, the messages kept
//!   over it, receipts included, are written at the next receive, before anything is paid,
//!   accepted or credited on it: until they are, every gate above holds the record
//!   ([`DivergentRecord::writes_waiting`]).
//! - **Writes over a divergent view** ([`Pause::write_waits`]): a stop (a cancellation or a
//!   rejection) is written; any other receive-step write is kept here (`p/dw/<record
//!   key>/<role>/<sender>/<msg_id>`, a message's identity its sender and `msg_id`, as the
//!   client counts it processed: of each role, the earliest the inbox accepted and the 16
//!   latest after it, one dropped for this bound dropped as one never processed, its pair
//!   forgotten so a re-send of it is taken, and the message just received, whose pair its
//!   own step writes, kept over the bound until a later one drops it so; one the client
//!   won't forget yet stays kept, over the bound; of lists, the newest alone), and written
//!   once the user has confirmed the record, in the order the inbox accepted them
//!   ([`Order`]: by acceptance time, then, within one millisecond, the feed `seq` its entry
//!   was read at, never by `msg_id`), the earliest into its role and the others reflected, or given up 30 days after its acceptance with the host's notice, as
//!   a stored entry's message is, but never while its record's copy may be incomplete; an
//!   own write of another kind, such as a receipt, waits for the confirmation. One rule for
//!   every write that adds no stop ([`Pause::adds_no_stop_waits`]): it waits while the view
//!   is divergent and unconfirmed, and while messages kept over the record that the inbox
//!   accepted before it wait to be written, so a message that comes after the confirmation,
//!   in the receive step or as a stored entry, a kept reply or a held list, is kept or waits
//!   behind them and never takes their role.
//! - **A proof of a payment without a request opens no record from here.** While its record is
//!   held, it is written into it as any message kept over it. Once the record is gone and the
//!   user has confirmed it, the proof is filed as a kept reply (`p/pr/`) in one commit, and is
//!   one of the waiting proofs from then on (`crate::waiting`,
//!   [`Paykit::file_proofs_of_gone_records`]).
//! - **A confirmation is of the write shown** ([`DivergentRecord::version`]): one given for
//!   another write than the one the app holds is refused, and so is one shown not divergent
//!   whose view shows it divergent by then: the host shows the record again.
//! - **Pointers are proven** before anything acts on them: a mark and a kept message keep
//!   the collection of their record and the write they were seen at, and a record held at
//!   their key of another collection or at an earlier write isn't theirs. Every reader of a
//!   mark goes through one check ([`Marked::of`]): a mark that doesn't name its record
//!   reads as paused and names nothing. Every gate holds the record, a stop goes over it
//!   with no mark written, the user's confirmation replaces it at the write held, and every
//!   other record goes on. A kept message that doesn't point to its record, kept over a
//!   later write, isn't written, holds nothing back, and is given up at its 30 days as any
//!   kept message. A proof of a payment without a request whose record is gone is filed
//!   without one, as above: that acts on no record.
//!
//! **Seen at every read.** A view is taken wherever the SDK reads a record to act on it, in
//! the receive step with the cursor move and in its calls. The client's report that a view
//! showed a record divergent (`AppEvent::RecordDivergent`) is a duty event, delivered until
//! acknowledged, through a restart and a flag cleared since: each receive takes it by the
//! record's key and pauses the record whatever its view shows now, in a commit before the
//! one that counts the event taken, so it is acknowledged only once the record is paused. A
//! record its user had confirmed is paused again: the confirmation was of the write shown
//! then, and confirms nothing for a later divergence. The mark keeps the latest event it
//! took, by its ID: the same event delivered again, as after a stop before the commit that
//! counts it taken, changes nothing, so it never pauses again a record confirmed after it;
//! an event raised again under a new ID while a paused mark waits, as after a restore,
//! leaves the pause as it is. At a load, every record held is looked at once too. No gate
//! waits for the next receive to take it: each takes the waiting reports of the record it
//! judges first ([`Paykit::pause_at`]). A mark that a view sets, or the user's confirmation,
//! takes the report of that view, so the user is asked about one divergence once.
//!
//! **Restore.** A backup carries the marks and the kept writes. A restore installs every
//! mark unconfirmed, a confirmation given before it included: the restored app pauses each
//! record it had seen divergent until its user confirms again. A restore in place keeps the
//! marks and the kept writes of the installation it replaces the same way, beside the
//! backup's (`protocol::keep_installation_stops`): of two marks of one record, the one that
//! saw the later write. A `missed` item changes no mark: it loses inbox entries, not the
//! records' views, which the listing after it reads again.
//!
//! **Two own apps** keep their own marks: one app's confirmation releases nothing in another,
//! which pauses until it has seen the record itself and its own user has confirmed.

use paykit_lib::collections::Collection;
use paykit_lib::derive::{natural_key, payment_obligation_blinded};
use paykit_lib::identifiers::SettlementId;
use paykit_lib::records::StoredMessage;
use paykit_lib::{AttemptId, Body};
use pubky_dispatch_client::app::{
    AppError, AppEvent, EventId, Initiator, ReceiveContext, RecordContent, RecordTarget,
    Refusal as ClientRefusal, SharedRecord, UserConfirmed,
};
use pubky_dispatch_core::claims::ClaimView;
use pubky_dispatch_core::enc::{b64, serde_b64};
use pubky_dispatch_core::ops::RecordVersion;
use serde::{Deserialize, Serialize};

use crate::activity::{ActivityTarget, Role};
use crate::error::{PaykitError, Refusal, Result};
use crate::paykit::Paykit;
use crate::receive::Fail;
use crate::records::{list_target, KeptMessage};
use crate::state::{self, key, Tx};
use crate::waiting::Waiting;

/// A record the app has seen divergent, as the host shows it (Paykit spec 6): from
/// [`Paykit::divergent_records`], a receive's summary, or a refusal
/// ([`crate::Refusal::Divergent`]). [`Paykit::confirm_divergent`] takes its `record`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DivergentRecord {
    /// The record key.
    pub record: [u8; 32],
    /// Its collection: what the upload may hold a newer copy of, such as a cancellation in a
    /// request record or a newer list in a `payment_lists` record.
    pub collection: Collection,
    /// Paused: nothing is paid, accepted or credited on it automatically, and by hand only
    /// once the user confirms ([`Paykit::confirm_divergent`]).
    pub paused: bool,
    /// The latest view the app read shows it divergent now.
    pub divergent: bool,
    /// The write of the record the app holds, the one shown; `None` for a record it holds
    /// no more. [`Paykit::confirm_divergent`] confirms only that write.
    pub version: Option<RecordVersion>,
    /// Shown for a credit (Paykit spec 8.1 step 4): the record may hold a credit of a
    /// settlement its current write lacks, a receipt in its upload, so the app can't tell a
    /// proof isn't credited already. Only a refusal of a credit
    /// ([`Paykit::confirm_payment`]) shows it, and the app keeps that it did, at the write
    /// shown: a confirmation counts for a credit only when given over a record shown with
    /// it, of the write a credit's refusal showed. A plain one, or one whose flag the host
    /// set itself, leaves the credit refused. The showing the app keeps is the refusal it
    /// returned to the host: that the user saw it is the host's word, as the
    /// [`UserConfirmed`] the confirmation takes is.
    pub may_hold_credit: bool,
    /// The user has confirmed it, and the messages kept over it, receipts included, are
    /// written at the next receive ([`Paykit::receive`]): until then nothing is paid,
    /// accepted or credited on it, by hand or automatically.
    pub writes_waiting: bool,
}

/// The version of a record's write, as a mark keeps it: by generation, then `seq`, the
/// order a record's versions only grow in (Dispatch wire 6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct SeenVersion {
    generation: u64,
    version: u64,
}

impl From<RecordVersion> for SeenVersion {
    fn from(version: RecordVersion) -> Self {
        Self {
            generation: version.generation,
            version: version.version,
        }
    }
}

impl SeenVersion {
    pub(crate) fn record_version(self) -> RecordVersion {
        RecordVersion {
            generation: self.generation,
            version: self.version,
        }
    }
}

/// The pause mark of one record (`p/dv/<record key>`). The record and its collection repeat
/// in it, so a reader binds the value to its key, and the version of the write whose view
/// showed it divergent is the proof of what it points to: a record held at that key is of
/// that collection, at that version or a later one ([`Marked::of`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DivergentMark {
    #[serde(with = "serde_b64")]
    record: [u8; 32],
    collection: String,
    /// The write whose view showed the record divergent when it was paused.
    seen: SeenVersion,
    /// The write the user confirmed over, at or after `seen`; `None` while paused.
    confirmed: Option<SeenVersion>,
    /// The write the user confirmed over shown that it may hold a credit
    /// ([`DivergentRecord::may_hold_credit`]); `None` until then. Always the write
    /// `credit_shown` names, at or before `confirmed` ([`DivergentMark::bind_to`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credit_confirmed: Option<SeenVersion>,
    /// The write a refusal of a credit showed the record at, that it may hold a credit
    /// ([`Paykit::refuse_credit_while_paused`]): only a confirmation of that write counts for
    /// a credit, whatever the host passes back. `None` until a credit's refusal names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credit_shown: Option<SeenVersion>,
    /// The latest of the client's divergence reports (`AppEvent::RecordDivergent`) this mark
    /// has taken, by its event ID's stable string form: the same report again, as a restart
    /// delivers one taken before its own commit, or an earlier one of the same store, changes
    /// nothing, so it never pauses again a record the user confirmed after it. `None` for a
    /// mark no report has set or kept since, and after a restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<String>,
}

impl DivergentMark {
    fn paused(view: &View) -> Self {
        Self {
            record: view.record,
            collection: view.collection.name().to_owned(),
            seen: view.version,
            confirmed: None,
            credit_confirmed: None,
            credit_shown: None,
            event: None,
        }
    }

    /// The mark with `event` the latest report it has taken.
    fn taking(mut self, event: &EventId) -> Self {
        self.event = Some(event.to_string());
        self
    }

    /// Whether `event` is a report this mark has taken already, or an earlier one of the same
    /// store: the client's event IDs order only within one store, so one of another store
    /// is never taken as taken.
    fn has_taken(&self, event: &EventId) -> bool {
        self.event
            .as_deref()
            .and_then(|taken| taken.parse::<EventId>().ok())
            .and_then(|taken| taken.cmp_same_store(event))
            .is_some_and(std::cmp::Ordering::is_ge)
    }

    /// Whether a credit waits for the user's confirmation of this record shown that it may
    /// hold one (Paykit spec 8.1 step 4).
    fn credit_waits(&self) -> bool {
        self.credit_confirmed.is_none()
    }

    /// Whether the record is paused: seen divergent and not confirmed since.
    pub(crate) fn is_paused(&self) -> bool {
        self.confirmed.is_none()
    }

    /// The mark's collection; a mark is read only bound, so it names one of Paykit's whose
    /// divergence pauses the record ([`pauses`]).
    fn collection(&self) -> Result<Collection> {
        Collection::from_name(&self.collection)
            .filter(|collection| pauses(*collection))
            .ok_or_else(PaykitError::corrupt)
    }

    /// The mark bound to the key it is read at, `dv/<record>` (`state::Stored`): the record
    /// its key names, of one of Paykit's collections, and a confirmation or a credit's
    /// showing, if any, not before the write it paused. A credit's confirmation is only of
    /// the write its showing names (`credit_shown == credit_confirmed`), beside a plain
    /// confirmation at that write or a later one (`confirmed >= credit_confirmed`): a
    /// confirmation for a credit is recorded only at the write a credit's refusal showed,
    /// and a later plain one only moves `confirmed` on ([`after_confirmation`]). The one
    /// check for a restore and for every read at runtime; a value that fails it is a corrupt
    /// store, never an absent mark, so no credit goes from it.
    pub(crate) fn bind_to(&self, record: &[u8; 32]) -> Result<()> {
        self.collection()?;
        if self.record != *record
            || self.confirmed.is_some_and(|at| at < self.seen)
            || self.credit_confirmed.is_some_and(|at| at < self.seen)
            || self.credit_shown.is_some_and(|at| at < self.seen)
            || self.credit_confirmed.is_some_and(|credit| {
                self.credit_shown != Some(credit) || self.confirmed.is_none_or(|at| at < credit)
            })
            || self
                .event
                .as_deref()
                .is_some_and(|event| event.parse::<EventId>().is_err())
        {
            return Err(PaykitError::corrupt());
        }
        self.collection().map(|_| ())
    }

    /// The mark as a restore installs it: paused, a confirmation given before the backup
    /// included, and shown for a credit again only by a refusal after the restore (module
    /// docs, "Restore").
    pub(crate) fn restored(mut self) -> Self {
        self.confirmed = None;
        self.credit_confirmed = None;
        self.credit_shown = None;
        // The restored client raises its reports again under IDs of its own store.
        self.event = None;
        self
    }

    /// Of this mark and `other` of the same record, the one that saw the later write divergent.
    pub(crate) fn later(self, other: Self) -> Self {
        if other.seen > self.seen {
            other
        } else {
            self
        }
    }
}

/// Whether a value that points to the record held as `view`, of `collection`, seen at the
/// write `seen`, points to it: the record held there is of that collection, at that write or
/// a later one, a record's versions only growing. A record not held proves nothing either
/// way: a pause stays.
fn points_to(view: Option<&View>, collection: Collection, seen: SeenVersion) -> bool {
    match view {
        Some(view) => view.collection == collection && view.version >= seen,
        None => true,
    }
}

/// A record's mark as every reader takes it ([`Marked::of`]): read bound to its key, then
/// checked against the record held there before anything is decided on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Marked {
    /// No mark.
    Clear,
    /// A mark that points to the record held at its key.
    Mark(DivergentMark),
    /// A mark that doesn't point to the record held at its key: one of another collection,
    /// or seen at a later write than the one held. It reads as paused and names nothing:
    /// every gate holds the record as paused, a stop goes over it without a mark written,
    /// only the user's confirmation replaces it, and every other record goes on (Paykit spec
    /// 6).
    Mismatch,
}

impl Marked {
    /// The one check of a mark, `mark` as read bound at the key of the record held as
    /// `view`, for every reader: the receive step, the calls, the gates, the loops and the
    /// confirmation. A mismatch is never an error: it is [`Marked::Mismatch`].
    pub(crate) fn of(mark: Option<DivergentMark>, view: Option<&View>) -> Self {
        match mark {
            None => Self::Clear,
            Some(mark)
                if mark
                    .collection()
                    .is_ok_and(|collection| points_to(view, collection, mark.seen)) =>
            {
                Self::Mark(mark)
            }
            Some(_) => Self::Mismatch,
        }
    }

    /// The mark it holds, if it points to its record.
    fn mark(&self) -> Option<&DivergentMark> {
        match self {
            Self::Mark(mark) => Some(mark),
            Self::Clear | Self::Mismatch => None,
        }
    }

    /// What the record allows, the view `view` taken: a mismatch is paused.
    pub(crate) fn pause(&self, view: Option<&View>) -> Pause {
        match self {
            Self::Mismatch => Pause {
                paused: true,
                divergent: view.is_some_and(|view| view.divergent),
                writes_waiting: false,
                credit_waits: true,
            },
            _ => Pause::of(self.mark(), view),
        }
    }

    /// The mark `view` sets ([`after_view`]); none over a mismatch, left as it is.
    fn after_view(&self, view: &View) -> Option<DivergentMark> {
        match self {
            Self::Mismatch => None,
            _ => after_view(self.mark(), view),
        }
    }

    /// The mark the client's report `event` sets ([`after_event`]); none over a mismatch,
    /// which is paused already and stays as it is.
    fn after_event(&self, view: &View, event: &EventId) -> Option<DivergentMark> {
        match self {
            Self::Mismatch => None,
            _ => after_event(self.mark(), view, event),
        }
    }

    /// The mark after the user's confirmation ([`after_confirmation`]): a mismatch is
    /// replaced by a mark confirmed at the write held, or goes for a record not held.
    fn after_confirmation(&self, view: Option<&View>, credit: bool) -> Option<DivergentMark> {
        after_confirmation(self.mark(), view, credit)
    }

    /// Whether the mark goes at a receive's end ([`confirmed_mark_ends`]); a mismatch never.
    fn ends(&self, view: Option<&View>) -> bool {
        self.mark()
            .is_some_and(|mark| confirmed_mark_ends(mark, view))
    }
}

/// The records of which the app keeps a mark or a message, for a list, which looks up only those
/// ([`Paykit::pause_in_list`]). Each is as the keys name it first, `dv/<record>` and
/// `dw/<record>/...`, byte for byte as the lookup of one record finds them: a record with a key or
/// a value that is damaged after that is among them, so its lookup reports it, and a key that names
/// no record is nobody's here.
pub(crate) struct KeptPauses(std::collections::HashSet<Vec<u8>>);

/// A record's view, as the pause rules read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct View {
    record: [u8; 32],
    collection: Collection,
    divergent: bool,
    version: SeenVersion,
    /// Deleted, with no divergent write: the app holds no record there.
    gone: bool,
}

impl View {
    /// The view of `held`; `None` for a record of a collection that isn't Paykit's, or whose
    /// divergence pauses nothing ([`pauses`]).
    pub(crate) fn of(held: &SharedRecord) -> Option<Self> {
        let collection = Collection::from_name(&held.collection).filter(|c| pauses(*c))?;
        Some(Self {
            record: held.key,
            collection,
            divergent: held.divergent,
            version: SeenVersion {
                generation: held.version.generation,
                version: held.version.version,
            },
            gone: !crate::receive::holds_activity(Some(held)),
        })
    }
}

/// The mark after `view`, when it changes: a divergent view pauses a record not paused,
/// unless the user confirmed that same write. A view that isn't divergent changes nothing:
/// the pause stays until the user confirms (Paykit spec 6), and a confirmed mark goes only
/// at a receive's end ([`confirmed_mark_ends`]).
pub(crate) fn after_view(mark: Option<&DivergentMark>, view: &View) -> Option<DivergentMark> {
    if !view.divergent {
        return None;
    }
    match mark {
        Some(mark) if mark.is_paused() || mark.confirmed == Some(view.version) => None,
        _ => Some(DivergentMark::paused(view)),
    }
}

/// The mark after the client's report `event` that the record was seen divergent
/// (`RecordDivergent`), whatever its view shows now: a view showed it so, and a later write
/// may have cleared it since, in the same read or before the report is taken. The report
/// carries the record's key, not the write it showed.
/// - A report the mark has taken already, or an earlier one of the same store, changes
///   nothing ([`DivergentMark::has_taken`]).
/// - With no mark, the record is paused, at the write held.
/// - A paused mark stays as it is, the report noted in it.
/// - A confirmed mark is of the write it was given over, and confirms nothing for the
///   divergence a new report tells of (Paykit spec 6): the record is paused again, at the
///   write held, with no confirmation, a credit's included, whatever the view shows now, the
///   write the user confirmed still shown divergent included. Paused, it is ended only by the
///   user's confirmation of the write the app then shows. A report always asks again; only
///   a view of the confirmed write asks nothing ([`after_view`]).
pub(crate) fn after_event(
    mark: Option<&DivergentMark>,
    view: &View,
    event: &EventId,
) -> Option<DivergentMark> {
    match mark {
        Some(mark) if mark.has_taken(event) => None,
        None => Some(DivergentMark::paused(view).taking(event)),
        Some(mark) if mark.is_paused() => Some(mark.clone().taking(event)),
        Some(_) => Some(DivergentMark::paused(view).taking(event)),
    }
}

/// Whether a confirmed mark goes at a receive's end: the record isn't held, or its view
/// isn't divergent any more, and for a payee's record, whose upload may hold a credit, the
/// user has confirmed it shown so (Paykit spec 8.1 step 4). A paused mark never goes but by
/// the user's confirmation.
pub(crate) fn confirmed_mark_ends(mark: &DivergentMark, view: Option<&View>) -> bool {
    let credit_told = mark.collection != Collection::PayeeActivity.name() || !mark.credit_waits();
    !mark.is_paused() && view.is_none_or(|view| !view.divergent && credit_told)
}

/// The mark after the user's confirmation of the record held as `view`, `mark` before it,
/// given over the record shown for a credit when `credit`: confirmed at the version held, or
/// none for a record no longer held. It counts for a credit only when a credit's refusal
/// showed the record so at that version (`credit_shown`), the mark's own record of what was
/// shown, not the host's say. A credit's confirmation given before stays.
pub(crate) fn after_confirmation(
    mark: Option<&DivergentMark>,
    view: Option<&View>,
    credit: bool,
) -> Option<DivergentMark> {
    let view = view?;
    let shown = mark.and_then(|mark| mark.credit_shown);
    Some(DivergentMark {
        record: view.record,
        collection: view.collection.name().to_owned(),
        seen: mark.map_or(view.version, |mark| mark.seen.min(view.version)),
        confirmed: Some(view.version),
        credit_confirmed: if credit && shown == Some(view.version) {
            Some(view.version)
        } else {
            mark.and_then(|mark| mark.credit_confirmed)
        },
        credit_shown: shown,
        event: mark.and_then(|mark| mark.event.clone()),
    })
}

/// What a record's mark and view allow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pause {
    /// Seen divergent and not confirmed since.
    pub(crate) paused: bool,
    /// The latest view shows it divergent.
    pub(crate) divergent: bool,
    /// Messages kept over it wait to be written: they go first, once the user has confirmed
    /// it, before anything is paid, accepted or credited on it ([`Paykit::pause_of`]).
    pub(crate) writes_waiting: bool,
    /// Seen divergent, and not confirmed since shown that it may hold a credit.
    pub(crate) credit_waits: bool,
}

impl Pause {
    /// The pause of a record with `mark` and `view`, `mark` as `view` leaves it; the kept
    /// writes are the caller's to add ([`Paykit::pause_of`]).
    pub(crate) fn of(mark: Option<&DivergentMark>, view: Option<&View>) -> Self {
        let after = view.and_then(|view| after_view(mark, view));
        let mark = after.as_ref().or(mark);
        Self {
            paused: mark.is_some_and(DivergentMark::is_paused),
            divergent: view.is_some_and(|view| view.divergent),
            writes_waiting: false,
            credit_waits: mark.is_some_and(DivergentMark::credit_waits),
        }
    }

    /// No automatic decision that starts or repeats a payment, or accepts a request: while
    /// the view shows it divergent, the user's confirmation included, while it is paused,
    /// and while the messages kept over it wait to be written (Paykit spec 6). Recording a
    /// payment already handed off is [`Pause::handed_off_write_waits`].
    pub(crate) fn blocks_automatic(self) -> bool {
        self.paused || self.divergent || self.writes_waiting
    }

    /// A payment, acceptance or `done` by hand, or the resume of an Allowance after a provider
    /// loss, waits for the user's confirmation, and then for the messages kept over the record
    /// to be written.
    pub(crate) fn blocks_by_hand(self) -> bool {
        self.paused || self.writes_waiting
    }

    /// A credit waits as [`Pause::blocks_by_hand`] does, and until the user has confirmed
    /// the record shown that it may hold a credit (Paykit spec 8.1 step 4,
    /// [`DivergentRecord::may_hold_credit`]).
    pub(crate) fn blocks_credit(self) -> bool {
        self.blocks_by_hand() || self.credit_waits
    }

    /// Whether it holds a credit over the record: as [`Pause::blocks_credit`] says, and for a
    /// payment without a request (`unrequested`), which no user credits by hand, also while
    /// the view shows the record divergent, whatever the user confirmed (Paykit spec 6,
    /// "Divergent records"; 8.1 step 4).
    pub(crate) fn holds_credit(self, unrequested: bool) -> bool {
        self.blocks_credit() || (unrequested && self.divergent)
    }

    /// Whether it holds back the answer that the record's payment is credited, by the receipt
    /// the record holds: as [`Pause::blocks_by_hand`] says, and for a payment without a request
    /// (`unrequested`) also while the view shows the record divergent, as
    /// [`Pause::holds_credit`]. `credit_waits` doesn't: that confirmation is for a credit the
    /// record's current write lacks, and this answer credits nothing.
    pub(crate) fn holds_receipt(self, unrequested: bool) -> bool {
        self.blocks_by_hand() || (unrequested && self.divergent)
    }

    /// A write over it that adds no stop waits for the user's confirmation: while the view
    /// shows it divergent and the user hasn't confirmed it (Paykit spec 6).
    pub(crate) fn write_waits(self) -> bool {
        self.paused && self.divergent
    }

    /// The one rule of every write over it that adds no stop: it waits while
    /// [`Pause::write_waits`] holds, and while messages kept over it wait to be written, so
    /// those go first, in the order the inbox accepted them (Paykit spec 8.1, "Stored
    /// entries"). A message the inbox accepted reads its own `writes_waiting`, of the kept
    /// messages accepted before it ([`waits_behind`]).
    pub(crate) fn adds_no_stop_waits(self) -> bool {
        self.write_waits() || self.writes_waiting
    }

    /// The messages kept over it wait for the user's confirmation: while it is paused. Once
    /// confirmed they are written, before anything else opens on it.
    pub(crate) fn kept_writes_wait(self) -> bool {
        self.paused
    }

    /// A write that records a payment already handed off, its acceptance owed, its outcome
    /// and its proof, at a payment, a resume or a repair, waits while the record is paused
    /// and while the messages kept over it wait to be written, and goes once the user has
    /// confirmed it and they are written, also over a view still divergent: the payee gets
    /// the proof of a payment made. [`Pause::blocks_automatic`] is for what starts or
    /// repeats a payment, not for recording one made.
    pub(crate) fn handed_off_write_waits(self) -> bool {
        self.paused || self.writes_waiting
    }
}

/// Reports for one pass over local records (Paykit spec 6). A Dispatch read can
/// bring another report, so a pass ends before any such read.
#[derive(Default)]
pub(crate) struct WaitingReports {
    by_record: Option<std::collections::HashMap<[u8; 32], Vec<EventId>>>,
}

impl WaitingReports {
    /// Read once at the first judgment. Keep each record's reports in order,
    /// in their own commits, only when the pass reaches that record.
    async fn take_for(&mut self, wallet: &mut Paykit, record: &[u8; 32]) -> Result<()> {
        if self.by_record.is_none() {
            let mut reports = std::collections::HashMap::<_, Vec<_>>::new();
            for (key, event) in wallet.waiting_reports().await? {
                reports.entry(key).or_default().push(event);
            }
            self.by_record = Some(reports);
        }
        if let Some(events) = self.by_record.as_mut().and_then(|all| all.remove(record)) {
            for event in events {
                wallet.take_divergent_event(record, &event).await?;
            }
        }
        Ok(())
    }

    /// [`Paykit::pause_at`] within this pass, using the current held view.
    pub(crate) async fn pause_at(
        &mut self,
        wallet: &mut Paykit,
        record: &[u8; 32],
    ) -> Result<Pause> {
        self.take_for(wallet, record).await?;
        wallet.pause_by_held(record).await
    }
}

/// The collections whose records the load's sweep and [`Paykit::divergent_records`] look at:
/// every collection of Paykit's (`Collection::ALL`), `allowance_ledgers` included (Paykit
/// spec 6), whose divergence pauses the record ([`pauses`]).
fn divergent_collections() -> impl Iterator<Item = &'static str> {
    Collection::ALL
        .into_iter()
        .filter(|collection| pauses(*collection))
        .map(Collection::name)
}

/// Whether a divergent record of `collection` is paused for the user. `block_floor` isn't: its
/// divergence is kept and the floor rewritten (`crate::floor`, Paykit wire 5.6, Rewriting the
/// floor). Nor is a history record: the user has nothing to decide on it, and it counts the
/// same whatever it holds (`crate::history`).
fn pauses(collection: Collection) -> bool {
    !matches!(
        collection,
        Collection::BlockFloor | Collection::PayerHistory | Collection::PayeeHistory
    )
}

/// Whether `stored` adds a stop to the record it goes into, which goes over a divergent view
/// (Paykit spec 6): a request's cancellation or rejection, and an Allowance's rejection or
/// end, each of which stops payment under it. A conflicting proposal or response is a stop
/// too, kept as one before any write (`allowances.rs`, `keep_conflict`). An Allowance's
/// proposal and acceptance add none: written over the record, they wait.
pub(crate) fn adds_stop(stored: &StoredMessage) -> bool {
    matches!(
        stored.body(),
        Body::PaymentRequestCancellation(_)
            | Body::PaymentRequestRejection(_)
            | Body::AllowanceRejection(_)
            | Body::AllowanceEnd(_)
    )
}

/// The role a message kept over a divergent record holds there (`p/dw/<record>/<role>`):
/// one kept per record and role, as a record holds one message per role (Paykit spec 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WriteRole {
    /// A request, in the payer's request record.
    Request,
    /// A payer's acceptance, in the payee's request record.
    Response,
    /// A payer's proof, in the payee's record of the request or of the settlement.
    Proof,
    /// A payee's receipt, in the payer's record.
    Receipt,
    /// A Private Payment List, in its `payment_lists` record.
    List,
}

impl WriteRole {
    /// The role's name in a key.
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Response => "response",
            Self::Proof => "proof",
            Self::Receipt => "receipt",
            Self::List => "list",
        }
    }

    /// The side of the records a message of this role goes into: a request, a receipt and a
    /// list are the payer's, an acceptance and a proof the payee's.
    fn side(self) -> crate::hold::RecordSide {
        match self {
            Self::Request | Self::Receipt | Self::List => crate::hold::RecordSide::Payer,
            Self::Response | Self::Proof => crate::hold::RecordSide::Payee,
        }
    }

    /// The role a key names.
    pub(crate) fn from_tag(tag: &str) -> Option<Self> {
        Some(match tag {
            "request" => Self::Request,
            "response" => Self::Response,
            "proof" => Self::Proof,
            "receipt" => Self::Receipt,
            "list" => Self::List,
            _ => return None,
        })
    }

    /// The role of a kept message; `None` for a stop, which is written over a divergent
    /// view and never kept, and for a kind no record of the SDK holds.
    pub(crate) fn of(stored: &StoredMessage) -> Option<Self> {
        Some(match stored.body() {
            Body::PaymentRequest(_) => Self::Request,
            Body::PaymentRequestAcceptance(_) => Self::Response,
            Body::PaymentProof(_) => Self::Proof,
            Body::PaymentReceipt(_) => Self::Receipt,
            Body::PrivatePaymentList(_) => Self::List,
            _ => return None,
        })
    }
}

/// A message kept to write over a divergent record after the user's confirmation
/// (`p/dw/<record key>/<role>/<sender>/<msg_id>`). The record and role repeat in it, and its
/// message names its sender and `msg_id`, so a reader binds the value to its key; the record
/// is the one its message names, derived again at every read;
/// and the version of the divergent write it was kept over is the proof that the record
/// held there later is that record, of its collection, at that write or a later one
/// ([`points_to`]).
///
/// A proof of a payment without a request goes into the payee's record of its settlement:
/// the settlement its rail named when it was kept persists with it and binds the value, as
/// the one a record names binds the record (Paykit wire 5.3), whatever the rail can answer
/// later.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DivergentWrite {
    #[serde(with = "serde_b64")]
    record: [u8; 32],
    role: WriteRole,
    seen: SeenVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settlement: Option<String>,
    /// The message, with the feed `seq` its entry was read at ([`Order`]). Every writer
    /// sets it: a value without it is a corrupt store. A proof of a payment without a request
    /// carries its whole feed position, and no other message does: it is filed as a kept
    /// reply once its record is gone ([`Paykit::file_proofs_of_gone_records`]).
    message: KeptMessage,
}

impl DivergentWrite {
    /// The order the inbox accepted this value's message in ([`Order`]).
    fn order(&self) -> Result<Order> {
        self.message.order()
    }

    /// The settlement kept.
    fn settlement(&self) -> Result<Option<SettlementId>> {
        self.settlement
            .as_deref()
            .map(SettlementId::parse)
            .transpose()
            .map_err(|_| PaykitError::corrupt())
    }

    /// The kept write bound to the key it is read at, `dw/<record>/<role>/<sender>/<msg_id>`
    /// (`state::Stored`): a message from that sender, of that `msg_id`, that verifies for
    /// `own`, accepted by its inbox, of that role, whose record, as `record_key` derives it
    /// from the message and the settlement kept, is the one its key names, with a settlement
    /// and the feed generation kept exactly for a proof of a payment without a request, and
    /// with none of the members only a held list or a kept stop carries: filed as a kept
    /// reply, it would fail that family's check. The one check for a restore and for every
    /// read at runtime; a value that fails it is a corrupt store.
    pub(crate) fn bind_to(
        &self,
        record: &[u8; 32],
        role: WriteRole,
        sender: &[u8; 32],
        msg_id: &str,
        own: &[u8; 32],
        record_key: &dyn Fn(&RecordTarget) -> Result<[u8; 32]>,
    ) -> Result<()> {
        let stored = self.message.stored(own)?;
        let settlement = self.settlement()?;
        let settled =
            matches!(stored.body(), Body::PaymentProof(_)) && stored.message().refs.is_empty();
        if self.record != *record
            || self.role != role
            || stored.sender() != *sender
            || stored.message().msg_id != msg_id
            || WriteRole::of(&stored) != Some(role)
            || stored.accepted_at().is_none()
            || self.message.seq().is_none()
            || settled != settlement.is_some()
            || settled != self.message.position().is_some()
            || self.message.missing_history
            || self.message.cancellation_counted
            || self.message.pending_create.is_some()
            || self.message.ended_acceptance.is_some()
        {
            return Err(PaykitError::corrupt());
        }
        let target =
            write_target(&stored, own, settlement.as_ref()).ok_or_else(PaykitError::corrupt)?;
        if target.collection().is_none() || record_key(&target.record_target())? != *record {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }

    /// The proof of a payment without a request it holds, kept at `kept_key` as `stored` and
    /// `kept`, as who paid is judged of it; `None` for any other message. It waits for no
    /// opening here.
    fn proof(
        &self,
        kept_key: &str,
        stored: &StoredMessage,
        kept: &KeptWrite,
    ) -> Result<Option<Waiting>> {
        let (Some(settlement), WriteTarget::Activity { target, .. }) =
            (self.settlement()?, &kept.target)
        else {
            return Ok(None);
        };
        Ok(Some(Waiting {
            kept_key: Some(kept_key.to_owned()),
            note_key: None,
            stored: stored.clone(),
            order: kept.order,
            record: self.record,
            target: target.clone(),
            settlement,
            held: true,
        }))
    }

    /// The kept write, read bound, as it is written: its message, where it goes, and the
    /// write it was kept over.
    pub(crate) fn kept(&self, own: &[u8; 32]) -> Result<KeptWrite> {
        let message = self.message.stored(own)?;
        let target = write_target(&message, own, self.settlement()?.as_ref())
            .ok_or_else(PaykitError::corrupt)?;
        Ok(KeptWrite {
            order: self.order()?,
            message,
            target,
            seen: self.seen,
        })
    }
}

/// The order the inbox accepted a kept message in (Paykit spec 8.1), which keeps the
/// earliest in its role, drops past the bound, holds a later write behind and places them:
/// by acceptance time, then, within one millisecond, by the feed `seq` its entry was read at
/// ([`crate::records::KeptOrder`]), the token the kept replies and the stored entries carry
/// too, never by `msg_id`, which its sender chooses, nor by the store a message came from. A
/// message moved over its record from `pr/`, or a stored entry's written later, keeps its
/// own.
pub(crate) type Order = crate::records::KeptOrder;

/// A kept write read bound ([`kept_write_at`]): its message, where it goes, the write it
/// was kept over, and the order its inbox accepted it in.
pub(crate) struct KeptWrite {
    pub(crate) message: StoredMessage,
    pub(crate) target: WriteTarget,
    pub(crate) seen: SeenVersion,
    pub(crate) order: Order,
}

/// Where a kept message goes, by its kind, as at its first read.
pub(crate) enum WriteTarget {
    /// An activity record, in `role`; `creates` when the message may open the record.
    Activity {
        target: ActivityTarget,
        role: Role,
        creates: bool,
    },
    /// A `payment_lists` record.
    List(RecordTarget),
}

impl WriteTarget {
    fn record_target(&self) -> RecordTarget {
        match self {
            Self::Activity { target, .. } => target.record_target(),
            Self::List(target) => target.clone(),
        }
    }

    /// The collection of the record it goes into.
    fn collection(&self) -> Option<Collection> {
        Collection::from_name(&self.record_target().collection.name)
    }
}

/// The record `stored`, a kept message, goes into, as the receive step places it: a request
/// into the payer's request record, an acceptance or a proof into the payee's record of the
/// request it names, a proof of a payment without a request into the payee's record of its
/// settlement, `settlement`, a receipt into the payer's record, a list into its
/// `payment_lists` record.
pub(crate) fn write_target(
    stored: &StoredMessage,
    own: &[u8; 32],
    settlement: Option<&SettlementId>,
) -> Option<WriteTarget> {
    let sender = stored.sender();
    let first = stored.message().refs.first().copied();
    let activity = |target, role, creates| {
        Some(WriteTarget::Activity {
            target,
            role,
            creates,
        })
    };
    match stored.body() {
        Body::PaymentRequest(_) => activity(
            ActivityTarget::payer(natural_key::request_record(&sender, &stored.hash())),
            Role::Request,
            true,
        ),
        Body::PaymentProof(proof) if first.is_none() => activity(
            ActivityTarget::payment_received(
                &proof.payment_endpoint_identifier,
                settlement?.clone(),
            ),
            Role::Proof,
            // It opens no record: once its record is gone it is a waiting proof, as any other
            // (`Paykit::file_proofs_of_gone_records`; Paykit spec 8.4).
            false,
        ),
        Body::PaymentRequestAcceptance(_) | Body::PaymentProof(_) => {
            let role = Role::of(stored.body())?;
            activity(
                ActivityTarget::payee(
                    natural_key::request_record(own, &first?),
                    stored.body().label(),
                ),
                role,
                false,
            )
        }
        Body::PaymentReceipt(receipt) => activity(
            crate::receive::receipt_target(stored, own, &receipt.attempt_id),
            Role::Receipt,
            false,
        ),
        Body::PrivatePaymentList(_) => Some(WriteTarget::List(list_target(
            &sender,
            &stored.message().from.app_id,
        ))),
        _ => None,
    }
}

/// How many later messages of one role a kept record reflects besides the one it stores
/// there, the newest: as many as a record's own bounded list of other `msg_id`s (Paykit wire
/// 5.3).
const KEPT_OTHERS: usize = 16;

/// How many messages of one role are kept over one record, all senders together: twice
/// what one sender keeps ([`KEPT_OTHERS`] and its first), so the record's counterparty
/// keeps its whole share beside the messages of others.
const KEPT_CAP: usize = 2 * (KEPT_OTHERS + 1);

/// A kept message's identity: its sender and its `msg_id`, as the client counts a message
/// processed. A `msg_id` is valid for each sender on its own, so the messages of two senders
/// may share one: every kept write is keyed, kept, dropped and removed by both.
pub(crate) type KeptId = ([u8; 32], String);

/// The identity of `stored`, a kept message ([`KeptId`]).
fn kept_id(stored: &StoredMessage) -> KeptId {
    (stored.sender(), stored.message().msg_id.clone())
}

/// The kept messages of one record and role, oldest first, that stay once `new` is kept
/// beside `kept` (Paykit spec 6, "One message per role", as the receive step places them):
/// for a list, latest state, only the newest version, and `new` taken with no effect when it
/// is no newer; for any other role, the first, which the record stores in its role, and the
/// newest [`KEPT_OTHERS`] after it, which it only reflects.
///
/// Each sender keeps at most its first and its [`KEPT_OTHERS`] newest: past that, its own
/// earliest go, so no sender pushes out a message of another. With one sender this is the
/// first of the role and the newest after it. All senders together keep at most
/// [`KEPT_CAP`]; past it, the role's first aside:
/// - over a record that `reads`, whose counterparty the receive step has shown is `new`'s
///   sender, the earliest messages of other senders go, never the counterparty's;
/// - over a record that doesn't read, whose counterparty can't be told, the earliest
///   message of the sender keeping the most goes, of the lower identity between senders
///   keeping as many, as past the bound in all on replies before their record.
///
/// The receipts `first` names ([`first_receipts`]) are kept whatever the bound, outside it.
///
/// Each message comes with the order its inbox accepted it in ([`Order`]), `new` with its
/// own, which may come before messages kept already. Returns whether `new` is kept, and the
/// identities of the kept messages that go.
fn kept_after(
    kept: &[(StoredMessage, Order)],
    new: &(StoredMessage, Order),
    first: &[KeptId],
    reads: bool,
) -> (bool, Vec<KeptId>) {
    let id = |(stored, _): &(StoredMessage, Order)| kept_id(stored);
    if kept.iter().any(|held| id(held) == id(new)) {
        return (false, Vec::new());
    }
    if matches!(WriteRole::of(&new.0), Some(WriteRole::List)) {
        let newest = kept
            .iter()
            .map(|(stored, _)| crate::receive::list_version(stored))
            .max();
        if newest.is_some_and(|newest| newest >= crate::receive::list_version(&new.0)) {
            return (false, Vec::new());
        }
        return (true, kept.iter().map(id).collect());
    }
    let new_id = id(new);
    // `new` may be one of `first` in place of a kept receipt its inbox accepted later, which
    // the bound then counts with the others.
    let mut all: Vec<&(StoredMessage, Order)> = kept
        .iter()
        .chain(std::iter::once(new))
        .filter(|entry| !first.contains(&id(entry)))
        .collect();
    all.sort_by_key(|(_, order)| *order);
    let Some(earliest) = all.first() else {
        return (true, Vec::new());
    };
    let first = id(earliest);
    let sender = new.0.sender();
    let from = |entry: &(StoredMessage, Order)| entry.0.sender();
    // The new message's sender's own, past its share, earliest first, the role's first aside.
    let own = all.iter().filter(|entry| from(entry) == sender).count();
    let mut gone: Vec<KeptId> = all
        .iter()
        .filter(|entry| from(entry) == sender && id(entry) != first)
        .take(own.saturating_sub(KEPT_OTHERS + 1))
        .map(|entry| id(entry))
        .collect();
    // All senders together, past the cap.
    loop {
        let left: Vec<&(StoredMessage, Order)> = all
            .iter()
            .copied()
            .filter(|entry| !gone.contains(&id(entry)))
            .collect();
        // The new message stays over the bound when it is the one that would go: its step
        // writes its pair (`step_keep`).
        let kept_count = left.len() + usize::from(gone.contains(&new_id));
        if kept_count <= KEPT_CAP {
            break;
        }
        let evictable = |entry: &(StoredMessage, Order)| id(entry) != first && id(entry) != new_id;
        let pick = if reads {
            left.iter()
                .filter(|entry| evictable(entry))
                .find(|entry| from(entry) != sender)
        } else {
            let mut counts: std::collections::BTreeMap<[u8; 32], usize> =
                std::collections::BTreeMap::new();
            for entry in &left {
                *counts.entry(from(entry)).or_default() += 1;
            }
            let mut senders: Vec<([u8; 32], usize)> = counts.into_iter().collect();
            senders.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            senders.iter().find_map(|(most, _)| {
                left.iter()
                    .filter(|entry| evictable(entry))
                    .find(|entry| from(entry) == *most)
            })
        };
        match pick {
            Some(entry) => gone.push(id(entry)),
            None => break,
        }
    }
    let kept_new = !gone.contains(&new_id);
    (kept_new, gone)
}

/// Of the receipts `kept` over one payer record and the one arriving, `new`, the first its
/// inbox accepted from each sender for each attempt: where the attempt is shown
/// ([`attempt_shown`]), the evidence that settles an attempt whose fate the payer may not
/// know, which no bound drops (Paykit spec 8.1, "Stored entries"). None while the bound drops
/// nothing.
fn first_receipts<'a>(
    kept: &'a [(StoredMessage, Order)],
    new: &'a (StoredMessage, Order),
) -> Vec<(&'a StoredMessage, AttemptId)> {
    if kept.len() <= KEPT_OTHERS {
        return Vec::new();
    }
    let mut all: Vec<&(StoredMessage, Order)> = kept.iter().chain(std::iter::once(new)).collect();
    all.sort_by_key(|(_, order)| *order);
    let mut seen = std::collections::BTreeSet::new();
    all.into_iter()
        .filter_map(|(stored, _)| match stored.body() {
            Body::PaymentReceipt(receipt) => Some((stored, receipt.attempt_id)),
            _ => None,
        })
        .filter(|(stored, attempt)| seen.insert((stored.sender(), attempt.to_bytes())))
        .collect()
}

/// Whether this app's journal, by its `entry` of `attempt`, or `claim`, the claim of the
/// obligation `receipt` names, as `view` holds it, shows the attempt, with the receipt's sender
/// its payee. An entry on another claim is of another payment, whose attempt the receipt names
/// for this one: it shows nothing. The claim of a payment without a request names no payee:
/// only the entry does, or the record where it reads, by its `counterparty`.
fn attempt_shown(
    receipt: &StoredMessage,
    attempt: &AttemptId,
    claim: &[u8; 32],
    entry: Option<&crate::journal::JournalEntry>,
    view: Option<&ClaimView>,
    counterparty: Option<[u8; 32]>,
) -> bool {
    let names_payee =
        receipt.message().refs.get(1).is_some() || counterparty == Some(receipt.sender());
    entry.is_some_and(|entry| entry.obligation == *claim && entry.payee == receipt.sender())
        || (names_payee && view.is_some_and(|view| view.attempt(&attempt.to_bytes()).is_some()))
}

/// Whether a message of `kept`, the messages kept over the record held as `view`, read bound,
/// waits to be written: one that still points to the record ([`DivergentWrite::kept`],
/// [`points_to`]) and, when `behind` is given, that its inbox accepted before `behind`, a
/// message written over the same record, with its order, in the order of [`Order`]: a held
/// list, which carries none, since the newest list is the one written, waits behind every
/// kept message of its millisecond and before. One that doesn't point to the record any more holds
/// nothing back (Paykit spec 8.1, "Stored entries"), and nor does a proof of a payment without
/// a request whose record is gone: it opens none, and holds up no other payer's proof
/// (Paykit spec 8.4, "Opened once verified").
fn waits_behind(
    kept: impl IntoIterator<Item = DivergentWrite>,
    own: &[u8; 32],
    view: Option<&View>,
    behind: Option<(&StoredMessage, Option<Order>)>,
) -> Result<bool> {
    let gone = view.is_none_or(|view| view.gone);
    let mut pointing = Vec::new();
    for kept in kept {
        if gone && kept.settlement.is_some() {
            continue;
        }
        let kept = kept.kept(own)?;
        let collection = kept.target.collection().ok_or_else(PaykitError::corrupt)?;
        if points_to(view, collection, kept.seen) {
            pointing.push(kept);
        }
    }
    let Some((behind, order)) = behind else {
        return Ok(!pointing.is_empty());
    };
    // A message is in its own order, and never waits behind itself; a held list waits behind
    // every message kept in its millisecond.
    let id = kept_id(behind);
    let at = behind.accepted_at().ok_or_else(PaykitError::corrupt)?;
    let earlier = |kept: &Order| match order {
        Some(order) => *kept < order,
        None => kept.0 <= at,
    };
    Ok(pointing
        .iter()
        .any(|kept| kept_id(&kept.message) != id && earlier(&kept.order)))
}

// ---------------------------------------------------------------------------------
// The receive step

/// The mark of the record held as `view` in the receive step, read bound and checked
/// against it ([`Marked::of`]).
fn step_mark(cx: &ReceiveContext<'_>, view: &View) -> std::result::Result<Marked, Fail> {
    let mark = state::cx_get::<DivergentMark>(cx, &key::divergent(&view.record))?;
    Ok(Marked::of(mark, Some(view)))
}

/// In the receive step: take the view of `held`, keeping the mark it sets with the cursor
/// move, and tell what it allows.
fn step_pause(
    cx: &mut ReceiveContext<'_>,
    held: &SharedRecord,
) -> std::result::Result<Pause, Fail> {
    let Some(view) = View::of(held) else {
        return Ok(Pause::default());
    };
    let marked = step_mark(cx, &view)?;
    if let Some(after) = marked.after_view(&view) {
        let write =
            state::local_put(&key::divergent(&held.key), &after).map_err(|_| Fail::corrupt())?;
        crate::receive::keep_local(cx, write);
    }
    Ok(marked.pause(Some(&view)))
}

/// The payer's replies to requests kept over the record `record` (`dw/`, the response
/// role), each read bound, with its order ([`Order`]): what [`crate::activity::replied_before`]
/// looks among, in the receive step.
pub(crate) fn step_responses_kept(
    cx: &ReceiveContext<'_>,
    record: &[u8; 32],
) -> std::result::Result<Vec<(StoredMessage, Order)>, Fail> {
    let values = state::cx_scan::<DivergentWrite>(cx, &key::divergent_writes_at(record))?;
    responses_of(&cx.identity(), values.into_iter().map(|(_, value)| value))
        .map_err(|_| Fail::corrupt())
}

/// The messages of the response role among `values`, each read bound, with its order.
fn responses_of(
    own: &[u8; 32],
    values: impl Iterator<Item = DivergentWrite>,
) -> Result<Vec<(StoredMessage, Order)>> {
    let mut out = Vec::new();
    for value in values.filter(|value| value.role == WriteRole::Response) {
        out.push((value.message.stored(own)?, value.order()?));
    }
    Ok(out)
}

/// In the receive step: take the view of `held` ([`step_pause`]) and tell whether a write of
/// `stored` over it waits, by the one rule of writes that add no stop
/// ([`Pause::adds_no_stop_waits`]): a stop never waits; any other message waits while the
/// view is divergent and unconfirmed, and while messages kept over the record before it
/// wait to be written, and is then kept beside them ([`step_keep`]).
pub(crate) fn step_write_waits(
    cx: &mut ReceiveContext<'_>,
    held: &SharedRecord,
    stored: &StoredMessage,
    seq: u64,
) -> std::result::Result<bool, Fail> {
    let pause = step_pause(cx, held)?;
    if adds_stop(stored) {
        return Ok(false);
    }
    if pause.write_waits() {
        return Ok(true);
    }
    let Some(view) = View::of(held) else {
        return Ok(false);
    };
    let at = stored.accepted_at().ok_or_else(Fail::corrupt)?;
    let kept = state::cx_scan::<DivergentWrite>(cx, &key::divergent_writes_at(&held.key))?;
    waits_behind(
        kept.into_iter().map(|(_, kept)| kept),
        &cx.identity(),
        Some(&view),
        Some((stored, Some((at, seq)))),
    )
    .map_err(|_| Fail::corrupt())
}

/// In the receive step: keep `stored`, a message whose write over `held`, a divergent
/// record, waits for the user's confirmation, with the cursor move (Paykit spec 6, 8.1
/// "Stored entries"). One kept already for the record and role stays, but for a newer list.
/// `settlement` is the one a proof of a payment without a request names, kept with it, and
/// the feed position its entry was read at.
pub(crate) fn step_keep(
    cx: &mut ReceiveContext<'_>,
    held: &SharedRecord,
    stored: &StoredMessage,
    seq: u64,
    settlement: Option<(&SettlementId, pubky_dispatch_client::app::FeedPosition)>,
    reads: bool,
) -> std::result::Result<(), Fail> {
    // A message no kept write holds for this record, such as period details, or a period's
    // proof, whose period record a kept write can't name, is held on the feed instead, never
    // written past the pause nor lost, until the user confirms the record or its 30 days
    // pass, when it is given up with the host's notice.
    let names_record = write_target(stored, &cx.identity(), settlement.map(|(id, _)| id))
        .map(|target| cx.record_key(&target.record_target()))
        .transpose()?
        .is_some_and(|key| key == held.key);
    let (Some(role), Some(view), true) = (WriteRole::of(stored), View::of(held), names_record)
    else {
        return crate::receive::hold_entry_for(
            cx,
            stored,
            crate::notices::GivenUpOrigin::Divergent,
            "activity record unresolved",
        );
    };
    let record = held.key;
    // The messages kept already for the record are read bound, and those of the role checked
    // against the record, before anything is decided on them: one that doesn't read holds
    // the entry, and is never a reason to drop this one. One that doesn't point to the
    // record, kept over a later write, decides nothing here; this one is kept beside it, in
    // its own order ([`Order`]).
    let values = state::cx_scan::<DivergentWrite>(cx, &key::divergent_writes_at(&record))?;
    let mut held_messages = Vec::new();
    for (_, kept) in values.iter().filter(|(_, kept)| kept.role == role) {
        let kept = kept.kept(&cx.identity()).map_err(|_| Fail::corrupt())?;
        let collection = kept.target.collection().ok_or_else(Fail::corrupt)?;
        if points_to(Some(&view), collection, kept.seen) {
            held_messages.push((kept.message, kept.order));
        }
    }
    let order = (stored.accepted_at().ok_or_else(Fail::corrupt)?, seq);
    let new = (stored.clone(), order);
    let mut first = Vec::new();
    for (receipt, attempt) in first_receipts(&held_messages, &new) {
        let claim = crate::receive::receipt_claim(
            receipt,
            &attempt,
            |request, start| crate::receive::obligation(cx, &receipt.sender(), request, start),
            |attempt| payment_obligation_blinded(&cx.blind(&attempt.to_bytes())),
        );
        let entry = crate::receive::journaled(cx, &attempt)?;
        let view = cx.claim_view(&claim)?;
        if attempt_shown(
            receipt,
            &attempt,
            &claim,
            entry.as_ref(),
            view.as_ref(),
            reads.then(|| stored.sender()),
        ) {
            first.push(kept_id(receipt));
        }
    }
    let (keep, gone) = kept_after(&held_messages, &new, &first, reads);
    // This step's own message, when the bound would drop it (it was accepted before the 16
    // latest kept, or in their millisecond before them), can't be dropped as one never
    // processed: the step's outcome writes its pair. It is kept instead, one over the bound,
    // until a later message of the role drops it with its pair forgotten.
    let keep = keep || gone.contains(&kept_id(stored));
    let mut dropped_at = Vec::new();
    for (sender, msg_id) in gone {
        let Some((dropped, at)) = held_messages
            .iter()
            .find(|(held, _)| kept_id(held) == (sender, msg_id.clone()))
        else {
            continue;
        };
        // A message kept already and dropped for the bound is dropped as one never processed:
        // its pair is forgotten in this step's commit, so a later re-send of it is taken, and
        // it counts in its sender's mark of dropped replies, which asks for it again (Paykit
        // spec 8.1, "Stored entries"; 9). A list only gives way to a newer one. One the client
        // won't forget yet stays kept, the bound over by one for this step.
        match cx.forget_processed(dropped.sender(), &msg_id) {
            Ok(_) => {}
            Err(AppError::Refused(ClientRefusal::NotNow(_))) => continue,
            // Past the step's bound on local writes: the context marks the step, and the
            // client stores the entry as too large, applying none of it.
            Err(AppError::Refused(ClientRefusal::Usage(_))) => {}
            Err(error) => return Err(error.into()),
        }
        crate::receive::keep_local(
            cx,
            pubky_dispatch_client::app::LocalWrite::Delete {
                key: key::divergent_write(&record, role, &sender, &msg_id).into_bytes(),
            },
        );
        if role != WriteRole::List {
            dropped_at.push((sender, (at.0, at.0)));
        }
    }
    crate::receive::mark_dropped(cx, dropped_at)?;
    if !keep {
        return Ok(());
    }
    let kept_key = key::divergent_write(&record, role, &stored.sender(), &stored.message().msg_id);
    let kept = DivergentWrite {
        record,
        role,
        seen: view.version,
        settlement: settlement.map(|(id, _)| id.to_text()),
        message: match settlement {
            Some((_, position)) => KeptMessage::taken_at(stored, position),
            None => KeptMessage::taken(stored, seq),
        },
    };
    let write = state::local_put(&kept_key, &kept).map_err(|_| Fail::corrupt())?;
    crate::receive::keep_local(cx, write);
    Ok(())
}

impl Paykit {
    /// The payer's replies to requests kept over the record `record` (`dw/`, the response
    /// role), outside the receive step ([`step_responses_kept`]).
    pub(crate) async fn responses_kept_over(
        &self,
        record: &[u8; 32],
    ) -> Result<Vec<(StoredMessage, Order)>> {
        let values = self
            .local_scan::<DivergentWrite>(&key::divergent_writes_at(record))
            .await?;
        responses_of(&self.identity(), values.into_iter().map(|(_, value)| value))
    }

    /// The Private Payment Lists of `payee`'s apps kept over their records until the user
    /// confirms them (`dw/`, the list role), as `(app, list version, record)`: each names a
    /// `payment_lists` record of that app the list request must judge ([`Paykit::pause_at`]),
    /// though the record may not read. A kept list that doesn't read, or is kept under
    /// another record than its app's, is left out: placing it reports it (Paykit spec 6).
    pub(crate) async fn lists_kept_over(
        &self,
        payee: &[u8; 32],
    ) -> Result<Vec<([u8; 16], paykit_lib::ListVersion, [u8; 32])>> {
        let own = self.identity();
        let mut kept = Vec::new();
        for (_, value) in self
            .local_scan_readable::<DivergentWrite>(key::DIVERGENT_WRITES)
            .await?
        {
            if value.role != WriteRole::List {
                continue;
            }
            let Ok(stored) = value.message.stored(&own) else {
                continue;
            };
            let app_id = stored.message().from.app_id;
            if stored.sender() != *payee
                || self.app.record_key(&list_target(payee, &app_id))? != value.record
            {
                continue;
            }
            if let Some(version) = crate::receive::list_version(&stored) {
                kept.push((app_id, version, value.record));
            }
        }
        Ok(kept)
    }

    /// The mark at `record`, read bound ([`state::Stored`]) and checked against the record
    /// held there, `view` ([`Marked::of`]), before anything is decided on it.
    async fn marked(&self, record: &[u8; 32], view: Option<&View>) -> Result<Marked> {
        let mark = self
            .local_get::<DivergentMark>(&key::divergent(record))
            .await?;
        Ok(Marked::of(mark, view))
    }

    /// The record held at `record`, as a view, and its mark checked against it.
    async fn mark_and_view(&self, record: &[u8; 32]) -> Result<(Marked, Option<View>)> {
        let held = self.app.shared_record(record).await?;
        let view = held.as_ref().and_then(View::of);
        let marked = self.marked(record, view.as_ref()).await?;
        Ok((marked, view))
    }

    /// Every mark, each read bound to its key.
    async fn divergent_marks(&self) -> Result<Vec<DivergentMark>> {
        Ok(self
            .local_scan::<DivergentMark>(key::DIVERGENT)
            .await?
            .into_iter()
            .map(|(_, mark)| mark)
            .collect())
    }

    /// Put or keep the mark `after` of `record`.
    async fn put_mark(&mut self, record: &[u8; 32], after: &DivergentMark) -> Result<()> {
        self.local_put(&key::divergent(record), after).await
    }

    /// Whether messages kept over the record at `record`, held as `view`, wait to be
    /// written: each read bound and checked against the record, one that doesn't point to
    /// it holding nothing back ([`waits_behind`]).
    async fn writes_waiting(&self, record: &[u8; 32], view: Option<&View>) -> Result<bool> {
        self.writes_waiting_before(record, view, None).await
    }

    /// [`Paykit::writes_waiting`], of the messages the inbox accepted before `behind`, with
    /// its order ([`waits_behind`]), when it is given.
    async fn writes_waiting_before(
        &self,
        record: &[u8; 32],
        view: Option<&View>,
        behind: Option<(&StoredMessage, Option<Order>)>,
    ) -> Result<bool> {
        let kept = self
            .local_scan::<DivergentWrite>(&key::divergent_writes_at(record))
            .await?;
        waits_behind(
            kept.into_iter().map(|(_, kept)| kept),
            &self.identity(),
            view,
            behind,
        )
    }

    /// What the record at `record`, held as `view`, allows with `marked`, its kept writes
    /// included: every gate reads a record through here.
    async fn pause_with(
        &self,
        record: &[u8; 32],
        marked: &Marked,
        view: Option<&View>,
    ) -> Result<Pause> {
        Ok(Pause {
            writes_waiting: self.writes_waiting(record, view).await?,
            ..marked.pause(view)
        })
    }

    /// Take the view of `held`, keeping the mark it sets, and tell what it allows. Its waiting
    /// reports are taken first ([`Paykit::take_waiting_reports`]): the report of a divergence
    /// this view shows too then goes into the same mark, so it never pauses the record again
    /// once the user has confirmed it.
    pub(crate) async fn pause_of(&mut self, held: &SharedRecord) -> Result<Pause> {
        self.take_waiting_reports(&[held.key]).await?;
        self.pause_by_view(held).await
    }

    /// [`Paykit::pause_of`] of a record whose waiting reports the caller has taken.
    async fn pause_by_view(&mut self, held: &SharedRecord) -> Result<Pause> {
        if held.collection == Collection::BlockFloor.name() {
            // No mark the user could confirm: the floor's divergence is kept, and the floor is
            // rewritten (Paykit wire 5.6, Rewriting the floor).
            self.keep_floor_view(held, false).await?;
            return Ok(Pause::default());
        }
        let Some(view) = View::of(held) else {
            return Ok(Pause::default());
        };
        let marked = self.marked(&held.key, Some(&view)).await?;
        if let Some(after) = marked.after_view(&view) {
            self.put_mark(&held.key, &after).await?;
        }
        self.pause_with(&held.key, &marked, Some(&view)).await
    }

    /// [`Paykit::pause_of`] for the record at `record`: a mark alone for one not held.
    pub(crate) async fn pause_at(&mut self, record: &[u8; 32]) -> Result<Pause> {
        self.take_waiting_reports(&[*record]).await?;
        self.pause_by_held(record).await
    }

    /// [`Paykit::pause_at`] for each of `records`, in their order, with the waiting reports of
    /// all of them taken once. Run before the reads of the records a payment goes by, so that
    /// no newer view of one clears its divergence before the user confirms it (Paykit spec 6),
    /// and after them.
    pub(crate) async fn pauses_at(&mut self, records: &[[u8; 32]]) -> Result<Vec<Pause>> {
        self.take_waiting_reports(records).await?;
        let mut pauses = Vec::with_capacity(records.len());
        for record in records {
            pauses.push(self.pause_by_held(record).await?);
        }
        Ok(pauses)
    }

    /// [`Paykit::pauses_at`], with what the client holds of each record.
    pub(crate) async fn pauses_held(
        &mut self,
        records: &[([u8; 32], Option<SharedRecord>)],
    ) -> Result<Vec<Pause>> {
        let keys: Vec<_> = records.iter().map(|(record, _)| *record).collect();
        self.take_waiting_reports(&keys).await?;
        let mut pauses = Vec::with_capacity(records.len());
        for (record, held) in records {
            pauses.push(self.pause_with_held(record, held.as_ref()).await?);
        }
        Ok(pauses)
    }

    /// [`Paykit::pause_at`] of a record whose waiting reports the caller has taken.
    async fn pause_by_held(&mut self, record: &[u8; 32]) -> Result<Pause> {
        let held = self.app.shared_record(record).await?;
        self.pause_with_held(record, held.as_ref()).await
    }

    /// [`Paykit::pause_by_held`], with what the client holds at `record` as `held`.
    async fn pause_with_held(
        &mut self,
        record: &[u8; 32],
        held: Option<&SharedRecord>,
    ) -> Result<Pause> {
        match held {
            Some(held) => self.pause_by_view(held).await,
            None => {
                let marked = self.marked(record, None).await?;
                self.pause_with(record, &marked, None).await
            }
        }
    }

    /// What the record at `record` allows, as its mark and view stand, writing nothing: for
    /// the views, and for a check that follows one of [`Paykit::pause_at`] in the same step. It
    /// takes no waiting report, which needs a write: what decides on the record alone asks
    /// [`Paykit::pause_at`].
    pub(crate) async fn pause_seen(&self, record: &[u8; 32]) -> Result<Pause> {
        let (marked, view) = self.mark_and_view(record).await?;
        self.pause_with(record, &marked, view.as_ref()).await
    }

    /// [`Paykit::pause_seen`] for the record `held`, as a list read took it from the client
    /// a moment before: the same record [`pubky_dispatch_client::app::App::shared_record`]
    /// returns, as nothing is written between them.
    pub(crate) async fn pause_seen_held(&self, held: &SharedRecord) -> Result<Pause> {
        let view = View::of(held);
        let marked = self.marked(&held.key, view.as_ref()).await?;
        self.pause_with(&held.key, &marked, view.as_ref()).await
    }

    /// The records with a mark or a message kept over them, for one list ([`KeptPauses`]). No mark
    /// or message is read here.
    pub(crate) async fn kept_pauses(&self) -> Result<KeptPauses> {
        let mut kept = self.local_named_first(key::DIVERGENT).await?;
        kept.extend(self.local_named_first(key::DIVERGENT_WRITES).await?);
        Ok(KeptPauses(kept.into_iter().collect()))
    }

    /// [`Paykit::pause_seen`] for a list that took `held` from the client at `record` a moment
    /// before, `None` where it holds none there. A record without anything in `kept` has the pause
    /// that its view alone gives.
    pub(crate) async fn pause_in_list(
        &self,
        kept: &KeptPauses,
        record: &[u8; 32],
        held: Option<&SharedRecord>,
    ) -> Result<Pause> {
        if kept.0.contains(b64(record).as_bytes()) {
            return match held {
                Some(held) => self.pause_seen_held(held).await,
                None => self.pause_seen(record).await,
            };
        }
        let view = held.and_then(View::of);
        Ok(Marked::Clear.pause(view.as_ref()))
    }

    /// The host's view of the record at `record`, `pause` as it allows, shown for a credit
    /// when `credit` ([`DivergentRecord::may_hold_credit`]).
    async fn shown(&self, record: [u8; 32], pause: Pause, credit: bool) -> Result<DivergentRecord> {
        let (marked, view) = self.mark_and_view(&record).await?;
        let collection = match (view, marked.mark()) {
            (Some(view), _) => view.collection,
            (None, Some(mark)) => mark.collection()?,
            (None, None) => return Err(PaykitError::corrupt()),
        };
        Ok(DivergentRecord {
            record,
            collection,
            paused: pause.paused,
            divergent: pause.divergent,
            version: view.map(|view| view.version.record_version()),
            may_hold_credit: credit,
            writes_waiting: pause.writes_waiting && !pause.paused,
        })
    }

    /// Refused for an action by hand while any of `records` is paused, or its kept
    /// messages wait to be written, naming those, for the user to confirm
    /// ([`Refusal::Divergent`]). Each record's view is taken first.
    pub(crate) async fn refuse_while_paused(&mut self, records: &[[u8; 32]]) -> Result<()> {
        self.refuse_where(records, Pause::blocks_by_hand, false)
            .await
    }

    /// Refused while any of `records` holds back a payment that `by` starts, naming those, for
    /// the user to confirm ([`Refusal::Divergent`]). Each record's view is taken first.
    pub(crate) async fn refuse_payment_over(
        &mut self,
        records: &[[u8; 32]],
        by: Initiator,
    ) -> Result<()> {
        let gate = match by {
            Initiator::User => Pause::blocks_by_hand,
            _ => Pause::blocks_automatic,
        };
        self.refuse_where(records, gate, false).await
    }

    /// Refused while `gate` holds any of `records`, naming those, each shown for a credit
    /// when `credit`. Each one's view is taken first.
    async fn refuse_where(
        &mut self,
        records: &[[u8; 32]],
        gate: fn(Pause) -> bool,
        credit: bool,
    ) -> Result<()> {
        let pauses = self.pauses_at(records).await?;
        let mut held = Vec::new();
        for (record, pause) in records.iter().zip(pauses) {
            if gate(pause) {
                if credit {
                    self.note_credit_shown(record).await?;
                }
                held.push(self.shown(*record, pause, credit).await?);
            }
        }
        if held.is_empty() {
            return Ok(());
        }
        Err(Refusal::Divergent { records: held }.into())
    }

    /// Keep in the mark at `record` that a credit's refusal shows the record, at the write
    /// held, as one that may hold a credit: the one proof [`Paykit::confirm_divergent`]
    /// takes that a confirmation was shown so (Paykit spec 8.1 step 4). A mark that doesn't
    /// point to its record keeps nothing: its confirmation replaces it, and the next
    /// credit's refusal shows the record again. A mark whose credit the user has confirmed
    /// keeps the showing that confirmation was of ([`DivergentMark::bind_to`]): its credit
    /// waits for nothing more, and a refusal that names it is for the messages kept over it.
    async fn note_credit_shown(&mut self, record: &[u8; 32]) -> Result<()> {
        let (marked, view) = self.mark_and_view(record).await?;
        if let (Marked::Mark(mut mark), Some(view)) = (marked, view) {
            if mark.credit_waits() && mark.credit_shown != Some(view.version) {
                mark.credit_shown = Some(view.version);
                self.put_mark(record, &mark).await?;
            }
        }
        Ok(())
    }

    /// The refusal of an own write over the divergent record `record`, naming it.
    pub(crate) async fn divergent_refusal(&mut self, record: [u8; 32]) -> Result<PaykitError> {
        let pause = self.pause_at(&record).await?;
        let shown = self.shown(record, pause, false).await?;
        Ok(Refusal::Divergent {
            records: vec![shown],
        }
        .into())
    }

    /// Whether a write that records a payment already handed off, its acceptance owed, its
    /// outcome and its proof, over the record at `record` waits
    /// ([`Pause::handed_off_write_waits`]): the one gate of every path that writes one.
    pub(crate) async fn handed_off_write_waits(&mut self, record: &[u8; 32]) -> Result<bool> {
        Ok(self.pause_at(record).await?.handed_off_write_waits())
    }

    /// Whether a later write of `stored` over the record at `record` waits, by the one rule
    /// of writes that add no stop ([`Pause::adds_no_stop_waits`]): a stop never waits; any
    /// other message waits while the record's view is divergent and not confirmed, and while
    /// messages kept over the record that its inbox accepted before `stored`, at `order`,
    /// wait to be written, so those go first. The stored entries, the kept replies, the held
    /// lists (`order` `None`: [`waits_behind`]) and the kept messages themselves are written
    /// through here.
    pub(crate) async fn divergent_write_waits(
        &mut self,
        record: &[u8; 32],
        stored: &StoredMessage,
        order: Option<Order>,
    ) -> Result<bool> {
        if adds_stop(stored) {
            return Ok(false);
        }
        if self.pause_at(record).await?.write_waits() {
            return Ok(true);
        }
        let held = self.app.shared_record(record).await?;
        let view = held.as_ref().and_then(View::of);
        self.writes_waiting_before(record, view.as_ref(), Some((stored, order)))
            .await
    }

    /// A payee app's credit of a proof in `record`, from `counterparty`, waits for the user
    /// while `record` or any other record of the same counterparty it holds, or one whose
    /// counterparty it can't tell, is paused, its
    /// kept messages wait to be written, or it was seen divergent and the user hasn't
    /// confirmed it shown that it may hold a credit of a settlement its current write lacks
    /// (Paykit spec 8.1 step 4): the upload may hold a receipt of the same settlement, so
    /// the app can't tell it isn't credited already. Refused naming them, each shown so
    /// ([`DivergentRecord::may_hold_credit`]): a confirmation of what the refusal shows
    /// counts for the credit, a plain one doesn't. A payment without a request
    /// (`unrequested`) is never credited by hand: while one of them holds a credit, or its
    /// view shows it divergent whatever the user confirmed, the credit waits with no refusal
    /// the user could confirm, and is made once none does (Paykit spec 6, "Divergent
    /// records"; 8.1 step 4). Whether the credit may go on.
    ///
    /// Only a record seen divergent, or with messages kept over it, can hold a credit
    /// ([`Pause`]), so only those are opened ([`Paykit::payee_records_that_may_pause`]).
    pub(crate) async fn refuse_credit_while_paused(
        &mut self,
        record: &[u8; 32],
        counterparty: &[u8; 32],
        unrequested: bool,
    ) -> Result<bool> {
        let held = self.payee_records_that_may_pause().await?;
        // A record that doesn't open or bind, a delete among them, may be of the same
        // counterparty, and its upload may hold a receipt: it counts as one of the
        // counterparty's here, failing closed, and holds the credit only while it is
        // paused, divergent or not confirmed for a credit.
        let mut records = vec![*record];
        records.extend(
            held.into_iter()
                .filter(|(key, of)| key != record && of.is_none_or(|of| of == *counterparty))
                .map(|(key, _)| key),
        );
        if unrequested {
            let pauses = self.pauses_at(&records).await?;
            return Ok(!pauses.iter().any(|pause| pause.holds_credit(true)));
        }
        self.refuse_where(&records, Pause::blocks_credit, true)
            .await?;
        Ok(true)
    }

    /// The `payee_activity` records held that a pause may hold a credit for, in the order of
    /// their keys, with whose each is: those with a pause mark (`dv/`), with a message kept
    /// over them (`dw/`), those the client's view shows divergent, and those a report says
    /// were, which no receive has taken yet ([`Paykit::waiting_reports`]). `None` for one that
    /// doesn't open or bind. A failure to read one is the call's error.
    async fn payee_records_that_may_pause(&mut self) -> Result<Vec<([u8; 32], Option<[u8; 32]>)>> {
        let payee = Collection::PayeeActivity.name();
        let marked = self.divergent_marks().await?;
        let written = self
            .local_scan::<DivergentWrite>(key::DIVERGENT_WRITES)
            .await?;
        let shown = self.app.records_needing_care(payee).await?;
        let reported = self.waiting_reports().await?;
        let records: std::collections::BTreeMap<String, [u8; 32]> = marked
            .iter()
            .map(|mark| mark.record)
            .chain(written.iter().map(|(_, kept)| kept.record))
            .chain(
                shown
                    .iter()
                    .filter(|held| held.divergent)
                    .map(|held| held.key),
            )
            .chain(reported.iter().map(|(record, _)| *record))
            .map(|record| (pubky_dispatch_core::enc::b64(&record), record))
            .collect();
        let mut out = Vec::new();
        for record in records.into_values() {
            let Some(held) = self.app.shared_record(&record).await? else {
                continue;
            };
            if held.collection != payee {
                continue;
            }
            out.push(match self.bound_payee_record(&held) {
                Ok((_, bound)) => (record, Some(bound.counterparty)),
                Err(PaykitError::Refused(Refusal::NotFound) | PaykitError::Lib(_)) => {
                    (record, None)
                }
                Err(error) => return Err(error),
            });
        }
        Ok(out)
    }

    /// The mark the client's report `event` that `record` was seen divergent sets, a duty
    /// event (`AppEvent::RecordDivergent`): a view showed it so, whatever its view shows now
    /// ([`after_event`]). It is kept in its own commit, before the one that counts the event
    /// taken, so the event is acknowledged only once the record is paused, or its mark has
    /// taken it. Taking the same report again changes nothing, so a report delivered twice
    /// never pauses again a record its user confirmed after it; a report of a later
    /// divergence pauses a record its user had confirmed. A mark that doesn't point to its
    /// record is paused already and left as it is ([`Marked::Mismatch`]); a record no
    /// longer held takes no mark.
    pub(crate) async fn take_divergent_event(
        &mut self,
        record: &[u8; 32],
        event: &EventId,
    ) -> Result<()> {
        if *record
            == self
                .app
                .record_key(&crate::floor::floor_target(&self.identity()))?
        {
            // Kept before the event is taken, held or not: the floor needs rewriting (Paykit
            // wire 5.6, Rewriting the floor).
            return self.keep_floor_divergent(event).await;
        }
        let (marked, Some(view)) = self.mark_and_view(record).await? else {
            return Ok(());
        };
        if let Some(after) = marked.after_event(&view, event) {
            self.put_mark(record, &after).await?;
        }
        Ok(())
    }

    /// Take the client's reports that any of `records` was seen divergent which no receive has
    /// taken yet, each as the next receive would ([`Paykit::take_divergent_event`]), leaving it
    /// to that receive to acknowledge. Every judgment of a record that writes takes them first
    /// ([`Paykit::pause_of`], [`Paykit::pause_at`]): any read since the last receive, a plan's
    /// or a wait's included, may have shown it divergent, and a newer view cleared it since
    /// (Paykit spec 6).
    async fn take_waiting_reports(&mut self, records: &[[u8; 32]]) -> Result<()> {
        for (record, event) in self.waiting_reports().await? {
            if records.contains(&record) {
                self.take_divergent_event(&record, &event).await?;
            }
        }
        Ok(())
    }

    /// The client's reports that a record was seen divergent which no receive has taken yet:
    /// the record and the event. Nothing is read for an identity that has lost no provider:
    /// only an upload after a loss makes a record divergent (Dispatch spec 12.6).
    async fn waiting_reports(&mut self) -> Result<Vec<([u8; 32], EventId)>> {
        if !self.lost_a_provider() {
            return Ok(Vec::new());
        }
        let mut reports = Vec::new();
        for duty in self.app.pending_duty_events().await? {
            let AppEvent::RecordDivergent { id, key, .. } = &duty.event else {
                continue;
            };
            // One Paykit has acknowledged may still be owed to another protocol.
            let owed = duty
                .owners
                .iter()
                .any(|owner| owner == crate::protocol::BACKUP_NAME);
            if owed {
                reports.push((*key, *id));
            }
        }
        Ok(reports)
    }

    /// Take the view of every record of Paykit's collections the client shows divergent, from
    /// its own list of the records needing care, once at a load: a flag a crash left before a
    /// receive's events were taken still pauses its record. No other record is read, so one
    /// that is damaged is found when it is used.
    pub(crate) async fn sweep_divergent(&mut self) -> Result<()> {
        Box::pin(self.keep_held_floor()).await?;
        let mut reports = WaitingReports::default();
        for collection in divergent_collections() {
            for held in self.app.records_needing_care(collection).await? {
                if held.divergent {
                    reports.take_for(self, &held.key).await?;
                    self.pause_by_view(&held).await?;
                }
            }
        }
        Ok(())
    }

    /// At a receive's end: the confirmed marks whose record's view isn't divergent any more,
    /// or that the app holds no more, go ([`confirmed_mark_ends`]). A mark that doesn't
    /// point to its record stays.
    pub(crate) async fn end_confirmed_marks(&mut self) -> Result<()> {
        let mut tx = Tx::default();
        for mark in self.divergent_marks().await? {
            let record = mark.record;
            let held = self.app.shared_record(&record).await?;
            let view = held.as_ref().and_then(View::of);
            // Nor while messages kept over it wait to be written: it stays shown until then.
            if Marked::of(Some(mark), view.as_ref()).ends(view.as_ref())
                && !self.writes_waiting(&record, view.as_ref()).await?
            {
                tx.delete(&key::divergent(&record));
            }
        }
        self.local_commit(tx).await
    }

    /// The records paused now, by key, each mark checked against its record: a mark that
    /// doesn't point to it is paused.
    pub(crate) async fn paused_records(&self) -> Result<std::collections::BTreeSet<[u8; 32]>> {
        let mut paused = std::collections::BTreeSet::new();
        for mark in self.divergent_marks().await? {
            let record = mark.record;
            let held = self.app.shared_record(&record).await?;
            let view = held.as_ref().and_then(View::of);
            if Marked::of(Some(mark), view.as_ref())
                .pause(view.as_ref())
                .paused
            {
                paused.insert(record);
            }
        }
        Ok(paused)
    }

    /// The records paused now that weren't in `before`, for a receive's summary.
    pub(crate) async fn newly_paused(
        &self,
        before: &std::collections::BTreeSet<[u8; 32]>,
    ) -> Result<Vec<DivergentRecord>> {
        let mut out = Vec::new();
        for record in self.paused_records().await? {
            if !before.contains(&record) {
                let pause = self.pause_seen(&record).await?;
                out.push(self.shown(record, pause, false).await?);
            }
        }
        Ok(out)
    }

    /// File every proof of a payment without a request kept over a divergent record that is
    /// gone, confirmed by the user, as an ordinary kept reply (`pr/`) of that record: from then
    /// on it is one of the waiting proofs, and opens the record only as any of them does
    /// (Paykit spec 8.4, "Opened once verified"). One commit moves it, the same message with
    /// its acceptance time and feed position, so there is one copy whatever interrupts it.
    /// Where the kept replies have no room for it ([`crate::receive::overflow_sender`]) it
    /// stays, holding up nothing ([`waits_behind`]), and is tried again at the next receive:
    /// it drops no other reply. It stays too while the payee's records aren't all listed, when
    /// an absent record decides nothing, and while the client keeps a batch of its write.
    ///
    /// The write it was seen at isn't asked for ([`points_to`]): filing it writes nothing into
    /// the record, the message itself names that record ([`DivergentWrite::bind_to`]), and it
    /// is judged from then on as the same proof is when the payer sends it again. Left here
    /// over an earlier deleted write, a true proof would be given up at its 30 days.
    ///
    /// Whether any message is kept over a divergent record after it: with none, a receive has
    /// nothing for [`Paykit::place_divergent_writes`].
    ///
    /// # Errors
    ///
    /// A store failure, or a kept message that doesn't read.
    pub(crate) async fn file_proofs_of_gone_records(&mut self) -> Result<bool> {
        let own = self.identity();
        let values = self
            .local_scan::<DivergentWrite>(key::DIVERGENT_WRITES)
            .await?;
        let mut left = values.len();
        let mut proofs = Vec::new();
        let mut reports = WaitingReports::default();
        for (rest, value) in values {
            if value.settlement.is_none() {
                continue;
            }
            let held = self.app.shared_record(&value.record).await?;
            if crate::receive::holds_activity(held.as_ref())
                || reports
                    .pause_at(self, &value.record)
                    .await?
                    .kept_writes_wait()
                || self.side_unlisted(crate::hold::RecordSide::Payee).await?
            {
                continue;
            }
            let stored = value.message.stored(&own)?;
            if !self.held_write_kept(&stored).await? {
                let kept_key = format!("{}{rest}", key::DIVERGENT_WRITES);
                proofs.push((value.order()?, kept_key, value, stored));
            }
        }
        if proofs.is_empty() {
            return Ok(left > 0);
        }
        // The earliest first, while there is room. Every kept reply counts here, those outside
        // the bounds too: a proof may wait a little longer for it, and none is dropped.
        proofs.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let mut counts = std::collections::BTreeMap::<[u8; 32], usize>::new();
        for (rest, _) in self.local_scan::<KeptMessage>(key::KEPT_REPLIES).await? {
            let at = format!("{}{rest}", key::KEPT_REPLIES);
            let Some(state::StateKey::KeptReply { sender, .. }) =
                state::StateKey::parse(at.as_bytes())
            else {
                return Err(PaykitError::corrupt());
            };
            *counts.entry(sender).or_default() += 1;
        }
        for (_, kept_key, value, stored) in proofs {
            let sender = stored.sender();
            if crate::receive::overflow_sender(&counts, &sender, 1).is_some() {
                continue;
            }
            let mut tx = Tx::default();
            tx.delete(&kept_key);
            tx.put(
                &key::kept_reply(&sender, &value.record, &stored.message().msg_id),
                &value.message,
            )?;
            self.local_commit(tx).await?;
            *counts.entry(sender).or_default() += 1;
            left = left.saturating_sub(1);
        }
        Ok(left > 0)
    }

    /// Write every message kept over a divergent record whose record the user has
    /// confirmed, each as a later write of the app's own with its kept copy dropped in the
    /// batch, through the stored entries' later write ([`Paykit::place_note`]) and its one
    /// rule ([`crate::stored::later_write`]); a list goes to its held list (`lh/`), which
    /// the receive places next. They go in the order the inbox accepted them, and one waits
    /// while one accepted before it over the same record waits
    /// ([`Paykit::divergent_write_waits`]). One whose record is still paused waits, and is
    /// given up [`crate::KEPT_MESSAGE_MS`] after its acceptance, on the highest service time
    /// verified, with the host's notice ([`crate::NoticeKind::MessageGivenUp`]) (Paykit spec
    /// 8.1, "Stored entries"). One that doesn't point to its record any more is never
    /// written, and is given up the same way. An error is returned, and the message stays
    /// kept. Nothing is kept of a proof of a payment without a request that the method rules
    /// out (Paykit spec 8.4, "Who paid").
    pub(crate) async fn place_divergent_writes(&mut self) -> Result<()> {
        let own = self.identity();
        // Each record's kept messages in the order they were accepted ([`Order`]): the first
        // is stored in its role, the later ones reflected, as the receive step would have
        // placed them.
        let mut all = Vec::new();
        for (rest, value) in self
            .local_scan::<DivergentWrite>(key::DIVERGENT_WRITES)
            .await?
        {
            let kept_key = format!("{}{rest}", key::DIVERGENT_WRITES);
            let stored = value.message.stored(&own)?;
            let kept = value.kept(&own)?;
            let order = value.order()?;
            if let Some(proof) = value.proof(&kept_key, &stored, &kept)? {
                if self.keeps_nothing_kept_over(&proof).await? {
                    continue;
                }
            }
            all.push((value.record, order, value.role, kept_key, stored, kept));
        }
        all.sort_by_key(|(record, order, ..)| (*record, *order));
        for (record, order, role, kept_key, stored, kept) in all {
            let accepted_at = stored.accepted_at().ok_or_else(PaykitError::corrupt)?;
            // What it points to is checked before anything is written: the record held at its
            // key is of its target's collection, at the write it was kept over or a later one.
            // The record's mark is judged by the one check below (`Paykit::pause_at`): one
            // that doesn't point to its record is paused.
            let held = self.app.shared_record(&record).await?;
            // Over a disputed record, a divergent delete among them, the message is kept, never
            // written, and given up at its 30 days with the host's notice; over a delete while
            // the copy may lack records, it waits, never given up meanwhile (Paykit spec 8.1,
            // "Records not listed yet"). A later write that ends the dispute lets it be placed.
            if role != WriteRole::List
                && held.as_ref().is_some_and(crate::records::content_disputed)
            {
                let unlisted = held
                    .as_ref()
                    .is_some_and(|held| held.content == RecordContent::Deleted)
                    && self.side_unlisted(role.side()).await?;
                if !unlisted && crate::stored::past_window(accepted_at, self.service_time()) {
                    self.give_up_divergent(&kept_key, &stored).await?;
                }
                continue;
            }
            let view = held.as_ref().and_then(View::of);
            let collection = kept.target.collection().ok_or_else(PaykitError::corrupt)?;
            let kept = points_to(view.as_ref(), collection, kept.seen).then_some(kept);
            // A record that reads names its counterparty: a message kept over it from anyone
            // else, kept while the record didn't read, is never written and holds nothing
            // back. It goes now, as the receive step drops it over a record that reads
            // (`receive::place`), paused or not.
            if let Some(KeptWrite {
                target: WriteTarget::Activity { target, .. },
                ..
            }) = &kept
            {
                if self
                    .held_activity(target)
                    .await?
                    .is_some_and(|read| read.counterparty != stored.sender())
                {
                    self.end_kept_copy(&kept_key, &stored, crate::stored::KeptEnd::Retired)
                        .await?;
                    continue;
                }
            }
            // A record absent or deleted while the copy of its side may lack records decides
            // nothing yet: the message waits, never given up meanwhile (Paykit spec 8.1,
            // "Records not listed yet"), as a stored entry's does.
            let content = held.map(|held| held.content);
            let placed = if matches!(content, None | Some(RecordContent::Deleted))
                && self.side_unlisted(role.side()).await?
            {
                crate::stored::Placed::Waits
            } else if let Some(kept) = kept {
                if self.pause_at(&record).await?.kept_writes_wait() {
                    crate::stored::Placed::Not
                } else {
                    let mut tx = Tx::default();
                    tx.delete(&kept_key);
                    match kept.target {
                        WriteTarget::List(_) => {
                            self.hold_kept_list(record, &stored, tx).await?;
                            crate::stored::Placed::Done
                        }
                        WriteTarget::Activity {
                            target,
                            role,
                            creates,
                        } => {
                            self.place_note(&target, role, creates, stored.clone(), order, tx)
                                .await?
                        }
                    }
                }
            } else {
                // One that doesn't point to its record any more, kept over a later write than
                // the one held, isn't written: it is given up at its 30 days as any kept
                // message, and nothing waits for it meanwhile ([`waits_behind`]).
                crate::stored::Placed::Not
            };
            if crate::stored::later_write(placed, accepted_at, self.service_time())
                == crate::stored::LaterWrite::GiveUp
            {
                self.give_up_divergent(&kept_key, &stored).await?;
            }
        }
        Ok(())
    }

    /// Move `stored`, a message kept at `kept_key` before its record `held` read (`pr/`),
    /// over that record now that it reads paused as divergent (`dw/`): from then on it is one
    /// of the messages kept over the record (Paykit spec 6), counted under their bound, held
    /// to their order and gates, and written once the user has confirmed the record. Its
    /// processed pair stays as it is, so it is applied once; the copy kept before goes in
    /// the commit that keeps it here. A message kept over the record already, from the same
    /// sender at the same `msg_id`, stays as it is. It keeps its order, `order`, its
    /// acceptance time and the feed `seq` its entry was read at ([`Order`]). A kept message the
    /// bound drops is dropped as one never processed, its pair forgotten and the drop counted
    /// in its sender's mark in the commit that drops it, as in the receive step
    /// ([`step_keep`]); one the client won't forget yet stays, over the bound, and so does
    /// this one when the bound would drop it, until a later message of its role drops it so.
    /// While the notices a drop owes have no room, this one waits where it is. `asks_read` is
    /// of the caller's whole pass ([`Paykit::drop_reply`]).
    pub(crate) async fn keep_over_paused(
        &mut self,
        held: &SharedRecord,
        stored: &StoredMessage,
        order: Order,
        kept_key: &str,
        asks_read: &mut bool,
    ) -> Result<()> {
        let (Some(role), Some(view)) = (WriteRole::of(stored), View::of(held)) else {
            return Ok(());
        };
        let record = held.key;
        let own = self.identity();
        let values = self
            .local_scan::<DivergentWrite>(&key::divergent_writes_at(&record))
            .await?;
        let mut held_messages = Vec::new();
        for (_, kept) in values.iter().filter(|(_, kept)| kept.role == role) {
            let kept = kept.kept(&own)?;
            let collection = kept.target.collection().ok_or_else(PaykitError::corrupt)?;
            if points_to(Some(&view), collection, kept.seen) {
                held_messages.push((kept.message, kept.order));
            }
        }
        let id = kept_id(stored);
        let kept_already = held_messages.iter().any(|(held, _)| kept_id(held) == id);
        let new = (stored.clone(), order);
        let mut first = Vec::new();
        for (receipt, attempt) in first_receipts(&held_messages, &new) {
            let sender = receipt.sender();
            let claim = crate::receive::receipt_claim(
                receipt,
                &attempt,
                |request, start| self.obligation(&sender, request, start),
                |attempt| self.payment_obligation(attempt),
            );
            let entry = self.journal_entry(&attempt).await?;
            let view = self.app.claim_evidence(&claim).await?.map(|kept| kept.view);
            if attempt_shown(
                receipt,
                &attempt,
                &claim,
                entry.as_ref(),
                view.as_ref(),
                Some(stored.sender()),
            ) {
                first.push(kept_id(receipt));
            }
        }
        let (keep, gone) = kept_after(&held_messages, &new, &first, true);
        for (sender, dropped_id) in gone.iter().filter(|gone| **gone != id) {
            let Some((_, at)) = held_messages
                .iter()
                .find(|(held, _)| kept_id(held) == (*sender, dropped_id.clone()))
            else {
                continue;
            };
            let delete = pubky_dispatch_client::app::LocalWrite::Delete {
                key: key::divergent_write(&record, role, sender, dropped_id).into_bytes(),
            };
            let drop = self.drop_reply(*sender, dropped_id, at.0, delete, asks_read);
            if drop.await? == crate::stored::ReplyDrop::NoRoom {
                return Ok(());
            }
        }
        let mut tx = Tx::default();
        tx.delete(kept_key);
        if !kept_already && (keep || gone.contains(&id)) {
            let kept = DivergentWrite {
                record,
                role,
                seen: view.version,
                // Only a proof of a payment without a request is kept with one.
                settlement: None,
                message: KeptMessage::taken(stored, order.1),
            };
            tx.put(&key::divergent_write(&record, role, &id.0, &id.1), &kept)?;
        }
        self.local_commit(tx).await
    }

    /// Hold `list`, kept over its divergent record `record` and confirmed since, as a list
    /// held over its record (`lh/`), unless a list as new is held, with `tx`, in one commit:
    /// [`Paykit::place_held_lists`] writes it, on the record as it reads then.
    async fn hold_kept_list(
        &mut self,
        record: [u8; 32],
        list: &StoredMessage,
        mut tx: Tx,
    ) -> Result<()> {
        let held_key = key::held_list(&record);
        // A list held already is read bound to its key: a list of the payee app whose
        // `payment_lists` record the key names (`state::Stored`).
        let newer = match self.local_get::<KeptMessage>(&held_key).await? {
            None => true,
            Some(kept) => {
                crate::receive::list_version(&kept.stored(&self.identity())?)
                    < crate::receive::list_version(list)
            }
        };
        if newer {
            tx.put(&held_key, &KeptMessage::of(list))?;
        }
        self.local_commit(tx).await
    }

    /// Give up `stored`, kept over a divergent record at `kept_key`: the kept copy goes and
    /// the host is told once (`Paykit::end_kept_copy`).
    pub(crate) async fn give_up_divergent(
        &mut self,
        kept_key: &str,
        stored: &StoredMessage,
    ) -> Result<()> {
        self.end_kept_copy(
            kept_key,
            stored,
            crate::stored::KeptEnd::GivenUp(crate::notices::GivenUpOrigin::Divergent),
        )
        .await
        .map(|_| ())
    }

    /// The records the app has seen divergent and its user hasn't confirmed, those whose
    /// latest view shows them divergent, and those whose kept messages wait to be written
    /// (Paykit spec 6), by record key: for the host to show, each with what the user is asked
    /// to see, such as a request the payee may have cancelled or a list that may be stale,
    /// and to confirm ([`Paykit::confirm_divergent`]). While one is paused, nothing is paid,
    /// accepted or credited on it automatically, and by hand only once the user confirms it
    /// and its kept messages are written; a write over it that adds no stop waits too. A
    /// record listed here is never shown for a credit
    /// ([`DivergentRecord::may_hold_credit`]): a credit's refusal shows it so, and its
    /// confirmation releases no credit. To credit a proof, the host calls
    /// [`Paykit::confirm_payment`] again, has the user confirm each record its
    /// [`Refusal::Divergent`] names, shown with `may_hold_credit`, exactly as that refusal
    /// gives it, and calls `confirm_payment` once more. A record listed or refused with
    /// [`DivergentRecord::writes_waiting`] is confirmed already: confirming it again writes
    /// nothing, so the host runs [`Paykit::receive`] until it is listed without
    /// `writes_waiting`, or no longer listed, before it calls the refused call again. The
    /// `payment_lists` record of an app
    /// the payee's `identity.json` no longer lists in `apps` is listed too while paused: it
    /// holds back no payment, since no list of that app is paid (Paykit spec 8.4), and
    /// confirming it only ends its pause.
    ///
    /// # Errors
    ///
    /// A store failure, or a mark that doesn't read.
    pub async fn divergent_records(&self) -> Result<Vec<DivergentRecord>> {
        let mut keys = std::collections::BTreeSet::new();
        for mark in self.divergent_marks().await? {
            keys.insert(mark.record);
        }
        for collection in divergent_collections() {
            for held in self.app.records_of(collection).await? {
                if held.divergent {
                    keys.insert(held.key);
                }
            }
        }
        let mut out = Vec::new();
        for record in keys {
            let pause = self.pause_seen(&record).await?;
            if pause.paused || pause.divergent || pause.writes_waiting {
                out.push(self.shown(record, pause, false).await?);
            }
        }
        Ok(out)
    }

    /// The user has seen `shown`, a divergent record as [`Paykit::divergent_records`] or a
    /// refusal ([`Refusal::Divergent`]) gave it, and what its upload may hold, such as a
    /// cancellation of a request, a receipt, a newer list or entries of a ledger, and lets
    /// its payments and writes go on (Paykit spec 6): the record's pause ends in this app.
    /// The confirmation is of the write shown: given while the view shows it divergent, it
    /// holds for that write, and a later divergent view of another write pauses it again.
    /// The messages kept over it are written at the next receive, before anything is paid,
    /// accepted or credited on it. No automatic payment is started or repeated on it, nor a
    /// request accepted, while its view still shows it divergent; a payment already made is
    /// recorded. Given over a record shown for a credit
    /// ([`DivergentRecord::may_hold_credit`]), of the write a credit's refusal showed, it also
    /// lets a credit go (Paykit spec 8.1 step 4); a plain one doesn't, nor one whose flag the
    /// refusal didn't set. So a payee app's host that confirmed a record from a receive's
    /// summary or [`Paykit::divergent_records`] doesn't stop there to credit a proof: it calls
    /// [`Paykit::confirm_payment`] again, confirms each record the refusal names, shown with
    /// `may_hold_credit`, as the refusal gives it, and calls `confirm_payment` once more.
    /// While a record it returned shows [`DivergentRecord::writes_waiting`], confirming it
    /// again writes nothing: only [`Paykit::receive`] writes the messages kept over it, so
    /// the host runs `receive` until [`Paykit::divergent_records`] lists it without
    /// `writes_waiting`, or no longer lists it, and only then calls the refused call again.
    /// The app knows only that it returned that refusal to the host; the host shows it to
    /// the user and passes `UserConfirmed` once the user has seen it. A mark
    /// that doesn't point to the record held is replaced. Confirming a record no longer held
    /// ends its pause and drops the mark. Another own app keeps its own pause until its own
    /// user confirms. A restore from a backup pauses the record again.
    ///
    /// # Errors
    ///
    /// [`PaykitError::Conflict`] when the record the app holds is another write than the one
    /// shown, is no longer held, or shows divergent now and was shown not to: the host shows
    /// it again. [`Refusal::NotFound`] when the record has no mark and its current view
    /// doesn't show it divergent, even if it was shown divergent. A waiting report then
    /// pauses the record at its next check. A store failure, or a mark that doesn't read.
    pub async fn confirm_divergent(
        &mut self,
        shown: &DivergentRecord,
        _confirmed: UserConfirmed,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        let record = &shown.record;
        // The floor's divergence is no record the user confirms: the floor is rewritten
        // (`crate::floor`).
        if *record
            == self
                .app
                .record_key(&crate::floor::floor_target(&self.identity()))?
        {
            return Err(Refusal::Usage(
                "Paykit wire 5.6: the block floor is rewritten, not confirmed".into(),
            )
            .into());
        }
        let (mut marked, view) = self.mark_and_view(record).await?;
        let divergent = view.is_some_and(|view| view.divergent);
        if marked == Marked::Clear && shown.divergent && divergent {
            // The view alone showed the divergence. Once it clears, a waiting report may
            // be of a later divergence at the same write (Paykit spec 6).
            self.take_waiting_reports(&[*record]).await?;
            marked = self.marked(record, view.as_ref()).await?;
        }
        if marked == Marked::Clear && !divergent {
            return Err(Refusal::NotFound.into());
        }
        if view.map(|view| view.version.record_version()) != shown.version
            || (divergent && !shown.divergent)
        {
            return Err(PaykitError::Conflict(
                "the record changed since it was shown".into(),
            ));
        }
        // A mark that doesn't point to its record is replaced by one confirmed at the write
        // held ([`Marked::after_confirmation`]).
        match marked.after_confirmation(view.as_ref(), shown.may_hold_credit) {
            Some(after) => self.put_mark(record, &after).await,
            None => self.local_delete(&key::divergent(record)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_divergent_collections_cover_every_collection_the_user_decides_on() {
        let looked_at: Vec<&str> = divergent_collections().collect();
        for collection in Collection::ALL {
            assert_eq!(
                looked_at.contains(&collection.name()),
                !matches!(
                    collection,
                    Collection::BlockFloor | Collection::PayerHistory | Collection::PayeeHistory
                ),
                "{collection:?}"
            );
        }
        assert!(looked_at.contains(&Collection::AllowanceLedgers.name()));
    }
    use crate::state::StateKey;

    const RECORD: [u8; 32] = [7; 32];

    fn view(divergent: bool, version: u64) -> View {
        View {
            record: RECORD,
            collection: Collection::PayerActivity,
            divergent,
            version: SeenVersion {
                generation: 1,
                version,
            },
            gone: false,
        }
    }

    fn confirmed(version: u64) -> DivergentMark {
        after_confirmation(None, Some(&view(true, version)), false).unwrap()
    }

    #[test]
    fn test_divergent_view_pauses_a_record_not_paused() {
        let after = after_view(None, &view(true, 3)).unwrap();
        assert!(after.is_paused());
        let pause = Pause::of(None, Some(&view(true, 3)));
        assert!(pause.blocks_automatic() && pause.blocks_by_hand() && pause.write_waits());
    }

    #[test]
    fn test_divergent_clean_view_neither_pauses_nor_ends_a_pause() {
        assert!(after_view(None, &view(false, 3)).is_none());
        let paused = DivergentMark::paused(&view(true, 3));
        assert!(after_view(Some(&paused), &view(false, 4)).is_none());
        let pause = Pause::of(Some(&paused), Some(&view(false, 4)));
        // Kept after a newer write cleared the view: by hand waits, a write doesn't.
        assert!(pause.blocks_by_hand() && pause.blocks_automatic() && !pause.write_waits());
        assert!(!confirmed_mark_ends(&paused, Some(&view(false, 4))));
        assert!(!confirmed_mark_ends(&paused, None));
    }

    #[test]
    fn test_divergent_confirmation_holds_for_its_write_only() {
        let mark = confirmed(3);
        assert!(after_view(Some(&mark), &view(true, 3)).is_none());
        let pause = Pause::of(Some(&mark), Some(&view(true, 3)));
        assert!(!pause.blocks_by_hand() && !pause.write_waits());
        // Still no automatic payment while the view shows it divergent.
        assert!(pause.blocks_automatic());
        // Another write seen divergent pauses it again.
        let again = after_view(Some(&mark), &view(true, 5)).unwrap();
        assert!(again.is_paused());
        assert!(Pause::of(Some(&mark), Some(&view(true, 5))).blocks_by_hand());
    }

    #[test]
    fn test_divergent_confirmed_mark_ends_once_the_view_clears() {
        let mark = confirmed(3);
        assert!(!confirmed_mark_ends(&mark, Some(&view(true, 3))));
        assert!(confirmed_mark_ends(&mark, Some(&view(false, 4))));
        assert!(confirmed_mark_ends(&mark, None));
        assert!(!Pause::of(Some(&mark), Some(&view(false, 4))).blocks_automatic());
    }

    /// Whatever the app keeps of a record, a list has the pause that its single lookup gives.
    #[tokio::test]
    async fn test_divergent_pause_in_a_list_is_that_of_the_single_lookup() {
        use crate::testkit::Dispatches;
        let w = Dispatches::new();
        let pay = crate::AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&w.alice, "wallet", pay).await;
        let ask = crate::AppScopes::new().request().build().unwrap();
        let mut payee = w.join(&w.bob, "payee", ask).await;
        wallet.app_mut().invite(&payee.identity()).await.unwrap();
        for reference in ["order-1", "order-2", "order-3", "order-4"] {
            let endpoint = paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt11");
            let payload = paykit_lib::PaymentEndpointPayload::new("lnbc1invoice");
            let draft = crate::RequestDraft::new(
                paykit_lib::PaymentAmount {
                    value: paykit_lib::Decimal::new("1").unwrap(),
                    asset: paykit_lib::Asset::new("btc").unwrap(),
                },
                paykit_lib::PaymentReference::new(reference).unwrap(),
                crate::RequestDestination::Endpoints(
                    [(endpoint.unwrap(), payload.unwrap())].into(),
                ),
            );
            payee.send_request(wallet.identity(), draft).await.unwrap();
        }
        wallet.receive(None).await.unwrap();
        let name = Collection::PayerActivity.name();
        let records = wallet.app.records_of(name).await.unwrap();
        assert_eq!(records.len(), 4);
        // One with a mark, one with a message waiting, one with both and one with nothing.
        let kept = [(true, false), (false, true), (true, true), (false, false)];
        for (held, (marked, waiting)) in records.iter().zip(kept) {
            let view = View::of(held).unwrap();
            if marked {
                let mark = DivergentMark::paused(&view);
                wallet.put_mark(&held.key, &mark).await.unwrap();
            }
            if waiting {
                let side = paykit_lib::records::ActivitySide::Payer;
                let record = wallet.bind_shown(held, side, None).unwrap();
                let request = record.request.unwrap();
                let role = WriteRole::Request;
                let msg_id = &request.message().msg_id;
                let at = key::divergent_write(&held.key, role, &request.sender(), msg_id);
                let write = DivergentWrite {
                    record: held.key,
                    role,
                    seen: view.version,
                    settlement: None,
                    message: KeptMessage::taken(&request, 1),
                };
                wallet.local_put(&at, &write).await.unwrap();
            }
        }
        // And a mark of a record the app holds nothing of.
        let gone = DivergentMark::paused(&view(false, 1));
        wallet.put_mark(&RECORD, &gone).await.unwrap();

        let kept_pauses = wallet.kept_pauses().await.unwrap();
        for (held, (marked, waiting)) in records.iter().zip(kept) {
            for divergent in [false, true] {
                let held = SharedRecord {
                    divergent,
                    ..held.clone()
                };
                let listed = wallet.pause_in_list(&kept_pauses, &held.key, Some(&held));
                let listed = listed.await.unwrap();
                assert_eq!(listed, wallet.pause_seen_held(&held).await.unwrap());
                let paused = (listed.paused, listed.divergent, listed.writes_waiting);
                assert_eq!(paused, (marked || divergent, divergent, waiting));
            }
        }
        for (record, paused) in [(RECORD, true), ([8; 32], false)] {
            let listed = wallet.pause_in_list(&kept_pauses, &record, None).await;
            let listed = listed.unwrap();
            assert_eq!(listed, wallet.pause_seen(&record).await.unwrap());
            assert_eq!(listed.paused, paused);
        }
    }

    /// The client's event ID `counter` of one store.
    fn event(counter: u64) -> EventId {
        format!("{}-{counter}", "ab".repeat(16)).parse().unwrap()
    }

    #[test]
    fn test_divergent_event_pauses_a_record_without_a_mark_whatever_its_view() {
        assert!(after_event(None, &view(false, 4), &event(1))
            .unwrap()
            .is_paused());
        // A new report pauses a confirmed record again, also while the view still shows the
        // write the user confirmed divergent; a view of it asks nothing.
        assert!(after_view(Some(&confirmed(3)), &view(true, 3)).is_none());
        let again = after_event(Some(&confirmed(3)), &view(true, 3), &event(1)).unwrap();
        assert!(again.is_paused() && again.credit_waits());
        // The same report again changes nothing.
        let confirmed_again =
            after_confirmation(Some(&again), Some(&view(true, 3)), false).unwrap();
        assert!(after_event(Some(&confirmed_again), &view(true, 3), &event(1)).is_none());
    }

    #[test]
    fn test_divergent_event_pauses_a_confirmed_record_again_whatever_its_view() {
        // A later divergence's report, its view cleared by a newer write before the report
        // is taken: the earlier confirmation, a credit's included, confirms nothing for it.
        let credit = DivergentMark {
            credit_shown: Some(view(true, 3).version),
            ..DivergentMark::paused(&view(true, 3))
        };
        let confirmed = after_confirmation(Some(&credit), Some(&view(true, 3)), true).unwrap();
        assert!(!confirmed.credit_waits());
        for held in [view(false, 5), view(true, 5)] {
            let again = after_event(Some(&confirmed), &held, &event(2)).unwrap();
            assert!(again.is_paused() && again.credit_waits());
            assert!(!confirmed_mark_ends(&again, Some(&view(false, 6))));
            let pause = Pause::of(Some(&again), Some(&view(false, 6)));
            assert!(pause.blocks_by_hand() && pause.blocks_automatic() && pause.blocks_credit());
            // A paused mark stays as it is at a later report, the report noted.
            let later = after_event(Some(&again), &view(false, 6), &event(3)).unwrap();
            assert_eq!(later.confirmed, None);
            assert_eq!(later.seen, again.seen);
        }
        // A report the mark took before its confirmation, delivered again, pauses nothing:
        // the confirmation came after it.
        let taken = after_event(None, &view(true, 3), &event(4)).unwrap();
        let confirmed = after_confirmation(Some(&taken), Some(&view(true, 3)), false).unwrap();
        assert!(after_event(Some(&confirmed), &view(false, 5), &event(4)).is_none());
        assert!(after_event(Some(&confirmed), &view(false, 5), &event(3)).is_none());
        // A report of another store is never taken as one taken.
        let other: EventId = format!("{}-4", "cd".repeat(16)).parse().unwrap();
        assert!(after_event(Some(&confirmed), &view(false, 5), &other)
            .unwrap()
            .is_paused());
        // A restore drops the report: the restored client's IDs are of its own store.
        assert_eq!(confirmed.restored().event, None);
    }

    #[test]
    fn test_divergent_confirmation_of_a_record_not_held_drops_the_mark() {
        assert!(
            after_confirmation(Some(&DivergentMark::paused(&view(true, 3))), None, false).is_none()
        );
        // Confirmed at the write held, keeping the write it was first seen divergent at.
        let mark = after_confirmation(
            Some(&DivergentMark::paused(&view(true, 3))),
            Some(&view(false, 4)),
            false,
        )
        .unwrap();
        assert_eq!(mark.seen, view(true, 3).version);
        assert_eq!(mark.confirmed, Some(view(false, 4).version));
    }

    #[test]
    fn test_divergent_mark_bound_to_the_record_its_key_names() {
        let mark = DivergentMark::paused(&view(true, 3));
        assert!(mark.bind_to(&RECORD).is_ok());
        // At another record's key.
        assert!(mark.bind_to(&[8; 32]).is_err());
        // Of a collection that isn't Paykit's.
        let foreign = DivergentMark {
            collection: "notes".into(),
            ..mark.clone()
        };
        assert!(foreign.bind_to(&RECORD).is_err());
        // Through the state's reader: a value at a key of another family doesn't read.
        assert!(StateKey::parse(key::divergent(&RECORD).as_bytes())
            .is_some_and(|family| family == StateKey::Divergent(RECORD)));
    }

    #[test]
    fn test_divergent_restore_pauses_a_confirmed_mark() {
        let restored = confirmed(3).restored();
        assert!(restored.is_paused());
        assert!(restored.bind_to(&RECORD).is_ok());
        assert!(DivergentMark::paused(&view(true, 3)).restored().is_paused());
    }

    #[test]
    fn test_divergent_mark_points_to_its_record_by_collection_and_version() {
        let mark = DivergentMark::paused(&view(true, 3));
        let marked = |view: Option<&View>| Marked::of(Some(mark.clone()), view);
        assert_eq!(marked(Some(&view(true, 3))), Marked::Mark(mark.clone()));
        assert_eq!(marked(Some(&view(false, 9))), Marked::Mark(mark.clone()));
        // Not held proves nothing: the pause stays.
        assert_eq!(marked(None), Marked::Mark(mark.clone()));
        // A record held at an earlier write than the one seen divergent isn't it.
        assert_eq!(marked(Some(&view(true, 2))), Marked::Mismatch);
        // Nor is one of another collection.
        let lists = View {
            collection: Collection::PaymentLists,
            ..view(true, 3)
        };
        assert_eq!(marked(Some(&lists)), Marked::Mismatch);
        assert_eq!(Marked::of(None, Some(&view(true, 3))), Marked::Clear);
    }

    #[test]
    fn test_divergent_mismatched_mark_reads_paused_and_names_nothing() {
        // Confirmed, then held at an earlier write: it doesn't point to the record.
        let marked = Marked::of(Some(confirmed(5)), Some(&view(false, 4)));
        assert_eq!(marked, Marked::Mismatch);
        for divergent in [true, false] {
            let held = view(divergent, 4);
            let pause = marked.pause(Some(&held));
            assert!(pause.paused && pause.blocks_by_hand() && pause.blocks_automatic());
            assert!(pause.blocks_credit() && pause.handed_off_write_waits());
            assert_eq!(pause.write_waits(), divergent);
            // No mark is written over it, and it never goes by itself.
            assert!(marked.after_view(&held).is_none());
            assert!(marked.after_event(&held, &event(1)).is_none());
            assert!(!marked.ends(Some(&held)));
        }
        // The user's confirmation replaces it at the write held.
        let replaced = marked
            .after_confirmation(Some(&view(true, 4)), false)
            .unwrap();
        assert_eq!(replaced, confirmed(4));
        assert!(replaced.bind_to(&RECORD).is_ok());
        assert!(marked.after_confirmation(None, false).is_none());
    }

    #[test]
    fn test_divergent_handed_off_write_waits_while_paused_and_goes_once_confirmed() {
        let paused = DivergentMark::paused(&view(true, 3));
        assert!(Pause::of(Some(&paused), Some(&view(true, 3))).handed_off_write_waits());
        // Paused with the view cleared: still waits for the confirmation.
        assert!(Pause::of(Some(&paused), Some(&view(false, 4))).handed_off_write_waits());
        // Confirmed over a view still divergent: the record of a payment made goes, while
        // nothing starts or repeats a payment automatically.
        let pause = Pause::of(Some(&confirmed(3)), Some(&view(true, 3)));
        assert!(!pause.handed_off_write_waits() && pause.blocks_automatic());
        // Messages kept over it go first.
        let waiting = Pause {
            writes_waiting: true,
            ..pause
        };
        assert!(waiting.handed_off_write_waits() && waiting.blocks_by_hand());
        assert!(waiting.blocks_credit() && !waiting.kept_writes_wait());
    }

    #[test]
    fn test_divergent_credit_waits_for_a_confirmation_shown_for_a_credit() {
        let sold = View {
            collection: Collection::PayeeActivity,
            ..view(true, 3)
        };
        let clear = View {
            collection: Collection::PayeeActivity,
            ..view(false, 4)
        };
        let paused = DivergentMark::paused(&sold);
        assert!(Pause::of(Some(&paused), Some(&clear)).holds_receipt(false));
        let plain = after_confirmation(Some(&paused), Some(&sold), false).unwrap();
        let pause = Pause::of(Some(&plain), Some(&clear));
        assert!(!pause.blocks_by_hand() && pause.blocks_credit());
        // The receipt the record holds is told from then on, one without a request only once
        // the view has cleared too.
        assert!(!pause.holds_receipt(false) && !pause.holds_receipt(true));
        let over = Pause::of(Some(&plain), Some(&sold));
        assert!(!over.holds_receipt(false) && over.holds_receipt(true));
        // The mark stays once the view clears: the credit still waits for it.
        assert!(!confirmed_mark_ends(&plain, Some(&clear)));
        // A confirmation given as for a credit counts only once a credit's refusal has
        // shown the record so, at that write.
        let unshown = after_confirmation(Some(&plain), Some(&sold), true).unwrap();
        assert!(unshown.credit_waits());
        let shown = DivergentMark {
            credit_shown: Some(sold.version),
            ..plain.clone()
        };
        let elsewhere = DivergentMark {
            credit_shown: Some(clear.version),
            ..plain.clone()
        };
        assert!(after_confirmation(Some(&elsewhere), Some(&sold), true)
            .unwrap()
            .credit_waits());
        let credit = after_confirmation(Some(&shown), Some(&sold), true).unwrap();
        assert!(!Pause::of(Some(&credit), Some(&clear)).blocks_credit());
        assert!(confirmed_mark_ends(&credit, Some(&clear)));
        assert!(credit.bind_to(&RECORD).is_ok());
        // A plain confirmation after keeps the credit's.
        let again = after_confirmation(Some(&credit), Some(&sold), false).unwrap();
        assert!(!again.credit_waits());
        // A restore drops it with the confirmation and the showing; one without a
        // confirmation is corrupt.
        let restored = credit.clone().restored();
        assert!(restored.credit_waits() && restored.credit_shown.is_none());
        let crossed = DivergentMark {
            confirmed: None,
            ..credit
        };
        assert!(crossed.bind_to(&RECORD).is_err());
        // A payer's record needs no credit's confirmation to end.
        assert!(confirmed_mark_ends(&confirmed(3), Some(&view(false, 4))));
    }

    #[test]
    fn test_divergent_mark_every_state_a_writer_leaves_binds() {
        let sold = |divergent, version| View {
            collection: Collection::PayeeActivity,
            ..view(divergent, version)
        };
        let paused = DivergentMark::paused(&sold(true, 3));
        let shown = DivergentMark {
            credit_shown: Some(sold(true, 3).version),
            ..paused.clone()
        };
        let plain = after_confirmation(Some(&paused), Some(&sold(true, 3)), false).unwrap();
        let plain_shown = after_confirmation(Some(&shown), Some(&sold(true, 3)), false).unwrap();
        let credit = after_confirmation(Some(&shown), Some(&sold(true, 3)), true).unwrap();
        let unshown = after_confirmation(Some(&paused), Some(&sold(true, 3)), true).unwrap();
        let elsewhere = after_confirmation(Some(&shown), Some(&sold(true, 4)), true).unwrap();
        // A later plain confirmation moves `confirmed` on, the credit's staying.
        let later = after_confirmation(Some(&credit), Some(&sold(false, 5)), false).unwrap();
        let later_credit = after_confirmation(Some(&credit), Some(&sold(false, 5)), true).unwrap();
        let repaused = after_event(Some(&credit), &sold(false, 5), &event(1)).unwrap();
        let paused_again = after_view(Some(&credit), &sold(true, 6)).unwrap();
        let restored = credit.clone().restored();
        let marks = [
            &paused,
            &shown,
            &plain,
            &plain_shown,
            &credit,
            &unshown,
            &elsewhere,
            &later,
            &later_credit,
            &repaused,
            &paused_again,
            &restored,
        ];
        for mark in marks {
            assert!(mark.bind_to(&RECORD).is_ok(), "{mark:?}");
        }
        assert!(!credit.credit_waits() && !later.credit_waits());
        assert_eq!(later.confirmed, Some(sold(false, 5).version));
        assert_eq!(later.credit_confirmed, Some(sold(true, 3).version));
    }

    #[test]
    fn test_divergent_mark_with_a_credit_confirmation_no_writer_leaves_is_corrupt() {
        let paused = DivergentMark::paused(&view(true, 3));
        let at = |version| Some(view(true, version).version);
        for (credit_shown, credit_confirmed, confirmed) in [
            // A credit's confirmation with no showing.
            (None, at(3), at(3)),
            (None, at(5), at(3)),
            // One of another write than its showing names.
            (at(4), at(3), at(4)),
            (at(3), at(4), at(4)),
            // One newer than the plain confirmation.
            (at(5), at(5), at(3)),
            // One with no plain confirmation.
            (at(3), at(3), None),
        ] {
            let mark = DivergentMark {
                credit_shown,
                credit_confirmed,
                confirmed,
                ..paused.clone()
            };
            assert!(mark.bind_to(&RECORD).is_err(), "{mark:?}");
        }
    }

    /// Bob's identity, and alice's proof to him of a payment without a request, of the
    /// settlement given with it.
    fn unrequested_proof() -> ([u8; 32], StoredMessage, SettlementId) {
        let alice =
            crate::testkit::Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = crate::testkit::Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let proof = alice.message(
            &bob,
            "paykit.payment_proof",
            Vec::new(),
            crate::testkit::object(serde_json::json!({
                "attempt_id": "mAFdg5_0tVNjmrgiTUZW4g",
                "payment_app_id": "brrz3m6g5rci6iqnzke44q4djc",
                "payment_endpoint_identifier": "btc-bitcoin-p2wpkh",
                "amount": { "asset": "btc", "value": "0.1" },
                "proof": { "rail": "fake", "tx": "t1" },
            })),
        );
        let settlement = SettlementId::new(b"t1".to_vec()).unwrap();
        (bob.id(), proof, settlement)
    }

    /// The feed position an entry was read at.
    fn position() -> pubky_dispatch_client::app::FeedPosition {
        pubky_dispatch_client::app::FeedPosition {
            generation: 1,
            seq: 0,
        }
    }

    #[test]
    fn test_divergent_only_a_proof_without_a_request_is_kept_with_its_generation() {
        // Once its record is gone, such a proof is one of the kept replies, which are ordered
        // by their whole feed position (Paykit spec 8.4, "Opened once verified"): one kept
        // without its generation is corrupt, and so is any other message kept with one.
        let (bob, proof, settlement) = unrequested_proof();
        let binds = |message: KeptMessage, settlement: Option<String>| {
            let stored = message.stored(&bob).unwrap();
            let role = WriteRole::of(&stored).unwrap();
            let kept = DivergentWrite {
                record: RECORD,
                role,
                seen: view(true, 3).version,
                settlement,
                message,
            };
            let (sender, msg_id) = (stored.sender(), &stored.message().msg_id);
            kept.bind_to(&RECORD, role, &sender, msg_id, &bob, &|_| Ok(RECORD))
                .is_ok()
        };
        let settled = || Some(settlement.to_text());
        assert!(binds(KeptMessage::taken_at(&proof, position()), settled()));
        assert!(!binds(KeptMessage::taken(&proof, 0), settled()));

        let alice =
            crate::testkit::Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let shop = crate::testkit::Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let reply = alice.message(
            &shop,
            "paykit.payment_request_acceptance",
            vec![[1; 32]],
            crate::testkit::object(serde_json::json!({ "label": null })),
        );
        assert!(binds(KeptMessage::taken(&reply, 0), None));
        assert!(!binds(KeptMessage::taken_at(&reply, position()), None));
    }

    #[test]
    fn test_divergent_kept_proof_points_to_the_settlement_it_was_kept_with() {
        let (bob, proof, settlement) = unrequested_proof();
        let kept = |settlement: Option<String>| DivergentWrite {
            record: RECORD,
            role: WriteRole::Proof,
            seen: view(true, 3).version,
            settlement,
            message: KeptMessage::taken_at(&proof, position()),
        };
        // Read with no payment method: what one can answer later moves nothing.
        let write = kept(Some(settlement.to_text())).kept(&bob).unwrap();
        let endpoint = paykit_lib::PaymentEndpointIdentifier::new("btc-bitcoin-p2wpkh").unwrap();
        let WriteTarget::Activity { target, .. } = write.target else {
            panic!("a proof goes into an activity record");
        };
        assert!(target == ActivityTarget::payment_received(&endpoint, settlement));
        // Without the settlement it was kept with, or with one that isn't one, the copy is
        // corrupt: it names no record.
        assert!(kept(None).kept(&bob).is_err());
        assert!(kept(Some(String::new())).kept(&bob).is_err());
    }

    #[test]
    fn test_divergent_mark_confirmed_before_its_write_is_corrupt() {
        let mark = DivergentMark {
            confirmed: Some(view(true, 2).version),
            ..DivergentMark::paused(&view(true, 3))
        };
        assert!(mark.bind_to(&RECORD).is_err());
    }

    /// `stored`, read from the feed at `seq`.
    fn taken(stored: StoredMessage, seq: u64) -> (StoredMessage, Order) {
        let order = (stored.accepted_at().unwrap(), seq);
        (stored, order)
    }

    #[test]
    fn test_divergent_kept_after_keeps_the_first_and_the_newest_others_in_acceptance_order() {
        let alice =
            crate::testkit::Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = crate::testkit::Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let reply = || {
            alice.message(
                &bob,
                "paykit.payment_request_acceptance",
                vec![[1; 32]],
                crate::testkit::object(serde_json::json!({ "label": null })),
            )
        };
        // One millisecond of acceptance, taken highest `msg_id` first: the inbox's order,
        // not the `msg_id`'s.
        let mut replies: Vec<StoredMessage> = (0..KEPT_OTHERS + 3).map(|_| reply()).collect();
        assert!(replies
            .iter()
            .all(|stored| stored.accepted_at() == replies[0].accepted_at()));
        replies.sort_by_key(|stored| std::cmp::Reverse(stored.message().msg_id.clone()));
        let mut taken_in: Vec<(StoredMessage, Order)> = replies
            .into_iter()
            .zip(0..)
            .map(|(stored, seq)| taken(stored, seq))
            .collect();
        let late = taken_in.pop().unwrap();
        let new = taken_in.pop().unwrap();
        let mut kept = Vec::new();
        for entry in taken_in {
            let (keep, gone) = kept_after(&kept, &entry, &[], true);
            assert!(keep && gone.is_empty());
            kept.push(entry);
        }
        // The same message again is no new one.
        assert_eq!(kept_after(&kept, &kept[3], &[], true), (false, Vec::new()));
        // Past the bound, the earliest taken of the others goes, the first taken staying,
        // although its `msg_id` is the highest.
        let (keep, gone) = kept_after(&kept, &new, &[], true);
        assert!(keep);
        assert_eq!(gone, vec![kept_id(&kept[1].0)]);
        kept.remove(1);
        kept.push(new);
        let (keep, gone) = kept_after(&kept, &late, &[], true);
        assert!(keep);
        assert_eq!(gone, vec![kept_id(&kept[1].0)]);
        // Every message of an earlier millisecond comes before them all, whatever its `seq`.
        assert!((late.1 .0 - 1, u64::MAX) < kept[0].1);
    }

    #[test]
    fn test_divergent_kept_after_counts_a_receipt_an_earlier_one_takes_the_place_of() {
        // An attempt's first receipt is kept outside the bound. An earlier one of the attempt
        // comes and is its first now, so the later one counts with the others: past the bound,
        // the earliest of them after the role's first goes. At the bound none does.
        let alice = crate::testkit::Party::new("alice", "wallet", &["paykit_pay"]);
        let bob = crate::testkit::Party::new("bob", "shop", &["paykit_request"]);
        let receipt = |seq: u64| {
            let body = paykit_lib::bodies::PaymentReceipt {
                attempt_id: AttemptId::from_bytes([1; 16]),
                billing_period: None,
                metadata: None,
                payment_reference: None,
            };
            let body = body.to_body(2).unwrap();
            let refs = vec![[2; 32], [3; 32]];
            taken(
                bob.message(&alice, "paykit.payment_receipt", refs, body),
                seq,
            )
        };
        let mut kept: Vec<_> = (1..=KEPT_OTHERS as u64 + 2).map(receipt).collect();
        let new = receipt(0);
        let first = [kept_id(&new.0)];
        let (keep, gone) = kept_after(&kept, &new, &first, true);
        assert!(keep);
        assert_eq!(gone, [kept_id(&kept[1].0)]);
        kept.remove(1);
        assert_eq!(kept_after(&kept, &new, &first, true), (true, Vec::new()));
        assert_eq!(kept_after(&[], &new, &first, true), (true, Vec::new()));
    }

    #[test]
    fn test_divergent_attempt_shown_for_the_records_counterparty_only() {
        // The claim of a payment without a request names no payee. A record that reads does:
        // it shows the attempt for a receipt of its counterparty, never for one of another
        // sender kept beside it. A receipt naming a request needs no record.
        let alice = crate::testkit::Party::new("alice", "wallet", &["paykit_pay"]);
        let bob = crate::testkit::Party::new("bob", "shop", &["paykit_request"]);
        let carol = crate::testkit::Party::new("carol", "shop", &["paykit_request"]);
        let attempt = AttemptId::from_bytes([9; 16]);
        let view = ClaimView::from_value(&serde_json::json!({
            "attempt_id": null, "attempts": [{
                "attempt_id": attempt.to_text(), "duplicate": false,
                "opened_at": "2026-01-01T00:00:00.000Z", "orphan_after": 86400,
                "orphaned": false, "outcome": "failed",
                "owner": "4ppx81nsrtmpoke6yjfueg957h", "possibly_duplicate": false
            }],
            "claim_key": "QZGfAHpm0NnUuyVE9zAHkr-1o0_2ofsJwVJJ2KQ8NCU",
            "deadline": null, "divergent": false, "next_possibly_duplicate": false,
            "owner": null, "state": "FREE", "step": 1, "tombstone": false
        }))
        .unwrap();
        let shown = |from: &crate::testkit::Party, refs: usize, counterparty| {
            let body = paykit_lib::bodies::PaymentReceipt {
                attempt_id: attempt,
                billing_period: None,
                metadata: None,
                payment_reference: None,
            };
            let body = body.to_body(refs).unwrap();
            let refs = vec![[2; 32]; refs];
            let receipt = from.message(&alice, "paykit.payment_receipt", refs, body);
            attempt_shown(
                &receipt,
                &attempt,
                &[4; 32],
                None,
                Some(&view),
                counterparty,
            )
        };
        assert!(shown(&bob, 1, Some(bob.id())));
        assert!(!shown(&carol, 1, Some(bob.id())));
        assert!(!shown(&bob, 1, None));
        assert!(shown(&bob, 2, None));
    }

    #[test]
    fn test_divergent_write_without_its_seq_is_corrupt_at_a_restore() {
        // Every writer of `dw/` keeps the feed `seq` its message was read at: a value without
        // it can't be ordered, and a restore refuses it.
        let alice =
            crate::testkit::Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = crate::testkit::Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let reply = alice.message(
            &bob,
            "paykit.payment_request_acceptance",
            vec![[4; 32]],
            crate::testkit::object(serde_json::json!({})),
        );
        let Some(WriteTarget::Activity { target, .. }) = write_target(&reply, &bob.id(), None)
        else {
            panic!("an acceptance goes into an activity record");
        };
        let keys = state::TestKeyDerivation {
            identity: bob.id(),
            naming: pubky_dispatch_core::ident::NamingKey::from_bytes([7; 32]),
        };
        let binder = state::Binder::with_keys(bob.id(), &bob.cert, &keys);
        let at = target.record_target();
        let record = binder.record_key(&at).unwrap();
        let kept = DivergentWrite {
            record,
            role: WriteRole::Response,
            seen: view(true, 3).version,
            settlement: None,
            message: KeptMessage::taken(&reply, 0),
        };
        let key = key::divergent_write(
            &record,
            WriteRole::Response,
            &alice.id(),
            &reply.message().msg_id,
        );
        let value = state::encode(&kept).unwrap();
        assert!(state::restored::<DivergentWrite>(key.as_bytes(), &value, &binder).is_ok());
        let mut without: serde_json::Value = serde_json::from_slice(&value).unwrap();
        assert!(without["d"]["message"]
            .as_object_mut()
            .unwrap()
            .remove("seq")
            .is_some());
        let without = serde_json::to_vec(&without).unwrap();
        assert!(state::restored::<DivergentWrite>(key.as_bytes(), &without, &binder).is_err());
        // Nor one without its acceptance time.
        let mut untimed: serde_json::Value = serde_json::from_slice(&value).unwrap();
        untimed["d"]["message"]["accepted_at"] = serde_json::Value::Null;
        let untimed = serde_json::to_vec(&untimed).unwrap();
        assert!(state::restored::<DivergentWrite>(key.as_bytes(), &untimed, &binder).is_err());
    }

    #[test]
    fn test_divergent_kept_after_drops_only_the_new_messages_sender() {
        // The bound is full of alice's messages; carol's come. None of alice's goes for them:
        // what goes past the bound is carol's own, the one a step takes kept over the bound
        // until a later message of carol's drops it.
        let alice =
            crate::testkit::Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let carol =
            crate::testkit::Party::new("carol", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = crate::testkit::Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let reply = |from: &crate::testkit::Party| {
            from.message(
                &bob,
                "paykit.payment_request_acceptance",
                vec![[1; 32]],
                crate::testkit::object(serde_json::json!({ "label": null })),
            )
        };
        let mut kept: Vec<(StoredMessage, Order)> = (0..=KEPT_OTHERS)
            .map(|seq| taken(reply(&alice), seq as u64))
            .collect();
        let alices: Vec<KeptId> = kept.iter().map(|(stored, _)| kept_id(stored)).collect();
        for seq in 0..3 {
            let new = taken(reply(&carol), (KEPT_OTHERS + 1 + seq) as u64);
            let (_, gone) = kept_after(&kept, &new, &[], false);
            assert!(gone.iter().all(|id| !alices.contains(id)), "{gone:?}");
            kept.retain(|(stored, _)| !gone.contains(&kept_id(stored)));
            kept.push(new);
        }
    }

    #[test]
    fn test_divergent_kept_after_caps_all_senders_together() {
        let bob = crate::testkit::Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let reply = |from: &crate::testkit::Party| {
            from.message(
                &bob,
                "paykit.payment_request_acceptance",
                vec![[1; 32]],
                crate::testkit::object(serde_json::json!({ "label": null })),
            )
        };
        let alice =
            crate::testkit::Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let others: Vec<crate::testkit::Party> = (0..32)
            .map(|i| {
                crate::testkit::Party::new(
                    &format!("other{i}"),
                    "wallet",
                    &["paykit_pay", "paykit_contacts"],
                )
            })
            .collect();
        let in_order = |from: Vec<StoredMessage>| -> Vec<(StoredMessage, Order)> {
            from.into_iter()
                .zip(0..)
                .map(|(stored, seq)| taken(stored, seq))
                .collect()
        };
        // Over a record that reads, the counterparty's message: past the cap, another
        // sender's goes, never the counterparty's, nor the first taken.
        let mut from: Vec<StoredMessage> = (0..KEPT_OTHERS).map(|_| reply(&alice)).collect();
        from.extend(others.iter().take(KEPT_CAP - KEPT_OTHERS).map(&reply));
        from.push(reply(&alice));
        let mut kept = in_order(from);
        let new = kept.pop().unwrap();
        assert_eq!(kept.len(), KEPT_CAP);
        let (keep, gone) = kept_after(&kept, &new, &[], true);
        assert!(keep);
        assert_eq!(gone.len(), 1, "{gone:?}");
        assert_ne!(gone[0].0, alice.id());
        assert_ne!(gone[0], kept_id(&kept[0].0));
        // Over a record that doesn't read: past the cap, the earliest taken of the sender
        // keeping the most goes, the role's first aside.
        let mut from: Vec<StoredMessage> = (0..3).map(|_| reply(&alice)).collect();
        from.extend(others.iter().take(KEPT_CAP - 3).map(&reply));
        from.push(reply(&others[KEPT_CAP - 3]));
        let mut kept = in_order(from);
        let new = kept.pop().unwrap();
        assert_eq!(kept.len(), KEPT_CAP);
        let (keep, gone) = kept_after(&kept, &new, &[], false);
        assert!(keep);
        assert_eq!(gone, vec![kept_id(&kept[1].0)]);
        assert_eq!(gone[0].0, alice.id());
    }

    #[test]
    fn test_divergent_write_role_never_keeps_a_stop() {
        for (kind, role) in [
            ("paykit.payment_request_cancellation", None),
            ("paykit.payment_request_rejection", None),
        ] {
            let alice =
                crate::testkit::Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
            let bob = crate::testkit::Party::new(
                "bob",
                "shop",
                &["paykit_request", "paykit_settlements", "paykit_contacts"],
            );
            let stop = alice.message(
                &bob,
                kind,
                vec![[1; 32]],
                crate::testkit::object(serde_json::json!({ "reason": null })),
            );
            assert_eq!(WriteRole::of(&stop), role, "{kind}");
            assert!(adds_stop(&stop), "{kind}");
        }
        for role in [
            WriteRole::Request,
            WriteRole::Response,
            WriteRole::Proof,
            WriteRole::Receipt,
            WriteRole::List,
        ] {
            assert_eq!(WriteRole::from_tag(role.tag()), Some(role));
        }
        assert_eq!(WriteRole::from_tag("cancellation"), None);
    }
}
