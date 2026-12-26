//! Entries the client stored locally for good, and what Paykit does with each (Dispatch spec
//! 8.2; Paykit spec 8.1): the duty events that tell of them are taken at every receive and
//! kept in Paykit's own state.
//!
//! - **An effect refused for good** (`EffectRefused`, or a `Parked` duty event of any reason
//!   but `Uncertain`, `Released` or `AwaitingAdmission`), such as a record write refused
//!   with `403 permission_missing`, or one over a quota: the message is kept
//!   (`p/se/<sender>/<msg_id>`)
//!   and written into its record by a later write of the app's own, tried at every receive
//!   until it lands, as room frees: a request, a payer's reply, a proof of a payment without
//!   a request into the record of its settlement, a receipt beside the proof it names, and
//!   period details and a Billing Period's proof into the period record, once the request
//!   record they are checked against is held.
//!   Meanwhile a Private Payment List is held over its record (`lh/`), the newer kept, and
//!   placed as any held list is ([`Paykit::place_held_lists`]); a request is shown unrecorded
//!   ([`crate::RequestStatus::Unrecorded`]). An Allowance proposal or answer is tried against
//!   its `allowances` record. An acceptance that would fill the empty `response` stays
//!   unplaced (Paykit spec 8.3.1). A payee's cancellation (`kc/`, Paykit spec 8.1) and an
//!   Allowance's end (`ae/`, Paykit spec 8.3) are kept as the stop at once, as the receive
//!   step keeps them, whether or not the app holds the record they name: the stop is placed
//!   in its record, or goes, as any kept stop is, and the entry has nothing more to wait for.
//!   A later write has the effects the message has at its first read, in the batch that
//!   writes it: a receipt's on its claim and in the journal, the notice "marked failed, was
//!   paid" included (`receive::receipt_settles`), and a request's or a list's
//!   note of its sender (`receive::peer_note`). Once written, the stored entry is forgotten,
//!   its message staying processed. One not written within [`crate::KEPT_MESSAGE_MS`] of its
//!   acceptance, such as a reply whose record never comes, is given up: its note goes, its
//!   entry stays stored, and the host is told
//!   ([`crate::NoticeKind::MessageGivenUp`]). One whose batch the client keeps to send again,
//!   whatever the Dispatch answered, is never written again nor given up while the client keeps
//!   that batch, which may still land ([`submitted`], [`held_write`]).
//! - **An effect of unknown fate** (`EffectUncertain`, or `Parked` as `Uncertain`): the same
//!   write compensates for it, since placing a message a record already holds writes
//!   nothing. A copy of the entry the host released after that is declined, its message
//!   processed, so its effect isn't applied twice (`PaykitProtocol`'s receive step).
//! - **A released entry that ran as a duplicate** (`ReleasedDuplicate`): its note goes.
//! - **An input awaiting protocol admission:** its informational parked notice creates no
//!   later-write note: custody alone does not authorize a later record write (Dispatch spec
//!   8.2). One the client drops there (`StoredEntryDropped` with its
//!   `WaitingReason::Admission`) counts in its sender's mark of dropped replies
//!   (`pd/<sender>`, `marks.rs`), which asks that sender to send it again, and changes
//!   nothing else: no processed pair, copy or effect of the message goes with it (Paykit spec
//!   8.1, "Waiting for admission"). The commit that counts it acknowledges its event.
//! - **An entry dropped unverified** (`StoredEntryDropped`): it counts in its sender's mark
//!   of entries dropped unverified (`ud/<sender>`, `marks.rs`), and the sender is asked at
//!   once to send again what its inbox accepted from the mark's earliest time to its latest,
//!   while it may still keep them, and again at most once a day while the mark lives (Paykit
//!   spec 8.1, 9).
//! - **An entry dropped while it waited for a scope key** (`StoredEntryDropped` with its
//!   `WaitingReason::Key`): this copy is dropped without being processed. The host is told
//!   once that it is given up ([`crate::NoticeKind::MessageGivenUp`]), by the event that
//!   names its `msg_id`,
//!   even while the copy of the records may lack its record, and the drop counts in its
//!   sender's mark of key waits (`kw/<sender>`, `marks.rs`), which asks that sender, on the
//!   same cadence, only once the app holds every key those messages waited for. A copy
//!   sent again is processed as a new message.
//!
//! **Taken at first sight.** The SDK acts on each such event the first time a receive sees
//! it, and keeps a mark of it (`p/dt/<event ID>`) in the same commit as what the event says,
//! so a crash before that commit leaves the event to be taken again, and a later sight does
//! nothing twice, whoever acknowledges it and whenever. A mark goes once its event is
//! acknowledged. An event whose message the SDK can't keep, such as one whose entry is
//! gone, is not taken, and stays for the host. A message dropped while it waited for
//! admission can't be counted while [`crate::marks::MAX_LOST_OWED`] windows of lost messages
//! wait for the host to acknowledge them, unless its sender has a mark or a mark already
//! asked for can go: its event stays for a later receive, unless the host's own
//! acknowledgement takes it first. So once [`Paykit::receive`] has returned,
//! the host may acknowledge for Paykit up to the last event its report showed
//! (`App::ack_events_for`), and app-wide (`App::ack_events`) only once every other protocol
//! each event is for has handled it. The SDK also acknowledges for Paykit each event it has
//! taken, one by one (`App::ack_event_with`), so they don't pile up for a host that
//! acknowledges only its own: housekeeping, which decides nothing. An event it doesn't take,
//! such as `AppEvent::ListsUnverified`, which the host shows the user, stays for the host,
//! and never holds back the acknowledgement of a later one Paykit took. The mark
//! says whether the host is shown the event: the end of a delivery that a request's
//! cancellation gave up is left out of what it reads (Paykit spec 8.1).

use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, StoredMessage};
use paykit_lib::{AttemptId, Body, Kind};
use pubky_dispatch_client::app::{
    AppError, AppEvent, LocalWrite, ObligationDeadline, OpBatch, ParkReason, RecordContent,
    Refusal as ClientRefusal,
};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::ops::Condition;
use pubky_dispatch_core::scopes::Permission;
use serde::{Deserialize, Serialize};

use crate::activity::{ActivityTarget, Role};
use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::history::late_target;
use crate::journal::JournalEntry;
use crate::notices::{KeptNotice, NoticeKind, StoredHandle};
use crate::paykit::Paykit;
use crate::publish::FirstDelivery;
use crate::receive::{
    failure_view, receipt_claim, receipt_deadline, receipt_on_record, receipt_repeats,
    receipt_settles, DispatchClaim, FailureView, ReceiptClaim, ReceiptOnRecord, ReceiptSettles,
};
use crate::records::{list_target, KeptMessage};
use crate::requests::{RequestRef, RequestStatus, RequestView};

use crate::open_requests::StoredJudgement;
use crate::state::{key, StateKey, Tx};

/// What became of a kept message a bound drops outside a receive step ([`Paykit::drop_reply`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyDrop {
    /// Dropped, and counted in its sender's mark.
    Gone,
    /// The client won't forget its pair now, its effect still owed: it stays.
    Owed,
    /// The notices of the windows its mark retires don't fit now: it stays.
    NoRoom,
}

/// Whether a kept message is in its record ([`Paykit::place_note`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placed {
    /// Written now, or reflected already.
    Done,
    /// Not written now: tried again at the next receive, and given up past its window, a
    /// message waiting for a scope key included.
    Not,
    /// Not written while the record's absence decides nothing yet, or while the client keeps
    /// a batch of its own write, which may still land ([`submitted`]): tried again at the next
    /// receive, and never given up meanwhile. A write that waits behind a batch kept from an
    /// earlier call is [`Placed::Not`].
    Waits,
}

/// What a later write's batch came to, judged first by whether the client still holds a batch
/// of it (Paykit spec 8.1, Stored entries; Dispatch spec 12.5, "Kept batches"):
///
/// - the client keeps the write's own batch to send again (`AppError::Kept`), whatever the
///   Dispatch answered inside it: the write may still land, so it waits ([`Placed::Waits`]),
///   never counted nor given up while the batch is held: given up meanwhile, the message
///   would go while its write may still be applied, and a stop kept beside it, a payee's
///   cancellation or an Allowance end, could go with it. The client saves the held batch's ID
///   ([`held_write`]), and the message isn't written again nor given up while the client
///   keeps that batch ([`Paykit::held_write_kept`]);
/// - otherwise nothing of the write is held, and it was not written now ([`Placed::Not`]),
///   counted toward the message's 30 days as any write not made: the Dispatch answered it with
///   an error code, one the client doesn't know included, or it waited behind a batch the client keeps from an earlier call
///   (`AppError::Ahead`), which sent nothing of it and whose answer is that earlier batch's;
/// - not sent now for want of a key (the client's bare `NotNow`): waiting.
///
/// A wallet-wide stop ([`crate::pay::stops_resume`]) and an own Dispatch that doesn't answer
/// ([`crate::pay::dispatch_unavailable`]) are returned, held batch or not. Any other error that
/// isn't the Dispatch's answer, such as a store failure or an answer that doesn't verify, is
/// returned too: the write wasn't evaluated, and nothing is given up on it.
///
/// The receive goes on past a failed upkeep of the app record only on answers that end
/// nothing here ([`crate::own_record::own_record_left_owed`]): a Dispatch that doesn't answer,
/// returned; a refusal of the Dispatch client before anything is sent, which no later write
/// meets; or the client's `NotNow`, which a later write takes as waiting ([`Placed::Waits`]).
pub(crate) fn submitted<T>(result: std::result::Result<T, AppError>) -> Result<Placed> {
    let Err(error) = result else {
        return Ok(Placed::Done);
    };
    if crate::pay::dispatch_unavailable(&error) {
        return Err(error.into());
    }
    let held = matches!(error, AppError::Kept { .. });
    let ahead = matches!(error, AppError::Ahead { .. });
    let bare_not_now = matches!(error, AppError::Refused(ClientRefusal::NotNow(_)));
    let answered = error.code_text().is_some();
    let error = PaykitError::from(error);
    if crate::pay::stops_resume(&error) {
        return Err(error);
    }
    if held || bare_not_now {
        return Ok(Placed::Waits);
    }
    if ahead || answered {
        return Ok(Placed::Not);
    }
    Err(error)
}

/// What one message's later write came to where building it was refused: `waiting`. A refusal
/// of Paykit's rules, or the client's bare `NotNow`, concerns that message alone, so it stays
/// kept within its window and the steps after a read go on for every other message and
/// contact (Paykit spec 8.1, Stored entries). An app removed from its identity and an own
/// Dispatch that doesn't answer concern the whole wallet and are returned, as is every
/// failure that isn't a refusal ([`submitted`]).
pub(crate) fn refused_alone<T>(result: Result<T>, waiting: T) -> Result<T> {
    match result {
        Err(PaykitError::Refused(Refusal::AppRemoved | Refusal::DispatchUnavailable(_))) => result,
        Err(
            PaykitError::Refused(_)
            | PaykitError::Client(AppError::Refused(ClientRefusal::NotNow(_))),
        ) => Ok(waiting),
        result => result,
    }
}

/// What a receipt written later settles ([`Paykit::settle_by_receipt`]).
struct Settling {
    attempt_id: AttemptId,
    obligation: [u8; 32],
    deadline: ObligationDeadline,
    /// The attempt's journal entry, if this app holds it.
    journaled: Option<JournalEntry>,
    found: ReceiptOnRecord,
}

/// What a stored receipt's later read of its claim gives its write: the claim to decide on,
/// as the Dispatch answered it, or the outcome the write ends in now. A refusal for good
/// settles nothing ([`DispatchClaim::Refused`]). An answer a later read may pass says nothing
/// of the claim: the receipt isn't written now, and reads the claim again at the next
/// receive, within its 30 days, as any stored entry not written ([`Placed::Not`]; Paykit spec
/// 8.1, Stored entries). A Dispatch that doesn't answer, a wallet-wide stop and a failure that
/// isn't the Dispatch's answer are the error (`receive::claim_read_after`).
fn claim_read_for_write(
    read: Result<Option<pubky_dispatch_core::claims::ClaimView>>,
) -> Result<std::result::Result<DispatchClaim, Placed>> {
    match read {
        Ok(view) => Ok(Ok(DispatchClaim::Read(view))),
        Err(PaykitError::Client(error)) => match crate::receive::claim_read_after(&error) {
            crate::receive::ClaimReadAfter::Refused => Ok(Ok(DispatchClaim::Refused)),
            crate::receive::ClaimReadAfter::ReadAgain => Ok(Err(Placed::Not)),
            crate::receive::ClaimReadAfter::Error => Err(error.into()),
        },
        Err(error) => Err(error),
    }
}

/// Every marker of a batch the client keeps that writes `stored` into its record: its own
/// later write's ([`held_write`]) and, for a proof of a payment without a request, a receipt
/// batch's that opens the record with it (`ob/`, [`crate::waiting::OpeningBatch`]).
pub(crate) fn held_markers(stored: &StoredMessage) -> [String; 2] {
    [
        held_write(stored),
        key::opening_batch(&stored.sender(), &stored.message().msg_id),
    ]
}

/// The local key at which the client saves the ID of the batch it keeps of `stored`'s later
/// write ([`OpBatch::keep_id_at`]); the batch removes it when it applies.
pub(crate) fn held_write(stored: &StoredMessage) -> String {
    key::held_write(&stored.sender(), &stored.message().msg_id)
}

/// `batch`, the later write of `stored`, with the client saving the ID of the batch it keeps
/// of it ([`held_write`]) and removing it when the batch applies.
pub(crate) fn holding(batch: OpBatch, stored: &StoredMessage) -> OpBatch {
    crate::records::id_kept_at(batch, held_write(stored))
}

/// What a proof's opening marker (`ob/`) says ([`Paykit::opening_batch_id`]).
enum OpeningMark {
    /// No marker, or one that names no batch any more.
    None,
    /// The receipt batch it names.
    Batch([u8; 16]),
    /// A marker that doesn't read while the client may keep its batch: a hold.
    Pending,
}

/// What the client reports of the batch it kept of a kept message's later write
/// ([`Paykit::held_write`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeldWrite {
    /// No batch of it held: none kept, or one dropped or with no status any more.
    None,
    /// Still kept, to send again: it may still land.
    Kept,
    /// Applied: the write is in its record.
    Applied,
}

/// How a kept copy of a message goes other than with its own write
/// ([`Paykit::end_kept_copy`]).
#[derive(Clone, Copy, Debug)]
pub(crate) enum KeptEnd<'a> {
    /// Given up at its 30 days, the host told ([`NoticeKind::MessageGivenUp`]) from `origin`.
    GivenUp(crate::notices::GivenUpOrigin),
    /// A stored entry's message, noted by `note`, given up at its 30 days, the host told
    /// with the entry's handle.
    GivenUpStored(&'a StoredNote),
    /// Retired with nothing told: what its write would go into is gone past its window, or
    /// can't take it.
    Retired,
}

/// What came of ending a kept copy ([`Paykit::end_kept_copy`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// Given up, the host told.
    GivenUp,
    /// Retired, nothing told.
    Retired,
    /// Not given up: the client still keeps a batch of its write.
    Waits,
    /// Placed: the client applied a batch of its write; nothing is told.
    Placed,
}

/// What becomes of a message kept to write later, by its write's outcome ([`later_write`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaterWrite {
    /// In its record: the kept copy goes.
    Done,
    /// Kept, to try again at the next receive.
    Keep,
    /// Given up, the host told ([`NoticeKind::MessageGivenUp`]).
    GiveUp,
}

/// The one rule of the later-write paths, a stored entry's note (`se/`), a reply kept before
/// its record (`pr/`) and a message kept over a divergent record (`dw/`): a message written,
/// or reflected already, is done; one not written now ([`Placed::Not`]: the Dispatch answered
/// its write, the record can't take it, its value doesn't open, or a scope key it waits for
/// hasn't come) is kept within [`crate::KEPT_MESSAGE_MS`] of its acceptance, `accepted_at`,
/// and given up from then on, judged on `service`, the highest service time verified (Paykit
/// spec 8.1: 30 days for a stored entry, a reply before its record, a message kept over a
/// divergent record and an Allowance message alike). One that waits ([`Placed::Waits`]),
/// while its record's absence decides nothing or while the client holds a batch of it, is
/// kept. An error, such as a Dispatch that doesn't answer or a store failure, never reaches
/// this: it is returned, and the message stays kept. A give-up checks once more that the
/// client holds no batch of the write ([`Paykit::give_up_stored`]).
pub(crate) fn later_write(placed: Placed, accepted_at: u64, service: Option<u64>) -> LaterWrite {
    match placed {
        Placed::Done => LaterWrite::Done,
        Placed::Waits => LaterWrite::Keep,
        Placed::Not if past_window(accepted_at, service) => LaterWrite::GiveUp,
        Placed::Not => LaterWrite::Keep,
    }
}

/// Whether a message accepted at `accepted_at` is past the [`crate::KEPT_MESSAGE_MS`] it is
/// kept at most, on `service`, the highest service time verified.
pub(crate) fn past_window(accepted_at: u64, service: Option<u64>) -> bool {
    service.is_some_and(|t| accepted_at.saturating_add(crate::receive::KEPT_MESSAGE_MS) <= t)
}

/// The side of the shared records `target` is of.
pub(crate) fn record_side(target: &ActivityTarget) -> crate::hold::RecordSide {
    match target.side {
        crate::activity::SideTag::Payer => crate::hold::RecordSide::Payer,
        crate::activity::SideTag::Payee => crate::hold::RecordSide::Payee,
    }
}

/// A stored entry's message Paykit writes into its record later (`p/se/<sender>/<msg_id>`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredNote {
    /// The entry's local ID at the client, its handle there; it orders nothing.
    pub(crate) stored_id: u64,
    /// The entry's message hash, which the client checks a forget by
    /// ([`pubky_dispatch_client::app::App::forget_parked`]): the note's message's own, so the
    /// ID is followed only to the entry of that message.
    #[serde(with = "serde_b64")]
    pub(crate) hash: [u8; 32],
    #[serde(with = "serde_b64")]
    pub(crate) sender: [u8; 32],
    pub(crate) msg_id: String,
    pub(crate) message: KeptMessage,
    /// The effect is in place: written by the app, or found in the record already.
    pub(crate) placed: bool,
}

/// A stored note with the message verified for its physical key during this read.
pub(crate) struct BoundNote {
    pub(crate) note: StoredNote,
    pub(crate) message: StoredMessage,
}

/// The host's notice that `stored`, which no entry keeps stored, was given up at `origin`,
/// raised at `at`, service time.
pub(crate) fn given_up_notice(
    stored: &StoredMessage,
    at: u64,
    origin: crate::notices::GivenUpOrigin,
) -> KeptNotice {
    KeptNotice::given_up(
        stored.sender(),
        &stored.message().msg_id,
        named_request(stored),
        at,
        crate::notices::GivenUpFrom::Origin(origin),
    )
}

impl BoundNote {
    /// Whether the kept effect for this request still needs a record write. A kept
    /// cancellation waits for that write before it can release its stop.
    pub(crate) fn writes_request(&self, request: &[u8; 32]) -> bool {
        !self.note.placed && named_request(&self.message) == Some(*request)
    }
}

impl StoredNote {
    /// The note read whole and bound to `key` (`se/<sender>/<msg_id>`), as every family is
    /// at a restore: its sender and `msg_id` are those the key names, its message verifies
    /// for `own` as that sender's message of that `msg_id`, and the entry's hash it keeps is
    /// that message's. Returns the message.
    ///
    /// # Errors
    ///
    /// A corrupt store, for a note at another key or a message that doesn't verify.
    pub(crate) fn bound(&self, key: &StateKey, own: &[u8; 32]) -> Result<StoredMessage> {
        let StateKey::StoredNote { sender, msg_id } = key else {
            return Err(PaykitError::corrupt());
        };
        let stored = self.message.stored(own)?;
        if (matches!(stored.body(), Body::AllowanceProposal(_))
            || crate::allowances::is_allowance_response(stored.body()))
            && self.message.position().is_none()
        {
            return Err(PaykitError::corrupt());
        }
        if self.sender != *sender
            || self.msg_id != *msg_id
            || stored.sender() != *sender
            || stored.message().msg_id != *msg_id
            || stored.hash() != self.hash
        {
            return Err(PaykitError::corrupt());
        }
        // Every note keeps the acceptance time and the feed `seq` its entry was read at,
        // which order it among the stored entries and the kept replies
        // (`records::KeptOrder`): one without them can't be ordered.
        self.message.order()?;
        Ok(stored)
    }
}

/// The request `stored` is, or names: a request's own hash, the first of a payer's reply's
/// `refs`, the second of a receipt's.
pub(crate) fn named_request(stored: &StoredMessage) -> Option<[u8; 32]> {
    let refs = &stored.message().refs;
    match stored.body() {
        Body::PaymentRequest(_) => Some(stored.hash()),
        Body::PaymentReceipt(_) => refs.get(1).copied(),
        _ => refs.first().copied(),
    }
}

/// Whether a released entry with `note` kept for its message is declined: only once the app
/// has written its effect itself (Dispatch spec 8.2). Without a note, or before the write, the
/// released run applies it.
pub(crate) fn declines(note: Option<&StoredNote>) -> bool {
    note.is_some_and(|note| note.placed)
}

/// Where a kept message goes.
enum Place {
    /// Into this record, in this role; `creates` when the message may open the record.
    Record {
        target: ActivityTarget,
        role: Role,
        creates: bool,
    },
    /// A list, held over its record: the hold to keep, `None` when a list as new is held.
    List(Option<(String, KeptMessage)>),
    /// An Allowance proposal or answer to place in its record later. An acceptance that
    /// would fill the empty `response` stays unplaced (Paykit spec 8.3.1).
    Allowance,
    /// Nowhere from here: a stop, kept as one in the commit that kept its note
    /// ([`Paykit::stop_to_keep`]).
    Stop,
    /// Into a period record of a request whose record of this side the app doesn't hold yet:
    /// which period record is decided once it does (Paykit spec 8.2).
    AwaitsRequest(crate::hold::RecordSide),
    /// Nowhere: taken with no effect, such as period details the payer doesn't store
    /// ([`crate::periods::stores_details`]).
    Taken,
    /// Nowhere: a proof of a Billing Period credited already ([`PeriodPlace::Credited`]).
    Credited(ActivityTarget),
    /// The record cannot take the message yet. The message stays within its normal window.
    AwaitsWrite,
    /// Period details whose storing can't be decided yet ([`PeriodPlace::Undecided`]).
    Undecided,
}

/// What a cancellation cancels for this app ([`Paykit::cancels`]).
struct Cancels {
    /// A payee's, of a request this identity pays: kept as its stop.
    of_payee: bool,
    /// A payer's, of a request this identity sent: written into the payee's record.
    of_payer: bool,
}

/// Where a message naming a request whose record is held goes ([`Paykit::period_destination`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PeriodPlace {
    /// Into the record at `into`: the request record, or the period record of the Billing
    /// Period it names, which it may open (`creates`).
    Record { into: ActivityTarget, creates: bool },
    /// Invalid against its request (Paykit wire 4.4, 4.9): dropped.
    Invalid,
    /// Period details the payer doesn't store ([`crate::periods::stores_details`]): taken
    /// with no effect.
    Taken,
    /// A proof of the Billing Period at this place, which the request's record notes as credited
    /// and whose own record isn't here: it credits nothing again
    /// ([`Paykit::take_proof_of_noted`]).
    Credited(ActivityTarget),
    /// The record cannot take the message yet. Its signed write is disputed or the
    /// proof names period details the record doesn't hold ([`crate::receive::awaits_named_details`]).
    AwaitsWrite,
    /// Period details whose storing can't be decided yet: no service time is verified
    /// ([`crate::periods::Window::NoTime`]), or they would be taken with no effect while the
    /// copy of the payer's records may lack records, a newer write such as another own app's
    /// acceptance among them, so the records the copy holds decide nothing then (Paykit spec
    /// 8.1, "Records not listed yet"). They wait, never given up meanwhile.
    Undecided,
}

/// Bind a parked message to the original admitted sender, recipient and service time.
pub(crate) fn parked_message(
    entry: &pubky_dispatch_client::app::ParkedMessage,
    own: &[u8; 32],
) -> Option<StoredMessage> {
    StoredMessage::new(
        entry.sender,
        &entry.cert,
        entry.plaintext.clone(),
        Some(entry.accepted_at_ms),
        own,
    )
    .ok()
}

impl Paykit {
    /// Whether an entry the client stores from `payee` is a cancellation or an
    /// `allowance_end` whose stop this app doesn't keep yet, whatever it is stored for: until
    /// then nothing else refuses the payment it stops (Paykit spec 8.1, "Messages not judged
    /// yet"). With its stop kept, the request or the Allowance it names refuses payment itself,
    /// and the payee's other payments go on. A stored entry of another kind says nothing.
    ///
    /// Whether an entry reads, and one whose sender couldn't be checked, is
    /// [`pubky_dispatch_client::app::App::has_undecided_from`]'s answer. Nothing is read from
    /// the store unless `payee`'s cancellation or `allowance_end` is stored.
    pub(crate) async fn stores_unkept_stop(&mut self, payee: &[u8; 32]) -> Result<bool> {
        let own = self.identity();
        for summary in self.app.parked_entries().await? {
            if !summary.readable {
                continue;
            }
            let Some(entry) = self.app.parked_entry(summary.stored_id).await? else {
                continue;
            };
            let other_kind = |message: &pubky_dispatch_core::message::Message| {
                message.kind != Kind::PaymentRequestCancellation.as_str()
                    && message.kind != Kind::AllowanceEnd.as_str()
            };
            if entry.sender != *payee || entry.message.as_ref().is_some_and(other_kind) {
                continue;
            }
            // One that fails the message's own checks is dropped by them, never applied.
            let Some(stop) = parked_message(&entry, &own) else {
                continue;
            };
            if !self.keeps_stop_of(&stop).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a Payment Request of `counterparty` that no record holds is still to be written
    /// into one: once written, an Allowance can pay it. That is a request this app keeps to
    /// write later, whether or not the client still stores its entry
    /// ([`Paykit::place_stored`]); and one the client stores whose receive step is still to
    /// come, since it tries the entry again ([`ParkReason::tried_again`]), or whose duty event
    /// this app hasn't taken yet ([`Paykit::take_stored_events`]). Nothing writes any other
    /// stored entry, so it doesn't count: nothing would end the wait for it. Nor does one given
    /// up, whose entry stays stored until its notice is acknowledged ([`Paykit::note_stored`]),
    /// nor one placed already or left out by the limit.
    pub(crate) async fn stores_request_to_record(
        &mut self,
        counterparty: &[u8; 32],
    ) -> Result<bool> {
        let notes = self
            .local_scan::<BoundNote>(&key::stored_notes_of(counterparty))
            .await?;
        if notes.iter().any(|(_, bound)| {
            !bound.note.placed && matches!(bound.message.body(), Body::PaymentRequest(_))
        }) {
            return Ok(true);
        }
        let own = self.identity();
        let duties = self.app.pending_duty_events().await?;
        for summary in self.app.parked_entries().await? {
            let owed = || {
                duties.iter().any(|duty| {
                    let ours = |owner: &String| owner == crate::protocol::BACKUP_NAME;
                    duty.owners.iter().any(ours)
                        && matches!(
                            &duty.event,
                            AppEvent::Parked { stored_id, .. }
                            | AppEvent::EffectRefused { stored_id, .. }
                            | AppEvent::EffectUncertain { stored_id, .. }
                                if *stored_id == summary.stored_id
                        )
                })
            };
            if !summary.readable || !(summary.reason.tried_again() || owed()) {
                continue;
            }
            let Some(entry) = self.app.parked_entry(summary.stored_id).await? else {
                continue;
            };
            let other_kind = |message: &pubky_dispatch_core::message::Message| {
                message.kind != Kind::PaymentRequest.as_str()
            };
            if entry.sender != *counterparty || entry.message.as_ref().is_some_and(other_kind) {
                continue;
            }
            // One that fails the message's own checks is dropped by them, never applied.
            let Some(stored) = parked_message(&entry, &own) else {
                continue;
            };
            if self.place_of(&stored).await?.is_none() {
                continue;
            }
            let msg_id = &stored.message().msg_id;
            let placed = notes.iter().any(|(_, bound)| bound.note.msg_id == *msg_id);
            let given_up = self
                .kept_notice(&key::message_notice(counterparty, msg_id))
                .await?
                .is_some_and(|notice| notice.keeps_processed());
            let left_out = self
                .local_get::<bool>(&key::left_out(counterparty, msg_id))
                .await?
                .is_some();
            if !placed && !given_up && !left_out {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether what `stop`, a payee's cancellation or a counterparty's `allowance_end`, names is
    /// stopped already as every payment reads it: by the record this app holds, or by a stop it
    /// keeps for the record (Paykit spec 8.1, 8.3). True as well for a cancellation that stops
    /// no payment of this identity, whatever becomes of it: a payer's, of a request this
    /// identity sent, or one from an app that can't cancel the request held (Paykit spec 3.4);
    /// for an `allowance_end` at an app without `paykit_allowance`, which pays under none, or
    /// of another proposal than the Allowance held has (Paykit wire 4.16);
    /// and for one past its 30 days of a request the payer's records don't hold, whose kept
    /// stop has gone as any does by then ([`Paykit::place_kept_cancellations`]).
    async fn keeps_stop_of(&mut self, stop: &StoredMessage) -> Result<bool> {
        if let Some(id) = crate::allowances::named_allowance(stop.body()) {
            if !self.holds("paykit_allowance") {
                return Ok(true);
            }
            let target = crate::allowances::allowance_target(&stop.sender(), id);
            let record = self.app.record_key(&target)?;
            if Box::pin(self.stopped_as(&record)).await?.is_some()
                || Box::pin(self.allowance_stopped(&record)).await?
            {
                return Ok(true);
            }
            let held = Box::pin(self.held_allowance(&record)).await?;
            return Ok(
                held.is_some_and(|held| stop.message().refs.first() != Some(&held.proposal.hash()))
            );
        }
        if !crate::requests::payee_cancels(stop) {
            return Ok(true);
        }
        let Some(request) = named_request(stop) else {
            return Ok(false);
        };
        let target = ActivityTarget::payer(natural_key::request_record(&stop.sender(), &request));
        let record = self.held_activity(&target).await?;
        if record.as_ref().is_some_and(crate::requests::cancelled)
            || !crate::requests::stop_applies(stop, record.as_ref())
        {
            return Ok(true);
        }
        let sale = ActivityTarget::payee(
            natural_key::request_record(&self.identity(), &request),
            stop.body().label(),
        );
        if self.holds_request(&sale).await? {
            return Ok(true);
        }
        let named = RequestRef {
            payee: stop.sender(),
            request_hash: request,
        };
        let past = |at| past_window(at, self.service_time());
        if stop.accepted_at().is_some_and(past) && self.request_gone(&named).await? {
            return Ok(true);
        }
        let kept = self.kept_stop_copies(&target).await?;
        Ok(kept
            .values()
            .any(|(_, kept)| crate::requests::stop_applies(kept, record.as_ref())))
    }

    /// The note kept at `key`, read whole and bound to it ([`StoredNote::bound`]).
    async fn stored_note(&self, key: &str) -> Result<Option<StoredNote>> {
        self.local_get::<StoredNote>(key).await
    }

    /// The requests received whose record write the Dispatch refused, kept to write later,
    /// as the payer sees them ([`RequestStatus::Unrecorded`]).
    pub(crate) async fn unrecorded_requests(&self) -> Result<Vec<RequestView>> {
        let mut out = Vec::new();
        for (_, bound) in self.local_scan::<BoundNote>(key::STORED_NOTES).await? {
            if bound.note.placed {
                continue;
            }
            let stored = bound.message;
            let Body::PaymentRequest(request) = stored.body() else {
                continue;
            };
            let target = ActivityTarget::payer(natural_key::request_record(
                &stored.sender(),
                &stored.hash(),
            ));
            out.push(RequestView {
                request: RequestRef {
                    payee: stored.sender(),
                    request_hash: stored.hash(),
                },
                record: self.activity_key(&target)?,
                amount: request.amount.clone(),
                payment_reference: request.payment_reference.as_str().to_owned(),
                label: request.label.as_ref().map(|l| l.as_str().to_owned()),
                proposal_expires_at_ms: request.proposal_expires_at,
                created_at_ms: stored.message().created_at_ms,
                recurring: request.is_recurring(),
                recurrence: request.recurrence,
                destination: request.destination.clone(),
                per_period_endpoints: request.per_period_endpoints,
                acceptance_created_at_ms: None,
                stop_reason: None,
                stopped_by: None,
                payment_deadline: request.payment_deadline,
                accepted_endpoint_identifiers: request
                    .accepted_payment_endpoint_identifiers
                    .clone(),
                conversion: request.conversion.clone(),
                metadata: request.metadata.clone(),
                status: RequestStatus::Unrecorded,
                held: None,
                divergent: false,
                receipt: None,
                allowance: None,
                manual_only: self.came_back_from_block(&stored).await?
                    || self.opens_by_hand(&target, &stored).await?,
                periods: Vec::new(),
            });
        }
        Ok(out)
    }

    /// Take Paykit's duty events about stored entries the client hasn't had acknowledged,
    /// from `events`, each at its first sight (module docs, "Taken at first sight");
    /// acknowledge each one taken, by itself, so one left to the host holds back none of
    /// them; drop the marks of events acknowledged. Only Paykit's own local state is
    /// written: the kept messages are written into their records by
    /// [`Paykit::place_stored`].
    pub(crate) async fn take_stored_events(&mut self, events: &[AppEvent]) -> Result<()> {
        let mut listed = std::collections::BTreeSet::new();
        let mut acknowledged = Vec::new();
        let mut asks_read = false;
        for event in events {
            if !self.app.event_is_for(event, crate::protocol::BACKUP_NAME) {
                continue;
            }
            let Some(id) = event.id() else {
                continue;
            };
            // A message dropped while it waited for admission counts with the replies dropped
            // for the bounds, whose sender is asked to send them again, in the commit that
            // acknowledges its event (Paykit spec 8.1, "Waiting for admission"; 9). While the
            // loss that the bound on marks makes of it can't be kept, the event stays for a
            // later receive.
            if let AppEvent::StoredEntryDropped {
                sender,
                accepted_at_ms,
                waiting: pubky_dispatch_client::app::WaitingReason::Admission,
                ..
            } = event
            {
                if let Some(writes) = self
                    .count_dropped_reply(*sender, *accepted_at_ms, &mut asks_read)
                    .await?
                {
                    self.ack_taken(id, &writes).await?;
                }
                continue;
            }
            let mark = key::taken(&id);
            let taken = match self.local_get::<bool>(&mark).await? {
                Some(_) => true,
                None => self.take_stored_event(event, &mark).await?,
            };
            listed.insert(mark);
            if taken {
                acknowledged.push(id);
            }
        }
        for id in acknowledged {
            self.ack_taken(id, &[]).await?;
        }
        let mut gone = Tx::default();
        for (rest, _) in self.local_scan::<bool>(key::TAKEN).await? {
            let mark = format!("{}{rest}", key::TAKEN);
            if !listed.contains(&mark) {
                gone.delete(&mark);
            }
        }
        self.local_commit(gone).await
    }

    /// Acknowledge for Paykit the duty event `id`, which it took, by itself, with the `writes`
    /// that keep what it says, if it kept none before, in the same commit (Dispatch spec 8.2).
    /// One acknowledged already, as by a commit whose outcome was unknown, is no longer owed
    /// to Paykit, and nothing is left to do; one still owed that the client refuses to
    /// acknowledge is the call's error.
    pub(crate) async fn ack_taken(
        &mut self,
        id: pubky_dispatch_client::app::EventId,
        writes: &[LocalWrite],
    ) -> Result<()> {
        match self
            .app
            .ack_event_with(crate::protocol::BACKUP_NAME, id, writes)
            .await
        {
            Ok(()) => Ok(()),
            Err(AppError::Refused(ClientRefusal::Usage(_)))
                if !self.app.pending_duty_events().await?.iter().any(|duty| {
                    duty.event.id() == Some(id)
                        && duty
                            .owners
                            .iter()
                            .any(|owner| owner == crate::protocol::BACKUP_NAME)
                }) =>
            {
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Take now the client's report of the first delivery of `msg_id` ending, undelivered
    /// or unknown, as the next receive would ([`Paykit::take_stored_events`]). A host can
    /// change or withdraw its list again after native delivery finished and before its next
    /// receive: the previous issue's outcome is recorded while its ID still identifies that
    /// recipient's reservation. A stop ended past its 30 days tells the host at once. Its
    /// duty is acknowledged at the next receive, as any Paykit takes. Once taken, whether no
    /// try of the message can have reached its recipient's Dispatch.
    pub(crate) async fn take_delivery_duty(&mut self, msg_id: &str) -> Result<Option<bool>> {
        for duty in self.app.pending_duty_events().await? {
            let Some((ended, undelivered)) = crate::send_holds::first_delivery_end(&duty.event)
            else {
                continue;
            };
            if ended == msg_id
                && duty
                    .owners
                    .iter()
                    .any(|owner| owner == crate::protocol::BACKUP_NAME)
            {
                let id = duty.event.id().ok_or_else(PaykitError::corrupt)?;
                let taken = self
                    .take_stored_event(&duty.event, &key::taken(&id))
                    .await?;
                return Ok(taken.then_some(undelivered));
            }
        }
        Ok(None)
    }

    /// Keep what a duty event about a stored entry says, with its mark `mark`, in one
    /// commit (module docs). Whether it was taken: `false` for an event of another kind, or
    /// one whose message can't be kept, which stays for the host.
    async fn take_stored_event(&mut self, event: &AppEvent, mark: &str) -> Result<bool> {
        let mut tx = Tx::default();
        let mut shown = true;
        let taken = match event {
            AppEvent::MessagesHeldAtRestore { .. } => {
                let owed = self
                    .local_get::<crate::restore_held::HeldPass>(key::HELD_MESSAGES_OWED)
                    .await?
                    .unwrap_or(crate::restore_held::HeldPass::HeldOnly);
                tx.put(key::HELD_MESSAGES_OWED, &owed)?;
                true
            }
            AppEvent::Parked {
                stored_id, reason, ..
            } if !matches!(reason, ParkReason::Released | ParkReason::AwaitingAdmission) => {
                self.note_stored(*stored_id, &mut tx).await?
            }
            AppEvent::EffectRefused { stored_id, .. }
            | AppEvent::EffectUncertain { stored_id, .. } => {
                self.note_stored(*stored_id, &mut tx).await?
            }
            AppEvent::ReleasedDuplicate { sender, msg_id, .. } => {
                tx.delete(&key::stored_note(sender, msg_id))
                    .delete(&key::left_out(sender, msg_id));
                true
            }
            // A copy dropped while it waited for a scope key. Its sender is asked
            // again once the app holds the key, and the host is told once, by the copy that
            // names the message, even while the copy of the records may lack its record.
            AppEvent::StoredEntryDropped {
                sender,
                accepted_at_ms,
                waiting: pubky_dispatch_client::app::WaitingReason::Key { data_epoch },
                message,
                ..
            } => {
                self.count_key_wait(&mut tx, *sender, *accepted_at_ms, *data_epoch)
                    .await?;
                self.give_up_key_wait(&mut tx, *sender, &message.msg_id)
                    .await?;
                true
            }
            AppEvent::StoredEntryDropped {
                sender,
                accepted_at_ms,
                waiting: pubky_dispatch_client::app::WaitingReason::Sender,
                ..
            } => {
                self.count_dropped_unverified(&mut tx, *sender, *accepted_at_ms)
                    .await?;
                true
            }
            // A record a view showed divergent pauses (`divergent.rs`): its mark is its own
            // commit, before this event's, and taking the event again changes nothing.
            AppEvent::RecordDivergent {
                key: record, id, ..
            } => {
                Box::pin(self.take_divergent_event(record, id)).await?;
                true
            }
            // The Dispatch owns the member and its expiry policy, including any pending
            // edit. Normal record upkeep runs after this receive completes.
            AppEvent::MemberChanged { protocol, .. }
                if protocol == paykit_lib::app_record::PROTOCOL_NAME =>
            {
                true
            }
            AppEvent::MessageUndelivered {
                msg_id,
                resend: false,
                ..
            } if self
                .take_list_delivery(&mut tx, msg_id, FirstDelivery::Undelivered)
                .await? =>
            {
                true
            }
            AppEvent::DeliveryUnknown { msg_id, .. }
                if self
                    .take_list_delivery(&mut tx, msg_id, FirstDelivery::Unknown)
                    .await? =>
            {
                true
            }
            _ if self.ends_untold(event).await? => {
                shown = false;
                true
            }
            // A `resend_request` given up settles its delivery evidence in the same commit,
            // so an overlapping recovery request may go (Paykit spec 7.2).
            _ if self.take_expired_stop(&mut tx, event).await? => {
                self.take_reply_ask_duty(&mut tx, event).await?;
                true
            }
            _ => self.take_reply_ask_duty(&mut tx, event).await?,
        };
        if taken {
            tx.put(mark, &shown)?;
            self.local_commit(tx).await?;
        }
        Ok(taken)
    }

    /// Keep, in `tx`, the message of the entry stored at `stored_id` to write it later, and
    /// a list's hold. Whether it is kept, or was already: `false` for an entry gone, one that
    /// doesn't read as a message that verifies for this app, and a kind no record of this
    /// app's holds.
    ///
    /// A message given up stays given up (Paykit spec 8.1): its record write has ended and
    /// the message stays processed. An entry the client tells of again with its notice kept,
    /// as a restore does with the parked entry it carries, only gives the notice the entry's
    /// handle, which its acknowledgement forgets: no note is kept, so nothing writes it.
    async fn note_stored(&mut self, stored_id: u64, tx: &mut Tx) -> Result<bool> {
        let own = self.identity();
        let Some(entry) = self.app.parked_entry(stored_id).await? else {
            return Ok(false);
        };
        let Some(stored) = parked_message(&entry, &own) else {
            return Ok(false);
        };
        let notice_key = key::message_notice(&entry.sender, &stored.message().msg_id);
        // One the client dropped while it waited for a key was never processed: a copy sent
        // again is a new message, kept as any other.
        if let Some(mut given_up) = self
            .kept_notice(&notice_key)
            .await?
            .filter(KeptNotice::keeps_processed)
        {
            let handle = StoredHandle {
                stored_id,
                hash: stored.hash(),
            };
            // A notice raised with no entry stored names its origin instead; once the
            // client stores the entry, the handle replaces it: a notice names one or the
            // other, never both.
            if given_up.stored.as_ref() != Some(&handle) || given_up.origin.is_some() {
                given_up.stored = Some(handle);
                given_up.origin = None;
                tx.put(&notice_key, &given_up)?;
            }
            return Ok(true);
        }
        let note_key = key::stored_note(&entry.sender, &stored.message().msg_id);
        if self.stored_note(&note_key).await?.is_some() {
            return Ok(true);
        }
        // A request the limit left out, told of again, as a restore does with the entry its
        // backup carried before the entry was forgotten: its note is kept placed, so the
        // entry is forgotten and the request never judged again (Paykit spec 8.1).
        let left_out = self
            .local_get::<bool>(&key::left_out(&entry.sender, &stored.message().msg_id))
            .await?
            .is_some();
        match self.place_of(&stored).await? {
            None => return Ok(false),
            // Held as a list whose record doesn't read is held at its first read, and its
            // sender noted with the hold, as there.
            Some(Place::List(hold)) => {
                if let Some((held, kept)) = hold {
                    tx.put(&held, &kept)?;
                }
                let (peer, at) = crate::receive::peer_note(&entry.sender, &stored);
                tx.put(&peer, &at)?;
            }
            Some(
                Place::Record { .. }
                | Place::Allowance
                | Place::Stop
                | Place::AwaitsRequest(_)
                | Place::Taken
                | Place::Credited(_)
                | Place::AwaitsWrite
                | Place::Undecided,
            ) => {}
        }
        let position = pubky_dispatch_client::app::FeedPosition {
            generation: entry.generation,
            seq: entry.seq,
        };
        if let Some((held, kept)) = self.stop_to_keep(&stored, position).await? {
            tx.put(&held, &kept)?;
        }
        let note = StoredNote {
            stored_id,
            hash: stored.hash(),
            sender: entry.sender,
            msg_id: stored.message().msg_id.clone(),
            message: if matches!(
                stored.body(),
                Body::AllowanceProposal(_)
                    | Body::AllowanceAcceptance(_)
                    | Body::AllowanceRejection(_)
            ) {
                KeptMessage::taken_at(&stored, position)
            } else {
                KeptMessage::taken(&stored, entry.seq)
            },
            placed: left_out,
        };
        tx.put(&note_key, &note)?;
        Ok(true)
    }

    /// Whether the stored note `bound`, not placed yet, may go into one of `records`, of
    /// `kind` (Paykit spec 7.2: a held decision waits for it). Its place is one of them; or
    /// an Allowance's or its proposal's at one of them; or, for activity records, not
    /// decided yet (`place_of` gives an undecided place only to a request's messages, so
    /// never to an Allowance's record); or a cancellation kept as a stop, or that this app
    /// doesn't place, matched by the request it names to the payer's record.
    pub(crate) async fn unplaced_note_in(
        &self,
        bound: &BoundNote,
        records: &[[u8; 32]],
        kind: crate::restore_held::Records,
    ) -> Result<bool> {
        use crate::restore_held::Records;
        if bound.note.placed {
            return Ok(false);
        }
        let sender = bound.message.sender();
        Ok(match self.place_of(&bound.message).await? {
            Some(Place::Record { target, .. }) => records.contains(&self.activity_key(&target)?),
            Some(Place::AwaitsRequest(_) | Place::AwaitsWrite | Place::Undecided) => {
                kind == Records::Activity
            }
            Some(Place::List(_) | Place::Taken | Place::Credited(_)) => false,
            Some(Place::Allowance | Place::Stop) | None => {
                let message = &bound.message;
                match (message.body(), message.message().refs.first()) {
                    (Body::PaymentRequestCancellation(_), Some(request)) => {
                        let payer =
                            ActivityTarget::payer(natural_key::request_record(&sender, request));
                        kind == Records::Activity && records.contains(&self.activity_key(&payer)?)
                    }
                    (body, _) => {
                        let Some(id) = crate::allowances::named_allowance(body) else {
                            return Ok(false);
                        };
                        let mut named = false;
                        for collection in [Collection::Allowances, Collection::AllowanceProposals] {
                            let target =
                                crate::allowances::allowance_record_target(collection, &sender, id);
                            named |= records.contains(&self.app.record_key(&target)?);
                        }
                        named
                    }
                }
            }
        })
    }

    /// The stop to keep of `stored`, read at `position`: its key and copy, as the receive step
    /// keeps them, or `None` for a message that stops nothing here and for one kept already.
    /// Kept whether or not the app holds the record it names, and without the spam rule and
    /// the bounds of a stop for a record not held, which the receive step gates: a stop only
    /// refuses payments, goes with its 30 days like any of those, and counts at the next stop
    /// received ([`crate::receive::make_room_for_stop`]).
    async fn stop_to_keep(
        &self,
        stored: &StoredMessage,
        position: pubky_dispatch_client::app::FeedPosition,
    ) -> Result<Option<(String, KeptMessage)>> {
        let at = match (stored.body(), stored.message().refs.first()) {
            (Body::PaymentRequestCancellation(_), Some(request))
                if self.cancels(stored, request).await?.of_payee =>
            {
                let payer =
                    ActivityTarget::payer(natural_key::request_record(&stored.sender(), request));
                key::kept_cancellation(
                    &self.activity_key(&payer)?,
                    &stored.cert().hash(),
                    position.generation,
                )
            }
            (Body::AllowanceEnd(end), _) if self.holds("paykit_allowance") => {
                let target =
                    crate::allowances::allowance_target(&stored.sender(), &end.allowance_id);
                key::allowance_end(&self.app.record_key(&target)?, &stored.message().msg_id)
            }
            _ => return Ok(None),
        };
        // Of two cancellations one certificate signed, the one its inbox accepted first stays.
        let kept = KeptMessage::taken_at(stored, position);
        let earlier = match self.local_get::<KeptMessage>(&at).await? {
            Some(held) => held.order()? <= kept.order()?,
            None => false,
        };
        Ok((!earlier).then_some((at, kept)))
    }

    /// Keep the stop of `stored`, whose entry `note` names, unless it is kept already.
    async fn keep_stop_of_entry(
        &mut self,
        note: &StoredNote,
        stored: &StoredMessage,
    ) -> Result<()> {
        let Some(entry) = self.app.parked_entry(note.stored_id).await? else {
            return Ok(());
        };
        let position = pubky_dispatch_client::app::FeedPosition {
            generation: entry.generation,
            seq: entry.seq,
        };
        if let Some((held, kept)) = self.stop_to_keep(stored, position).await? {
            self.local_put(&held, &kept).await?;
        }
        Ok(())
    }

    /// What `stored`, a cancellation naming `request`, cancels here, as the receive step
    /// decides it (Paykit spec 3.3, 3.4): a cancellation that may be of either side is of the
    /// one whose record holds the request, the payer's first, and of both while neither does.
    async fn cancels(&self, stored: &StoredMessage, request: &[u8; 32]) -> Result<Cancels> {
        let label = stored.body().label();
        let mut cancels = Cancels {
            of_payee: self.holds("paykit_pay") && crate::requests::payee_cancels(stored),
            of_payer: crate::protocol::writes_payee_label(&self.scopes(), label)
                && paykit_lib::kinds::may_send(
                    Kind::PaymentRequestCancellation,
                    paykit_lib::kinds::Side::Payer,
                    stored.cert().scopes(),
                    label,
                ),
        };
        if cancels.of_payee && cancels.of_payer {
            let bought = natural_key::request_record(&stored.sender(), request);
            let sold = natural_key::request_record(&self.identity(), request);
            if self.holds_request(&ActivityTarget::payer(bought)).await? {
                cancels.of_payer = false;
            } else if self
                .holds_request(&ActivityTarget::payee(sold, label))
                .await?
            {
                cancels.of_payee = false;
            }
        }
        Ok(cancels)
    }

    /// Whether the record this app holds at `target` holds its signed request.
    async fn holds_request(&self, target: &ActivityTarget) -> Result<bool> {
        let held = self.held_activity(target).await?;
        Ok(held
            .as_ref()
            .and_then(crate::requests::request_of)
            .is_some())
    }

    /// Where `stored` goes for this app: a request into the payer's request record; a
    /// payer's reply into the payee's record of the request it names, under its label; a
    /// proof of a payment without a request into the payee's record of its settlement,
    /// which it opens only once it may (`Paykit::may_open`, Paykit spec 8.4); a receipt into the payer's record; a list held
    /// over its record, unless a list as new is held; a stop nowhere more, once it is kept
    /// ([`Paykit::stop_to_keep`]). `None` for a kind no record of this
    /// app's holds, or one its scopes don't write.
    async fn place_of(&self, stored: &StoredMessage) -> Result<Option<Place>> {
        let own = self.identity();
        let sender = stored.sender();
        let scopes = self.scopes();
        let pay = self.holds("paykit_pay");
        let first = stored.message().refs.first().copied();
        let record = |target, role, creates| {
            Some(Place::Record {
                target,
                role,
                creates,
            })
        };
        Ok(match stored.body() {
            Body::PaymentRequest(_) if pay => record(
                ActivityTarget::payer(natural_key::request_record(&sender, &stored.hash())),
                Role::Request,
                true,
            ),
            Body::PaymentProof(proof)
                if first.is_none() && crate::protocol::writes_payee_label(&scopes, None) =>
            {
                // Who paid is decided first, as in the receive step: a method that doesn't
                // declare that it states who paid leaves the payer unknown, and the entry is
                // taken with no effect, so it goes with no notice, before the method is asked
                // anything (Paykit spec 8.4, "Who paid").
                if !self.states_payer(&proof.payment_endpoint_identifier) {
                    return Ok(Some(Place::Taken));
                }
                // The receive's one answer for this proof, which the judgement of its opening
                // reads too (`Paykit::settlement_answer_of`).
                let settlement = match self.settlement_answer_of(
                    stored,
                    &proof.payment_endpoint_identifier,
                    &proof.proof,
                ) {
                    crate::rail::Settled::Named(id) => id,
                    // The method can't say now: kept, asked again after each later receive,
                    // and given up at its 30 days (Paykit spec 8.4, "Opened once verified").
                    crate::rail::Settled::NotNow => return Ok(Some(Place::AwaitsWrite)),
                    // A proof that names no settlement keeps nothing: taken with no effect, so
                    // its entry goes with no notice (Paykit spec 8.4, "Opened once verified").
                    crate::rail::Settled::NoSettlement => return Ok(Some(Place::Taken)),
                };
                record(
                    ActivityTarget::payment_received(
                        &proof.payment_endpoint_identifier,
                        settlement,
                    ),
                    Role::Proof,
                    true,
                )
            }
            Body::PaymentRequestCancellation(_) => {
                let Some(request) = first else {
                    return Ok(None);
                };
                let cancels = self.cancels(stored, &request).await?;
                let sale = if cancels.of_payer {
                    Box::pin(self.period_place(stored, &request)).await?
                } else {
                    None
                };
                sale.or(cancels.of_payee.then_some(Place::Stop))
            }
            Body::PaymentRequestAcceptance(_)
            | Body::PaymentRequestRejection(_)
            | Body::PaymentProof(_) => {
                let label = stored.body().label().cloned();
                match first {
                    Some(request)
                        if crate::protocol::writes_payee_label(&scopes, label.as_ref()) =>
                    {
                        // The period's place goes on the heap, as `receive`'s steps do: it
                        // nests deep.
                        Box::pin(self.period_place(stored, &request)).await?
                    }
                    _ => None,
                }
            }
            Body::PaymentPeriodDetails(_) if pay => match first {
                Some(request) => Box::pin(self.period_place(stored, &request)).await?,
                None => None,
            },
            Body::PaymentReceipt(receipt) if pay => record(
                crate::receive::receipt_target(stored, &own, &receipt.attempt_id),
                Role::Receipt,
                false,
            ),
            Body::PrivatePaymentList(_) if pay => {
                let target = list_target(&sender, &stored.message().from.app_id);
                let held = key::held_list(&self.app.record_key(&target)?);
                let newer = match self.local_get::<KeptMessage>(&held).await? {
                    None => true,
                    Some(kept) => {
                        crate::receive::list_version(&kept.stored(&own)?)
                            < crate::receive::list_version(stored)
                    }
                };
                Some(Place::List(newer.then(|| (held, KeptMessage::of(stored)))))
            }
            Body::AllowanceProposal(_)
            | Body::AllowanceAcceptance(_)
            | Body::AllowanceRejection(_)
                if self.holds("paykit_allowance") =>
            {
                Some(Place::Allowance)
            }
            Body::AllowanceEnd(_) if self.holds("paykit_allowance") => Some(Place::Stop),
            // An app without the scope, such as one renewed without it, keeps no Allowance
            // the end could stop, and the receive step does nothing with one either.
            Body::AllowanceEnd(_) => Some(Place::Taken),
            _ => None,
        })
    }

    /// Where `stored`, a payer's reply or a payee's period details naming `request`, goes: a
    /// Billing Period's into its period record, once the request record is held to check the
    /// period against, else into the request record ([`Paykit::period_destination`]); `None`
    /// for a period that isn't the request's (Paykit wire 4.4, 5.3).
    async fn period_place(
        &self,
        stored: &StoredMessage,
        request: &[u8; 32],
    ) -> Result<Option<Place>> {
        let own = self.identity();
        let target = crate::receive::kept_request_target(&own, stored, request);
        let periodic = matches!(stored.body(), Body::PaymentPeriodDetails(_))
            || stored.body().billing_period().is_some();
        let role = Role::of(stored.body()).unwrap_or(Role::Response);
        if self
            .activity_base_changed(&self.activity_key(&target)?)
            .await?
        {
            return Ok(Some(Place::AwaitsWrite));
        }
        let Some(record) = self.held_activity(&target).await? else {
            return Ok(Some(if periodic {
                Place::AwaitsRequest(record_side(&target))
            } else {
                Place::Record {
                    target,
                    role,
                    creates: false,
                }
            }));
        };
        Ok(
            match self
                .period_destination(&target, &record, stored, request)
                .await?
            {
                PeriodPlace::Record { into, creates } => Some(Place::Record {
                    target: into,
                    role,
                    creates,
                }),
                PeriodPlace::Invalid => None,
                PeriodPlace::Taken => Some(Place::Taken),
                PeriodPlace::Credited(period) => Some(Place::Credited(period)),
                PeriodPlace::AwaitsWrite => Some(Place::AwaitsWrite),
                PeriodPlace::Undecided => Some(Place::Undecided),
            },
        )
    }

    /// Where `stored`, a message naming `request`, goes now that `record`, the request record
    /// at `target`, is held: the one rule of the later writes, a stored entry's and a message
    /// kept before its record (`pr/`), as the receive step decides it. A message from anyone
    /// but the record's counterparty is [`PeriodPlace::Invalid`]. The period it names
    /// is checked against the request ([`crate::receive::period_or_request`]); details go
    /// only where the payer stores them ([`crate::periods::stores_details`]), and are taken
    /// with no effect only once the copy of the payer's records lacks none; a proof naming
    /// details the period record doesn't hold waits for them
    /// ([`crate::receive::awaits_named_details`]).
    pub(crate) async fn period_destination(
        &self,
        target: &ActivityTarget,
        record: &ActivityRecord,
        stored: &StoredMessage,
        request: &[u8; 32],
    ) -> Result<PeriodPlace> {
        // Only the record's counterparty writes into it or its period records: a message from
        // anyone else is no update of this activity, and goes nowhere.
        if record.counterparty != stored.sender() {
            return Ok(PeriodPlace::Invalid);
        }
        let own = self.identity();
        let Some(into) = crate::receive::period_or_request(&own, target, record, stored, request)
        else {
            return Ok(PeriodPlace::Invalid);
        };
        if self
            .activity_base_changed(&self.activity_key(&into)?)
            .await?
        {
            return Ok(PeriodPlace::AwaitsWrite);
        }
        // Over the request record or the period record seen divergent and not confirmed,
        // whose upload may hold a stop or other details, a write that adds no stop waits for
        // the user's confirmation, nothing decided on the writes held, the period's window
        // included (Paykit spec 6). The order among the messages kept over a record is
        // `place_note`'s (`Paykit::divergent_write_waits`).
        if !crate::divergent::adds_stop(stored) {
            for over in [target, &into] {
                if Box::pin(self.pause_seen(&self.activity_key(over)?))
                    .await?
                    .write_waits()
                {
                    return Ok(PeriodPlace::AwaitsWrite);
                }
            }
        }
        if matches!(stored.body(), Body::PaymentPeriodDetails(_)) {
            let stopped = self.kept_stop(target).await?;
            let period = self.held_activity(&into).await?;
            match crate::periods::stores_details(
                record,
                period.as_ref(),
                stored,
                self.service_time(),
                stopped,
            ) {
                Ok(crate::periods::Window::Takes) => {}
                Ok(crate::periods::Window::Closed) => {
                    return Ok(if self.side_unlisted(record_side(target)).await? {
                        PeriodPlace::Undecided
                    } else {
                        PeriodPlace::Taken
                    });
                }
                Ok(crate::periods::Window::NoTime) => return Ok(PeriodPlace::Undecided),
                // A payment deadline past 64 bits: no attempt on the period can be made.
                Err(_) => return Ok(PeriodPlace::Invalid),
            }
        }
        if into != *target {
            let payee = into.side.side() == paykit_lib::records::ActivitySide::Payee;
            if payee && self.noted_and_not_here(record, &into, stored).await? {
                return Ok(PeriodPlace::Credited(into));
            }
            let period = self.held_activity(&into).await?;
            if crate::receive::awaits_named_details(period.as_ref(), into.side.side(), stored) {
                return Ok(PeriodPlace::AwaitsWrite);
            }
            // The period may have been credited under a record that was moved: its proof waits,
            // and never opens another (Paykit spec 6.1, "Not here").
            if period.is_none()
                && payee
                && self
                    .period_may_be_moved(target, &into, stored, record.request.as_ref())
                    .await?
            {
                return Ok(PeriodPlace::AwaitsWrite);
            }
        }
        Ok(PeriodPlace::Record {
            creates: into != *target,
            into,
        })
    }

    /// Whether a stored entry's message can be judged now: not while the note its request's record
    /// may hold can't be read ([`Paykit::request_to_judge_by`]).
    async fn judges_by_the_note(&mut self, stored: &StoredMessage) -> Result<bool> {
        let (Body::PaymentProof(_) | Body::PaymentPeriodDetails(_), Some(request)) =
            (stored.body(), stored.message().refs.first().copied())
        else {
            return Ok(true);
        };
        let parent = crate::receive::kept_request_target(&self.identity(), stored, &request);
        let Some(record) = self.held_activity(&parent).await? else {
            return Ok(true);
        };
        let judged = self.request_to_judge_by(&parent, record, stored, &request);
        Ok(judged.await?.is_some())
    }

    /// Write every kept message whose record can take it now, each as a later write of the
    /// app's own, built on the version held; then forget the stored entry of each one in
    /// place, and drop its note. A write that fails now is tried again at the next receive;
    /// a message not written within [`crate::KEPT_MESSAGE_MS`] of its acceptance, on the
    /// highest service time verified, is given up, its entry left stored for the host. The
    /// messages are taken in the order their inbox accepted them, by acceptance time and
    /// then by the feed `seq` their entries were read at, as the kept replies are, never in
    /// the order of their `msg_id`s nor of their entries' local IDs.
    pub(crate) async fn place_stored(
        &mut self,
        pending_read: Option<&pubky_dispatch_client::app::ReceiveReport>,
    ) -> Result<()> {
        // Every note in the order its inbox accepted its message, never in the order of the
        // keys, which end in a `msg_id` its sender chooses: by acceptance time, then by the
        // feed `seq` its entry was read at (`records::KeptOrder`, Paykit spec 8.1), the
        // token the kept replies carry too. Each is read bound to its key first.
        let mut notes = Vec::new();
        for (rest, BoundNote { note, message }) in self.local_scan(key::STORED_NOTES).await? {
            let note_key = format!("{}{rest}", key::STORED_NOTES);
            notes.push((note.message.order()?, note_key, note, message));
        }
        notes.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let requests = notes.iter().any(|(_, _, note, stored)| {
            !note.placed && matches!(stored.body(), Body::PaymentRequest(_))
        });
        let proofs = notes.iter().any(|(_, _, note, stored)| {
            !note.placed
                && matches!(stored.body(), Body::PaymentProof(_))
                && stored.message().refs.is_empty()
        });
        // A stored request reads the lists now even after a read that stopped, so it is
        // judged in this receive; a proof without a request waits for the next receive's
        // read then (`Paykit::read_lists_if_behind`).
        if requests {
            self.read_lists_if_behind_now().await?;
        } else {
            self.read_lists_if_behind(proofs).await?;
        }
        for (order, note_key, _, stored) in notes {
            // The note as it is now, not as the scan read it: one may have been ended since,
            // where the method's answer that keeps nothing of its proof was learnt, gone or
            // marked placed with its entry still to forget ([`Paykit::end_stored_note`]). A
            // note marked placed is ended again, never placed a second time.
            let Some(note) = self.local_get::<StoredNote>(&note_key).await? else {
                continue;
            };
            if !note.placed {
                // A kept message carries its entry's acceptance time; one without it is a
                // corrupt store, never a message past its window.
                let accepted_at = stored.accepted_at().ok_or_else(PaykitError::corrupt)?;
                // Nothing is kept of a proof whose method doesn't state who paid (Paykit spec
                // 8.4, "Who paid").
                if self.undeclared(&note_key, &stored).await? {
                    continue;
                }
                // The files say what one about a record that moved does (Paykit spec 6.1, "A late
                // message or payment"), where the note of its request's record doesn't.
                let own = self.identity();
                let done = match late_target(&own, &stored) {
                    Some(into) => on_heap(|| self.take_late(&stored, &into)).await?,
                    None => false,
                };
                let place = if done {
                    // It counts as one whose record is here does ([`Place::Credited`], below).
                    if let Some(tx) = self.count_stored_reply(&note_key, &note, &stored).await? {
                        self.local_commit(tx).await?;
                    }
                    Some(Place::Taken)
                } else if on_heap(|| self.judges_by_the_note(&stored)).await? {
                    self.place_of(&stored).await?
                } else {
                    Some(Place::Undecided)
                };
                // The entry's step was refused with all its effects, what a proof says of a
                // list included: told now, also while the proof waits. A proof that names no
                // settlement says nothing.
                if matches!(
                    place,
                    Some(Place::Record { .. } | Place::Credited(_) | Place::AwaitsWrite)
                ) {
                    Box::pin(self.note_kept_proof(&stored)).await?;
                }
                let placed = match place {
                    Some(Place::List(hold)) => {
                        if let Some((held, kept)) = hold {
                            self.local_put(&held, &kept).await?;
                        }
                        Placed::Done
                    }
                    // Not kept with its note where the app's certificate then didn't let it
                    // stop anything here: one renewed with a wider scope keeps it now.
                    Some(Place::Stop) => {
                        self.keep_stop_of_entry(&note, &stored).await?;
                        Placed::Done
                    }
                    Some(Place::Allowance) => {
                        Box::pin(self.place_allowance_note(
                            stored.clone(),
                            &note.message,
                            note.stored_id,
                            pending_read,
                        ))
                        .await?
                    }
                    Some(Place::Record {
                        target,
                        role,
                        creates,
                        // An error isn't a refusal: the write wasn't evaluated, so the note stays,
                        // neither counted nor given up, and the receive returns the error.
                    }) => {
                        // A proof of a payment without a request opens its record only once
                        // it may, and nothing is kept of one whose sender the method states
                        // didn't pay (Paykit spec 8.1, "Stored entries"; 8.4, "Who paid").
                        // Judged on the proof itself, not on a second answer of the method,
                        // which may differ from the one that named this target.
                        let creates = if crate::receive::is_unrequested_proof(&stored) {
                            match Box::pin(self.may_open(&stored)).await? {
                                crate::waiting::StoredOpening::Opens => true,
                                crate::waiting::StoredOpening::Waits => false,
                                // Its note and entry went where the answer was learnt
                                // (`Paykit::judge`).
                                crate::waiting::StoredOpening::KeepsNothing => continue,
                            }
                        } else {
                            creates
                        };
                        let tx = self.count_stored_reply(&note_key, &note, &stored).await?;
                        let tx = tx.unwrap_or_default();
                        self.place_note(&target, role, creates, stored.clone(), order, tx)
                            .await?
                    }
                    Some(Place::AwaitsRequest(side)) => {
                        if self.side_unlisted(side).await? {
                            Placed::Waits
                        } else {
                            Placed::Not
                        }
                    }
                    // Taken with no effect, but never while the client keeps a batch of
                    // its write: that batch may still apply (Paykit spec 8.1, "Kept batch").
                    Some(Place::Taken) => {
                        if crate::receive::is_unrequested_proof(&stored)
                            && self.held_write_kept(&stored).await?
                        {
                            Placed::Waits
                        } else {
                            Placed::Done
                        }
                    }
                    // A proof the method can't name now is a message whose record the copy
                    // may lack while the payee's records aren't listed: neither written nor
                    // given up meanwhile (Paykit spec 8.1, "Records not listed yet").
                    Some(Place::AwaitsWrite)
                        if crate::receive::is_unrequested_proof(&stored)
                            && self.side_unlisted(crate::hold::RecordSide::Payee).await? =>
                    {
                        Placed::Waits
                    }
                    Some(Place::AwaitsWrite) => Placed::Not,
                    Some(Place::Credited(period)) => {
                        let taken = self.take_proof_of_noted(&period, &stored);
                        let taken = Box::pin(taken).await?;
                        if taken == Placed::Done {
                            let counted = self.count_stored_reply(&note_key, &note, &stored);
                            if let Some(tx) = counted.await? {
                                self.local_commit(tx).await?;
                            }
                        }
                        taken
                    }
                    // Not decided yet: it waits, never given up meanwhile.
                    Some(Place::Undecided) => Placed::Waits,
                    None => Placed::Not,
                };
                let later = later_write(placed, accepted_at, self.service_time());
                // Never given up while the client still keeps a batch of its write; placed
                // when the client applied one (`Paykit::give_up_stored`).
                if later != LaterWrite::Done
                    && (later != LaterWrite::GiveUp
                        || Box::pin(self.give_up_stored(&note_key, &note, &stored)).await?
                            != Ended::Placed)
                {
                    continue;
                }
            }
            self.end_stored_note(&note_key, note).await?;
        }
        Ok(())
    }

    /// What counts `stored`, the reply of the stored entry whose `note` is at `note_key`, where it
    /// shows that the payer may have lost a cancellation ([`Paykit::count_later_reply`]). The
    /// note is done with in the same commit, so a write that is answered late, or a crash after
    /// it, doesn't count it again. `None` where it shows no such thing.
    async fn count_stored_reply(
        &self,
        note_key: &str,
        note: &StoredNote,
        stored: &StoredMessage,
    ) -> Result<Option<Tx>> {
        let mut tx = Tx::default();
        if !self.count_later_reply(stored, &mut tx).await? {
            return Ok(None);
        }
        let placed = StoredNote {
            placed: true,
            ..note.clone()
        };
        tx.put(note_key, &placed)?;
        Ok(Some(tx))
    }

    /// End the note at `note_key` of an entry that is done: placed, taken with no effect,
    /// or released by the client. The note is marked placed first, so a forget that fails
    /// leaves it to be ended at the next receive; then the client forgets the entry and the
    /// note goes. One function for every caller: a receive's placement, and a call that
    /// learns that the method keeps nothing of the entry's proof ([`Paykit::judge`]; Paykit
    /// spec 8.4, "Who paid"). Local only: nothing shared is written.
    ///
    /// # Errors
    ///
    /// A store failure, or an entry at the note's ID holding another message.
    pub(crate) async fn end_stored_note(
        &mut self,
        note_key: &str,
        mut note: StoredNote,
    ) -> Result<()> {
        if !note.placed {
            note.placed = true;
            self.local_put(note_key, &note).await?;
        }
        // The note's entry, found by its ID and bound to the hash the note keeps: an
        // entry at that ID holding another message is a corrupt store, and nothing is
        // forgotten or dropped. The client forgets by the note's own hash, never the
        // entry's.
        let summary = self
            .app
            .parked_entries()
            .await?
            .into_iter()
            .find(|entry| entry.stored_id == note.stored_id);
        let gone = match summary {
            None => true,
            Some(entry) if entry.hash != note.hash => return Err(PaykitError::corrupt()),
            Some(_) => self
                .app
                .forget_parked(note.stored_id, &note.hash)
                .await
                .is_ok(),
        };
        if gone {
            let mut tx = Tx::default();
            tx.delete(note_key)
                .delete(&key::left_out(&note.sender, &note.msg_id));
            self.local_commit(tx).await?;
        }
        Ok(())
    }

    /// Read the lists once when `waiting`, an item this app judges by the spam rule on its
    /// copy of them is waiting, and that copy is behind the lists
    /// ([`Paykit::lists_copy_behind`]: a deny list gap told since the read the copy is from,
    /// or a read that may have left one untold, `Paykit::mark_lists_behind_if_untold`): a
    /// stored request, or a proof of a payment without a
    /// request, stored or kept. Nothing is judged on such a copy: the deny list, the flagged
    /// senders and the read's time then come from one read. Lists too large for one commit
    /// (`receive::lists_not_kept`), a read that fails, in this operation or before in it, or
    /// a receive whose read stopped early, leave the item waiting for the next receive, given
    /// up at its days (Paykit spec 8.1, "When it is judged"; 8.4; Paykit wire 4.1).
    ///
    /// # Errors
    ///
    /// A store failure or an alarm.
    pub(crate) async fn read_lists_if_behind(&mut self, waiting: bool) -> Result<()> {
        if !waiting || self.read_stopped {
            return Ok(());
        }
        self.read_lists_if_behind_now().await
    }

    /// [`Paykit::read_lists_if_behind`] for an item that waits, after a read that stopped
    /// too: a stored request, which is judged as soon as the lists read (Paykit spec 8.1,
    /// "When it is judged").
    ///
    /// # Errors
    ///
    /// A store failure or an alarm.
    pub(crate) async fn read_lists_if_behind_now(&mut self) -> Result<()> {
        if !self.lists_copy_behind().await? || self.protocol.delivery.has_failed() {
            return Ok(());
        }
        match Box::pin(self.read_lists_now()).await {
            Err(PaykitError::Client(error))
                if matches!(error.unkept(), AppError::Alarm(_) | AppError::Store(_)) =>
            {
                Err(error.into())
            }
            _ => Ok(()),
        }
    }

    /// Drop the left-out marks (`lo/`) that no stored entry stands behind: neither a note nor
    /// a parked entry the client holds for the same message. A backup taken after an entry
    /// was forgotten and before its note and mark went carries the mark alone, which nothing
    /// else removes. A mark whose entry the client still holds stays, so that entry is still
    /// forgotten rather than judged again (Paykit spec 8.1, "When it is judged"). Run once
    /// the restored entries are reconciled ([`Paykit::finish_reconcile`]).
    pub(crate) async fn drop_unbacked_left_out(&mut self) -> Result<()> {
        let marks = self.local_scan::<bool>(key::LEFT_OUT).await?;
        if marks.is_empty() {
            return Ok(());
        }
        let own = self.identity();
        let mut held = std::collections::BTreeSet::new();
        for summary in self.app.parked_entries().await? {
            if let Some(entry) = self.app.parked_entry(summary.stored_id).await? {
                if let Some(stored) = parked_message(&entry, &own) {
                    held.insert(key::left_out(&entry.sender, &stored.message().msg_id));
                }
            }
        }
        let mut tx = Tx::default();
        for (rest, _) in marks {
            let mark = format!("{}{rest}", key::LEFT_OUT);
            let note = format!("{}{rest}", key::STORED_NOTES);
            if !held.contains(&mark) && self.stored_note(&note).await?.is_none() {
                tx.delete(&mark);
            }
        }
        self.local_commit(tx).await
    }

    /// Tell the host, in `tx`, that the message `msg_id` from `sender`, whose entry the client
    /// dropped while it waited for a scope key, is given up ([`NoticeKind::MessageGivenUp`],
    /// from a key wait, with no entry's handle and no request named: the entry is gone). The
    /// notice is raised once: none is raised over one kept already. A `msg_id` that isn't
    /// one a message carries raises none, since no notice could be kept for it.
    async fn give_up_key_wait(&self, tx: &mut Tx, sender: [u8; 32], msg_id: &str) -> Result<()> {
        if pubky_dispatch_core::json::check_uuid_v4(msg_id).is_err() {
            return Ok(());
        }
        let notice = key::message_notice(&sender, msg_id);
        if self.kept_notice(&notice).await?.is_none() {
            let at = self.service_time().unwrap_or(0);
            tx.put(
                &notice,
                &KeptNotice::given_up(
                    sender,
                    msg_id,
                    None,
                    at,
                    crate::notices::GivenUpFrom::Origin(crate::notices::GivenUpOrigin::KeyWait),
                ),
            )?;
        }
        Ok(())
    }

    /// Give up `stored`, a stored entry's message noted at `note_key` (`se/`): the note goes,
    /// and the host is told ([`NoticeKind::MessageGivenUp`], with the entry's handle)
    /// ([`Paykit::end_kept_copy`]). Returns what came of it: one whose batch the client
    /// applied is placed, the caller noting it placed, with nothing told.
    ///
    /// # Errors
    ///
    /// A store failure, or a notice or marker that doesn't read.
    pub(crate) async fn give_up_stored(
        &mut self,
        note_key: &str,
        note: &StoredNote,
        stored: &StoredMessage,
    ) -> Result<Ended> {
        self.end_kept_copy(note_key, stored, KeptEnd::GivenUpStored(note))
            .await
    }

    /// Give up `stored`, a payer's reply kept at `kept_key` (`pr/`): the kept copy goes and
    /// the host is told once ([`NoticeKind::MessageGivenUp`], from a kept reply, with no
    /// entry's handle) ([`Paykit::end_kept_copy`]).
    pub(crate) async fn give_up(&mut self, kept_key: &str, stored: &StoredMessage) -> Result<()> {
        self.end_kept_copy(
            kept_key,
            stored,
            KeptEnd::GivenUp(crate::notices::GivenUpOrigin::KeptReply),
        )
        .await
        .map(|_| ())
    }

    /// The one way a kept copy of a message, a stored entry's note (`se/`), a reply kept
    /// before its record (`pr/`) or a message kept over a divergent record (`dw/`), goes
    /// other than in the commit of its own write: given up at its 30 days, or retired, as
    /// `end` says. Nothing goes while the client still keeps a batch of its write, which may
    /// still land ([`Paykit::held_write_kept`]; Paykit spec 8.1, Stored entries, Kept
    /// batch): the copy stays, to be decided again at the next receive ([`Ended::Waits`]).
    /// One whose batch the client applied is placed, its write in its record: the copy and
    /// the marker go, nothing told ([`Ended::Placed`]); a stored entry's note stays, for its
    /// caller to note it placed. Otherwise the copy goes in one commit with the marker of a
    /// batch the client no longer keeps, and, when given up, with the host's notice, raised
    /// once.
    ///
    /// The raw delete of a kept copy's key is written here and in the commit of the copy's
    /// own write only: a guard test (`test_stored_kept_copies_removed_only_through_the_gate`)
    /// counts every delete of one, so a new way to remove one goes through this function.
    ///
    /// # Errors
    ///
    /// A store failure, or a notice or marker that doesn't read.
    pub(crate) async fn end_kept_copy(
        &mut self,
        kept_key: &str,
        stored: &StoredMessage,
        end: KeptEnd<'_>,
    ) -> Result<Ended> {
        let mut tx = Tx::default();
        match self.held_give_up(stored, &mut tx).await? {
            Some(Ended::Waits) => return Ok(Ended::Waits),
            Some(Ended::Placed) => {
                if !matches!(end, KeptEnd::GivenUpStored(_)) {
                    tx.delete(kept_key);
                }
                self.local_commit(tx).await?;
                return Ok(Ended::Placed);
            }
            // `held_give_up` answers only `Waits` or `Placed` when a batch is held.
            Some(Ended::GivenUp | Ended::Retired) | None => {}
        }
        tx.delete(kept_key);
        for at in held_markers(stored) {
            tx.delete(&at);
        }
        let notice = key::message_notice(&stored.sender(), &stored.message().msg_id);
        match end {
            KeptEnd::Retired => {
                self.local_commit(tx).await?;
                return Ok(Ended::Retired);
            }
            KeptEnd::GivenUp(origin) => {
                if self.kept_notice(&notice).await?.is_none() {
                    let at = self.service_time().unwrap_or(0);
                    tx.put(&notice, &given_up_notice(stored, at, origin))?;
                }
            }
            KeptEnd::GivenUpStored(note) => {
                let notice = key::message_notice(&note.sender, &note.msg_id);
                // The notice keeps the entry's handle, which its acknowledgement forgets; one
                // kept already, as after a restore onto another store, takes the entry's
                // handle here.
                let handle = StoredHandle {
                    stored_id: note.stored_id,
                    hash: note.hash,
                };
                match self.kept_notice(&notice).await? {
                    None => {
                        let at = self.service_time().unwrap_or(0);
                        let given_up = KeptNotice::given_up(
                            note.sender,
                            &note.msg_id,
                            named_request(stored),
                            at,
                            crate::notices::GivenUpFrom::Stored(handle),
                        );
                        tx.put(&notice, &given_up)?;
                    }
                    Some(mut kept) if kept.stored.as_ref() != Some(&handle) => {
                        kept.stored = Some(handle);
                        kept.origin = None;
                        tx.put(&notice, &kept)?;
                    }
                    Some(_) => {}
                }
            }
        }
        self.local_commit(tx).await?;
        Ok(Ended::GivenUp)
    }

    /// Forget every marker of a batch the client no longer keeps, of both families: a kept
    /// message's later write (`hw/`, [`held_write`]) and a receipt's batch that opens a record
    /// with a proof (`ob/`, [`crate::waiting::OpeningBatch`]): applied, dropped, or one it
    /// holds nothing of. A marker goes with its batch's apply, and with a given-up message;
    /// this takes the rest, as of a message written another way, taken or retired while its
    /// batch was dropped, so no marker of a dropped batch keeps its proof outside the bounds
    /// on kept replies ([`crate::receive::opens_record_now`]). It is safe: a marker's batch is
    /// kept by the client in the same call that writes the marker, so a marker whose batch the
    /// client doesn't hold, read in this same pass, is always stale. A marker that doesn't
    /// read goes too: it names no batch. Run at the end of each receive, so the scan is
    /// bounded: no more markers than the batches the client keeps plus the messages ended
    /// since the last receive.
    ///
    /// # Errors
    ///
    /// A store failure, or a kept batch that doesn't read.
    pub(crate) async fn sweep_batch_markers(&mut self) -> Result<()> {
        let mut markers = self.held_write_markers().await?;
        // A marker whose value doesn't read can't name its batch: an opening may be pending,
        // so it stays while the client may keep a receipt batch it could belong to, and goes
        // once it keeps none (`Paykit::receipt_batch_may_be_kept`). It never fails the
        // receive.
        for (marker, opening) in self.opening_batch_markers().await? {
            let batch = match opening {
                Some(opening) => self
                    .local_get::<crate::receipt_delivery::ReceiptBatch>(&opening.at)
                    .await?
                    .map(|batch| batch.id()),
                None => {
                    let proof = match StateKey::parse(marker.as_bytes()) {
                        Some(StateKey::OpeningBatch { sender, msg_id }) => Some((sender, msg_id)),
                        _ => None,
                    };
                    if self
                        .receipt_batch_may_be_kept(proof.as_ref().map(|(s, m)| (s, m.as_str())))
                        .await?
                    {
                        continue;
                    }
                    None
                }
            };
            markers.push((marker, batch));
        }
        let mut gone = Tx::default();
        let mut any = false;
        for (marker, batch_id) in markers {
            let kept = match batch_id {
                Some(batch_id) => matches!(
                    self.app.kept_batch(batch_id).await?,
                    Some(pubky_dispatch_client::app::KeptBatchStatus::Kept { .. })
                ),
                None => false,
            };
            if !kept {
                gone.delete(&marker);
                any = true;
            }
        }
        if any {
            self.local_commit(gone).await?;
        }
        Ok(())
    }

    /// Whether the client still keeps a batch of `stored`'s later write ([`held_write`]),
    /// which may still land: the message is then neither written again, which would keep
    /// another batch behind it, nor given up ([`submitted`]). A marker whose batch the client
    /// applied, dropped or holds nothing of any more goes, and the write is tried as any.
    ///
    /// The client keeps a batch it sent at most
    /// [`pubky_dispatch_client::app::KEPT_BATCH_ANSWER_MS`] after its first send, the service's
    /// 30 days for a batch's proofs less a one-hour margin, then applies or drops it; one never
    /// sent goes at its first answered send, or is dropped at its first-handoff cutoff. So a
    /// message waits on a held batch at most about 30 days after that batch's first send
    /// (Paykit spec 8.1, Stored entries, Kept batch).
    ///
    /// # Errors
    ///
    /// A store failure, or a marker or kept batch that doesn't read.
    pub(crate) async fn held_write_kept(&mut self, stored: &StoredMessage) -> Result<bool> {
        match self.held_write(stored).await? {
            HeldWrite::Kept => Ok(true),
            HeldWrite::Applied => {
                let mut tx = Tx::default();
                for at in held_markers(stored) {
                    tx.delete(&at);
                }
                self.local_commit(tx).await?;
                Ok(false)
            }
            HeldWrite::None => Ok(false),
        }
    }

    /// What the client reports of the batch it kept of `stored`'s later write
    /// ([`held_write`]), in its own terms: still kept, or applied, its operations then
    /// committed as one transaction (Pubky Dispatch spec, Section 10.1, Batches), so the write
    /// is in its record. A marker whose batch the client dropped, or holds no status of any
    /// more, establishes nothing ([`HeldWrite::None`]): it goes, and the record decides as
    /// for a message with no batch kept (Paykit spec 8.1, Stored entries, Kept batch). An
    /// applied batch's marker stays for its caller to drop in the commit that places the
    /// message.
    ///
    /// # Errors
    ///
    /// A store failure, or a later write's marker (`hw/`) or kept batch that doesn't read.
    /// An opening marker (`ob/`) that doesn't read is a hold, never an error.
    async fn held_write(&mut self, stored: &StoredMessage) -> Result<HeldWrite> {
        let marker = held_write(stored);
        let batch_id = match self.local_get::<[u8; 16]>(&marker).await? {
            Some(id) => Some(id),
            None => match self.opening_batch_id(stored).await? {
                OpeningMark::None => None,
                OpeningMark::Batch(id) => Some(id),
                // A marker that doesn't read: an opening may be pending.
                OpeningMark::Pending => return Ok(HeldWrite::Kept),
            },
        };
        let Some(batch_id) = batch_id else {
            return Ok(HeldWrite::None);
        };
        match self.app.kept_batch(batch_id).await? {
            Some(pubky_dispatch_client::app::KeptBatchStatus::Kept { .. }) => Ok(HeldWrite::Kept),
            Some(pubky_dispatch_client::app::KeptBatchStatus::Applied { .. }) => {
                Ok(HeldWrite::Applied)
            }
            // Dropped, whatever the reason (one dropped as uncertain may have been
            // applied), or no status any more: nothing established.
            _ => {
                let mut tx = Tx::default();
                for at in held_markers(stored) {
                    tx.delete(&at);
                }
                self.local_commit(tx).await?;
                Ok(HeldWrite::None)
            }
        }
    }

    /// Bring the kept replies back within both bounds, 64 per sender and 128 in all, when the
    /// pool stands over them: as after a proof of a payment without a request, kept outside
    /// them while a batch was to open its record with it, comes back under them, or after a
    /// restore brought a pool over them (Paykit spec 8.1, "Replies before their record").
    /// Read from the pool's state, never from a note of what changed, so a restart between
    /// an exemption's end and this leaves nothing over the bounds for good. It applies
    /// admission's own rule ([`crate::receive::pool_drops`]) with no reply arriving, one drop
    /// at a time: the reply goes as one never processed, its pair forgotten, and counts in
    /// its sender's mark by admission's one count ([`crate::receive::drop_marks`]), a window
    /// the bound on marks retires told to the host, all in one commit. A reply whose pair
    /// the client won't forget now leaves its sender over the bound for the next admission,
    /// which waits on it as the step does, and the other senders' drops go on; a drop whose
    /// recovery state wouldn't fit stops it there. Run after the receive's pass that opens
    /// and places what it can ([`Paykit::place_kept_replies`]), so no reply that could go
    /// into its record in this receive is dropped for the bounds.
    ///
    /// # Errors
    ///
    /// A store failure, or a kept reply that doesn't read.
    pub(crate) async fn keep_replies_in_bounds(&mut self) -> Result<()> {
        // Senders whose next drop the client refused now: left for the next admission.
        let mut refused = std::collections::BTreeSet::<[u8; 32]>::new();
        let mut asks_read = false;
        loop {
            let own = self.identity();
            let pool = self.local_scan::<KeptMessage>(key::KEPT_REPLIES).await?;
            // No pool this small stands over either bound.
            if pool.len() <= crate::receive::MAX_KEPT_REPLIES_PER_SENDER {
                return Ok(());
            }
            let mut entries = Vec::with_capacity(pool.len());
            for (rest, kept) in pool {
                let at = format!("{}{rest}", key::KEPT_REPLIES);
                let Some(StateKey::KeptReply { record, .. }) = StateKey::parse(at.as_bytes())
                else {
                    return Err(PaykitError::corrupt());
                };
                let reply = kept.stored(&own)?;
                let answers_held = if crate::allowances::is_allowance_response(reply.body()) {
                    Some(
                        kept.pending_source.is_some()
                            || self.app.shared_record(&record).await?.is_some()
                            || self.holds_pending_answer_now(&reply).await?,
                    )
                } else {
                    None
                };
                entries.push(crate::receive::PoolEntry {
                    key: at,
                    sender: reply.sender(),
                    msg_id: reply.message().msg_id.clone(),
                    at: kept.received_at()?,
                    record,
                    opens_now: self.opens_record_now(&record, &reply).await?,
                    answers_held,
                });
            }
            let drops = match crate::receive::pool_drops(&entries, None, |a, b| {
                self.app.received_order(a, b)
            }) {
                Ok(Some(drops)) => drops,
                Ok(None) | Err(crate::receive::Fail::AwaitAdmission) => return Ok(()),
                Err(_) => return Err(PaykitError::corrupt()),
            };
            let Some(gone) = drops
                .dropped
                .iter()
                .filter_map(|index| entries.get(*index))
                .find(|entry| !refused.contains(&entry.sender))
            else {
                return Ok(());
            };
            match self
                .drop_reply(
                    gone.sender,
                    &gone.msg_id,
                    gone.at.0,
                    crate::receive::evicted_reply_write(gone),
                    &mut asks_read,
                )
                .await?
            {
                ReplyDrop::Gone => {}
                ReplyDrop::Owed => {
                    refused.insert(gone.sender);
                }
                ReplyDrop::NoRoom => return Ok(()),
            }
        }
    }

    /// Drop a kept message of `sender`, accepted at `at`, for a bound on kept messages, outside
    /// a receive step: as one never processed, its copy gone by `evict` and its pair forgotten,
    /// and counted in its sender's mark of dropped replies ([`Paykit::count_dropped_reply`],
    /// `asks_read` as there), all in one commit (Paykit spec 8.1, "Replies before their
    /// record"; 9).
    pub(crate) async fn drop_reply(
        &mut self,
        sender: [u8; 32],
        msg_id: &str,
        at: u64,
        evict: LocalWrite,
        asks_read: &mut bool,
    ) -> Result<ReplyDrop> {
        let Some(mut writes) = self.count_dropped_reply(sender, at, asks_read).await? else {
            return Ok(ReplyDrop::NoRoom);
        };
        writes.push(evict);
        match self
            .app
            .forget_processed(crate::protocol::BACKUP_NAME, sender, msg_id, &writes)
            .await
        {
            Ok(_) => Ok(ReplyDrop::Gone),
            Err(AppError::Refused(ClientRefusal::NotNow(_))) => Ok(ReplyDrop::Owed),
            Err(error) => Err(error.into()),
        }
    }

    /// The writes that count a message of `sender`, accepted at `at` and dropped outside a
    /// receive step, in its mark of dropped replies, as a receive step counts one
    /// ([`crate::receive::drop_marks`]), with what tells the host of a window the bound on
    /// marks retires for it. `None` while that window's loss wouldn't fit beside those kept:
    /// the drop waits (Paykit spec 8.1, "Replies before their record"; 9).
    ///
    /// `asks_read` says whether this pass over the drops has read what became of the asks; no
    /// ask is sent between two of them.
    async fn count_dropped_reply(
        &mut self,
        sender: [u8; 32],
        at: u64,
        asks_read: &mut bool,
    ) -> Result<Option<Vec<LocalWrite>>> {
        let mut marks = self.reply_marks().await?;
        let dropped = [(sender, (at, at))];
        let mut asks = std::collections::BTreeMap::new();
        if !crate::receive::marks_fit(&marks, &dropped) {
            // A mark already asked for goes first, so an ask that a flush delivered counts
            // before one is chosen.
            if !std::mem::replace(asks_read, true) {
                self.reconcile_reply_asks().await?;
                marks = self.reply_marks().await?;
            }
            for (rest, held) in self
                .local_scan::<crate::reply_asks::ReplyAsks>(key::REPLY_ASKS)
                .await?
            {
                asks.insert(format!("{}{rest}", key::REPLY_ASKS), held);
            }
        }
        let (mut writes, retired) = crate::receive::drop_marks(marks, &asks, dropped)
            .map_err(|_| PaykitError::corrupt())?;
        if retired.is_empty() {
            return Ok(Some(writes));
        }
        let retiring = crate::reply_asks::retire_outside_receive(
            asks,
            self.local_scan(key::NOTICES).await?,
            &retired,
            self.service_time().unwrap_or(0),
        )?;
        Ok(retiring.map(|retiring| {
            writes.extend(retiring);
            writes
        }))
    }

    /// The marks of dropped replies.
    async fn reply_marks(&self) -> Result<Vec<crate::marks::DropMark>> {
        Ok(self
            .local_scan::<crate::marks::DropMark>(crate::marks::MarkFamily::Replies.prefix())
            .await?
            .into_iter()
            .map(|(_, mark)| mark)
            .collect())
    }

    /// Whether `reply`, kept for `record`, is the proof that opens it now, outside the bounds
    /// on kept replies ([`crate::receive::opens_record_now`]), on this app's copy of the
    /// record and markers. The record is read only for such a proof.
    pub(crate) async fn opens_record_now(
        &self,
        record: &[u8; 32],
        reply: &StoredMessage,
    ) -> Result<bool> {
        use crate::receive::OpeningMarker;
        // A proof with no record yet opens none: no batch of it was ever built.
        if !matches!(reply.body(), Body::PaymentProof(_))
            || !reply.message().refs.is_empty()
            || crate::receive::no_record_yet(record)
        {
            return Ok(false);
        }
        let holds = crate::receive::holds_activity(self.app.shared_record(record).await?.as_ref());
        let (sender, msg_id) = (reply.sender(), &reply.message().msg_id);
        let held = self
            .local_get::<[u8; 16]>(&key::held_write(&sender, msg_id))
            .await?
            .is_some();
        let batch = self
            .local_get_or_damaged::<crate::waiting::OpeningBatch>(&key::opening_batch(
                &sender, msg_id,
            ))
            .await?
            .is_some();
        crate::receive::opens_record_now(
            reply,
            || Ok(holds),
            |marker| {
                Ok(match marker {
                    OpeningMarker::HeldWrite(_) => held,
                    OpeningMarker::OpeningBatch(_) => batch,
                })
            },
        )
    }

    /// What the marker of a receipt batch that opens a record with `stored`, a proof of a
    /// payment without a request, says ([`crate::waiting::OpeningBatch`]). A marker whose
    /// receipt marker is gone names no batch any more, and goes. A marker that doesn't read
    /// means an opening of the settlement may be pending: it holds while the client keeps
    /// a receipt batch it could belong to ([`Paykit::receipt_batch_may_be_kept`]), and goes
    /// once it keeps none.
    async fn opening_batch_id(&mut self, stored: &StoredMessage) -> Result<OpeningMark> {
        let (sender, msg_id) = (stored.sender(), stored.message().msg_id.clone());
        let at = key::opening_batch(&sender, &msg_id);
        let opening = match self
            .local_get_or_damaged::<crate::waiting::OpeningBatch>(&at)
            .await?
        {
            None => return Ok(OpeningMark::None),
            Some(Some(opening)) => opening,
            Some(None) => {
                if self
                    .receipt_batch_may_be_kept(Some((&sender, &msg_id)))
                    .await?
                {
                    return Ok(OpeningMark::Pending);
                }
                self.local_delete(&at).await?;
                return Ok(OpeningMark::None);
            }
        };
        match self
            .local_get::<crate::receipt_delivery::ReceiptBatch>(&opening.at)
            .await?
        {
            Some(batch) => Ok(OpeningMark::Batch(batch.id())),
            None => {
                self.local_delete(&at).await?;
                Ok(OpeningMark::None)
            }
        }
    }

    /// Whether the client may still keep the receipt batch an opening marker of a proof,
    /// `(sender, msg_id)`, names, when the marker doesn't read and so can't name it: whether
    /// it keeps any receipt batch this app recorded for the proof's record, the record read
    /// from the proof's kept copy, or any at all when no kept copy names it (or the marker's
    /// key names no proof). The client answers for one batch ID at a time and lists none, so
    /// the batch IDs this app recorded itself are the narrowest set to ask about. One that
    /// doesn't read names no batch, so the client may still keep its.
    pub(crate) async fn receipt_batch_may_be_kept(
        &self,
        proof: Option<(&[u8; 32], &str)>,
    ) -> Result<bool> {
        let mut record = None;
        if let Some((sender, msg_id)) = proof {
            record = self
                .local_scan_readable::<crate::records::KeptMessage>(&key::kept_replies_of(sender))
                .await?
                .into_iter()
                .find_map(|(rest, _)| {
                    let (record, id) = rest.split_once('/')?;
                    (id == msg_id).then(|| record.to_owned())
                });
        }
        let prefix = match record {
            Some(record) => format!("{}{record}/", key::RECEIPT_BATCHES),
            None => key::RECEIPT_BATCHES.to_owned(),
        };
        for (_, batch) in self
            .local_scan_or_damaged::<crate::receipt_delivery::ReceiptBatch>(&prefix)
            .await?
        {
            let Some(batch) = batch else {
                return Ok(true);
            };
            if matches!(
                self.app.kept_batch(batch.id()).await?,
                Some(pubky_dispatch_client::app::KeptBatchStatus::Kept { .. })
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a kept message's give-up may go ahead, by the batch the client kept of its
    /// write ([`Paykit::held_write`]): `Some(Ended::Waits)` while the batch is kept,
    /// `Some(Ended::Placed)` once it applied, the marker dropped in `tx`; `None` when no batch
    /// of it is held, and the give-up goes ahead on the record this pass read. That read is
    /// still good when the pass learns of a drop after it: a dropped batch changed nothing in
    /// the record, so the record the pass read is the one the drop leaves, and a message whose
    /// write another path placed there reads as placed, never given up.
    pub(crate) async fn held_give_up(
        &mut self,
        stored: &StoredMessage,
        tx: &mut Tx,
    ) -> Result<Option<Ended>> {
        match self.held_write(stored).await? {
            HeldWrite::Kept => Ok(Some(Ended::Waits)),
            HeldWrite::Applied => {
                for at in held_markers(stored) {
                    tx.delete(&at);
                }
                Ok(Some(Ended::Placed))
            }
            HeldWrite::None => Ok(None),
        }
    }

    /// Place `stored` in its `role` of the record at `target`, as a write of the app's own.
    /// Whether it is in place: written now, or reflected already.
    ///
    /// A record that is absent or deleted is opened only by a message that may open it
    /// (`creates`), and a receipt goes only beside the proof it names (Paykit wire 5.3). A
    /// record held as a value that doesn't read, or that the app can't open, is never
    /// written over (Dispatch spec 8.2: a reader doesn't act on a record it can't read, and a
    /// write over one that is only unopenable for now could drop what its writer stored). A
    /// value sealed at a key the app doesn't hold yet (`Unopened::KeyNotHeld`) and a record
    /// whose scope's key at the current data epoch the app doesn't hold yet wait for the key:
    /// tried again at each receive and placed once it comes, and given up as any other
    /// message not written once [`crate::KEPT_MESSAGE_MS`] have passed since its acceptance
    /// (Paykit spec 8.1). A record absent while the copy of its side may lack records
    /// ([`Paykit::side_unlisted`]) waits, never given up meanwhile, and the message is placed
    /// once the records are listed. A value that never opens stays as it is.
    pub(crate) async fn place_note(
        &mut self,
        target: &ActivityTarget,
        role: Role,
        creates: bool,
        stored: StoredMessage,
        order: crate::records::KeptOrder,
        mut locals: Tx,
    ) -> Result<Placed> {
        // A batch of this write the client still keeps may land: nothing more is written, and
        // nothing is given up, until it applies or the client drops it.
        if self.held_write_kept(&stored).await? {
            return Ok(Placed::Waits);
        }
        let key = self.activity_key(target)?;
        let held = self.app.shared_record(&key).await?;
        if crate::records::activity_base_changed(held.as_ref()) {
            return Ok(Placed::Not);
        }
        // A held live activity record that disappeared from the service with no delete and no
        // covering provider loss must not be rebuilt at `{0, 0}` from the stale local copy
        // (Paykit spec 6, "A record that disappears").
        if let Some(ref record) = held {
            if record.content.value().is_some() {
                let condition = self.app.record_condition(&key).await?;
                let recovery_from = self.app.own_identity().body().recovery_from;
                if crate::receive::record_disappeared_without_loss(
                    record,
                    &condition,
                    recovery_from,
                ) {
                    return Ok(Placed::Not);
                }
            }
        }
        let disputed = held.as_ref().is_some_and(crate::records::content_disputed);
        let kept_over_a_delete = held.as_ref().is_some_and(crate::history::is_over_a_delete);
        let content = held.map(|record| record.content);
        // Absent or deleted while the copy of its side may lack records: the copy decides
        // nothing yet (Paykit spec 8.1, "Records not listed yet"), whatever key the record's
        // scope waits for, nor whatever waits over the record: the message is neither written
        // nor given up meanwhile.
        if matches!(content, None | Some(RecordContent::Deleted))
            && self.side_unlisted(record_side(target)).await?
        {
            return Ok(Placed::Waits);
        }
        // Over a divergent delete, or a divergent value the app can't read, whose upload may
        // hold what the current write lacks, such as a cancellation, the record is never
        // opened again: the message isn't written, and is given up at its 30 days with the
        // host's notice, confirmed or not (`content_disputed`).
        if disputed {
            return Ok(Placed::Not);
        }
        // Over a divergent record its user hasn't confirmed, only a stop is written, and while
        // messages kept over it before this one wait to be written, they go first: the
        // message waits, within its own window (Paykit spec 6, 8.1 "Stored entries").
        if Box::pin(self.divergent_write_waits(&key, &stored, Some(order))).await? {
            return Ok(Placed::Not);
        }
        // Without the current data epoch's key of the record's scope, nothing can be sealed
        // there yet: the message waits for it, within its window.
        let scope = target.record_target().collection.policy.read_scope;
        if self.app.scope_key(self.app.data_epoch(), &scope).is_none() {
            return Ok(Placed::Not);
        }
        match content {
            // A request or period details open their record over a delete too, paid only by
            // hand (Paykit spec 6.1, "A request that arrives"). No other message does: a delete
            // never reads as a record never written (Paykit spec 6).
            Some(RecordContent::Deleted)
                if !matches!(role, Role::Request | Role::PeriodDetails) =>
            {
                return Ok(Placed::Not)
            }
            None | Some(RecordContent::Deleted) => {
                if !creates {
                    return Ok(Placed::Not);
                }
                // A request that would open its payer's record is judged by the limit on
                // requests not yet accepted, at its own times, once any kept batch of it is
                // settled (above); one left out is no longer stored (Paykit spec 8.1).
                if role == Role::Request
                    && target.side.side() == paykit_lib::records::ActivitySide::Payer
                {
                    match self.admits_stored_request(&stored, &key).await? {
                        StoredJudgement::Admitted(writes) => {
                            locals.extend(writes);
                        }
                        StoredJudgement::SenderHeld => return Ok(Placed::Not),
                        // Left out in one commit: the notice, the mark that told, and the
                        // stored note marked placed, so no crash leaves it to be judged
                        // again. Its entry is forgotten after, and again at each receive
                        // until it goes ([`Paykit::place_stored`]).
                        StoredJudgement::LeftOut(writes) => {
                            locals.extend(writes);
                            let sender = stored.sender();
                            let note_key = key::stored_note(&sender, &stored.message().msg_id);
                            locals.put(&key::left_out(&sender, &stored.message().msg_id), &true)?;
                            for (rest, BoundNote { mut note, .. }) in
                                self.local_scan::<BoundNote>(&note_key).await?
                            {
                                if rest.is_empty() {
                                    note.placed = true;
                                    locals.put(&note_key, &note)?;
                                }
                            }
                            self.local_commit(locals).await?;
                            return Ok(Placed::Done);
                        }
                    }
                }
            }
            // A value sealed under a key the app doesn't hold yet: the message waits for it,
            // within its window.
            Some(content) if crate::hold::awaits_key(&content) => return Ok(Placed::Not),
            Some(RecordContent::Unreadable(_)) => return Ok(Placed::Not),
            Some(RecordContent::Value(_)) => {
                let Some(record) = self.held_activity(target).await? else {
                    return Ok(Placed::Not);
                };
                // A record that reads names its counterparty: a message about it from anyone
                // else is never placed, its role held or not (Paykit spec 8.1), and is done
                // with, nothing written. A receipt finds the same in `place_receipt`.
                if role != Role::Receipt && record.counterparty != stored.sender() {
                    self.local_commit(locals).await?;
                    return Ok(Placed::Done);
                }
                // The record's file may hold more than a copy over a delete: a message the
                // copy lacks waits, and nothing is written (Paykit spec 6.1, "Joining").
                if kept_over_a_delete && !record.reflects(&stored.message().msg_id) {
                    return Ok(Placed::Not);
                }
                if role == Role::Receipt {
                    return Box::pin(self.place_receipt(target, &record, stored, order, locals))
                        .await;
                }
                // A payer's reply never takes the response while a different one its inbox
                // accepted earlier is still kept to write, as at receive: it is only
                // reflected, and the earlier one is the response once written.
                if role == Role::Response
                    && record.response.is_none()
                    && crate::activity::replied_before(
                        &record,
                        &stored,
                        order,
                        &Box::pin(self.replies_kept(&key, &stored)).await?,
                    )
                {
                    return self.write_placed(target, stored, locals, true).await;
                }
            }
        }
        self.write_placed(target, stored, locals, false).await
    }

    /// The payer's replies from the sender of `stored` the app keeps to write into the
    /// request record at `record`, outside the receive step, as the step reads them
    /// (`receive::step_replies_kept`): kept before the record (`pr/`), stored and not yet
    /// placed (`se/`), and kept over it while its view is divergent (`dw/`).
    async fn replies_kept(
        &self,
        record: &[u8; 32],
        stored: &StoredMessage,
    ) -> Result<Vec<(StoredMessage, crate::records::KeptOrder)>> {
        let own = self.identity();
        let sender = stored.sender();
        let mut kept = Vec::new();
        for (_, message) in self
            .local_scan::<KeptMessage>(&key::kept_reply(&sender, record, ""))
            .await?
        {
            kept.push((message.stored(&own)?, message.order()?));
        }
        let prefix = key::stored_notes_of(&sender);
        for (_, BoundNote { note, message }) in self.local_scan(&prefix).await? {
            if !note.placed {
                kept.push((message, note.message.order()?));
            }
        }
        kept.extend(Box::pin(self.responses_kept_over(record)).await?);
        Ok(kept)
    }

    /// A stored receipt's later write, into `record`, the payer's record at `target` it
    /// names, with the same effects as at its first read (`receive::receipt_effect`), in one
    /// batch: beside the proof it names, the attempt settled by evidence, or where no `done`
    /// can be written for it the notice "marked failed, was paid", and the journal entry no
    /// longer waiting for its receipt ([`crate::receive::receipt_settles`]). A receipt of this
    /// app's own attempt whose proof the record doesn't hold, another attempt's being there, is
    /// checked against the proof this app sent. Done when the batch went, or when the receipt
    /// does nothing here, as at its first read; a claim read or a batch that fails now is tried
    /// again at the next receive.
    async fn place_receipt(
        &mut self,
        target: &ActivityTarget,
        record: &ActivityRecord,
        stored: StoredMessage,
        order: crate::records::KeptOrder,
        locals: Tx,
    ) -> Result<Placed> {
        let Body::PaymentReceipt(receipt) = stored.body() else {
            return Ok(Placed::Not);
        };
        let attempt_id = receipt.attempt_id;
        let mut conditions = Vec::new();
        let current;
        let mut terms = None;
        let record = if let Some(parent) = crate::receive::receipt_parent(&stored) {
            let key = self.activity_key(target)?;
            let parent_key = self.activity_key(&parent)?;
            conditions.push(self.app.record_condition(&key).await?);
            conditions.push(self.app.record_condition(&parent_key).await?);
            let held = self.app.shared_record(&key).await?;
            let parent_held = self.app.shared_record(&parent_key).await?;
            if crate::records::activity_base_changed(held.as_ref())
                || crate::records::activity_base_changed(parent_held.as_ref())
                || Box::pin(self.divergent_write_waits(&parent_key, &stored, Some(order))).await?
            {
                return Ok(Placed::Not);
            }
            let Some(parent) = self.read_activity(&parent, parent_held.as_ref()) else {
                if !crate::receive::holds_activity(parent_held.as_ref())
                    && self.side_unlisted(crate::hold::RecordSide::Payer).await?
                {
                    return Ok(Placed::Waits);
                }
                return Ok(Placed::Not);
            };
            current = self.read_activity(target, held.as_ref());
            let Some(record) = current.as_ref() else {
                return Ok(Placed::Not);
            };
            match crate::receive::period_receipt(&stored, record, &parent) {
                crate::receive::PeriodReceipt::Missing => return Ok(Placed::Not),
                crate::receive::PeriodReceipt::Different => {
                    self.local_commit(locals).await?;
                    return Ok(Placed::Done);
                }
                crate::receive::PeriodReceipt::Matched
                | crate::receive::PeriodReceipt::AnotherProof => {}
            }
            terms = Some(parent);
            record
        } else if stored.message().refs.get(1).is_some() {
            let key = self.activity_key(target)?;
            conditions.push(self.app.record_condition(&key).await?);
            let held = self.app.shared_record(&key).await?;
            if crate::records::activity_base_changed(held.as_ref())
                || crate::receive::waits_for_requested_record(&stored, held.as_ref())
            {
                return Ok(Placed::Not);
            }
            current = self.read_activity(target, held.as_ref());
            let Some(record) = current.as_ref() else {
                return Ok(Placed::Not);
            };
            record
        } else {
            record
        };
        let mut tx = locals;
        let Some(found) = receipt_on_record(record, &stored) else {
            self.local_commit(tx).await?;
            return Ok(Placed::Done);
        };
        let sender = stored.sender();
        let obligation = self.claim_of_receipt(&stored, &attempt_id);
        // The record holds the proof of another attempt, as where the request, or one of its
        // Billing Periods, was paid twice:
        // this app checks the receipt against the proof it sent of its own attempt. The record
        // keeps the one proof, and only reflects the receipt (Paykit spec 6, "One message per
        // role"; 7.3).
        let of_sent_proof = found.beside_another_proof
            && self
                .confirms_sent_proof(&attempt_id, &obligation, &stored)
                .await?;
        if (found.waits_for_proof || found.beside_another_proof) && !of_sent_proof {
            // The own app whose attempt it names checked it, and the record reflects it. Only
            // beside a proof: with none, no own app has, and the payee, who picks the
            // receipt's `msg_id`, may have taken that of another message there.
            if found.beside_another_proof && record.reflects(&stored.message().msg_id) {
                self.local_commit(tx).await?;
                return Ok(Placed::Done);
            }
            return Ok(Placed::Not);
        }
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
        let mut writes = false;
        if found.names_held_proof || of_sent_proof {
            if let Some(entry) = self
                .placed_write_with(
                    target,
                    sender,
                    Role::Receipt,
                    stored.clone(),
                    conditions.clone(),
                    &[],
                    false,
                    of_sent_proof,
                )
                .await?
            {
                batch = batch.entry(entry);
                writes = true;
            }
        }
        // Read bound to its key and to the claim the receipt settles, as at the first read.
        let journaled = self.journal_entry_on(&attempt_id, &obligation).await?;
        let deadline = receipt_deadline(
            &stored,
            terms.as_ref().unwrap_or(record),
            journaled.as_ref(),
        );
        let settling = Settling {
            attempt_id,
            obligation,
            deadline,
            journaled,
            found,
        };
        let settled =
            on_heap(|| self.settle_by_receipt(&stored, settling, conditions, batch, &mut tx))
                .await?;
        let batch = match settled {
            Ok((batch, settles)) => {
                writes |= settles;
                batch
            }
            Err(placed) => return Ok(placed),
        };
        if !writes {
            self.local_commit(tx).await?;
            return Ok(Placed::Done);
        }
        submitted(
            self.submit_holding(batch.locals(tx.into_writes()), &stored)
                .await,
        )
    }

    /// The claim that the receipt `stored` of the attempt `attempt_id` settles
    /// ([`receipt_claim`]).
    fn claim_of_receipt(&self, stored: &StoredMessage, attempt_id: &AttemptId) -> [u8; 32] {
        let sender = stored.sender();
        receipt_claim(
            stored,
            attempt_id,
            |request, start| self.obligation(&sender, request, start),
            |attempt| self.payment_obligation(attempt),
        )
    }

    /// Add to `batch` and `tx` what the receipt `stored` does on its claim and in the journal
    /// ([`receipt_settles`]), and whether the batch writes the claim; or the outcome the
    /// receipt's write ends in now, its claim unread.
    async fn settle_by_receipt(
        &mut self,
        stored: &StoredMessage,
        settling: Settling,
        conditions: Vec<Condition>,
        mut batch: OpBatch,
        tx: &mut Tx,
    ) -> Result<std::result::Result<(OpBatch, bool), Placed>> {
        let Settling {
            attempt_id,
            obligation,
            deadline,
            journaled,
            found,
        } = settling;
        let evidence = self.app.claim_evidence(&obligation).await?;
        let gone = evidence.as_ref().is_some_and(|kept| kept.gone);
        let kept = evidence.map(|kept| kept.view);
        if !self.app.cert().has_permission(Permission::ClaimsWrite)
            || receipt_repeats(&found, journaled.as_ref(), kept.as_ref(), &attempt_id)
        {
            return Ok(Ok((batch, false)));
        }
        // The claim views as the first read takes them, by the same rule
        // (`receive::failure_view`): the view the app keeps, or the Dispatch's read where
        // it asks for it, with no view kept, past the window or where the kept view can't
        // decide. A read the Dispatch refuses for good writes nothing on the claim.
        let service_time = self.service_time();
        let mut view = failure_view(kept.clone(), gone, None, service_time, &attempt_id);
        if matches!(view, FailureView::ReadDispatch) {
            let read = self
                .read_claim(&obligation)
                .await
                .map(|read| read.map(|read| read.view));
            let read = match claim_read_for_write(read)? {
                Ok(read) => read,
                Err(placed) => return Ok(Err(placed)),
            };
            view = failure_view(kept, gone, Some(read), service_time, &attempt_id);
        }
        // The notice is raised at the service time the read verified, not before it.
        let service_time = self.service_time();
        let settles = match view {
            FailureView::View(views) => receipt_settles(&ReceiptClaim {
                stored,
                attempt_id,
                obligation,
                deadline,
                view: views.current.as_ref(),
                kept: views.kept.as_ref(),
                service_time,
                journaled,
                first_receipt: found.first_receipt,
            })?,
            FailureView::ReadDispatch => ReceiptSettles::default(),
        };
        let mut writes = false;
        if let Some((op, deadline)) = settles.claim {
            batch = batch
                .op_if(op.kind(), conditions)
                .obligation_deadline(obligation, deadline);
            writes = true;
        }
        if let Some(late) = settles.notice {
            let notice = key::notice(&attempt_id, NoticeKind::PaidAfterFailed);
            if self.kept_notice(&notice).await?.is_none() {
                tx.put(&notice, &late)?;
            }
        }
        if let Some(entry) = settles.received {
            entry.check_bound(|input| self.app.blind(input))?;
            tx.journal(&entry)?;
        }
        Ok(Ok((batch, writes)))
    }

    /// Settle the payment this app made that the receipt `stored` confirms by its journal entry
    /// alone, while the payer's record at `into` isn't at the Dispatch: none is written (Paykit
    /// spec 7.3; 6.1, "A late message or payment"). `None` where the journal
    /// can't show that the receipt confirms the proof sent, past a pause the user hasn't
    /// confirmed (Paykit spec 6), and while the records aren't listed.
    ///
    /// # Errors
    ///
    /// A store failure, or a Dispatch that doesn't answer.
    pub(crate) async fn settle_own_payment(
        &mut self,
        stored: &StoredMessage,
        into: &ActivityTarget,
    ) -> Result<Option<Placed>> {
        let Body::PaymentReceipt(receipt) = stored.body() else {
            return Ok(None);
        };
        let attempt_id = receipt.attempt_id;
        let obligation = self.claim_of_receipt(stored, &attempt_id);
        if !self
            .confirms_sent_proof(&attempt_id, &obligation, stored)
            .await?
        {
            return Ok(None);
        }
        let Some(entry) = self.journal_entry(&attempt_id).await? else {
            return Ok(None);
        };
        let key = self.activity_key(into)?;
        let held = self.app.shared_record(&key).await?;
        if held.as_ref().is_some_and(crate::records::content_disputed)
            || Box::pin(self.pause_at(&key)).await?.kept_writes_wait()
        {
            return Ok(None);
        }
        if self.side_unlisted(crate::hold::RecordSide::Payer).await? {
            return Ok(None);
        }
        // Only a payment made after `failed` was written leaves a receipt something to settle, and
        // that once (Paykit spec 7.2, "What a payment method declares").
        if !entry.failed_on_claim {
            return Ok(Some(Placed::Done));
        }
        if self.held_write_kept(stored).await? {
            return Ok(Some(Placed::Waits));
        }
        let settling = Settling {
            attempt_id,
            obligation,
            deadline: crate::pay::own_deadline(entry.deadline),
            journaled: Some(entry),
            // The entry alone tells whether `failed` stands on its claim: the record that would
            // show a first receipt isn't here, and the receipt is judged at every receive.
            found: ReceiptOnRecord {
                waits_for_proof: false,
                beside_another_proof: false,
                names_held_proof: true,
                first_receipt: false,
            },
        };
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
        let mut tx = Tx::default();
        let settled = self
            .settle_by_receipt(stored, settling, Vec::new(), batch, &mut tx)
            .await?;
        let (batch, writes) = match settled {
            Ok(settled) => settled,
            Err(placed) => return Ok(Some(placed)),
        };
        if !writes {
            self.local_commit(tx).await?;
            return Ok(Some(Placed::Done));
        }
        let batch = batch.locals(tx.into_writes());
        submitted(self.submit_holding(batch, stored).await).map(Some)
    }

    /// Whether `receipt` confirms the proof this app sent of its own `attempt` at
    /// `obligation`, which the client keeps to send again (Paykit spec 7.3, 9). One still
    /// queued counts too: the payee's inbox may have taken it, with its answer lost. An attempt
    /// of this app at another obligation is another payment's, which the receipt doesn't
    /// confirm.
    async fn confirms_sent_proof(
        &self,
        attempt: &paykit_lib::AttemptId,
        obligation: &[u8; 32],
        receipt: &StoredMessage,
    ) -> Result<bool> {
        let entry = self.journal_entry(attempt).await?;
        let Some(entry) = entry.filter(|entry| entry.obligation == *obligation) else {
            return Ok(false);
        };
        let (Some(proof), Some(named)) = (&entry.proof_msg_id, receipt.message().refs.first())
        else {
            return Ok(false);
        };
        let payee = receipt.sender();
        let sent = self.app.sent_to(&payee, 0, u64::MAX).await?;
        if sent
            .iter()
            .any(|sent| sent.msg_id == *proof && sent.plaintext.hash() == *named)
        {
            return Ok(true);
        }
        let queued = self.app.queued_messages(crate::protocol::BACKUP_NAME);
        Ok(queued
            .await?
            .iter()
            .any(|queued| queued.to == payee && queued.msg_id == *proof && queued.hash == *named))
    }

    /// Write `stored` into its record at `target`, in its role or, when `reflect_only`, by
    /// its `msg_id` alone, with `locals` in the same batch, or committed alone when the
    /// record reflects it already.
    async fn write_placed(
        &mut self,
        target: &ActivityTarget,
        stored: StoredMessage,
        locals: Tx,
        reflect_only: bool,
    ) -> Result<Placed> {
        let role = Role::of(stored.body()).unwrap_or(Role::Response);
        let sender = stored.sender();
        let held = stored.clone();
        // A request notes its sender in the batch that writes it, as at its first read.
        let peer = (role == Role::Request).then(|| crate::receive::peer_note(&sender, &stored));
        let mut tx = locals;
        if let Some((peer, at)) = peer {
            tx.put(&peer, &at)?;
        }
        // A one-time request that came back after the user's block, and a request or period
        // details about an old subject, open their record paid only by hand, as at their first
        // read (`receive.rs`).
        let manual_only = match role {
            Role::Request => {
                self.came_back_from_block(&stored).await?
                    || self.opens_by_hand(target, &stored).await?
            }
            Role::PeriodDetails => self.opens_by_hand(target, &stored).await?,
            _ => false,
        };
        // A proof opens a Billing Period's record only over the request's record it was judged by:
        // one written since may note the period (Paykit spec 6.1, "Not here").
        let conditions = match (role, stored.message().refs.first()) {
            (Role::Proof, Some(request)) if self.held_activity(target).await?.is_none() => {
                let parent =
                    crate::receive::kept_request_target(&self.identity(), &stored, request);
                match parent == *target {
                    true => Vec::new(),
                    false => vec![self.judged_record(&parent).await?],
                }
            }
            _ => Vec::new(),
        };
        let Some(entry) = self
            .placed_write_with(
                target,
                sender,
                role,
                stored,
                conditions,
                &[],
                manual_only,
                reflect_only,
            )
            .await?
        else {
            self.local_commit(tx).await?;
            return Ok(Placed::Done);
        };
        let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .entry(entry)
            .locals(tx.into_writes());
        submitted(self.submit_holding(batch, &held).await)
    }

    /// Submit `batch`, the later write of `stored`, with the client saving its ID at the
    /// message's later-write marker ([`holding`]). The marker lives exactly as long as the
    /// client keeps the batch, at every outcome:
    /// - applied: the batch's own local write removes it, in the batch's commit;
    /// - kept, to send again (a Dispatch that didn't answer): it stays;
    /// - refused for good (a conflict, too large, a permission missing, a full limit) or dropped
    ///   unsent: it goes here, in its own commit, once the client says the batch is dropped
    ///   ([`Paykit::retire_refused_receipt_batch`]);
    /// - refused before the client kept anything: no marker was written.
    ///
    /// A store failure while retiring it leaves it for the next sweep, which finds the batch
    /// not kept ([`Paykit::sweep_batch_markers`]); the submission's own error is returned.
    /// A marker left in place would keep its proof outside the bounds on kept replies as an
    /// opening still pending (`receive::opens_record_now`; Paykit spec 8.1, "Replies before
    /// their record").
    pub(crate) async fn submit_holding(
        &mut self,
        batch: OpBatch,
        stored: &StoredMessage,
    ) -> std::result::Result<pubky_dispatch_client::client::Submitted, AppError> {
        let submitted = self.submit(holding(batch, stored)).await;
        if let Err(error) = &submitted {
            if error.kept_batch().is_none() {
                let marker = held_write(stored);
                // The submission's error is the one to report; the sweep retires a marker
                // this can't.
                let _ = self.retire_refused_receipt_batch(Some(&marker)).await;
            }
        }
        submitted
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Every removal of a kept copy's key (`se/`, `pr/`, `dw/`) in the SDK's sources, by
    /// the function it is written in: other than in the commit of the copy's own write, a
    /// kept copy goes only through [`Paykit::end_kept_copy`], which asks first whether the
    /// client still keeps a batch of its write (Paykit spec 8.1, Stored entries, Kept
    /// batch). A new delete of one, anywhere, fails this test until it is routed through
    /// that function or listed here with what it is. A kept copy's key is held in a binding
    /// named `kept_key` or `note_key`, or built in place, so the scan sees it: a binding of
    /// one under another name fails too.
    #[test]
    fn test_stored_kept_copies_removed_only_through_the_gate() {
        use std::collections::BTreeMap;
        const KEPT: [&str; 9] = [
            "kept_key",
            "note_key",
            "key::stored_note(",
            "key::kept_reply(",
            "key::divergent_write(",
            "KEPT_REPLIES",
            "STORED_NOTES",
            "DIVERGENT_WRITES",
            "drop_kept",
        ];
        const BUILDERS: [&str; 3] = [
            "key::stored_note(",
            "key::kept_reply(",
            "key::divergent_write(",
        ];
        // (file, function, deletes): what each is.
        let allowed: BTreeMap<(&str, &str), usize> = [
            // The gate.
            (("stored.rs", "end_kept_copy"), 2),
            // Placed: staged with the copy's own write, committed only with it.
            (("receive.rs", "place_kept_replies"), 3),
            (("allowances.rs", "place_kept_allowance_response"), 2),
            (("divergent.rs", "place_divergent_writes"), 1),
            // A proof without a request: its record opened by a write at version 0, the
            // proof alone or with its receipt (Paykit spec 8.4, "Opened once verified").
            (("waiting.rs", "open_alone"), 1),
            (("requests.rs", "confirm_payment_with_inner"), 1),
            (("allowances/pending.rs", "place_incoming_proposal"), 1),
            (("allowances/pending.rs", "remove_withdrawn_proposal"), 1),
            // Settled: the exact discard of the proposal it answers, committed with the
            // record view that retires the proposal (Paykit spec 8.3.1).
            (("allowances/replies.rs", "retire"), 1),
            // Moved: a kept receipt goes to `dw/` in the commit that keeps it there, its
            // marker kept; and a bound's drop there.
            (("divergent.rs", "keep_over_paused"), 2),
            // Moved: a proof kept with no record yet goes under its record's key once the
            // method names its settlement, in the commit that keeps it there, the same copy
            // (Paykit spec 8.4, "Opened once verified").
            (("receive.rs", "file_unnamed_proof"), 1),
            // Moved: a proof kept over a divergent record now gone goes to `pr/`, in the commit
            // that keeps it there, the same message.
            (("divergent.rs", "file_proofs_of_gone_records"), 1),
            // Dropped for a bound, as never processed: its pair forgotten in the same
            // commit, so its sender is asked again (Paykit spec 9, Messages dropped for a
            // bound); not a give-up. One eviction serves the receive step's admission
            // (`make_room_for_reply`) and the trim outside it (`keep_replies_in_bounds`), whose
            // delete, mark and forgetting go in one client commit (`forget_processed`).
            (("receive.rs", "evicted_reply_write"), 1),
            (("divergent.rs", "step_keep"), 1),
            // Cleanup of a note whose entry is done: placed, or released by the client as a
            // duplicate of one it processed.
            (("stored.rs", "end_stored_note"), 1),
            (("stored.rs", "take_stored_event"), 1),
        ]
        .into_iter()
        .collect();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        let mut dirs = vec![root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    files.push(path);
                }
            }
        }
        let mut found: BTreeMap<(String, String), usize> = BTreeMap::new();
        for path in files {
            let name = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let source = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = source
                .lines()
                .take_while(|line| !line.starts_with("#[cfg(test)]"))
                .collect();
            let mut function = String::new();
            for (at, line) in lines.iter().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                if let Some(rest) = code.split("fn ").nth(1).filter(|_| code.contains("fn ")) {
                    if let Some(end) = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')) {
                        if end > 0 && (code.starts_with("fn ") || code.contains(" fn ")) {
                            function = rest[..end].to_string();
                        }
                    }
                }
                // A kept copy's key bound under a name the scan doesn't see.
                if let Some(binding) = code.strip_prefix("let ") {
                    let builds = BUILDERS.iter().any(|b| binding.contains(b));
                    if builds && !binding.contains(", \"\")") {
                        let bound = binding.split([' ', ':']).next().unwrap_or_default();
                        assert!(
                            ["kept_key", "note_key", "kept"].contains(&bound),
                            "{name}:{}: a kept copy's key bound as `{bound}`",
                            at + 1
                        );
                    }
                }
                let deletes = code.contains(".delete(")
                    || code.contains("local_delete(")
                    || code.contains("Delete {");
                if !deletes {
                    continue;
                }
                let window = if code.contains("Delete {") {
                    lines[at..lines.len().min(at + 3)].join(" ")
                } else {
                    code.to_string()
                };
                if KEPT.iter().any(|k| window.contains(k)) || window.contains("(&kept)") {
                    *found.entry((name.clone(), function.clone())).or_default() += 1;
                }
            }
        }
        let found: BTreeMap<(&str, &str), usize> = found
            .iter()
            .map(|((file, function), n)| ((file.as_str(), function.as_str()), *n))
            .collect();
        assert_eq!(found, allowed);
    }
    use crate::testkit::{object, Party};

    #[test]
    fn test_stored_receipt_claim_read_decides_its_write() {
        use pubky_dispatch_core::http::ErrorCode;
        let answered = |code: ErrorCode| {
            Err(PaykitError::Client(AppError::Dispatch(
                pubky_dispatch_client::error::ClientError::Dispatch {
                    status: code.status(),
                    code,
                    message: String::new(),
                    current: serde_json::Value::Null,
                    known_version: None,
                    retry_after: None,
                    head_present: false,
                },
            )))
        };
        // A later read may pass: not written now, read again within the 30 days.
        assert_eq!(
            claim_read_for_write(answered(ErrorCode::Conflict))
                .unwrap()
                .err(),
            Some(Placed::Not)
        );
        // Refused for good: the receipt settles nothing, and is written.
        assert!(matches!(
            claim_read_for_write(answered(ErrorCode::PermissionMissing)).unwrap(),
            Ok(DispatchClaim::Refused)
        ));
        // A Dispatch that doesn't answer, and a wallet-wide stop: the error.
        assert!(claim_read_for_write(answered(ErrorCode::Unavailable)).is_err());
        assert!(claim_read_for_write(answered(ErrorCode::CertExpired)).is_err());
        // Read: the claim as read.
        assert!(matches!(
            claim_read_for_write(Ok(None)).unwrap(),
            Ok(DispatchClaim::Read(None))
        ));
    }

    /// The later write's rule over every answer of the Dispatch, bare and with the batch held by
    /// the client (Dispatch spec 6.4, 12.5; Paykit spec 8.1). A batch held is judged first:
    /// whatever the code inside it, the write waits, never counted nor given up, but for a
    /// wallet-wide stop or an own Dispatch that doesn't answer, which are returned. A bare answer
    /// counts toward the 30 days as any write not made. Every answer the receive goes past at
    /// a failed upkeep of the app record is never counted. (A write waiting
    /// behind an earlier kept batch, `AppError::Ahead`, can't be built here, its `KeptAhead`
    /// being the client's own; the flows take it.)
    #[test]
    fn test_stored_later_write_rule_over_every_answer_bare_and_held() {
        use pubky_dispatch_client::error::ClientError;
        use pubky_dispatch_core::http::ErrorCode;
        for code in ErrorCode::ALL {
            let bare = AppError::Dispatch(ClientError::Dispatch {
                status: code.status(),
                code,
                message: String::new(),
                current: serde_json::Value::Null,
                known_version: None,
                retry_after: None,
                head_present: false,
            });
            let held = AppError::Kept {
                batch_id: [7; 16],
                error: Box::new(bare.clone()),
            };
            // Returned, held or bare: the own Dispatch not answering, and the Dispatch's
            // wallet-wide stops, by name.
            let returned = matches!(
                code,
                ErrorCode::Unavailable
                    | ErrorCode::Staged
                    | ErrorCode::NotCurrent
                    | ErrorCode::CertExpired
                    | ErrorCode::RecoveryRequired
            );
            let bare_placed = submitted::<()>(Err(bare.clone()));
            let bare_counted = matches!(bare_placed, Ok(Placed::Not));
            let held_placed = submitted::<()>(Err(held));
            if returned {
                assert!(bare_placed.is_err(), "{code:?} bare");
                assert!(held_placed.is_err(), "{code:?} held");
            } else {
                // Bare, nothing of it held: a write not made, counted (Paykit spec 8.1).
                assert_eq!(bare_placed.unwrap(), Placed::Not, "{code:?} bare");
                // Never counted, never given up, while the client holds a batch of it.
                assert_eq!(held_placed.unwrap(), Placed::Waits, "{code:?} held");
            }
            // A failed upkeep of the app record goes past this answer only if no later write
            // counts it (`own_record::own_record_left_owed`).
            if crate::own_record::own_record_left_owed(&PaykitError::Client(bare)).is_some() {
                assert!(
                    !bare_counted,
                    "{code:?} goes past the upkeep but counts here"
                );
            }
        }
    }

    /// The later write's rule over an answer with a code the client doesn't know (Dispatch wire
    /// 7.6): the write waits while the client holds its batch, and is never given up. One like
    /// `503` is returned, as the own Dispatch not answering.
    #[test]
    fn test_stored_later_write_unknown_code_waits_while_the_batch_is_held() {
        for status in [400, 403, 404, 409, 429, 408, 425, 500, 503] {
            let bare = AppError::Dispatch(pubky_dispatch_client::error::ClientError::UnknownCode {
                status,
                code: "a_later_code".into(),
                retry_after: None,
            });
            let held = AppError::Kept {
                batch_id: [7; 16],
                error: Box::new(bare.clone()),
            };
            if matches!(status, 408 | 425 | 500..) {
                assert!(submitted::<()>(Err(bare)).is_err(), "{status} bare");
                assert!(submitted::<()>(Err(held)).is_err(), "{status} held");
            } else {
                assert_eq!(
                    submitted::<()>(Err(bare)).unwrap(),
                    Placed::Not,
                    "{status} bare"
                );
                assert_eq!(
                    submitted::<()>(Err(held)).unwrap(),
                    Placed::Waits,
                    "{status} held"
                );
            }
        }
    }

    #[test]
    fn test_stored_held_client_refusals_wait() {
        // A batch kept behind batches kept from earlier calls, and one the client keeps on its
        // own `NotNow`: held, so the write waits; bare `NotNow` waits too.
        for refusal in [
            ClientRefusal::NotNow("not now".into()),
            ClientRefusal::Usage("kept behind".into()),
        ] {
            let held = AppError::Kept {
                batch_id: [7; 16],
                error: Box::new(AppError::Refused(refusal.clone())),
            };
            assert_eq!(
                submitted::<()>(Err(held)).unwrap(),
                Placed::Waits,
                "{refusal:?}"
            );
        }
        assert_eq!(
            submitted::<()>(Err(AppError::Refused(ClientRefusal::NotNow("key".into())))).unwrap(),
            Placed::Waits
        );
    }

    /// A message whose later write's batch the client still keeps is never given up, by
    /// any of the give-up paths, a stored entry's (`se/`), a reply's kept before its record
    /// (`pr/`) and one's kept over a divergent record (`dw/`): nothing is told, and the
    /// batch stays marked.
    #[tokio::test]
    async fn test_stored_give_ups_wait_while_the_batch_is_held() {
        let w = crate::testkit::Dispatches::new();
        let mut wallet = w
            .join(
                &w.alice,
                "wallet",
                crate::AppScopes::new()
                    .pay()
                    .manage_contacts()
                    .build()
                    .unwrap(),
            )
            .await;
        let noted = note(false);
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let stored = bob.message(
            &alice,
            "paykit.payment_request",
            vec![],
            object(serde_json::json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order-1",
                "proposal_expires_at": null
            })),
        );
        w.hold_write(&mut wallet, &stored).await;
        let note_key = key::stored_note(&noted.sender, &noted.msg_id);
        assert_eq!(
            Box::pin(wallet.give_up_stored(&note_key, &noted, &stored))
                .await
                .unwrap(),
            Ended::Waits
        );
        Box::pin(wallet.give_up("pr/held", &stored)).await.unwrap();
        Box::pin(wallet.give_up_divergent("dw/held", &stored))
            .await
            .unwrap();
        assert!(wallet.notices().await.unwrap().is_empty());
        assert!(wallet.held_write_kept(&stored).await.unwrap());
    }

    /// The client applied the batch of a kept message's write, its operations committed as
    /// one: the message is placed, not given up, and nothing is told. A marker naming a batch
    /// the client holds no status of establishes nothing: the give-up goes ahead, told.
    #[tokio::test]
    async fn test_stored_give_up_places_an_applied_batch_and_gives_up_one_with_no_status() {
        let w = crate::testkit::Dispatches::new();
        let mut wallet = w
            .join(
                &w.alice,
                "wallet",
                crate::AppScopes::new()
                    .pay()
                    .manage_contacts()
                    .build()
                    .unwrap(),
            )
            .await;
        let noted = note(false);
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let stored = bob.message(
            &alice,
            "paykit.payment_request",
            vec![],
            object(serde_json::json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order-1",
                "proposal_expires_at": null
            })),
        );
        let note_key = key::stored_note(&noted.sender, &noted.msg_id);
        // Kept, then sent again by the client's next read, past the rate limit, and applied.
        w.hold_write(&mut wallet, &stored).await;
        w.clock.advance_ms(11 * 60_000);
        wallet.app_mut().receive_and_look_up(None).await.unwrap();
        assert_eq!(
            Box::pin(wallet.give_up_stored(&note_key, &noted, &stored))
                .await
                .unwrap(),
            Ended::Placed
        );
        assert!(wallet.notices().await.unwrap().is_empty());
        assert_eq!(
            wallet
                .local_get::<[u8; 16]>(&held_write(&stored))
                .await
                .unwrap(),
            None
        );
        // A marker of a batch the client holds nothing of: given up, the host told.
        wallet
            .app_mut()
            .protocol_commit(
                crate::protocol::BACKUP_NAME,
                &[pubky_dispatch_client::app::LocalWrite::Put {
                    key: held_write(&stored).into_bytes(),
                    value: vec![3; 16],
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            Box::pin(wallet.give_up_stored(&note_key, &noted, &stored))
                .await
                .unwrap(),
            Ended::GivenUp
        );
        assert_eq!(wallet.notices().await.unwrap().len(), 1);
    }

    #[test]
    fn test_stored_later_write_gives_up_at_the_window_only_what_isnt_held() {
        let window = crate::receive::KEPT_MESSAGE_MS;
        let at = 1_000;
        assert_eq!(later_write(Placed::Not, at, Some(at + 1)), LaterWrite::Keep);
        assert_eq!(
            later_write(Placed::Not, at, Some(at + window)),
            LaterWrite::GiveUp
        );
        // Waiting, as while the client holds a batch of the write: kept past any bound.
        assert_eq!(
            later_write(Placed::Waits, at, Some(at + 4 * window)),
            LaterWrite::Keep
        );
    }

    fn note(placed: bool) -> StoredNote {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let stored = bob.message(
            &alice,
            "paykit.payment_request",
            vec![],
            object(serde_json::json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order-1",
                "proposal_expires_at": null
            })),
        );
        StoredNote {
            stored_id: 1,
            hash: stored.hash(),
            sender: bob.id(),
            msg_id: stored.message().msg_id.clone(),
            message: KeptMessage::taken(&stored, 1),
            placed,
        }
    }

    #[test]
    fn test_stored_released_entry_declined_once_its_effect_is_written() {
        assert!(declines(Some(&note(true))));
    }

    #[test]
    fn test_stored_released_entry_applied_before_its_effect_is_written() {
        assert!(!declines(Some(&note(false))));
        assert!(!declines(None));
    }

    /// A message of `kind` naming `refs`, signed by bob's shop holding `shop`, parked at
    /// alice's wallet holding `wallet` before its effect: an unreadable notice of the message
    /// holds the verified entry in the client's store, which the client tries again, and the
    /// notice is then removed. No note is kept for it. The wallet, bob, the entry's stored
    /// ID and the events of the receive that parked it.
    pub(crate) async fn parked_at_wallet(
        wallet: crate::RequestedScopes,
        shop: crate::RequestedScopes,
        kind: paykit_lib::kinds::Kind,
        refs: Vec<[u8; 32]>,
        body: serde_json::Map<String, serde_json::Value>,
    ) -> (Paykit, [u8; 32], u64, Vec<AppEvent>) {
        let w = crate::testkit::Dispatches::new();
        let mut wallet = Box::pin(w.join(&w.alice, "wallet", wallet)).await;
        let shop = Box::pin(w.join(&w.bob, "shop", shop)).await;
        let bob = shop.identity();
        let signed = shop.sign(wallet.identity(), kind, refs, body).unwrap();
        wallet.app_mut().invite(&bob).await.unwrap();
        let notice = key::message_notice(&bob, signed.msg_id());
        wallet.local_put(&notice, &false).await.unwrap();
        let seq = w
            .alice
            .dispatch()
            .send_plaintext(bob, shop.app.cert(), signed.plaintext(), &[wallet.app_id()])
            .unwrap();
        let report = Box::pin(wallet.app_mut().receive_and_look_up(None))
            .await
            .unwrap();
        wallet.local_delete(&notice).await.unwrap();
        let parked = wallet.app_mut().parked_entries().await.unwrap();
        let id = parked.iter().find(|p| p.seq == seq).unwrap().stored_id;
        (wallet, bob, id, report.events)
    }

    /// Whether the wallet keeps no stored note at all.
    pub(crate) async fn no_notes(wallet: &Paykit) -> bool {
        wallet
            .local_scan::<BoundNote>(key::STORED_NOTES)
            .await
            .unwrap()
            .is_empty()
    }

    /// What `note_stored` does with the entry at `stored_id`, told of it as a duty: whether
    /// it returns that the entry is kept, and whether it stages the entry's note. What it
    /// stages is dropped, never committed, so the store is left as it was.
    pub(crate) async fn note_staged(wallet: &mut Paykit, stored_id: u64) -> (bool, bool) {
        let entry = wallet.app.parked_entry(stored_id).await.unwrap().unwrap();
        let stored = parked_message(&entry, &wallet.identity()).unwrap();
        let note = key::stored_note(&entry.sender, &stored.message().msg_id);
        let mut tx = Tx::default();
        let kept = Box::pin(wallet.note_stored(stored_id, &mut tx))
            .await
            .unwrap();
        let staged = tx.into_writes().iter().any(|write| {
            matches!(write,
                pubky_dispatch_client::app::LocalWrite::Put { key, .. } if key == note.as_bytes())
        });
        (kept, staged)
    }

    /// What `note_stored` stages for the entry at `stored_id`, told of it as a duty, this
    /// time committed: whether it returns that the entry is kept, and whether the store now
    /// holds the entry's note.
    pub(crate) async fn note_committed(wallet: &mut Paykit, stored_id: u64) -> (bool, bool) {
        let entry = wallet.app.parked_entry(stored_id).await.unwrap().unwrap();
        let stored = parked_message(&entry, &wallet.identity()).unwrap();
        let note = key::stored_note(&entry.sender, &stored.message().msg_id);
        let mut tx = Tx::default();
        let kept = Box::pin(wallet.note_stored(stored_id, &mut tx))
            .await
            .unwrap();
        wallet.local_commit(tx).await.unwrap();
        let held = wallet.stored_note(&note).await.unwrap().is_some();
        (kept, held)
    }

    /// How many stops the wallet keeps beside its records, of either family.
    async fn stops(wallet: &Paykit) -> usize {
        let mut kept = 0;
        for family in [key::KEPT_CANCELLATIONS, key::ALLOWANCE_ENDS] {
            kept += wallet
                .local_scan::<KeptMessage>(family)
                .await
                .unwrap()
                .len();
        }
        kept
    }

    /// A counterparty's stop that names what the app holds no record of, stored for good, is
    /// kept as the stop in the commit that notes it, so a restore-held stop over that record
    /// waits for it, and its entry goes at the next placement (Paykit spec 8.1, 8.3).
    #[tokio::test]
    async fn test_stored_stop_of_no_record_held_is_kept_and_its_entry_forgotten() {
        use crate::restore_held::Records;
        use paykit_lib::kinds::Kind;
        let request = [1; 32];
        let id = paykit_lib::AllowanceId::generate().unwrap();
        let end = paykit_lib::bodies::AllowanceReply {
            allowance_id: id.clone(),
            executor_app_id: None,
        };
        let end = end.to_body(Kind::AllowanceEnd).unwrap();
        for (kind, refs, body) in [
            (
                Kind::PaymentRequestCancellation,
                vec![request],
                serde_json::Map::new(),
            ),
            (Kind::AllowanceEnd, vec![request, [2; 32]], end),
        ] {
            let (mut wallet, bob, stored_id, _) = Box::pin(parked_at_wallet(
                crate::AppScopes::new().pay().allowance().build().unwrap(),
                crate::AppScopes::new()
                    .request()
                    .allowance()
                    .build()
                    .unwrap(),
                kind,
                refs,
                body,
            ))
            .await;
            let (record, records) = if kind == Kind::AllowanceEnd {
                let target = crate::allowances::allowance_target(&bob, &id);
                (wallet.app.record_key(&target).unwrap(), Records::Allowance)
            } else {
                let payer = ActivityTarget::payer(natural_key::request_record(&bob, &request));
                (wallet.activity_key(&payer).unwrap(), Records::Activity)
            };
            assert!(
                wallet.app.shared_record(&record).await.unwrap().is_none(),
                "{kind:?}"
            );
            assert!(wallet.stores_unkept_stop(&bob).await.unwrap(), "{kind:?}");
            let noted = Box::pin(note_committed(&mut wallet, stored_id)).await;
            assert_eq!(noted, (true, true), "{kind:?}");
            assert_eq!(stops(&wallet).await, 1, "{kind:?}");
            assert!(!wallet.stores_unkept_stop(&bob).await.unwrap(), "{kind:?}");
            let waits = wallet.unplaced_for(&[record], &bob, records).await.unwrap();
            assert!(waits, "{kind:?}");
            Box::pin(wallet.place_stored(None)).await.unwrap();
            assert!(no_notes(&wallet).await, "{kind:?}");
            assert!(
                wallet.app_mut().parked_entries().await.unwrap().is_empty(),
                "{kind:?}"
            );
            assert_eq!(stops(&wallet).await, 1, "{kind:?}");
        }
    }

    /// Of two cancellations of one request its inbox accepted under one certificate, the app
    /// keeps the one accepted first, whichever is stored (Paykit spec 8.1).
    #[tokio::test]
    async fn test_stored_payee_cancellation_leaves_an_earlier_kept_one() {
        use paykit_lib::kinds::Kind;
        let (mut wallet, _, stored_id, _) = Box::pin(parked_at_wallet(
            crate::AppScopes::new().pay().build().unwrap(),
            crate::AppScopes::new().request().build().unwrap(),
            Kind::PaymentRequestCancellation,
            vec![[1; 32]],
            serde_json::Map::new(),
        ))
        .await;
        let entry = wallet.app.parked_entry(stored_id).await.unwrap().unwrap();
        let stored = parked_message(&entry, &wallet.identity()).unwrap();
        for (seq, keeps) in [(entry.seq, true), (entry.seq + 1, false)] {
            let position = pubky_dispatch_client::app::FeedPosition {
                generation: entry.generation,
                seq,
            };
            let kept = wallet.stop_to_keep(&stored, position).await.unwrap();
            assert_eq!(kept.is_some(), keeps, "{seq}");
            if let Some((at, kept)) = kept {
                wallet.local_put(&at, &kept).await.unwrap();
            }
        }
        assert_eq!(stops(&wallet).await, 1);
    }

    /// An Allowance's end at an app without `paykit_allowance`, which keeps no Allowance, is
    /// taken with no effect, as the receive step takes one.
    #[tokio::test]
    async fn test_stored_allowance_end_at_an_app_without_the_scope_is_taken() {
        use crate::testkit::Party;
        use paykit_lib::kinds::Kind;
        let w = crate::testkit::Dispatches::new();
        let pays = crate::AppScopes::new().pay().build().unwrap();
        let wallet = Box::pin(w.join(&w.alice, "wallet", pays)).await;
        let end = paykit_lib::bodies::AllowanceReply {
            allowance_id: paykit_lib::AllowanceId::generate().unwrap(),
            executor_app_id: None,
        };
        let stored = Party::new("bob", "shop", &["paykit_request", "paykit_allowance"]).message(
            &Party::new("alice", "wallet", &["paykit_pay"]),
            Kind::AllowanceEnd.as_str(),
            vec![[1; 32], [2; 32]],
            end.to_body(Kind::AllowanceEnd).unwrap(),
        );
        let place = Box::pin(wallet.place_of(&stored)).await.unwrap();
        assert!(matches!(place, Some(Place::Taken)));
        let position = pubky_dispatch_client::app::FeedPosition {
            generation: 1,
            seq: 1,
        };
        let kept = wallet.stop_to_keep(&stored, position).await.unwrap();
        assert!(kept.is_none());
    }

    /// Bob's proof of a payment without a request, parked at alice's wallet, which holds
    /// `paykit_request`, before its effect and noted (`se/`), on a rail of the test's own
    /// that confirms the payment: the wallet, the rail and the payment's attempt.
    async fn unrequested_proof_noted() -> (
        Paykit,
        std::sync::Arc<crate::rail::FakeRail>,
        paykit_lib::AttemptId,
    ) {
        use paykit_lib::kinds::Kind;
        let attempt = paykit_lib::AttemptId::generate().unwrap();
        let endpoint = paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt12").unwrap();
        let amount = paykit_lib::PaymentAmount {
            value: paykit_lib::Decimal::new("0.0015").unwrap(),
            asset: paykit_lib::Asset::new("btc").unwrap(),
        };
        let proof = crate::testkit::object(serde_json::json!({"rail": "fake", "tx": "stored"}));
        let payee = crate::testkit::Dispatches::new()
            .alice
            .identity()
            .app_keys("wallet")
            .app_id_bytes();
        let body = paykit_lib::bodies::PaymentProof {
            attempt_id: attempt,
            billing_period: None,
            payment_endpoint_identifier: endpoint.clone(),
            payment_app_id: payee,
            list_version: None,
            amount: Some(amount.clone()),
            allowance_id: None,
            label: None,
            payment_reference: None,
            proof: proof.clone(),
        }
        .to_body(0)
        .unwrap();
        let (mut wallet, _, stored_id, _) = Box::pin(parked_at_wallet(
            crate::AppScopes::new().request().build().unwrap(),
            crate::AppScopes::new().pay().build().unwrap(),
            Kind::PaymentProof,
            Vec::new(),
            body,
        ))
        .await;
        assert_eq!(wallet.app_id(), payee);
        let rail = std::sync::Arc::new(crate::rail::FakeRail::new());
        rail.confirm_payment(&attempt, None, amount, proof);
        wallet.rail = std::sync::Arc::clone(&rail) as std::sync::Arc<dyn crate::rail::Rail>;
        assert_eq!(
            Box::pin(note_committed(&mut wallet, stored_id)).await,
            (true, true)
        );
        (wallet, rail, attempt)
    }

    /// The `payee_activity` records alice's wallet holds.
    async fn sales(wallet: &Paykit) -> usize {
        wallet
            .app
            .records_of(Collection::PayeeActivity.name())
            .await
            .unwrap()
            .len()
    }

    /// A stored entry's proof of a payment without a request is placed by who paid, as one
    /// read in the receive step: where the method doesn't declare that it states who paid,
    /// or states that the sender didn't pay, nothing is kept of it at once, no record opened
    /// and no notice raised, and a method that doesn't declare it is asked nothing (Paykit
    /// spec 8.4, "Who paid").
    #[tokio::test]
    async fn test_stored_unrequested_proof_of_an_unstated_payer_keeps_nothing() {
        for answer in ["not declared", "did not"] {
            let (mut wallet, rail, attempt) = Box::pin(unrequested_proof_noted()).await;
            match answer {
                "not declared" => rail.declare_no_payer(true),
                _ => rail.state_no_payer(true),
            }
            Box::pin(wallet.place_stored(None)).await.unwrap();
            assert!(no_notes(&wallet).await, "{answer}");
            assert!(
                wallet.app_mut().parked_entries().await.unwrap().is_empty(),
                "{answer}"
            );
            assert_eq!(sales(&wallet).await, 0, "{answer}");
            assert!(wallet.notices().await.unwrap().is_empty(), "{answer}");
            if answer == "not declared" {
                assert_eq!(rail.paid_by_asked(&attempt), 0);
                assert!(rail.proof_checks().is_empty());
            }
        }
    }

    /// A stored entry's proof of a payment without a request opens its record where the
    /// method states that its sender paid, and stays kept while it can't say now (Paykit
    /// spec 8.4, "Who paid" and "Opened once verified").
    #[tokio::test]
    async fn test_stored_unrequested_proof_opens_or_waits_as_the_method_states() {
        for answer in ["paid", "not now"] {
            let (mut wallet, rail, _) = Box::pin(unrequested_proof_noted()).await;
            let bob = wallet
                .local_scan::<BoundNote>(key::STORED_NOTES)
                .await
                .unwrap()[0]
                .1
                .message
                .sender();
            if answer == "not now" {
                rail.set_paid_by_unanswered(bob, true);
            }
            Box::pin(wallet.place_stored(None)).await.unwrap();
            let opened = answer == "paid";
            assert_eq!(sales(&wallet).await, usize::from(opened), "{answer}");
            assert_eq!(no_notes(&wallet).await, opened, "{answer}");
        }
    }

    /// While the method can't say who paid a stored entry's proof, it is asked once in a
    /// receive, whichever passes judge the proof, its placement and the opening of waiting
    /// proofs, so both go by one answer; the next receive asks again (Paykit spec 8.4, "Who
    /// paid").
    #[tokio::test]
    async fn test_stored_unrequested_proof_unanswered_is_asked_once_per_receive() {
        let (mut wallet, rail, _) = Box::pin(unrequested_proof_noted()).await;
        let bob = wallet
            .local_scan::<BoundNote>(key::STORED_NOTES)
            .await
            .unwrap()[0]
            .1
            .message
            .sender();
        rail.set_paid_by_unanswered(bob, true);
        for receive in 1..=2 {
            let _answers = wallet.begin_method_answers(true);
            Box::pin(wallet.place_stored(None)).await.unwrap();
            Box::pin(wallet.open_waiting_proofs()).await.unwrap();
            assert_eq!(rail.unanswered_asked(bob), receive);
            assert!(!no_notes(&wallet).await);
        }
    }

    /// A stored entry's proof of a payment without a request, kept while the method can't
    /// say who paid, goes at once when a call outside a receive learns that its sender didn't
    /// pay: listing the waiting proofs, or a check or credit of its record. Its note and its
    /// entry go, no notice is raised, and it isn't listed again when the method can't say
    /// once more (Paykit spec 8.4, "Who paid").
    #[tokio::test]
    async fn test_stored_unrequested_proof_ruled_out_goes_where_it_is_learnt() {
        for call in ["waiting_proofs", "verify_payment", "confirm_payment"] {
            let (mut wallet, rail, _) = Box::pin(unrequested_proof_noted()).await;
            let bob = wallet
                .local_scan::<BoundNote>(key::STORED_NOTES)
                .await
                .unwrap()[0]
                .1
                .message
                .sender();
            rail.set_paid_by_unanswered(bob, true);
            Box::pin(wallet.place_stored(None)).await.unwrap();
            assert!(!no_notes(&wallet).await, "{call}");
            let waiting = Box::pin(wallet.waiting_proofs()).await.unwrap();
            let [proof] = waiting.as_slice() else {
                panic!("{call}: {waiting:?}")
            };
            let record = proof.record;
            rail.set_paid_by_unanswered(bob, false);
            rail.state_no_payer(true);
            match call {
                "waiting_proofs" => {
                    assert!(Box::pin(wallet.waiting_proofs()).await.unwrap().is_empty());
                }
                "verify_payment" => {
                    assert_eq!(
                        Box::pin(wallet.verify_payment(&record)).await.unwrap(),
                        None
                    );
                }
                _ => assert!(matches!(
                    Box::pin(wallet.confirm_payment(&record)).await,
                    Ok(None)
                )),
            }
            rail.set_paid_by_unanswered(bob, true);
            assert!(no_notes(&wallet).await, "{call}");
            assert!(
                wallet.app_mut().parked_entries().await.unwrap().is_empty(),
                "{call}"
            );
            assert!(
                Box::pin(wallet.waiting_proofs()).await.unwrap().is_empty(),
                "{call}"
            );
            assert_eq!(sales(&wallet).await, 0, "{call}");
            assert!(wallet.notices().await.unwrap().is_empty(), "{call}");
        }
    }
}
