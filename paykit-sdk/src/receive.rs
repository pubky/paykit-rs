//! Receiving (Paykit spec 6, 7.3, 8.1, 8.4, 9; Paykit wire 5.3, 5.4): the effect of each
//! Paykit message that passed the recipient checks, built in the client's receive step so
//! that the record write it causes and the cursor move past it go in one batch (Dispatch spec
//! 8.2).
//!
//! The client runs check 10 first ([`crate::PaykitProtocol`]'s `check_body`); then [`effect`]
//! adds, through the client's
//! [`ReceiveContext`], the writes the message causes:
//!
//! - **payer side** (`paykit_pay`): a request opens its request record; a payee's cancellation, a
//!   receipt and a Private Payment List go into theirs. A payee's cancellation is kept,
//!   never written in the receive step: the app places it in the request record afterwards
//!   (the kept-copy stop, Paykit spec 8.1). Period details go into the period record of
//!   their Billing Period, or, for a request whose record the app doesn't hold yet, are
//!   kept until it does (`p/pr/`). A receipt also settles the attempt
//!   it names, by evidence (Dispatch spec 10.2 row 3), in the same batch: only the payee's yes
//!   counts (Paykit spec 7.3).
//! - **payee side** (`paykit_request` or a label): the payer's acceptance, rejection, cancellation
//!   and proof go into the request record under the request's label, or, for a request
//!   whose record the app doesn't hold yet, are kept until it does (`p/pr/`); a Billing
//!   Period's proof into the period record, never the request record; a proof of a
//!   payment without a request into the record of its settlement, so one settlement is
//!   credited once (Paykit spec 8.4).
//! - a `resend_request` is kept, with the cursor move, for [`crate::Paykit::receive`] to
//!   answer (Paykit spec 9): answering sends messages, which no batch carries.
//!
//! The spam rule (Paykit wire 4.1, Dispatch spec 7) gates every message that would create
//! state, at an app holding `paykit_contacts`: a request, a list, a cancellation or a proof that no
//! held record matches, and a `resend_request`. From a sender the user blocked or the
//! service flagged it is only counted; while the app's copy of the lists isn't known to be
//! complete, it waits on the feed until the lists are read. A message that updates a record
//! the app holds, such as a receipt for a payment in progress, is applied whoever sent it.
//! An app without `paykit_contacts` can't read the lists, and gates nothing.
//!
//! Every write builds on the record the app holds. A record that already reflects a message
//! was written by another own app: nothing more is written, and only the cursor moves. When
//! another own app wrote the record meanwhile, the batch fails `409 conflict`, the client
//! reads the record again and calls the protocol once more, and the effect is built again
//! on what the Dispatch holds.

use paykit_lib::bodies::ResendRequest;
use paykit_lib::derive::{natural_key, request_obligation_blinded};
use paykit_lib::records::{
    ActivityRecord, ActivitySide, PaymentListRecord, StoredMessage, UnrequestedDestination,
};
use paykit_lib::{AttemptId, Body, ListVersion};
use pubky_dispatch_client::app::{
    AdmissionCustody, AppError, ClaimFetch, ClaimOp, DeferCustody, FeedPosition, KeptBatchStatus,
    LocalWrite, Need, ObligationDeadline, ReceiveContext, RecordContent, RecordTarget,
    Refusal as ClientRefusal, SharedRecord, StoreFailure, Unopened,
};
use pubky_dispatch_client::error::StoreError;
use pubky_dispatch_core::claims::{Basis, ClaimStatus, ClaimView, Outcome, RECONCILIATION_MS};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::ops::Condition;
use pubky_dispatch_core::records::AppCert;
use pubky_dispatch_core::scopes::Permission;
use pubky_dispatch_core::sig::SignedDoc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::activity::{self, ActivityTarget, Role};
use crate::heap::on_heap;
use crate::history::{
    late_target, step_opens_by_hand, step_period_may_be_moved, step_receipt_may_be_moved,
};
use crate::hold::RecordSide;
use crate::journal::JournalEntry;
use crate::loss::ListHistory;
use crate::marks::{count_dropped, MarkFamily};
use crate::notices::{KeptNotice, NoticeKind, SettlementSubject};
use crate::paykit::Paykit;
use crate::protocol::writes_payee_label;
use crate::records::{list_target, KeptMessage};
use crate::requests::{CancellationAgain, OwnCancellation};
use crate::state::{self, key, OwnBlockMark, Tx};

/// Why an effect wasn't built.
pub(crate) enum Fail {
    /// A record write can't be built now, for want of a scope key. Only the receive
    /// context's write gives it, and the context then holds the entry itself, whatever the
    /// step returns (Dispatch spec 3.5): the SDK never makes one of its own.
    NotNow,
    /// The effect can't be built: the entry is dropped, with the rule.
    Drop(String),
    /// The effect needs these claims read from the Dispatch first (Dispatch spec 10.2): the
    /// client reads them and calls the step again.
    Need(Vec<Need>),
    /// The incoming reply is the selected drop. Commit its recovery window without a processed pair.
    Consume,
    /// Admission waits until the app can select any required eviction and retain its recovery state.
    AwaitAdmission,
    /// The reply waits for ordinary admission while the payer takes custody of its signed stop.
    AwaitAdmissionWithCustody(AdmissionCustody),
    /// The original delivery is still owed while Paykit waits for this prerequisite.
    Defer {
        reason: &'static str,
        custody: DeferCustody,
    },
    /// The store failed, or holds data of the SDK's own that doesn't read: the entry is
    /// held, or parked, never consumed (Dispatch spec 8.2).
    Store(StoreFailure),
    /// The message's record holds a value sealed at data epoch `data_epoch`, whose scope key
    /// the app doesn't hold yet ([`wait_for_key`]): the entry waits for the key in the
    /// client's store (`Outcome::AwaitKey`, `PaykitProtocol`'s receive step).
    AwaitsKey {
        /// The data epoch the value is sealed at.
        data_epoch: u64,
    },
}

impl Fail {
    /// Retry this entry on the feed until the client's bounded wait expires.
    pub(crate) fn wait_for(reason: &'static str) -> Self {
        Self::Defer {
            reason,
            custody: DeferCustody::AfterBoundedWait,
        }
    }

    /// Local data of the SDK's own that doesn't read: retrying on the feed can't mend it,
    /// so the entry is parked at once.
    pub(crate) fn corrupt() -> Self {
        Self::Store(StoreFailure::of_entry(StoreError::Corrupt))
    }
}

impl From<AppError> for Fail {
    fn from(error: AppError) -> Self {
        match error {
            AppError::Refused(ClientRefusal::NotNow(_)) => Self::NotNow,
            // A store that fails for now, or holds a value that doesn't read, holds the
            // entry: a valid message is never consumed by a store failure (Dispatch spec 8.2).
            AppError::Store(error) => Self::Store(StoreFailure::from(error)),
            AppError::Protocol(failure) => Self::Store(failure),
            // Any other client error from a receive context (such as a corrupt local claim
            // view or an unexpected usage refusal) is not a malformed incoming message: park
            // the entry instead of dropping and consuming it (Dispatch spec 8.2).
            AppError::InvalidData(_)
            | AppError::Refused(_)
            | AppError::Alarm(_)
            | AppError::ExpiredUnsent
            | AppError::Dispatch(_)
            | AppError::Transport(_)
            | AppError::PushRelay(_)
            | AppError::NotAnsweringAsAccount { .. }
            | AppError::Kept { .. }
            | AppError::Ahead { .. }
            | _ => Self::corrupt(),
        }
    }
}

impl From<paykit_lib::Error> for Fail {
    fn from(_: paykit_lib::Error) -> Self {
        Self::Drop("the message's record doesn't serialize".into())
    }
}

/// A `resend_request` received and still to be answered (`p/ans/<seq>/<msg_id>`).
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueuedAnswer {
    /// The `seq` and `msg_id` it was read at, which its key names.
    pub(crate) seq: u64,
    pub(crate) msg_id: String,
    #[serde(with = "serde_b64")]
    pub(crate) requester: [u8; 32],
    pub(crate) cert: SignedDoc,
    pub(crate) body: Map<String, Value>,
}

impl std::fmt::Debug for QueuedAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("QueuedAnswer(..)")
    }
}

/// Check the payer's floor before taking any further one-time request, `one_time_request`,
/// from a sender it saw unblocked (Paykit spec 8.1).
pub(crate) fn check_before_effect(
    cx: &ReceiveContext<'_>,
    sender: &[u8; 32],
    one_time_request: bool,
) -> Result<(), Fail> {
    let pay = cx
        .cert()
        .scopes()
        .iter()
        .any(|s| s == paykit_lib::scopes::PAY);
    // Only a one-time request waits for the raise of its sender's unblock: the floor applies to
    // it alone, and every other entry goes on under its own rules (Paykit spec 8.1; Paykit
    // wire 5.6, Raising).
    if pay
        && one_time_request
        && (crate::floor::owed_raises_at(cx)?.holds_one_time_requests_of(sender)
            || (state::cx_get::<Vec<[u8; 32]>>(cx, key::DENIED)?
                .is_some_and(|deny| deny.contains(sender))
                && !cx.sender_disposition(sender)?.blocked
                && !state::cx_get::<OwnBlockMark>(cx, &key::own_block(sender))?
                    .is_some_and(|mark| mark.blocked())))
    {
        return Err(Fail::wait_for("unblock floor pending"));
    }
    Ok(())
}

/// Whether `stored` is a proof of a payment without a request: one that names no request.
pub(crate) fn is_unrequested_proof(stored: &StoredMessage) -> bool {
    matches!(stored.body(), Body::PaymentProof(_)) && stored.message().refs.is_empty()
}

/// The record key a proof of a payment without a request is kept under while its payment
/// method can't say which settlement it names: no record yet (Paykit spec 8.4, "Opened once
/// verified"). A record key is a keyed hash of the record's collection and natural key
/// (Dispatch spec 9.1), so no record has the all-zero key but by a hash collision; and the
/// binding of a kept proof without a request never reads its record from the key, which is
/// proven when the proof is placed (`state::Stored`). The key is local, and never on the
/// wire.
pub(crate) const NO_RECORD_YET: [u8; 32] = [0; 32];

/// Whether a kept reply's `record` is [`NO_RECORD_YET`]: a proof whose settlement the method
/// couldn't name when it was kept, filed under its record once the method names it
/// (`Paykit::place_kept_replies`).
pub(crate) fn no_record_yet(record: &[u8; 32]) -> bool {
    *record == NO_RECORD_YET
}

/// What became of a proof kept with no record yet when the method was asked about it again
/// (`Paykit::file_unnamed_proof`).
pub(crate) enum Filed {
    /// Filed under its record: the copy's new key and the record key.
    Under(String, [u8; 32]),
    /// Gone: it names no settlement, or the same message is kept under its record already.
    Gone,
    /// Kept as it is: the method can't say now.
    NotNow,
}

/// What the payment method says of the settlement the proof of the step's message names.
pub(crate) type AskSettled<'a> =
    &'a dyn Fn(&paykit_lib::bodies::PaymentProof) -> crate::rail::Settled;

/// Whether the payment method states who paid a payment to an endpoint
/// ([`crate::rail::Rail::states_payer`]).
pub(crate) type StatesPayer<'a> = &'a dyn Fn(&paykit_lib::PaymentEndpointIdentifier) -> bool;

/// The writes `stored`, a message that passed check 10, causes, added to `cx` (module docs).
/// `conflict` is what the Dispatch answered when it refused the step's last batch.
pub(crate) fn effect(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    position: pubky_dispatch_client::app::FeedPosition,
    conflict: Option<&Value>,
    continuity: crate::loss::Continuity,
    settled: AskSettled<'_>,
    states_payer: StatesPayer<'_>,
) -> Result<(), Fail> {
    let seq = position.seq;
    let sender = stored.sender();
    let scopes = cx.cert().scopes().to_vec();
    let pay = scopes.iter().any(|s| s == paykit_lib::scopes::PAY);
    let payee = paykit_lib::scopes::acts_as_payee(&scopes);
    note_cursor_time(cx, stored)?;
    match stored.body() {
        Body::PaymentRequest(_) if pay => {
            let target =
                ActivityTarget::payer(natural_key::request_record(&sender, &stored.hash()));
            let held = intake_activity(cx, &target, RecordSide::Payer)?;
            // Over a disputed record, a divergent delete among them, the request is kept for
            // the record, not decided on what the copy holds (`content_disputed`).
            if let Some(record) = held
                .as_ref()
                .filter(|r| crate::records::content_disputed(r))
            {
                crate::divergent::step_keep(cx, record, stored, seq, None, false)?;
                return note_peer(cx, &sender, stored);
            }
            // Only the creation of a request record is limited (Paykit spec 8.1, "Requests
            // not yet accepted"): never a write over a record the app holds. One of which it
            // keeps a copy over the delete isn't at the Dispatch: the write creates it again.
            let again = held.as_ref().is_some_and(|held| held.deleted);
            let opens = again || !holds_activity(held.as_ref());
            let here = !again && activity_bytes(held.as_ref()).is_some();
            if here || admits_new_state(cx, &sender, &scopes, stored)? {
                let record_key = cx.record_key(&target.record_target())?;
                if opens && !crate::open_requests::step_admits(cx, stored, &record_key)? {
                    return Ok(());
                }
                let ops = cx.len();
                // A one-time request that came back after a block opens its record held for
                // the user's confirmation (`manual_only`), and so does an old request that
                // nothing shows to be new (Paykit spec 6.1, "A request that arrives").
                let one_time =
                    matches!(stored.body(), Body::PaymentRequest(r) if !r.is_recurring());
                if !here
                    && (one_time && came_back_from_block(cx, &sender, stored, continuity)?
                        || step_opens_by_hand(cx, held.as_ref(), stored, seq, None)?)
                {
                    place_manual_only(
                        cx,
                        &target,
                        sender,
                        stored,
                        position,
                        continuity.recovery_from,
                    )?;
                } else {
                    place(
                        cx,
                        &target,
                        sender,
                        Role::Request,
                        stored,
                        position,
                        continuity.recovery_from,
                    )?;
                    // A record this step opens without the mark is checked again once the
                    // read is done: a raise of the block floor the read took before this
                    // entry isn't committed yet, so this step doesn't see it
                    // (`crate::floor`).
                    // One opened while an own write of the floor is still kept waits the same
                    // way: the check runs only once the client no longer keeps that write, and
                    // then against the floor this app holds, the higher of the floor when it
                    // opened and the floor that write wrote (Paykit wire 5.6, Rewriting the
                    // floor).
                    if !here && one_time {
                        keep_local(cx, local(&key::floor_opened(&record_key), &true)?);
                    }
                }
                if opens && cx.len() > ops {
                    crate::open_requests::step_recorded(cx, stored, &record_key)?;
                }
                note_peer(cx, &sender, stored)?;
            }
        }
        Body::PaymentRequestAcceptance(_)
        | Body::PaymentRequestRejection(_)
        | Body::PaymentProof(_)
            if payee =>
        {
            payer_reply(
                cx,
                stored,
                position,
                &scopes,
                continuity.recovery_from,
                settled,
                states_payer,
            )?;
        }
        Body::PaymentRequestCancellation(_) => {
            let Some(request) = stored.message().refs.first().copied() else {
                return Ok(());
            };
            let payer_target =
                ActivityTarget::payer(natural_key::request_record(&sender, &request));
            let label = stored.body().label();
            let sender_scopes = stored.cert().scopes();
            let stop = pay && crate::requests::payee_cancels(stored);
            let reply = writes_payee_label(&scopes, label)
                && paykit_lib::kinds::may_send(
                    paykit_lib::Kind::PaymentRequestCancellation,
                    paykit_lib::kinds::Side::Payer,
                    sender_scopes,
                    label,
                );
            if !stop {
                if reply {
                    payer_reply(
                        cx,
                        stored,
                        position,
                        &scopes,
                        continuity.recovery_from,
                        settled,
                        states_payer,
                    )?;
                }
                return Ok(());
            }
            let payee_target =
                ActivityTarget::payee(natural_key::request_record(&cx.identity(), &request), label);
            let payer_record = cx.record(&payer_target.record_target())?;
            if has_original(cx, &payer_target, payer_record.as_ref())? {
                return keep_cancellation(cx, &payer_target, stored, position, true);
            }
            let mut owed = holds_activity(payer_record.as_ref());
            for (_, crate::stored::BoundNote { note, message }) in
                state::cx_scan(cx, &key::stored_notes_of(&sender))?
            {
                if note.placed {
                    continue;
                }
                if matches!(message.body(), Body::PaymentRequest(_)) && message.hash() == request {
                    return keep_cancellation(cx, &payer_target, stored, position, true);
                }
                owed |= crate::stored::named_request(&message) == Some(request);
            }
            // A bound original identifies a sale even when a sibling signed it. A delete,
            // unreadable row or stored message merely referring to the hash does not.
            if writes_payee_label(&scopes, label) {
                let sale = cx.record(&payee_target.record_target())?;
                if has_original(cx, &payee_target, sale.as_ref())? {
                    if reply {
                        payer_reply(
                            cx,
                            stored,
                            position,
                            &scopes,
                            continuity.recovery_from,
                            settled,
                            states_payer,
                        )?;
                    }
                    return Ok(());
                }
            }
            if !owed {
                hold_while_unlisted(cx, RecordSide::Payer)?;
            }
            if !reply && owed {
                return keep_cancellation(cx, &payer_target, stored, position, true);
            }
            if reply {
                // A record of this sale the app holds sealed under a scope key it doesn't hold
                // yet is no new state: counted for the sender's block or flag, its payer's
                // cancellation would be lost, so the entry waits for the key, as at an app
                // that only sells (Paykit spec 8.1, "Stored entries"). The stop of a request
                // to pay waits for no key: owed, it is kept below, and of a request not held
                // it is new state, which a sender not admitted adds none of.
                if !owed && sender_admitted(cx, &sender, &scopes)? == Some(false) {
                    wait_for_key(cx, &payee_target)?;
                }
                hold_while_unlisted(cx, RecordSide::Payee)?;
            }
            let admitted = admits_new_state(cx, &sender, &scopes, stored)?;
            if !owed && !admitted {
                return Ok(());
            }
            let writes = cancellation_writes(cx, &payer_target, stored, position, owed)?;
            let ordinary = if reply && admitted {
                keep_reply(cx, &payee_target, stored, position)
            } else {
                Ok(())
            };
            if owed && matches!(ordinary, Err(Fail::AwaitAdmission)) && !writes.is_empty() {
                let mut custody = AdmissionCustody::default();
                for write in writes {
                    custody.try_push(write).map_err(|refusal| {
                        Fail::Store(StoreFailure::of_entry(StoreError::Other(
                            refusal.to_string(),
                        )))
                    })?;
                }
                return Err(Fail::AwaitAdmissionWithCustody(custody));
            }
            for write in writes {
                keep_local(cx, write);
            }
            ordinary?;
        }
        Body::PaymentReceipt(receipt) if pay => {
            receipt_effect(
                cx,
                stored,
                position,
                receipt.attempt_id,
                shows_no_claim(conflict),
                continuity.recovery_from,
            )?;
        }
        Body::PaymentPeriodDetails(_) if pay => {
            period_details_effect(cx, stored, position, &scopes, continuity.recovery_from)?;
        }
        Body::PrivatePaymentList(_) if pay => {
            let target = list_target(&sender, &stored.message().from.app_id);
            let record = cx.record(&target)?;
            let held = holds_record(record.as_ref().map(|held| &held.content));
            if !held {
                hold_while_unlisted(cx, RecordSide::Payer)?;
            }
            if held || admits_new_state(cx, &sender, &scopes, stored)? {
                list_effect(cx, stored, seq, continuity)?;
                note_peer(cx, &sender, stored)?;
            }
        }
        Body::ResendRequest(_) => {
            if !admits_new_state(cx, &sender, &scopes, stored)? {
                return Ok(());
            }
            let queued = QueuedAnswer {
                seq,
                msg_id: stored.message().msg_id.clone(),
                requester: sender,
                cert: stored.cert().signed().clone(),
                body: stored.message().body.clone(),
            };
            keep_local(
                cx,
                local(&key::answer(seq, &stored.message().msg_id), &queued)?,
            );
        }
        // Allowances (Paykit spec 8.3): the four messages go into the `allowances` record, an
        // end kept first as the stop; a notice changes only the executor's consent list.
        Body::AllowanceProposal(_)
        | Body::AllowanceAcceptance(_)
        | Body::AllowanceRejection(_)
        | Body::AllowanceEnd(_)
            if scopes.iter().any(|s| s == "paykit_allowance") =>
        {
            crate::allowances::receive_effect(cx, stored, position, &scopes)?;
        }
        Body::ExecutorNotice(notice) if scopes.iter().any(|s| s == "paykit_allowance_execute") => {
            crate::allowances::notice_effect(cx, notice)?;
        }
        Body::PrivatePaymentListRequest(request) => {
            crate::publish::answers::note(cx, stored, &scopes, request)?;
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn local<T: Serialize>(key: &str, value: &T) -> Result<LocalWrite, Fail> {
    state::local_put(key, value).map_err(|_| Fail::corrupt())
}

/// Add `write` to the step's local writes. Past the step's bound
/// ([`pubky_dispatch_client::app::MAX_STEP_LOCAL_BYTES`]) the context refuses it and marks
/// the step; the step goes on, and the client stores the entry as too large once the step
/// applies (Dispatch spec 8.2). Dropping the message here instead would consume a valid
/// entry, so the refusal is not passed on.
pub(crate) fn keep_local(cx: &mut ReceiveContext<'_>, write: LocalWrite) {
    if let Err(error) = cx.local(write) {
        debug_assert!(
            matches!(error, AppError::Refused(ClientRefusal::Usage(_))),
            "{error:?}"
        );
    }
}

/// Keep the acceptance time of the latest Paykit entry the receive step passed, with the
/// cursor move: a backup carries it, and a restore asks the counterparties to re-send from
/// it (`hold.rs`, Paykit spec 7.2).
fn note_cursor_time(cx: &mut ReceiveContext<'_>, stored: &StoredMessage) -> Result<(), Fail> {
    let Some(at) = stored.accepted_at() else {
        return Ok(());
    };
    note_cursor_time_at(cx, at)
}

/// [`note_cursor_time`] of an entry accepted at `at`.
pub(crate) fn note_cursor_time_at(cx: &mut ReceiveContext<'_>, at: u64) -> Result<(), Fail> {
    let held = state::cx_get::<u64>(cx, key::CURSOR_TIME)?.unwrap_or(0);
    if at > held {
        keep_local(cx, local(key::CURSOR_TIME, &at)?);
    }
    Ok(())
}

/// Whether the spam rule (Paykit wire 4.1, Dispatch spec 7) lets a message from `sender`
/// create state, asked only of a message no held record matches. An app without `paykit_contacts`
/// can't read the lists, and gates nothing. At one holding it, a message from a sender the
/// user blocked or the service flagged is only counted, in the effect's batch; while the
/// app's copy of the lists isn't known to be complete, the message waits until the lists
/// are read. The copy is incomplete when the client says so (`lists_as_of_ms: None`), or
/// when the SDK's due read failed ([`key::LISTS_READ`] absent). A copy older than the
/// refresh interval may miss a flag, and [`Paykit::refresh_lists_when_due`] runs before the
/// next read of the feed. A failed store read holds the message too: it is never read as a
/// clean sender. A block of `sender` this app wrote and the list doesn't show yet (`bk/`)
/// counts at once, failing closed: the client's copy of the lists shows it only once the
/// list does. An unblock this app wrote never overrides the copy here, kept unanswered or
/// not: the copy decides at every read. A step can't ask the client what became of the
/// unblock's batch, which the Dispatch may refuse for good when the client's read sends it
/// again before the feed, and a sender the copy shows blocked gets only a count (Paykit
/// wire 4.1). An unblock the Dispatch applied lets the sender through all the same: the
/// service refuses a denied sender's appends (Dispatch spec 7), and the copy drops the sender
/// at the client's commit of the applied unblock, or at the feed's `deny.delete` item,
/// which comes before any message the sender appends after the unblock.
pub(crate) fn admits_new_state(
    cx: &mut ReceiveContext<'_>,
    sender: &[u8; 32],
    scopes: &[String],
    stored: &StoredMessage,
) -> Result<bool, Fail> {
    admits_new_state_of(
        cx,
        sender,
        scopes,
        &stored.message().msg_id,
        stored.accepted_at().unwrap_or(0),
    )
}

/// What the app's copy of the lists says of a sender of new state ([`admits_new_state`]),
/// read only.
pub(crate) enum SenderHold {
    /// The copy isn't known to be complete.
    Unknown,
    /// Neither blocked nor flagged, or the app can't read the lists.
    Admitted,
    /// Blocked by the user's list or this app's own block mark.
    Blocked,
    /// Flagged by the service only.
    Flagged,
}

/// What an app reading the lists knows of a sender's standing, for [`hold_of`].
pub(crate) struct Standing {
    /// The app has read the lists (`lr`).
    pub(crate) lists_read: bool,
    /// The copy of the lists is known to be complete now.
    pub(crate) lists_complete: bool,
    /// Blocked by the user's list or this app's own block mark.
    pub(crate) blocked: bool,
    /// Flagged by the service; `None` when the copy of the flagged senders isn't kept, as one
    /// past [`crate::marks::MAX_FLAGGED_COPY`] isn't.
    pub(crate) flagged: Option<bool>,
}

/// The spam rule's view of a sender (Paykit wire 4.1), the one rule the receive step and a
/// stored entry's later write both judge by: unknown until the lists are read and their copy
/// is complete; then blocked, flagged or admitted. A sender whose flagged state isn't kept
/// counts as flagged, so its new state is never let through unseen, and a stored entry held
/// so is given up at its 30 days rather than waiting for good.
pub(crate) fn hold_of(standing: &Standing) -> SenderHold {
    if !standing.lists_read || !standing.lists_complete {
        SenderHold::Unknown
    } else if standing.blocked {
        SenderHold::Blocked
    } else if standing.flagged != Some(false) {
        SenderHold::Flagged
    } else {
        SenderHold::Admitted
    }
}

fn sender_hold(
    cx: &mut ReceiveContext<'_>,
    sender: &[u8; 32],
    scopes: &[String],
) -> Result<SenderHold, Fail> {
    if !reads_lists(scopes) {
        return Ok(SenderHold::Admitted);
    }
    let standing = cx.sender_disposition(sender)?;
    let own_block = state::cx_get::<OwnBlockMark>(cx, &key::own_block(sender))?
        .is_some_and(|mark| mark.blocked());
    Ok(hold_of(&Standing {
        lists_read: state::cx_get::<u64>(cx, key::LISTS_READ)?.is_some(),
        lists_complete: standing.lists_as_of_ms.is_some(),
        blocked: own_block || standing.blocked,
        flagged: Some(standing.flagged),
    }))
}

/// Whether [`admits_new_state`] would let `sender`'s new state through, read only: nothing
/// is counted or written. `Some(true)` at an app that can't read the lists or for a sender
/// neither blocked (by the user's list or this app's own block mark) nor flagged;
/// `Some(false)` for one blocked or flagged; `None` while the app's copy of the lists isn't
/// known to be complete. A caller that takes a message without asking admission, because it
/// updates a record the app holds, asks this before treating the message as evidence from
/// an admitted sender: a message a blocked or flagged sender sends shows nothing new
/// (Paykit spec 8.1, 9).
pub(crate) fn sender_admitted(
    cx: &mut ReceiveContext<'_>,
    sender: &[u8; 32],
    scopes: &[String],
) -> Result<Option<bool>, Fail> {
    Ok(match sender_hold(cx, sender, scopes)? {
        SenderHold::Unknown => None,
        SenderHold::Admitted => Some(true),
        SenderHold::Blocked | SenderHold::Flagged => Some(false),
    })
}

pub(crate) fn admits_new_state_of(
    cx: &mut ReceiveContext<'_>,
    sender: &[u8; 32],
    scopes: &[String],
    msg_id: &str,
    accepted_at_ms: u64,
) -> Result<bool, Fail> {
    let blocked = match sender_hold(cx, sender, scopes)? {
        SenderHold::Unknown => return Err(Fail::wait_for("sender lists unknown")),
        SenderHold::Admitted => return Ok(true),
        SenderHold::Blocked => true,
        SenderHold::Flagged => false,
    };
    // Counted because the user blocked the sender: dropped as one never processed, to ask
    // for again once it is unblocked (`marks.rs`, Paykit spec 8.1). One counted only because
    // the service flagged its sender is counted, its pair kept.
    if blocked {
        mark_blocked(cx, sender, msg_id, accepted_at_ms)?;
    }
    let kept = key::spam(sender);
    let count = state::cx_get::<u64>(cx, &kept)?.unwrap_or(0);
    keep_local(cx, local(&kept, &count.saturating_add(1))?);
    Ok(false)
}

/// Count `stored`, from `sender` the user blocked, in the sender's mark (`bd/<sender>`,
/// `marks.rs`, [`crate::marks::count_blocked`]), with its `msg_id` among the pairs to forget
/// once the step has committed ([`crate::Paykit::forget_blocked_pairs`]). The entry is held
/// instead, so none is lost and no pair is left unforgotten: while the mark already names
/// [`crate::marks::MAX_PENDING_FORGETS`] pairs, or while past the bound on marks every mark
/// that could go still names pairs to forget. A mark the bound drops before it asked raises
/// the notice that its window can no longer come back: at once when it names no request as
/// queued; otherwise the notice is kept owed in the commit that drops the mark
/// ([`crate::marks::LostOwed`]), and the pass after the read tells it unless the outbox shows
/// that request delivered before the mark's expiry. Past [`crate::marks::MAX_LOST_OWED`]
/// notices owed, the entry is held instead. A request still queued isn't cancelled: the
/// host's next flush may still deliver it after the notice, and its window's messages then
/// come back.
fn mark_blocked(
    cx: &mut ReceiveContext<'_>,
    sender: &[u8; 32],
    msg_id: &str,
    at: u64,
) -> Result<(), Fail> {
    let held_entry = || Fail::wait_for("blocked sender mark pending");
    let msg_id = msg_id.to_owned();
    let family = MarkFamily::Blocked;
    let mark_key = family.key(sender);
    let held = state::cx_get::<crate::marks::DropMark>(cx, &mark_key)?;
    if held
        .as_ref()
        .is_some_and(|mark| mark.pending_forget.len() >= crate::marks::MAX_PENDING_FORGETS)
    {
        return Err(held_entry());
    }
    let others: Vec<crate::marks::DropMark> = match held {
        Some(_) => Vec::new(),
        None => state::cx_scan::<crate::marks::DropMark>(cx, family.prefix())?
            .into_iter()
            .map(|(_, mark)| mark)
            .collect(),
    };
    let raised = state::cx_get::<u64>(cx, key::CURSOR_TIME)?.unwrap_or(at);
    match crate::marks::count_blocked(held, &others, *sender, (at, at), true) {
        crate::marks::BlockedCount::Put { mut mark, evicted } => {
            if let Some(gone) = evicted {
                let mut tx = Tx::default();
                match (gone.delivered, &gone.queued) {
                    // Whether the request it names was delivered is the outbox's to answer,
                    // which this step can't read: the notice is owed, in this commit, so the
                    // mark goes now and the bounds hold. Nothing is written before the bound
                    // on notices owed is checked: an entry held there changes nothing.
                    (false, Some(queued)) => {
                        let owed = state::cx_scan::<crate::marks::LostOwed>(cx, key::LOST_OWED)?;
                        if owed.len() >= crate::marks::MAX_LOST_OWED {
                            return Err(held_entry());
                        }
                        tx.put(
                            &key::lost_owed(&gone.sender, &queued.msg_id),
                            &crate::marks::LostOwed::of(&gone, queued, raised),
                        )
                        .map_err(|_| Fail::corrupt())?;
                    }
                    _ => crate::marks::tell_lost_if_unasked(&mut tx, &gone, raised)
                        .map_err(|_| Fail::corrupt())?,
                }
                tx.delete(&family.key(&gone.sender));
                for write in tx.into_writes() {
                    keep_local(cx, write);
                }
            }
            if !mark.pending_forget.contains(&msg_id) {
                mark.pending_forget.push(msg_id);
            }
            keep_local(cx, local(&mark_key, &*mark)?);
            Ok(())
        }
        // A real message's new mark is never the one dropped; past the bound with every
        // mark naming pairs still to forget, it waits.
        crate::marks::BlockedCount::Held | crate::marks::BlockedCount::Dropped => Err(held_entry()),
    }
}

/// Whether `stored`, a request from `sender`, may have come back after a block (`marks.rs`):
/// its signed `created_at` is earlier than its sender's block mark's latest time, or the
/// block floor, the identity's or the raise this app owes, plus the clock tolerance, or the
/// floor can't be read or needs rewriting, with `continuity`: the loss the client follows, as
/// it has told it in this read, and its lower floor writes refused; and the loss bound kept
/// (`crate::floor`). Such a request is paid only by hand: it is never paid
/// automatically, by this app or another own app's executor (`manual_only`, Paykit wire 5.3;
/// Paykit spec 8.1, "Blocked counterparties").
fn came_back_from_block(
    cx: &ReceiveContext<'_>,
    sender: &[u8; 32],
    stored: &StoredMessage,
    continuity: crate::loss::Continuity,
) -> Result<bool, Fail> {
    let (lost, refused_lower) = (continuity.recovery_from, continuity.floor_refused_lower);
    let mark = state::cx_get::<crate::marks::DropMark>(cx, &MarkFamily::Blocked.key(sender))?;
    let owed = crate::floor::owed_raises_at(cx)?.to_ms();
    let target = crate::floor::floor_target(&cx.identity());
    let held = cx.record(&target)?;
    let seen = cx.record_seen(&cx.record_key(&target)?)?;
    let kept = state::cx_get::<crate::floor::FloorKept>(cx, key::FLOOR_KEPT)?.unwrap_or_default();
    // The loss bound kept: the loss step writes it in the receive that follows a loss. One
    // whose declaration time isn't known holds (Paykit wire 5.6, Rewriting the floor); with
    // no loss named, no window is kept for one.
    let window = match (lost, kept.loss_bound_ms) {
        (None, None) => None,
        _ => state::cx_get::<crate::loss::LossBoundary>(cx, key::LOSS_BOUNDARY)?,
    };
    // The same rule as every other reader ([`crate::loss::loss_bound_of`]); the step can't
    // read the client's view of a loss it follows, whose step writes its bound first.
    let bound = crate::loss::loss_bound_of(&kept, window.as_ref(), None);
    // The record as the service holds it now ([`crate::floor::FloorView`]): the condition
    // the client gives tells an absence since, and the refused lower write read before the
    // step one this write still is.
    let condition = match held.as_ref() {
        Some(record) if record.flagged || !kept.absence_unlawful(lost) => {
            Some(cx.record_condition(&cx.record_key(&target)?)?)
        }
        _ => None,
    };
    // A lower floor refused in this read is the one the client's regression check has just
    // judged, against the mark it still holds, when the verdict names the write the client
    // flagged: the first write after the version the app holds, at the condition's version
    // ([`crate::loss::Continuity::floor_verdict`]). One refused before it, the version the
    // client's flagged writes gave, counts while the condition still names it
    // ([`crate::floor::FloorView::of`]). Any other flagged write needs rewriting.
    let seen_floor = seen
        .as_deref()
        .and_then(|seen| paykit_lib::records::BlockFloorRecord::read(seen).ok())
        .map(|record| record.floor_ms);
    let refused_now = match (&condition, held.as_ref(), continuity.floor_verdict) {
        (Some(Condition::RecordVersion { version, .. }), Some(record), Some(verdict))
            if record.flagged
                && verdict.refused_lower
                && verdict.built_on == record.version
                && seen_floor == Some(verdict.over) =>
        {
            Some(*version)
        }
        _ => None,
    };
    let view = match (held.as_ref(), condition.as_ref()) {
        (Some(_), Some(condition)) => {
            crate::floor::FloorView::of(
                held.as_ref(),
                condition,
                refused_now.or(refused_lower),
                lost,
                // Taken as listed: a write the listing may yet show counts as absent, which
                // holds a request rather than letting one through.
                true,
            )
        }
        _ => crate::floor::FloorView::from(held.as_ref()),
    };
    let shared = crate::floor::shared_floor_of(view, seen.as_deref(), kept, lost, bound);
    Ok(came_back_by(
        stored,
        mark.map(|mark| mark.latest_ms),
        shared,
        owed,
    ))
}

/// Whether `stored`, signed at its `created_at`, is dated before `latest`, its sender's
/// block mark's latest time, plus the clock tolerance, or before the block floor, `shared`
/// or `owed` ([`crate::floor::dated_before`]).
fn came_back_by(
    stored: &StoredMessage,
    latest: Option<u64>,
    shared: crate::floor::SharedFloor,
    owed: Option<u64>,
) -> bool {
    let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
    let created = stored.message().created_at_ms;
    latest.is_some_and(|time| created < time.saturating_add(tolerance))
        || crate::floor::dated_before(stored, shared, owed)
}

impl Paykit {
    /// Whether `stored` is a one-time request that came back after the user's block
    /// ([`came_back_from_block`]), as the app's state shows it now: for a request written
    /// after its first read, or shown before it is.
    ///
    /// # Errors
    ///
    /// A store failure, or a corrupt mark.
    pub(crate) async fn came_back_from_block(
        &self,
        stored: &StoredMessage,
    ) -> crate::error::Result<bool> {
        if !matches!(stored.body(), Body::PaymentRequest(r) if !r.is_recurring()) {
            return Ok(false);
        }
        let mark = self
            .local_get::<crate::marks::DropMark>(&MarkFamily::Blocked.key(&stored.sender()))
            .await?;
        let latest = mark.map(|mark| mark.latest_ms);
        let tolerance = pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
        Ok(latest
            .is_some_and(|time| stored.message().created_at_ms < time.saturating_add(tolerance))
            || self.floor_holds(stored).await?)
    }
}

/// Whether a read of the lists failed only because its answer is too large for one commit of
/// the client's copy (Dispatch wire 7.4.6): the read is taken as one that failed
/// ([`Paykit::lists_read_not_kept`]), never as a store that stopped.
pub(crate) fn lists_not_kept(error: &AppError) -> bool {
    matches!(
        error,
        AppError::Store(pubky_dispatch_client::error::StoreError::TooLarge { .. })
    )
}

/// Keep the flagged senders a read of the lists gave (`fg`), in `tx`: none past
/// [`crate::marks::MAX_FLAGGED_COPY`], so that every sender's flagged state counts as not
/// known, which holds every ask of a block's mark (`marks.rs`).
fn put_flagged(
    tx: &mut Tx,
    flagged: &[pubky_dispatch_client::client::answers::Flagged],
) -> crate::error::Result<()> {
    if flagged.len() > crate::marks::MAX_FLAGGED_COPY {
        tx.delete(key::FLAGGED);
        return Ok(());
    }
    let copy: Vec<[u8; 32]> = flagged.iter().map(|f| f.pubky).collect();
    tx.put(key::FLAGGED, &copy)?;
    Ok(())
}

/// Whether an app with `scopes` reads the lists: `paykit_contacts` gives `lists.read`.
pub(crate) fn reads_lists(scopes: &[String]) -> bool {
    scopes.iter().any(|s| s == paykit_lib::scopes::CONTACTS)
}

/// Note a counterparty with Paykit activity, for re-sends after a `missed` item or a
/// provider loss (Paykit spec 9, Dispatch spec 12.6).
pub(crate) fn note_peer(
    cx: &mut ReceiveContext<'_>,
    pubky: &[u8; 32],
    stored: &StoredMessage,
) -> Result<(), Fail> {
    let (peer, at) = peer_note(pubky, stored);
    keep_local(cx, local(&peer, &at)?);
    Ok(())
}

/// The note of `pubky` as a counterparty with Paykit activity (`peer/`), for re-sends after
/// a `missed` item or a provider loss (Paykit spec 9, Dispatch spec 12.6): its key, and the
/// acceptance time of `stored`, the message that shows it. A request or a Private Payment
/// List notes its sender, at its first read and at a stored entry's later write alike.
pub(crate) fn peer_note(pubky: &[u8; 32], stored: &StoredMessage) -> (String, u64) {
    (key::peer(pubky), stored.accepted_at().unwrap_or(0))
}

/// The value of the record the app holds at `target`, if it holds a readable one.
fn held_value(cx: &ReceiveContext<'_>, target: &ActivityTarget) -> Result<Option<Vec<u8>>, Fail> {
    Ok(cx.record(&target.record_target())?.and_then(activity_value))
}

/// A decision can read these bytes only if the next write still uses the signed
/// operation that supplied them.
fn activity_value(held: SharedRecord) -> Option<Vec<u8>> {
    match held.content {
        RecordContent::Value(value) if !held.different_write_at_held_version => Some(value),
        _ => None,
    }
}

/// [`activity_value`] of a record that stays held.
fn activity_bytes(held: Option<&SharedRecord>) -> Option<&[u8]> {
    held.filter(|held| !held.different_write_at_held_version)?
        .content
        .value()
}

/// Hold the entry while the record at `target` holds a value not open only for want of its
/// scope key (Dispatch spec 3.5), as the client holds one whose write it can't seal yet: such
/// a value opens once the key comes, so it is neither absent nor a value that doesn't read,
/// and a message about it is read again then. Written over now, it would lose what it holds
/// unseen. The app may hold the current epoch's key and not the one the value is sealed at,
/// as with a bundle that came in parts, so the context's own wait doesn't cover it
/// ([`Fail::AwaitsKey`]).
fn wait_for_key(cx: &ReceiveContext<'_>, target: &ActivityTarget) -> Result<(), Fail> {
    wait_for_record_key(cx, &target.record_target())
}

/// [`wait_for_key`] for the record at any client target, such as an `allowances` record.
pub(crate) fn wait_for_record_key(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
) -> Result<(), Fail> {
    record_with_key(cx, target).map(|_| ())
}

pub(crate) fn record_with_key(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
) -> Result<Option<SharedRecord>, Fail> {
    let held = cx.record(target)?;
    if let Some(RecordContent::Unreadable(Unopened::KeyNotHeld { data_epoch })) =
        held.as_ref().map(|record| &record.content)
    {
        return Err(Fail::AwaitsKey {
            data_epoch: *data_epoch,
        });
    }
    Ok(held)
}

/// `value`, the activity record value the app's copy holds at `target`, read bound to its
/// key ([`crate::records::bind_activity`]), as the later writes read it
/// ([`crate::Paykit::held_activity`]): `None` for a value that doesn't read or bind, which
/// the reader doesn't act on (Paykit wire 5.3).
fn bound_activity(
    cx: &ReceiveContext<'_>,
    target: &ActivityTarget,
    value: &[u8],
) -> Result<Option<paykit_lib::records::ActivityRecord>, Fail> {
    let key = cx.record_key(&target.record_target())?;
    Ok(crate::records::bind_activity(
        value,
        &cx.identity(),
        target.side.side(),
        target.label().as_ref(),
        &key,
        |t| cx.record_key(t).ok(),
    ))
}

/// Whether the app's copy holds the record at `target` ([`holds_record`]).
fn held_request(cx: &ReceiveContext<'_>, target: &ActivityTarget) -> Result<bool, Fail> {
    Ok(holds_activity(cx.record(&target.record_target())?.as_ref()))
}

/// Is the exact signed parent readable at this side's derived physical key?
fn has_original(
    cx: &ReceiveContext<'_>,
    target: &ActivityTarget,
    held: Option<&SharedRecord>,
) -> Result<bool, Fail> {
    let Some(value) = held.and_then(|r| r.content.value()) else {
        return Ok(false);
    };
    Ok(bound_activity(cx, target, value)?
        .is_some_and(|r| crate::requests::request_of(&r).is_some()))
}

/// A signed delete disputed at its version cannot show the request is gone. Its
/// cancellation stays protected on admission, under capacity and as it ages.
pub(crate) fn holds_activity(held: Option<&SharedRecord>) -> bool {
    held.is_some_and(|r| crate::records::content_disputed(r) || holds_record(Some(&r.content)))
}

/// Whether `content`, what the app's copy holds at a record, is a record held, for the stop a
/// payee's cancellation keeps: any content but a delete, a value that doesn't read and one
/// sealed under a scope key the app doesn't hold yet included. A stop for a request held
/// stays until it is placed; one for a request not held is bounded ([`keep_cancellation`]).
/// An Allowance end kept as the stop follows the same rule (`allowances.rs`).
pub(crate) fn holds_record(content: Option<&RecordContent>) -> bool {
    content.is_some_and(|content| *content != RecordContent::Deleted)
}

/// The value held at `target`, which is of `side`: `None` for none, or one that isn't
/// open or is deleted. The entry is held instead while the value waits for its scope key
/// ([`wait_for_key`]), and while the record is absent or deleted and the app's copy of
/// `side` may lack records ([`hold_while_unlisted`]): the copy decides nothing then, a
/// delete it holds included, which a later write at the Dispatch may have replaced.
fn held_or_unlisted(
    cx: &ReceiveContext<'_>,
    target: &ActivityTarget,
    side: RecordSide,
) -> Result<Option<Vec<u8>>, Fail> {
    Ok(intake_activity(cx, target, side)?.and_then(activity_value))
}

/// The record an incoming activity message can classify. A missing scope key
/// holds the original entry even when a different write at the same version is current.
fn intake_activity(
    cx: &ReceiveContext<'_>,
    target: &ActivityTarget,
    side: RecordSide,
) -> Result<Option<SharedRecord>, Fail> {
    let held = record_with_key(cx, &target.record_target())?;
    if !holds_activity(held.as_ref()) {
        hold_while_unlisted(cx, side)?;
    }
    Ok(held)
}

/// [`held_or_unlisted`] for the record at any client target, such as an `allowances`
/// record, of `side`.
pub(crate) fn held_or_unlisted_at(
    cx: &ReceiveContext<'_>,
    target: &RecordTarget,
    side: RecordSide,
) -> Result<Option<Vec<u8>>, Fail> {
    let record = record_with_key(cx, target)?;
    if !holds_record(record.as_ref().map(|held| &held.content)) {
        hold_while_unlisted(cx, side)?;
    }
    Ok(record.and_then(|held| held.content.value().map(<[u8]>::to_vec)))
}

/// Hold the entry while the app's copy of `side`'s records may lack records (Paykit spec
/// 8.1, "Records not listed yet"): after a restore, a `missed` item, or under another
/// certificate than the one they were listed under, until Paykit has listed them. The rule
/// is [`crate::hold::side_unlisted`], read per entry from the context's certificate and
/// Paykit's state (`nl`, `ml`, `lc`), so an entry after a certificate or a `missed` item
/// the same read took is held too. The client retries the original entry on later reads.
pub(crate) fn hold_while_unlisted(cx: &ReceiveContext<'_>, side: RecordSide) -> Result<(), Fail> {
    if side_may_lack(cx, side)? {
        return Err(Fail::wait_for("records not listed"));
    }
    Ok(())
}

/// Whether the app's copy of `side`'s records may lack records ([`hold_while_unlisted`]).
pub(crate) fn side_may_lack(cx: &ReceiveContext<'_>, side: RecordSide) -> Result<bool, Fail> {
    let marked = state::cx_get::<bool>(cx, key::RECORDS_UNLISTED)?.is_some()
        || state::cx_get::<bool>(cx, key::MISSED_UNLISTED)?.is_some();
    let listed = match state::cx_get::<SignedDoc>(cx, key::LISTED_CERT)? {
        None => None,
        Some(signed) => {
            Some(AppCert::verify(&signed, &cx.identity()).map_err(|_| Fail::corrupt())?)
        }
    };
    Ok(crate::hold::side_unlisted(
        side,
        marked,
        listed.as_ref(),
        cx.cert(),
    ))
}

/// The activity record held at `target` read and bound to its key and label, as the app's
/// later writes read it (`Paykit::held_activity`): `None` for none, a delete, a value that
/// isn't open, or one that doesn't read or bind. Every decision on who a record's
/// counterparty is takes it from here.
fn held_bound(
    cx: &ReceiveContext<'_>,
    target: &ActivityTarget,
) -> Result<Option<ActivityRecord>, Fail> {
    let Some(value) = held_value(cx, target)? else {
        return Ok(None);
    };
    let key = cx.record_key(&target.record_target())?;
    Ok(crate::records::bind_activity(
        &value,
        &cx.identity(),
        target.side.side(),
        target.label().as_ref(),
        &key,
        |t| cx.record_key(t).ok(),
    ))
}

/// Hold `stored`'s entry unprocessed while the record it goes into is held but can't be read
/// now (Paykit spec 17, question 27): the client reads it
/// again at later reads, and stores it locally after its bounded wait, so the feed goes on
/// meanwhile. Only a message whose record key binds its sender is held so, a request in the
/// payer's record of it: its counterparty is the record's by the key, and one record takes
/// one request. Every other message over such a record is kept as a reply before its record
/// instead, under the spam rule ([`payer_reply`]). Once [`KEPT_MESSAGE_MS`] have passed since
/// its acceptance, on the highest service time verified, the message is given up, the host
/// told ([`NoticeKind::MessageGivenUp`]), and the entry is passed, processed, nothing written.
fn hold_until_it_reads(cx: &mut ReceiveContext<'_>, stored: &StoredMessage) -> Result<(), Fail> {
    hold_entry_for(
        cx,
        stored,
        crate::notices::GivenUpOrigin::HeldUnread,
        "activity record unresolved",
    )
}

/// Hold `stored`'s entry unprocessed, for `reason`, until
/// [`KEPT_MESSAGE_MS`] have passed since its acceptance on the highest service time
/// verified; then give it up, the host told once ([`NoticeKind::MessageGivenUp`], from
/// `origin`), and pass the entry, processed. The caller calls it before queuing any write of
/// the message's own: a message given up is in no record (Paykit spec 8.1).
pub(crate) fn hold_entry_for(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    origin: crate::notices::GivenUpOrigin,
    reason: &'static str,
) -> Result<(), Fail> {
    let accepted_at = stored.accepted_at().ok_or_else(Fail::corrupt)?;
    if !crate::stored::past_window(accepted_at, cx.highest_service_time()) {
        return Err(Fail::wait_for(reason));
    }
    let notice = key::message_notice(&stored.sender(), &stored.message().msg_id);
    if state::cx_get::<KeptNotice>(cx, &notice)?.is_none() {
        let at = cx.highest_service_time().unwrap_or(0);
        let given_up = crate::stored::given_up_notice(stored, at, origin);
        keep_local(cx, local(&notice, &given_up)?);
    }
    Ok(())
}

/// Place `stored` in its `role` of the record at `target`, in the effect's batch, built on
/// the version the app holds. Nothing is written when the record already reflects the
/// message. A message whose sender, `counterparty`, isn't the counterparty of the record
/// held, read and bound ([`held_bound`]), is dropped, never placed nor kept.
///
/// A record held whose value can't be read now (one that doesn't open, or that doesn't read
/// or bind) is never written over by a received message, whoever sends it (Paykit wire
/// 5.3: a reader doesn't act on an invalid record, and the value may hold what another own
/// app stored): the entry is held until the record reads ([`hold_until_it_reads`]). A payer's reply
/// over such a payee record is kept as a reply before its record before this
/// ([`payer_reply`]).
fn held_bound_record(
    cx: &ReceiveContext<'_>,
    target: &ActivityTarget,
    held: Option<&SharedRecord>,
) -> Result<Option<ActivityRecord>, Fail> {
    let Some(value) = held.and_then(|record| match &record.content {
        RecordContent::Value(value) if !record.different_write_at_held_version => Some(value),
        _ => None,
    }) else {
        return Ok(None);
    };
    Ok(bound_activity(cx, target, value)?
        .zip(held)
        .map(|(record, held)| crate::history::over_a_delete(record, held)))
}

fn place(
    cx: &mut ReceiveContext<'_>,
    target: &ActivityTarget,
    counterparty: [u8; 32],
    role: Role,
    stored: &StoredMessage,
    position: FeedPosition,
    recovery_from: Option<u64>,
) -> Result<(), Fail> {
    place_with(
        cx,
        target,
        counterparty,
        role,
        stored,
        position,
        recovery_from,
        false,
        Vec::new(),
    )
}

/// [`place`], setting `manual_only` on a record it opens when `manual_only`, its write only under
/// `conditions`.
#[allow(clippy::too_many_arguments)] // the step's context, the message and its feed position
fn place_with(
    cx: &mut ReceiveContext<'_>,
    target: &ActivityTarget,
    counterparty: [u8; 32],
    role: Role,
    stored: &StoredMessage,
    position: FeedPosition,
    recovery_from: Option<u64>,
    manual_only: bool,
    conditions: Vec<Condition>,
) -> Result<(), Fail> {
    let seq = position.seq;
    wait_for_key(cx, target)?;
    let record_target = target.record_target();
    let held = cx.record(&record_target)?;
    // A held live activity record that disappeared from the service with no delete and no
    // covering provider loss must not be rebuilt at `{0, 0}` from the stale local copy
    // (Paykit spec 6, "A record that disappears").
    if let Some(ref record) = held {
        if record.content.value().is_some() {
            let key = cx.record_key(&record_target)?;
            let condition = cx.record_condition(&key)?;
            if record_disappeared_without_loss(record, &condition, recovery_from) {
                return hold_until_it_reads(cx, stored);
            }
        }
    }
    let read = held_bound_record(cx, target, held.as_ref())?;
    // Whatever is held that doesn't read may have held this message or its answer: nothing is
    // opened over it. Over a delete, which never reads as never written, a record is opened
    // only with the mark (Paykit spec 6.1, "A request that arrives").
    let over_a_delete =
        manual_only && matches!(&held, Some(held) if held.content == RecordContent::Deleted);
    if read.is_none() && held.is_some() && !over_a_delete {
        return hold_until_it_reads(cx, stored);
    }
    // A record that reads names its counterparty: a message about it from anyone else is
    // never placed, written or kept over it, paused or not (Paykit spec 8.1, "Replies before
    // their record"). A record held is never taken for its sender being the counterparty.
    if read
        .as_ref()
        .is_some_and(|record| record.counterparty != counterparty)
    {
        return Err(Fail::Drop(
            "Paykit spec 8.1: a message about a record from anyone but its counterparty".into(),
        ));
    }
    let reads = read.is_some();
    let mut record = read.unwrap_or_else(|| activity::opened(target, counterparty));
    // A payer's reply never takes the response while a different one its inbox accepted
    // earlier is still kept to write, before the record, stored, or over it while its view
    // is divergent: it is only reflected, and the earlier one is the response once written.
    let placed = if role == Role::Response
        && record.response.is_none()
        && activity::replied_before(
            &record,
            stored,
            (stored.accepted_at().ok_or_else(Fail::corrupt)?, seq),
            &step_replies_kept(cx, &cx.record_key(&record_target)?, stored)?,
        ) {
        activity::reflect(&mut record, stored)
    } else {
        activity::place(&mut record, role, stored.clone())
    };
    // Told also when the record reflects the proof already: another own app may have placed it
    // there first, and that app told only its own host.
    if activity::shows_duplicate_payment(target, &record, stored) {
        tell_duplicate_payment(cx, &record_target, counterparty)?;
    }
    // One sent again that the copy over a delete has opens its record again all the same, from
    // that copy: the copy goes once a file accounts for it, and the request with it (Paykit spec
    // 6.1, "A request that arrives").
    let opens_again = role == Role::Request && held.as_ref().is_some_and(|held| held.deleted);
    if !placed && !opens_again {
        return Ok(());
    }
    if opens_again {
        // The bound on open requests counts it by when it came this time (Paykit spec 8.1,
        // "Requests not yet accepted").
        record.request = Some(stored.clone());
    }
    if manual_only && !reads {
        record.manual_only = true;
    }
    // Over a divergent record its user hasn't confirmed, only a stop is written; any other
    // message is kept, and written once the user confirms (Paykit spec 6), as one is while
    // messages kept over the record before it wait to be written. The view is taken either
    // way: a stop written over it leaves the record paused.
    if let Some(held) = held {
        if crate::divergent::step_write_waits(cx, &held, stored, seq)? {
            return crate::divergent::step_keep(
                cx,
                &held,
                stored,
                seq,
                target
                    .settlement
                    .as_ref()
                    .map(|settlement| (settlement, position)),
                reads,
            );
        }
    }
    cx.put_record(&target.record_target(), &record.to_json()?, conditions)?;
    Ok(())
}

/// Tell the user, once per record, that `payer` sent a proof of a second payment for the
/// occurrence at `target` ([`activity::shows_duplicate_payment`]).
fn tell_duplicate_payment(
    cx: &mut ReceiveContext<'_>,
    target: &pubky_dispatch_client::app::RecordTarget,
    payer: [u8; 32],
) -> Result<(), Fail> {
    let subject = SettlementSubject::DuplicateProof {
        record: cx.record_key(target)?,
    };
    let notice = subject.key();
    if !state::cx_holds(cx, &notice)? {
        let at = cx.highest_service_time().unwrap_or(0);
        let kept = KeptNotice::settlement(subject, Some(payer), at);
        keep_local(cx, local(&notice, &kept)?);
    }
    Ok(())
}

/// The payer's replies from the sender of `stored` the app keeps to write into the request
/// record at `record`, in the receive step, each read bound to its key, with its order: those
/// kept before the record (`pr/`), the stored entries' not yet placed (`se/`), and those
/// kept over the record while its view is divergent (`dw/`). Only a reply of the response
/// role to the request `stored` names counts ([`activity::replied_before`]).
fn step_replies_kept(
    cx: &ReceiveContext<'_>,
    record: &[u8; 32],
    stored: &StoredMessage,
) -> Result<Vec<(StoredMessage, crate::records::KeptOrder)>, Fail> {
    let own = cx.identity();
    let sender = stored.sender();
    let mut kept = Vec::new();
    for (_, message) in state::cx_scan::<KeptMessage>(cx, &key::kept_reply(&sender, record, ""))? {
        let reply = message.stored(&own).map_err(|_| Fail::corrupt())?;
        kept.push((reply, ordered(&message)?));
    }
    for (_, crate::stored::BoundNote { note, message }) in
        state::cx_scan(cx, &key::stored_notes_of(&sender))?
    {
        if !note.placed {
            kept.push((message, ordered(&note.message)?));
        }
    }
    kept.extend(crate::divergent::step_responses_kept(cx, record)?);
    Ok(kept)
}

/// [`place`] for a request that opens its record, with `manual_only` set (Paykit wire 5.3):
/// no app pays the request automatically.
fn place_manual_only(
    cx: &mut ReceiveContext<'_>,
    target: &ActivityTarget,
    counterparty: [u8; 32],
    stored: &StoredMessage,
    position: FeedPosition,
    recovery_from: Option<u64>,
) -> Result<(), Fail> {
    place_with(
        cx,
        target,
        counterparty,
        Role::Request,
        stored,
        position,
        recovery_from,
        true,
        Vec::new(),
    )
}

/// A payee's cancellation of a one-time request, kept with the cursor move (Paykit spec
/// 8.1, the kept-copy stop): the receive step writes no record for it. The app places it in
/// the request record as a later write of its own ([`crate::Paykit::receive`],
/// [`crate::Paykit::resume_payments`] and before any payment), once it holds the record, a
/// request first unopenable and re-sent later (Paykit spec 9) included; and every new
/// attempt reads the kept copies itself, so a stop that can't be placed still refuses the
/// payment. Keep original certificates separately across renewals. An earlier original from
/// the same installation suffices for every parent its selling scopes already cover. Other
/// originals stay distinct until the parent determines which ones can cancel it (Paykit spec 3.4).
///
/// Security: the cancellation passed every recipient check and check 10 before it was kept,
/// and is verified again when it is placed. It is keyed by the payer's record of the request
/// it names first in `refs`, which derives from the sender and that hash, so it can only
/// cancel that sender's request. A stop for a request `held` ([`holds_record`]) is kept until
/// it is placed. One for a request not held is new state, which admission gates (Dispatch spec
/// 7), and is kept under the bounds of a payer's reply before its record, counted apart from
/// those and together with the Allowance ends kept as stops for Allowances not held
/// ([`make_room_for_stop`]): past its sender's [`MAX_KEPT_REPLIES_PER_SENDER`] such stops,
/// that sender's earliest goes, and past [`MAX_KEPT_REPLIES`] in all, the earliest of the
/// sender keeping the most ([`kept_reply_evicted`]). It goes [`KEPT_MESSAGE_MS`] after the cancellation's acceptance
/// while the request is still not held ([`crate::Paykit::place_kept_cancellations`]): by then
/// its sender re-sends nothing, and any own app that held the request got the cancellation
/// too.
fn keep_cancellation(
    cx: &mut ReceiveContext<'_>,
    target: &ActivityTarget,
    stored: &StoredMessage,
    position: FeedPosition,
    held: bool,
) -> Result<(), Fail> {
    for write in cancellation_writes(cx, target, stored, position, held)? {
        keep_local(cx, write);
    }
    Ok(())
}

/// The signed original to retain and exact keys of previously held copies it supersedes.
/// An already covered input needs no custody writes, even if it still owes a reply.
fn cancellation_writes(
    cx: &mut ReceiveContext<'_>,
    target: &ActivityTarget,
    stored: &StoredMessage,
    position: FeedPosition,
    held: bool,
) -> Result<Vec<LocalWrite>, Fail> {
    let record = cx.record_key(&target.record_target())?;
    let name = key::kept_cancellation(&record, &stored.cert().hash(), position.generation);
    let order = (stored.accepted_at().ok_or_else(Fail::corrupt)?, position);
    let mut superseded = Vec::new();
    for (key, kept) in state::cx_scan::<KeptMessage>(cx, &key::kept_cancellations(&record))? {
        let (old, _) = kept_with_time(cx, &kept)?;
        if old.message().from.app_id != stored.message().from.app_id {
            continue;
        }
        let prior = kept.received_at().map_err(|_| Fail::corrupt())?;
        let Some(comparison) =
            crate::records::compare_received(prior, order, |a, b| cx.received_order(a, b))
        else {
            continue;
        };
        // The next loss can obscure a known tie across generations. Keep those originals
        // available to compare again when the parent arrives.
        if prior.0 == order.0 && prior.1.generation != position.generation {
            continue;
        }
        if !comparison.is_gt() && covers_selling_scopes(&old, stored) {
            return Ok(Vec::new());
        }
        if !comparison.is_lt() && covers_selling_scopes(stored, &old) {
            superseded.push(key);
        }
    }
    if !held && superseded.is_empty() {
        make_room_for_stop(
            cx,
            &stored.sender(),
            StopAdmission::Counted((order.0, position.seq)),
        )?;
    }
    let put = local(&name, &KeptMessage::taken_at(stored, position))?;
    let reserved = pubky_dispatch_client::app::local_writes_bytes(std::slice::from_ref(&put));
    let mut writes = vec![put];
    for old in cancellation_keys_to_retire(superseded.iter().filter(|key| *key != &name), reserved)
    {
        writes.push(LocalWrite::Delete {
            key: old.as_bytes().to_vec(),
        });
    }
    Ok(writes)
}

/// Keep the mandatory write first. Reclaim as many known redundant originals as fit,
/// leaving room in an ordinary step for its cursor, admitted reply and recovery mark.
/// Once the parent is readable, placement retires any remaining copies under this same limit.
pub(crate) fn cancellation_keys_to_retire<'a>(
    keys: impl Iterator<Item = &'a String>,
    reserved: usize,
) -> impl Iterator<Item = &'a String> {
    use pubky_dispatch_client::app::{LOCAL_WRITE_OVERHEAD_BYTES, MAX_STEP_LOCAL_BYTES};
    let mut remaining = (MAX_STEP_LOCAL_BYTES / 2).saturating_sub(reserved);
    keys.take_while(move |key| {
        let Some(rest) = remaining.checked_sub(key.len() + LOCAL_WRITE_OVERHEAD_BYTES) else {
            return false;
        };
        remaining = rest;
        true
    })
}

/// Whether every parent label the second original can cancel is also covered by the first.
/// Other certificate permissions do not participate in the payee's selling authority.
fn covers_selling_scopes(first: &StoredMessage, second: &StoredMessage) -> bool {
    use paykit_lib::scopes::{holds, paykit_scopes, PaykitScope};

    paykit_scopes(second.cert().scopes())
        .iter()
        .filter(|s| matches!(s, PaykitScope::Request | PaykitScope::RequestLabel(_)))
        .all(|s| holds(first.cert().scopes(), s))
}

/// Keep `stored`, a message whose record this app holds no record of yet, as a message
/// before its record (Paykit spec 8.1), under `record`, the request record it waits for:
/// new state, which the spam rule gates, within the bounds on kept replies
/// ([`keep_reply`]).
fn keep_before_record(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    position: FeedPosition,
    scopes: &[String],
    record: &ActivityTarget,
) -> Result<(), Fail> {
    if admits_new_state(cx, &stored.sender(), scopes, stored)? {
        keep_reply(cx, record, stored, position)?;
    }
    Ok(())
}

/// Keep `stored`, a payee's period details at the payer, naming the request whose record
/// is at `record`, until they can be placed. That record's key derives from the details'
/// sender, so a record held there is one whose counterparty is the sender. With none held
/// they are new state, kept through the spam rule ([`keep_before_record`]). With one held
/// that they can't be placed in now (a value that doesn't open for good, read or bind, or
/// a period record that doesn't open or bind), they update activity the app holds, no new
/// state: they are kept outside the spam rule, within the bounds on kept replies
/// ([`keep_reply`]), so a blocked or flagged payee's details are never dropped for a record
/// the app can't read yet. The later write places them once the record can take them, or
/// gives them up with the host's notice past their 30 days
/// ([`crate::Paykit::place_kept_replies`]).
fn keep_until_placed(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    position: FeedPosition,
    scopes: &[String],
    record: &ActivityTarget,
) -> Result<(), Fail> {
    if held_request(cx, record)? {
        return keep_reply(cx, record, stored, position);
    }
    keep_before_record(cx, stored, position, scopes, record)
}

/// The order a kept message of a bounded pool was accepted in (`records::KeptOrder`), in
/// the step: one without it is a corrupt store.
fn ordered(kept: &KeptMessage) -> Result<crate::records::KeptOrder, Fail> {
    kept.order().map_err(|_| Fail::corrupt())
}

pub(crate) enum StopAdmission {
    Counted(crate::records::KeptOrder),
    Matched([u8; 32]),
}

/// Make room for a new stop from `sender` among the stops kept for records not held, in the
/// step: those the bounds drop ([`kept_reply_evicted`]) go, until there is room. The payees'
/// cancellations of requests not held (`kc/`) and the counterparties' ends of Allowances not
/// held (`ae/`, `allowances.rs`) are counted together, under one sender's bound and the
/// bound in all (Paykit spec 8.3, "Ends reach the executor"). Left out of the bounds,
/// neither counted nor dropped, are:
/// - a request's stop for a request the copy holds ([`holds_record`]), and one for a request
///   the app keeps a stored message of to write ([`crate::stored::BoundNote::writes_request`]), the
///   request's own entry among them. Potentially applicable originals for those requests
///   stay protected until the authenticated parent can be judged (Paykit spec 3.4, 8.1);
/// - an Allowance's stop over a record held that doesn't read, or that reads and holds what
///   the end names ([`crate::allowances::end_bounded`]), and one whose Allowance has a stored
///   message kept to write ([`crate::allowances::keeps_stored_message`]): the message could
///   open the record, and the stop must then be there. Of the ends kept for one Allowance,
///   the end matched to the current signed acceptance, or otherwise the earliest, is
///   judged so; the others count, since until the record
///   reads none of them can be told to name what it holds, and a sender's ends past its
///   bound are asked for again like any stop dropped for the bounds.
///
/// A stop dropped for the bounds, a cancellation or an end, is dropped as one never
/// processed, as a reply is ([`make_room_for_reply`]): the client marked it processed when
/// it was kept, so the step forgets its pair ([`ReceiveContext::forget_processed`]) in the
/// commit that drops it, and a re-sent copy is taken, and kept again, as a new message. Kept
/// processed, a re-send would be declined as a duplicate, and the request or Allowance it
/// stops could be paid once it came. The stop counts in its sender's mark of dropped replies,
/// due at once ([`mark_dropped`]), so the sender is asked to send it again, at most once a day
/// and not while sends to it are held (`marks.rs`). When the client won't forget the pair
/// now, the stop stays kept and the bounds are over by one for this step. The new stop,
/// accepted at `new`, counts among its sender's: when it is the one the bounds would drop,
/// a stored entry tried again after later ones were kept, it is kept over the bound, by one
/// for each such stop, and nothing goes.
///
/// One that is left out no longer counts again from then on, which can put its sender past
/// the bound: the loop drops back to it. A new stop is reached here only once its own side's
/// copy lacks no record: an entry over a record absent or deleted from a copy that may lack
/// records is held before ([`hold_while_unlisted`]). The other side's copy may still lack
/// records, as after a narrowing of one side: none of that side's stops is counted or
/// dropped then, since they would be judged from a copy that decides nothing.
pub(crate) fn make_room_for_stop(
    cx: &mut ReceiveContext<'_>,
    sender: &[u8; 32],
    admission: StopAdmission,
) -> Result<(), Fail> {
    // Each stop counted, with the order its inbox accepted it in (`records::KeptOrder`).
    let mut counted = Vec::new();
    if !side_may_lack(cx, RecordSide::Payer)? {
        for (name, stop) in state::cx_scan::<KeptMessage>(cx, key::KEPT_CANCELLATIONS)? {
            let Some(crate::state::StateKey::KeptCancellation { record, .. }) =
                crate::state::StateKey::parse(name.as_bytes())
            else {
                return Err(Fail::corrupt());
            };
            let (cancellation, _) = kept_with_time(cx, &stop)?;
            if holds_activity(cx.record_at(&record)?.as_ref()) {
                continue;
            }
            let from = cancellation.sender();
            if let Some(request) = cancellation.message().refs.first() {
                if keeps_stored_of(cx, &from, request)? {
                    continue;
                }
            }
            counted.push((
                ordered(&stop)?,
                from,
                name.into_bytes(),
                cancellation.message().msg_id.clone(),
            ));
        }
    }
    if !side_may_lack(cx, RecordSide::Allowances)? {
        // The verified match takes the exemption, including the incoming match.
        // Without one, only the earliest end can qualify for it.
        let mut ends: std::collections::BTreeMap<[u8; 32], Vec<_>> =
            std::collections::BTreeMap::new();
        for (name, stop) in state::cx_scan::<KeptMessage>(cx, key::ALLOWANCE_ENDS)? {
            let Some(crate::state::StateKey::AllowanceEnd { record, .. }) =
                crate::state::StateKey::parse(name.as_bytes())
            else {
                return Err(Fail::corrupt());
            };
            let (end, _) = kept_with_time(cx, &stop)?;
            ends.entry(record).or_default().push((
                ordered(&stop)?,
                name,
                end,
                stop.ended_acceptance.is_some(),
            ));
        }
        for (record, mut group) in ends {
            group.sort_by_key(|(order, _, _, _)| *order);
            let content = cx.record_at(&record)?.map(|held| held.content);
            let replaced = matches!(admission, StopAdmission::Matched(key) if key == record);
            let matched = group.iter().position(|(_, _, _, matched)| *matched);
            for (index, (order, name, end, _)) in group.into_iter().enumerate() {
                if matched == Some(index) {
                    continue;
                }
                if !replaced
                    && matched.is_none()
                    && index == 0
                    && (!crate::allowances::end_bounded(cx, content.as_ref(), &end)?
                        || crate::allowances::keeps_stored_message(cx, &end.sender(), &record)?)
                {
                    continue;
                }
                counted.push((
                    order,
                    end.sender(),
                    name.into_bytes(),
                    end.message().msg_id.clone(),
                ));
            }
        }
    }
    // Earliest accepted first, so a sender's earliest goes first: within one millisecond
    // the one its inbox took first, never the one whose `msg_id` sorts first. The removals
    // keep that order.
    counted.sort_by_key(|(order, ..)| *order);
    let mut kept = Vec::new();
    let mut names = Vec::new();
    let mut msg_ids = Vec::new();
    for (order, from, name, msg_id) in counted {
        kept.push((from, order));
        names.push(name);
        msg_ids.push(msg_id);
    }
    let mut dropped: std::collections::BTreeMap<[u8; 32], (u64, u64)> =
        std::collections::BTreeMap::new();
    let victim = |kept: &[CountedReply]| match admission {
        StopAdmission::Counted(order) => kept_reply_evicted(kept, sender, order),
        StopAdmission::Matched(_) => stop_victim(kept, sender, None),
    };
    while let Some(index) = victim(&kept) {
        let (from, (at, _)) = kept[index];
        match cx.forget_processed(from, &msg_ids[index]) {
            Ok(_) => {}
            // The client won't forget the pair now: dropped without forgetting it, the stop
            // could never be taken again, so it stays kept.
            Err(AppError::Refused(ClientRefusal::NotNow(_))) => break,
            // Past the step's bound on local writes: the context marks the step, and the
            // client stores the entry as too large, applying none of it (`keep_local`).
            Err(AppError::Refused(ClientRefusal::Usage(_))) => {}
            Err(error) => return Err(error.into()),
        }
        kept.remove(index);
        msg_ids.remove(index);
        keep_local(
            cx,
            LocalWrite::Delete {
                key: names.remove(index),
            },
        );
        let times = dropped.entry(from).or_insert((at, at));
        *times = (times.0.min(at), times.1.max(at));
    }
    mark_dropped(cx, dropped)
}

/// A payee's period details, at the payer (Paykit spec 8.2, Paykit wire 4.9, 5.3): stored in
/// the payer's period record, which keeps every details of the period, once they are checked
/// against the request its request record holds. Details for a request this app holds no
/// record of yet are kept until it does, as a payer's reply is at the payee (Paykit spec
/// 8.1, "Replies before their record"); while the copy of the payer's records may lack
/// records, the absence decides nothing and the entry is held ([`held_or_unlisted`]), and a
/// value of either record waiting for its scope key holds it too ([`wait_for_key`]).
/// Details invalid against the request are dropped. Those the payer doesn't store, for a
/// request it hasn't accepted, or rejected, or either side cancelled, or for a period that
/// doesn't take details now ([`crate::periods::stores_details`]), are taken with no effect.
/// With no service time verified yet, the entry is held until one is. Both records are read
/// bound to their keys, as the later writes read them: a request record or period record
/// whose value doesn't open, read or bind decides nothing and is never written over here, so
/// the details are kept until placed ([`keep_until_placed`]), and the later write waits for
/// a value that binds ([`crate::Paykit::place_kept_replies`]).
///
/// The spam rule (Paykit wire 4.1) doesn't gate the details stored here, nor those kept over
/// a request record the app holds: they go only into the period record of a subscription
/// the payer accepted, an update of activity it holds with this payee, not new state.
/// Details kept before their request record is held are new state, and
/// [`keep_before_record`] gates them.
fn period_details_effect(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    position: FeedPosition,
    scopes: &[String],
    recovery_from: Option<u64>,
) -> Result<(), Fail> {
    let seq = position.seq;
    let sender = stored.sender();
    let own = cx.identity();
    let Some(request_hash) = stored.message().refs.first().copied() else {
        return Ok(());
    };
    let request_target = ActivityTarget::payer(natural_key::request_record(&sender, &request_hash));
    let Some(value) = held_or_unlisted(cx, &request_target, RecordSide::Payer)? else {
        return keep_until_placed(cx, stored, position, scopes, &request_target);
    };
    let Some(record) = bound_activity(cx, &request_target, &value)? else {
        return keep_until_placed(cx, stored, position, scopes, &request_target);
    };
    if record.counterparty != sender || record.request.is_none() {
        return Ok(());
    }
    let Some(target) = period_or_request(&own, &request_target, &record, stored, &request_hash)
    else {
        return Err(Fail::Drop(
            "Paykit wire 4.9: period details invalid against their request".into(),
        ));
    };
    // A kept stop is read back as a restore reads it, bound to its key: one that doesn't
    // verify is corrupt state, never taken as a stop that drops the details. Whether it
    // stops the request is the one rule of every reader of a stop. The user's own
    // cancellation, not recorded yet, stops it too ([`Paykit::kept_stop`]).
    let record_key = cx.record_key(&request_target.record_target())?;
    let kept_stops = key::kept_cancellations(&record_key);
    let users = key::own_cancellation(&record_key);
    let mut stopped = state::cx_get::<OwnCancellation>(cx, &users)?.is_some();
    for (_, kept) in state::cx_scan::<KeptMessage>(cx, &kept_stops)? {
        let stop = kept.stored(&own).map_err(|_| Fail::corrupt())?;
        stopped |= crate::requests::stop_applies(&stop, Some(&record));
    }
    // The period record's paid state decides too; one absent shows nothing paid. One whose
    // value waits for its key holds the entry; one held that doesn't open, read or bind
    // decides nothing and is never written over here: the details are kept until placed.
    wait_for_key(cx, &target)?;
    // Paid by the note in the request's record, wherever the period's own is (Paykit spec 6.1,
    // "Paid periods"): what is held of that one changes nothing.
    let named = stored.body().billing_period();
    let noted = named.is_some_and(|named| record.paid_periods.notes(named.start_secs()));
    // Over the request record or the period record seen divergent and not confirmed, whose
    // upload may hold a stop or other details, nothing is decided on the writes held, the
    // period's window included: the details wait for the user's confirmation, as every
    // write over them that adds no stop does (Paykit spec 6).
    for over in [&request_target, &target] {
        if let Some(held) = cx.record(&over.record_target())? {
            if crate::divergent::step_write_waits(cx, &held, stored, seq)? {
                return crate::divergent::step_keep(cx, &held, stored, seq, None, true);
            }
        }
    }
    let held = cx.record(&target.record_target())?;
    let period = match activity_bytes(held.as_ref()) {
        _ if noted => None,
        // Only the request's record read after this delete shows whether the period was paid
        // ([`crate::Paykit::read_note_after_delete`]).
        _ if held.as_ref().is_some_and(crate::history::read_deleted) => {
            return keep_until_placed(cx, stored, position, scopes, &request_target);
        }
        None if holds_activity(held.as_ref()) => {
            return keep_until_placed(cx, stored, position, scopes, &request_target);
        }
        None => None,
        Some(value) => match bound_activity(cx, &target, value)? {
            Some(period) => Some(period),
            None => return keep_until_placed(cx, stored, position, scopes, &request_target),
        },
    };
    let stores = crate::periods::stores_details(
        &record,
        period.as_ref(),
        stored,
        cx.highest_service_time(),
        stopped,
    )
    .map_err(|_| Fail::Drop("Paykit wire 4.5: a payment deadline past 64 bits".into()))?;
    match stores {
        crate::periods::Window::Takes => {}
        // Taken with no effect, as decided from the records the copy holds: never while the
        // copy of the payer's records may lack records, a newer write such as another own
        // app's acceptance among them (Paykit spec 8.1, "Records not listed yet"): the entry
        // is held then, and read again once they are listed.
        crate::periods::Window::Closed => {
            hold_while_unlisted(cx, RecordSide::Payer)?;
            return Ok(());
        }
        // The period window can be judged only on verified service time.
        crate::periods::Window::NoTime => {
            return Err(Fail::wait_for("service time unknown"));
        }
    }
    // An old period that nothing shows to be new is paid only by hand (Paykit spec 6.1, "A
    // request that arrives").
    let manual_only = period.is_none()
        && step_opens_by_hand(cx, held.as_ref(), stored, seq, record.request.as_ref())?;
    // Opened only over the request's record judged here: one written since may note the period
    // (Paykit spec 6.1, "Not here").
    let mut conditions = Vec::new();
    if period.is_none() {
        conditions.push(cx.record_condition(&record_key)?);
    }
    // The period record is of the request record's side, whose hold was judged above, and
    // `place_with` holds the entry while its value waits for its key.
    place_with(
        cx,
        &target,
        sender,
        Role::PeriodDetails,
        stored,
        position,
        recovery_from,
        manual_only,
        conditions,
    )
}

/// The message `kept`, read bound to its key (`state::Stored`), with its acceptance time,
/// which every stop and kept reply carries.
fn kept_with_time(
    cx: &ReceiveContext<'_>,
    kept: &KeptMessage,
) -> Result<(StoredMessage, u64), Fail> {
    let message = kept.stored(&cx.identity()).map_err(|_| Fail::corrupt())?;
    let at = message.accepted_at().ok_or_else(Fail::corrupt)?;
    Ok((message, at))
}

/// Whether the app keeps a stored message from `sender` of `request` still to write
/// ([`crate::stored::BoundNote::writes_request`]).
fn keeps_stored_of(
    cx: &ReceiveContext<'_>,
    sender: &[u8; 32],
    request: &[u8; 32],
) -> Result<bool, Fail> {
    for (_, note) in state::cx_scan::<crate::stored::BoundNote>(cx, &key::stored_notes_of(sender))?
    {
        if note.writes_request(request) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `stored`, the payer's message about the request whose payee record is `bound`,
/// shows that the payer may not have this app's cancellation of it: the acceptance of a
/// recurring request, or the proof of one of its Billing Periods, whose next ones it would
/// pay too. A one-time request's come with its one payment, which leaves nothing to stop.
/// Only the app that signed the cancellation knows its delivery, so it alone sends it again
/// ([`crate::Paykit::send_cancellations_again`]; Paykit spec 8.1, "Messages that cross").
pub(crate) fn shows_cancellation_missed(
    own: &[u8; 32],
    app_id: &[u8; 16],
    bound: &paykit_lib::records::ActivityRecord,
    stored: &StoredMessage,
) -> bool {
    matches!(
        stored.body(),
        Body::PaymentRequestAcceptance(_) | Body::PaymentProof(_)
    ) && bound.counterparty == stored.sender()
        && bound
            .cancellation
            .as_ref()
            .is_some_and(|cancellation| crate::hold::own_signed(cancellation, own, app_id))
        && crate::requests::request_of(bound).is_some_and(|(_, sent)| sent.recurrence.is_some())
}

/// A payer's acceptance, rejection, cancellation or proof, at the payee (Paykit spec 3.4,
/// 6, 8.4). Returns whether it is about a record of this app's: a request it holds, or a
/// payment without a request.
// The step's inputs and what the method answers or declares for its proof, each its own
// value, as `effect` passes them.
fn payer_reply(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    position: FeedPosition,
    scopes: &[String],
    recovery_from: Option<u64>,
    settled: AskSettled<'_>,
    states_payer: StatesPayer<'_>,
) -> Result<bool, Fail> {
    let sender = stored.sender();
    let own = cx.identity();
    let label = stored.body().label().cloned();
    // An app writes only records its scopes cover: a labelled selling app its own label's
    // (Paykit spec 3.1, 6).
    if !writes_payee_label(scopes, label.as_ref()) {
        return Ok(false);
    }
    let role = match stored.body() {
        Body::PaymentProof(_) => Role::Proof,
        Body::PaymentRequestCancellation(_) => Role::Cancellation,
        _ => Role::Response,
    };
    match stored.message().refs.first() {
        Some(request) => {
            let target =
                ActivityTarget::payee(natural_key::request_record(&own, request), label.as_ref());
            // A reply to a request this app holds no record of yet, such as one another own
            // app sent whose record this app hasn't taken yet, is kept until the record is
            // held, then placed (`Paykit::place_kept_replies`). It is new state, which the
            // spam rule gates, within the bounds on kept replies ([`kept_reply_evicted`]).
            // While the copy of the payee's records may lack records, the absence decides
            // nothing: the entry is held instead ([`held_or_unlisted`]). A request record held
            // whose value doesn't open, read or bind, other than for want of a scope key, is no
            // absence, but the payee's request record key doesn't name the sender, so whether
            // the sender is its counterparty can't be told: the reply is kept as a reply before
            // its record, under the spam rule, never written over the value, and placed once
            // the record reads naming its sender (Paykit spec 8.1).
            let held = intake_activity(cx, &target, RecordSide::Payee)?;
            let disputed = crate::records::activity_base_changed(held.as_ref());
            // The bound signed request still identifies its payer and its periods.
            let bound = match held.as_ref().and_then(|r| r.content.value()) {
                Some(bytes) => bound_activity(cx, &target, bytes)?,
                None => None,
            };
            let Some(bound) = bound else {
                keep_before_record(cx, stored, position, scopes, &target)?;
                return Ok(false);
            };
            // A Billing Period's proof goes into its period record, never the request's
            // (Paykit wire 5.3 "Binding"): the period is checked against the request first,
            // and a proof naming a period that isn't the request's is dropped.
            let request_target = target;
            let target = period_or_request(&own, &request_target, &bound, stored, request)
                .ok_or_else(|| {
                    Fail::Drop("Paykit wire 4.4: a message naming another period".into())
                })?;
            if bound.counterparty != sender {
                if target != request_target {
                    // A third party's proof of a valid period is new state. Admission
                    // may keep it, but it never becomes the named payer's proof.
                    keep_before_record(cx, stored, position, scopes, &request_target)?;
                    return Ok(true);
                }
                return Err(Fail::Drop(
                    "Paykit spec 8.1: a reply from someone other than the request's payer".into(),
                ));
            }
            // A request can be paid from this app's list too (Paykit spec 8.4). As for a
            // payment without a request, only a sender admitted now gives evidence.
            if let Body::PaymentProof(proof) = stored.body() {
                if proof.list_version.is_some()
                    && sender_admitted(cx, &sender, scopes)? == Some(true)
                {
                    crate::publish::answers::note_proof(cx, stored, proof)?;
                }
            }
            // A copy over a delete takes nothing, since the record's file may hold more than the
            // copy (Paykit spec 6.1, "Joining"): of the request here, of its period below. That
            // the user was paid twice, the copy of the request shows all the same.
            let of_the_request = target == request_target;
            let over_a_delete =
                of_the_request && held.as_ref().is_some_and(crate::history::is_over_a_delete);
            if disputed || over_a_delete {
                if over_a_delete && activity::shows_duplicate_payment(&target, &bound, stored) {
                    tell_duplicate_payment(cx, &target.record_target(), sender)?;
                }
                keep_reply(cx, &request_target, stored, position)?;
                return Ok(true);
            }
            let mut conditions = Vec::new();
            if !of_the_request {
                // From the counterparty, a proof the period record can't take now updates
                // activity the app holds: kept outside the spam rule ([`keep_reply`]).
                let kept = intake_activity(cx, &target, RecordSide::Payee)?;
                let named = stored.body().billing_period();
                let noted = named.is_some_and(|named| bound.paid_periods.notes(named.start_secs()));
                let held = match activity_bytes(kept.as_ref()) {
                    _ if kept.as_ref().is_some_and(crate::history::read_deleted) => {
                        keep_reply(cx, &request_target, stored, position)?;
                        return Ok(true);
                    }
                    None if holds_activity(kept.as_ref()) => {
                        keep_reply(cx, &request_target, stored, position)?;
                        return Ok(true);
                    }
                    // The period was credited under a record that was moved, or may have been: the
                    // proof is kept, and never opens another (Paykit spec 6.1, "Not here"). One
                    // the request's record notes is taken with no effect once it is known whether
                    // it is a second payment ([`crate::Paykit::take_proof_of_noted`]).
                    None if noted
                        || step_period_may_be_moved(
                            cx,
                            &target.record_target(),
                            kept.as_ref(),
                            stored,
                            held.as_ref(),
                            bound.request.as_ref(),
                            recovery_from,
                        )? =>
                    {
                        keep_reply(cx, &request_target, stored, position)?;
                        return Ok(true);
                    }
                    None => None,
                    Some(value) => match bound_activity(cx, &target, value)? {
                        Some(period) => Some(period),
                        None => {
                            keep_reply(cx, &request_target, stored, position)?;
                            return Ok(true);
                        }
                    },
                };
                if awaits_named_details(held.as_ref(), ActivitySide::Payee, stored) {
                    keep_reply(cx, &request_target, stored, position)?;
                    return Ok(true);
                }
                // Opened only over the request's record judged here: one written since may note
                // the period.
                if held.is_none() {
                    let parent = cx.record_key(&request_target.record_target())?;
                    conditions.push(cx.record_condition(&parent)?);
                }
            }
            // One kept above counts later in this receive ([`Paykit::count_later_reply`]).
            if shows_cancellation_missed(&own, &cx.app_id(), &bound, stored) {
                let again =
                    key::cancellation_again(&cx.record_key(&request_target.record_target())?);
                let row = CancellationAgain::owed_beside(state::cx_get(cx, &again)?);
                keep_local(cx, local(&again, &row)?);
            }
            // A period record is of the request record's side, whose hold was judged above,
            // and `place_with` holds the entry while its value waits for its key.
            place_with(
                cx,
                &target,
                sender,
                role,
                stored,
                position,
                recovery_from,
                false,
                conditions,
            )?;
            Ok(true)
        }
        None => {
            // A payment without a request: keyed by its settlement, so every proof of one
            // settlement names one record and is credited once (Paykit spec 8.4). The app's
            // rail gives the settlement ID, so a method of its own is credited too; a proof
            // whose method gives none isn't credited, and is dropped with that reason rather
            // than applied, so the host sees it wasn't taken (Paykit wire 1.5).
            let Body::PaymentProof(proof) = stored.body() else {
                return Ok(false);
            };
            // A method that doesn't state who paid leaves its payer unknown: no record is
            // opened, at once, before its record, its sender's standing or the method is
            // asked, and no notice is raised. It shows which list version its sender held, and
            // used up, only while the lists copy is known and its sender neither blocked nor
            // flagged (Paykit spec 8.4, "Who paid", "Answering a list request"; 9).
            if !states_payer(&proof.payment_endpoint_identifier) {
                if sender_admitted(cx, &sender, scopes)? == Some(true) {
                    crate::publish::answers::note_proof(cx, stored, proof)?;
                }
                return Ok(true);
            }
            let settlement = match settled(proof) {
                crate::rail::Settled::Named(settlement) => settlement,
                // The method can't say now which settlement it names: the proof is kept as a
                // reply before its record all the same, under no record key yet, as new state
                // under the spam rule and within the bounds on kept replies, and asked about
                // again after each later receive (Paykit spec 8.4, "Opened once verified";
                // 8.1, "Replies before their record"). Its record isn't known, so the step
                // can't tell whether one is held: it waits, as any proof for a record the app
                // doesn't hold, while the copy of the records may lack it.
                crate::rail::Settled::NotNow => {
                    hold_while_unlisted(cx, RecordSide::Payee)?;
                    if admits_new_state(cx, &sender, scopes, stored)? {
                        keep_reply_at(cx, NO_RECORD_YET, stored, position)?;
                        crate::publish::answers::note_proof(cx, stored, proof)?;
                    }
                    return Ok(true);
                }
                crate::rail::Settled::NoSettlement => {
                    return Err(Fail::Drop(
                        "Paykit wire 1.5: the payment method names no settlement for this proof"
                            .into(),
                    ));
                }
            };
            let target =
                ActivityTarget::payment_received(&proof.payment_endpoint_identifier, settlement);
            // A proof no held record matches is new state, which the spam rule gates.
            let held = intake_activity(cx, &target, RecordSide::Payee)?;
            // A record held whose value doesn't open, read or bind can't show its
            // counterparty, and its key, the endpoint and the settlement, doesn't bind the
            // proof's sender: the proof is new state, under the spam rule first, and one
            // admitted is kept as a reply before its record (`pr/`), within those bounds,
            // never written over the value (Paykit spec 8.1, "Replies before their record").
            // A proof kept or placed, its sender admitted, also shows which list version the
            // payer held; one dropped as never processed shows nothing (Paykit spec 9). It is
            // judged when the proof is taken: a kept proof evicted later for room leaves the
            // evidence, which was genuine.
            if holds_activity(held.as_ref()) && held_bound(cx, &target)?.is_none() {
                if admits_new_state(cx, &sender, scopes, stored)? {
                    keep_reply(cx, &target, stored, position)?;
                    crate::publish::answers::note_proof(cx, stored, proof)?;
                }
                return Ok(true);
            }
            // A proof updating a held record is placed without asking admission, but it shows
            // which list version the payer held only from a sender admitted now: one blocked
            // or flagged, or whose standing isn't known yet, gives no evidence (Paykit spec
            // 8.1, 9). A proof for a record the app holds nothing at opens no record by
            // arriving: it is new state, kept as a reply before its record, and opens the
            // record only once it may (Paykit spec 8.4, "Opened once verified";
            // `Paykit::open_waiting_proofs`). So is one for a copy over a delete, which nothing
            // is written into (Paykit spec 6.1, "Joining").
            let here = held.filter(|held| !crate::history::is_over_a_delete(held));
            let evidence = if activity_bytes(here.as_ref()).is_some() {
                place(cx, &target, sender, role, stored, position, recovery_from)?;
                sender_admitted(cx, &sender, scopes)? == Some(true)
            } else if admits_new_state(cx, &sender, scopes, stored)? {
                keep_reply(cx, &target, stored, position)?;
                true
            } else {
                false
            };
            if evidence {
                crate::publish::answers::note_proof(cx, stored, proof)?;
            }
            Ok(true)
        }
    }
}

/// Keep `stored`, a payer's reply or a payee's period details naming the request whose
/// record at `target` the app doesn't hold yet or can't read now, a proof of a payment
/// without a request for the payee's record of its settlement at `target`, which the app
/// can't read now, or a receipt for the payer record at `target`, which the app can't read
/// now (`pr/<sender>/<record key>/<msg_id>`), within the bounds on kept replies
/// ([`make_room_for_reply`]); one kept already is read with a restore's check and left as
/// it is. Admission is the caller's.
fn keep_reply(
    cx: &mut ReceiveContext<'_>,
    target: &ActivityTarget,
    stored: &StoredMessage,
    position: FeedPosition,
) -> Result<(), Fail> {
    let record = cx.record_key(&target.record_target())?;
    keep_reply_at(cx, record, stored, position)
}

/// [`keep_reply`] under the record key `record`, [`NO_RECORD_YET`] for a proof whose
/// settlement the method can't name now.
fn keep_reply_at(
    cx: &mut ReceiveContext<'_>,
    record: [u8; 32],
    stored: &StoredMessage,
    position: FeedPosition,
) -> Result<(), Fail> {
    let sender = stored.sender();
    let kept = key::kept_reply(&sender, &record, &stored.message().msg_id);
    // One kept already is read bound to its key, and stays as it is.
    if state::cx_get::<KeptMessage>(cx, &kept)?.is_none() {
        let message = KeptMessage::taken_at(stored, position);
        make_room_for_reply(cx, stored, &message, None)?;
        keep_local(cx, local(&kept, &message)?);
    }
    Ok(())
}

/// A receipt (Paykit spec 7.3, 8.4): stored in the payer's record and, in the same batch,
/// what [`receipt_settles`] decides: the attempt it names settled by evidence when it is
/// open, unknown or failed and the claim isn't SETTLED (Dispatch spec 10.2 row 3), or, once
/// the claim is gone, the notice "marked failed, was paid" for a payment made after
/// `failed` was written (Paykit spec 7.2). A stored entry's receipt written later
/// (`Paykit::place_receipt`) decides the same.
///
/// Over a payer record that isn't here, but was moved or may have been, the receipt is kept as a
/// reply ([`receipt_not_here`]).
///
/// A payer record held whose value doesn't open for good, or doesn't read, decides nothing
/// about the receipt, and a receipt taken with no effect could leave the attempt open or
/// unknown: the receipt is kept instead ([`receipt_over_unread_record`]), and written later,
/// with its first read's effects, once the record reads (Paykit spec 8.1, "Stored
/// entries").
///
/// The divergent pause comes before that: over a payer record paused and divergent, or
/// while messages kept over it that the inbox accepted before this receipt wait to be
/// written, the receipt is kept over the divergent record (`dw/`,
/// [`crate::divergent::step_keep`]) whether the record reads or not, and written once the
/// user has confirmed it and it reads (Paykit spec 6). So no receipt is written, and no
/// claim settled by one, past an unconfirmed pause.
fn receipt_effect(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    position: FeedPosition,
    attempt_id: AttemptId,
    claim_gone: bool,
    recovery_from: Option<u64>,
) -> Result<(), Fail> {
    let seq = position.seq;
    let sender = stored.sender();
    let own = cx.identity();
    let target = receipt_target(stored, &own, &attempt_id);
    let held = intake_activity(cx, &target, RecordSide::Payer)?;
    // A receipt over a disputed record, a divergent delete among them, which can't show where
    // the receipt goes, is kept until the record reads (`content_disputed`).
    if held.as_ref().is_some_and(crate::records::content_disputed) {
        return receipt_over_unread_record(cx, &target, stored, position);
    }
    let content = held.as_ref().map(|held| held.content.clone());
    let record = match content.as_ref().and_then(RecordContent::value) {
        Some(value) => bound_activity(cx, &target, value)?,
        None => None,
    };
    // A record that reads names its counterparty: a receipt from anyone else does nothing,
    // paused or not, and is never kept over it.
    let found = match &record {
        Some(record) => match receipt_on_record(record, stored) {
            Some(found) => Some(found),
            None => return Ok(()),
        },
        None => None,
    };
    // The pause comes first. Over a divergent record its user hasn't confirmed, or while
    // messages kept over it before this one wait to be written, the receipt is kept whole
    // beside them (`dw/`), its effects on the claim and the journal with it, and taken once
    // the user confirms and the record reads (Paykit spec 6): a receipt over a record that
    // doesn't read is kept there too, not as a reply before its record, so nothing is
    // written or settled past the pause and the record's gates hold until it is written.
    // Kept so over a record that doesn't read, it takes the spam rule a reply before its
    // record takes ([`admits_receipt_over_unread_record`]).
    if let Some(held) = held
        .as_ref()
        .filter(|held| holds_record(Some(&held.content)))
    {
        if crate::divergent::step_write_waits(cx, held, stored, seq)? {
            if record.is_none() && !admits_receipt_over_unread_record(cx, stored)? {
                return Ok(());
            }
            return crate::divergent::step_keep(cx, held, stored, seq, None, record.is_some());
        }
    }
    let over_a_delete = held.as_ref().is_some_and(crate::history::is_over_a_delete);
    let (Some(record), Some(found)) = (record, found) else {
        // Held, though not readable now, it may read later.
        if holds_record(content.as_ref()) && !over_a_delete {
            return receipt_over_unread_record(cx, &target, stored, position);
        }
        // Never written, the record says the receipt has nowhere to go, unless the app itself made
        // the payment: its entry then settles it (Paykit spec 8.4).
        let (held, at) = (held.as_ref(), target.record_target());
        let own = is_of_own_payment(cx, stored, &attempt_id)?;
        if !own && !step_receipt_may_be_moved(cx, &at, held, recovery_from)? {
            return Ok(());
        }
        return receipt_not_here(cx, &target, stored, position, own);
    };
    if over_a_delete {
        return receipt_not_here(cx, &target, stored, position, true);
    }
    if found.waits_for_proof || waits_for_requested_record(stored, held.as_ref()) {
        return keep_reply(cx, &target, stored, position);
    }
    let mut conditions = Vec::new();
    if stored.message().refs.get(1).is_some() {
        let key = cx.record_key(&target.record_target())?;
        let condition = cx.record_condition(&key)?;
        if held
            .as_ref()
            .is_some_and(|h| record_disappeared_without_loss(h, &condition, recovery_from))
        {
            return receipt_over_unread_record(cx, &target, stored, position);
        }
        conditions.push(condition);
    }
    // The receipt's own write, queued only once its claim read is decided below: a receipt
    // given up on a claim that doesn't read is in no record (Paykit spec 8.1).
    let mut placement = None;
    let parent = if let Some(parent_target) = receipt_parent(stored) {
        let parent_key = cx.record_key(&parent_target.record_target())?;
        conditions.push(cx.record_condition(&parent_key)?);
        let held = intake_activity(cx, &parent_target, RecordSide::Payer)?;
        let Some(held) = held.filter(|h| !crate::records::activity_base_changed(Some(h))) else {
            return keep_reply(cx, &target, stored, position);
        };
        if crate::divergent::step_write_waits(cx, &held, stored, seq)? {
            return keep_reply(cx, &target, stored, position);
        }
        let Some(parent) = held_bound(cx, &parent_target)? else {
            return keep_reply(cx, &target, stored, position);
        };
        match period_receipt(stored, &record, &parent) {
            PeriodReceipt::Missing | PeriodReceipt::AnotherProof => {
                return keep_reply(cx, &target, stored, position)
            }
            PeriodReceipt::Different | PeriodReceipt::AnotherProofOfAttempt => return Ok(()),
            PeriodReceipt::Matched => {}
        }
        let mut updated = record.clone();
        if activity::place(&mut updated, Role::Receipt, stored.clone()) {
            placement = Some(ReceiptPlacement::Period(Box::new(updated)));
        }
        Some(parent)
    } else {
        if found.names_held_proof {
            placement = Some(ReceiptPlacement::Record);
        }
        None
    };
    // The journal entry of the attempt, if this app made it: it holds a payment without a
    // request's deadline, and whether `failed` stands on the claim of a payment made. One on
    // another claim than the receipt settles parks the receipt too: the store is corrupt.
    let obligation = receipt_obligation(cx, stored, &attempt_id);
    let journaled = JournalEntry::on_claim(journaled(cx, &attempt_id)?, &obligation)
        .map_err(|_| Fail::corrupt())?;
    // A receipt reaches only an app holding `paykit_pay`, which carries `claims.write`, and an
    // entry that comes under a certificate without it is held unprocessed: without it, which
    // only a certificate Paykit's checks would refuse has, the receipt is placed and settles
    // nothing.
    let claims_write = cx.cert().has_permission(Permission::ClaimsWrite);
    // A later copy of a receipt the record holds already, for an attempt no entry waits on,
    // decides nothing more once the view the app keeps shows the claim's `done` written
    // ([`receipt_repeats`]). It reads no claim.
    let kept_view = cx.claim_view(&obligation)?;
    let claims_write = claims_write
        && !receipt_repeats(&found, journaled.as_ref(), kept_view.as_ref(), &attempt_id);
    // A claim the app keeps no view of is read from the Dispatch first, so the receipt
    // settles it in the cursor's batch (Dispatch spec 10.2 row 3).
    let fetched = if claims_write {
        cx.dispatch_claim(&obligation)
    } else {
        None
    };
    let read = match fetched {
        Some(ClaimFetch::Read(read)) => Some(DispatchClaim::Read(Some(read.view.clone()))),
        Some(ClaimFetch::Absent | ClaimFetch::DeletedAfterFinish(_)) => {
            Some(DispatchClaim::Read(None))
        }
        // Refused for good: no later read by this app passes, such as without `claims.read`.
        Some(ClaimFetch::Refused(code))
            if pubky_dispatch_core::http::ErrorCode::parse(code)
                .is_some_and(claim_read_refused_for_good) =>
        {
            Some(DispatchClaim::Refused)
        }
        // An answer a later read may pass says nothing of the claim, and neither does a code
        // or a fetch outcome this version doesn't know: the entry is held and reads the claim
        // again, for at most its 30 days, then given up, the host told (`hold_entry_for`;
        // Paykit spec 8.1). The client refuses for good, before this sees them, a read
        // answered `409 conflict`, `stale_epoch`, `stale_generation`, `stale_key`,
        // `not_current`, `cert_expired` or `stale_identity`; it holds the entry itself on the
        // others a later read may pass. Decided before the receipt's own write is queued, so a
        // receipt given up is in no record.
        Some(_) => {
            return hold_entry_for(
                cx,
                stored,
                crate::notices::GivenUpOrigin::ClaimUnread,
                "receipt claim unread",
            );
        }
        None => None,
    };
    if let Some(DispatchClaim::Read(Some(view))) = &read {
        keep_settled_mark(cx, view)?;
    }
    match placement {
        Some(ReceiptPlacement::Period(updated)) => {
            cx.put_record(
                &target.record_target(),
                &updated.to_json()?,
                conditions.clone(),
            )?;
        }
        Some(ReceiptPlacement::Record) => {
            place(
                cx,
                &target,
                sender,
                Role::Receipt,
                stored,
                position,
                recovery_from,
            )?;
        }
        None => {}
    }
    if !claims_write {
        return Ok(());
    }
    let deadline = receipt_deadline(
        stored,
        parent.as_ref().unwrap_or(&record),
        journaled.as_ref(),
    );
    let service_time = cx.highest_service_time();
    // The context's view doesn't say whether the claim is gone, which a `done` written by it
    // finds out: the Dispatch refuses it showing no claim (`claim_gone`).
    let views = failure_view(kept_view, claim_gone, read, service_time, &attempt_id);
    let (view, kept) = match views {
        FailureView::View(views) => (views.current, views.kept),
        FailureView::ReadDispatch => return Err(Fail::Need(vec![Need::Claim(obligation)])),
    };
    let settles = receipt_settles(&ReceiptClaim {
        stored,
        attempt_id,
        obligation,
        deadline,
        view: view.as_ref(),
        kept: kept.as_ref(),
        service_time,
        journaled,
        first_receipt: found.first_receipt,
    })?;
    if let Some((op, deadline)) = settles.claim {
        cx.claim(op, conditions, deadline)?;
    }
    if let Some(late) = settles.notice {
        let notice = key::notice(&attempt_id, NoticeKind::PaidAfterFailed);
        // A notice kept already is read whole and bound to its key, as `Paykit::kept_notice`
        // reads it.
        if state::cx_get::<KeptNotice>(cx, &notice)?.is_none() {
            keep_local(cx, local(&notice, &late)?);
        }
    }
    if let Some(entry) = settles.received {
        entry
            .check_bound(|input| cx.blind(input))
            .map_err(|_| Fail::corrupt())?;
        for write in state::journal_puts(&entry).map_err(|_| Fail::corrupt())? {
            keep_local(cx, write);
        }
    }
    Ok(())
}

/// A receipt whose payer's record isn't here: the app read its delete, or it may have been
/// moved. It is kept as a reply before that record, which alone shows whether it names its proof
/// (Paykit spec 6.1, "A late message or payment"). One that confirms the proof of a payment this
/// app made settles that payment meanwhile, with the kept replies ([`Paykit::settle_own_payment`];
/// Paykit spec 7.3).
///
/// One whose sender the app's own journal or its copy of the record names (`named`) is kept
/// whatever the spam rule says of them. Any other is new state, which that rule gates (Paykit wire
/// 4.1).
fn receipt_not_here(
    cx: &mut ReceiveContext<'_>,
    target: &ActivityTarget,
    stored: &StoredMessage,
    position: FeedPosition,
    named: bool,
) -> Result<(), Fail> {
    let scopes = cx.cert().scopes().to_vec();
    if !named && !admits_new_state(cx, &stored.sender(), &scopes, stored)? {
        return Ok(());
    }
    keep_reply(cx, target, stored, position)
}

/// Whether the receipt `stored` of the attempt `attempt_id` names a payment that the app's own
/// journal shows ([`is_receipt_of`]).
fn is_of_own_payment(
    cx: &ReceiveContext<'_>,
    stored: &StoredMessage,
    attempt_id: &AttemptId,
) -> Result<bool, Fail> {
    let obligation = receipt_obligation(cx, stored, attempt_id);
    let entry = journaled(cx, attempt_id)?;
    Ok(entry.is_some_and(|entry| is_receipt_of(stored, &entry, &obligation)))
}

/// [`receipt_claim`] of the attempt `attempt_id` that `stored` names, in the receive step.
fn receipt_obligation(
    cx: &ReceiveContext<'_>,
    stored: &StoredMessage,
    attempt_id: &AttemptId,
) -> [u8; 32] {
    receipt_claim(
        stored,
        attempt_id,
        |request, start| obligation(cx, &stored.sender(), request, start),
        |attempt| paykit_lib::derive::payment_obligation_blinded(&cx.blind(&attempt.to_bytes())),
    )
}

/// The journal entry of `attempt` in the step, if this app made it, read as
/// [`Paykit::journal_entry`] reads it: bound to its key, and through what the method said of
/// it, as every read of an entry lays it over ([`JournalEntry::with_facts`]). One that doesn't
/// read parks the receipt that names the attempt rather than settling the claim with no
/// deadline, or consuming it (Dispatch spec 8.2): the store is corrupt.
pub(crate) fn journaled(
    cx: &ReceiveContext<'_>,
    attempt: &AttemptId,
) -> Result<Option<JournalEntry>, Fail> {
    let facts = state::cx_get::<state::StoredFacts>(cx, &key::attempt_facts(attempt))?;
    state::cx_get::<state::StoredEntry>(cx, &key::journal(attempt))?
        .map(|entry| entry.with_facts(facts.as_ref()))
        .transpose()
        .map_err(|_| Fail::corrupt())
}

/// Whether `receipt`, which is about the claim `claim`, names the payment made of `entry`: it is
/// its payee's, and of its request and Billing Period, which the claim names, or, without a
/// request, of its attempt. It doesn't say that the receipt confirms the proof sent.
fn is_receipt_of(receipt: &StoredMessage, entry: &JournalEntry, claim: &[u8; 32]) -> bool {
    entry.payee == receipt.sender() && entry.obligation == *claim && entry.proof_msg_id.is_some()
}

/// Keep the SETTLED mark of a claim the client read for the step, where `view` shows it SETTLED,
/// as [`Paykit::read_claim`] does of its own reads: the client tells no change of it. The mark
/// names the generation followed now, whose service answered the read: a receipt stored before
/// a provider loss keeps the position it had at the lost one (Dispatch spec 12.6).
fn keep_settled_mark(cx: &mut ReceiveContext<'_>, view: &ClaimView) -> Result<(), Fail> {
    let Some(seen) = state::SettledObligation::from_view(view, cx.generation()) else {
        return Ok(());
    };
    let slot = key::settled_obligation(&view.claim_key);
    let mark = match state::cx_get::<state::SettledObligation>(cx, &slot)? {
        Some(kept) => kept.merge(seen),
        None => seen,
    };
    keep_local(cx, local(&slot, &mark)?);
    Ok(())
}

/// The write a receipt makes to its record ([`receipt_effect`]), queued once its claim read
/// is decided.
enum ReceiptPlacement {
    /// A period's receipt, into the period's record as updated.
    Period(Box<ActivityRecord>),
    /// Into the record at its target, by [`place`].
    Record,
}

/// A receipt whose payer record at `target` the app holds but can't read now: a value that
/// doesn't open for good ([`Unopened::DoesNotOpen`]), or one that doesn't read as an activity
/// record. A value waiting for its scope key waits for it before this ([`wait_for_key`]).
/// The receipt is kept as a reply before its record is (`pr/`, [`keep_reply`]), within the
/// bounds on kept replies: one dropped for the bounds has its pair forgotten and counts in
/// its sender's mark, which asks for it again. The app writes it once the record reads, with
/// the effects of its first read on the claim and in the journal
/// ([`Paykit::place_kept_replies`], `Paykit::place_receipt`); one not written within
/// [`KEPT_MESSAGE_MS`] of its acceptance is given up, the host told
/// ([`NoticeKind::MessageGivenUp`]). Nothing holds the feed.
///
/// Only the counterparty a record would name keeps a receipt so. A request's receipt names
/// the payer record of its sender's request, whose key derives from that sender (Paykit
/// wire 5.3), so no other sender reaches that record, and a receipt over a held record is
/// no new state. A receipt of a payment without a request names the record of the attempt
/// alone, whose counterparty can't be read while its value can't: that one is new state,
/// which the spam rule gates (Paykit wire 4.1). One from a sender the user blocked is
/// dropped as never processed, to ask for again once it is unblocked (`marks.rs`); one from
/// a sender only flagged counts; and while the copy of the lists isn't known the entry
/// waits on the feed. So no blocked third party keeps anything through a record that
/// doesn't read, and a kept receipt whose sender the record, once read, doesn't name does
/// nothing.
fn receipt_over_unread_record(
    cx: &mut ReceiveContext<'_>,
    target: &ActivityTarget,
    stored: &StoredMessage,
    position: FeedPosition,
) -> Result<(), Fail> {
    if !admits_receipt_over_unread_record(cx, stored)? {
        return Ok(());
    }
    keep_reply(cx, target, stored, position)
}

/// Whether `stored`, a receipt over a payer record the app holds but can't read now, may be
/// kept, wherever it is kept: as a reply before its record ([`receipt_over_unread_record`])
/// or over the record paused as divergent ([`receipt_effect`]). A request's receipt names a
/// record whose key derives from its sender, so it is no new state; a receipt of a payment
/// without a request names a record whose counterparty can't be read while its value
/// can't, so it is new state, which the spam rule gates (Paykit wire 4.1).
fn admits_receipt_over_unread_record(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
) -> Result<bool, Fail> {
    if stored.message().refs.get(1).is_some() {
        return Ok(true);
    }
    let scopes = cx.cert().scopes().to_vec();
    admits_new_state(cx, &stored.sender(), &scopes, stored)
}

/// Whether the Dispatch's answer `code` to a receipt's claim read refuses it for good, so the
/// receipt settles nothing: whether no later read by this app passes after anything that
/// can happen without its user. Any other answer says nothing of the claim, and the read is
/// made again later, within the receipt's 30 days: settling nothing on it would leave a paid
/// attempt unsettled, its late-receipt notice unraised and its journal entry not updated.
pub(crate) fn claim_read_refused_for_good(code: pubky_dispatch_core::http::ErrorCode) -> bool {
    use pubky_dispatch_core::http::ErrorCode as E;
    // No wildcard: a code the Dispatch adds fails to build here until it is classified.
    match code {
        // A read this app makes that the service can't take, whatever happens later.
        E::BadRequest | E::BadSignature | E::TooLarge => true,
        // The read needs `claims.read`, or the service holds no such account: only the user
        // (a renewal with another scope, a new account) changes that.
        E::NotAdmitted | E::PermissionMissing | E::NotFound => true,
        // A renewal of the certificate, a newer identity.json or a provider move, which come
        // without the user, lets a later read pass.
        E::NotCurrent | E::CertExpired | E::StaleIdentity | E::Moved => false,
        // A new timestamp, a re-read, new keys, re-signing or re-sealing, which the client
        // does by itself.
        E::StaleTimestamp
        | E::Conflict
        | E::StaleEpoch
        | E::StaleGeneration
        | E::StaleKey
        | E::IdentityNeeded => false,
        // A wait.
        E::RateLimited | E::QuotaExceeded | E::Staged | E::Unavailable | E::RecoveryRequired => {
            false
        }
    }
}

/// What a failed read of a receipt's claim at a later write comes to
/// ([`claim_read_after`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimReadAfter {
    /// Refused for good: the receipt settles nothing, and is still recorded.
    Refused,
    /// An answer a later read may pass: the receipt isn't written now, and reads the claim
    /// again at the next receive, within its 30 days.
    ReadAgain,
    /// Not the Dispatch's answer, or a Dispatch that doesn't answer: the error, nothing decided.
    Error,
}

/// What `error`, a failed read of a receipt's claim at a stored receipt's later write, comes
/// to, by the rule of the first read ([`claim_read_refused_for_good`]): a Dispatch that doesn't
/// answer, a wallet-wide stop and a failure that isn't the Dispatch's answer are the error. A
/// refusal with a code the client doesn't know says nothing of the claim (Dispatch wire 7.6),
/// so it is never one for good: the claim is read again.
pub(crate) fn claim_read_after(error: &pubky_dispatch_client::app::AppError) -> ClaimReadAfter {
    use pubky_dispatch_client::{app::AppError, error::ClientError};
    if crate::pay::dispatch_unavailable(error)
        || crate::pay::stops_resume(&crate::error::PaykitError::Client(error.clone()))
    {
        return ClaimReadAfter::Error;
    }
    match error.code() {
        Some(code) => {
            if claim_read_refused_for_good(code) {
                ClaimReadAfter::Refused
            } else {
                ClaimReadAfter::ReadAgain
            }
        }
        None => match error.unkept() {
            AppError::Dispatch(ClientError::UnknownCode { .. }) => ClaimReadAfter::ReadAgain,
            _ => ClaimReadAfter::Error,
        },
    }
}

/// What the Dispatch answered for a receipt's claim (Dispatch wire 7.4.8).
pub(crate) enum DispatchClaim {
    /// The claim as read, `None` when the Dispatch holds none.
    Read(Option<ClaimView>),
    /// The read refused for good, such as without `claims.read`.
    Refused,
}

/// The claim a receipt is decided on, and the view the app keeps ([`failure_view`]).
#[derive(Debug)]
pub(crate) struct ClaimViews {
    /// The claim the receipt is decided on, `None` when the Dispatch holds none or refuses
    /// its read for good: either way nothing is written on it.
    pub(crate) current: Option<ClaimView>,
    /// The view the app keeps, which can show a failure the Dispatch no longer holds.
    pub(crate) kept: Option<ClaimView>,
}

/// The claim views a receipt decides on ([`failure_view`]).
#[derive(Debug)]
pub(crate) enum FailureView {
    /// The claim and the kept view.
    View(Box<ClaimViews>),
    /// The view the app keeps can't decide: the Dispatch's answer is needed first.
    ReadDispatch,
}

/// The claim views a receipt's claim effect decides on ([`receipt_settles`]), the one rule
/// for its first read (`receipt_effect`) and a stored entry's later write
/// (`Paykit::place_receipt`). The Dispatch's answer, `read`, which the caller fetches once
/// this asks for it, decides whenever it is there. Without it the view the app keeps,
/// `kept`, decides while its pinned deadline plus the reconciliation window is after
/// `service_time`, the highest service time verified. A provider loss can leave the claim
/// gone even then. Only a view seen SETTLED still counts in that case, as in
/// [`crate::pay::counted_view`] (Dispatch spec 12.6). Otherwise the Dispatch holds the claim
/// through that window. A `done` at a step that has moved on meets `409 conflict`,
/// after which the client reads the claim again (Dispatch spec 6.3, 10.2).
/// Past the window, or with no view kept, only the Dispatch's answer shows
/// whether it still holds the claim: the time alone never shows it gone, since a claim with
/// an open or `unknown` attempt is never deleted by age and the others go only when the
/// service's own time base allows (Dispatch spec 6.3; Dispatch wire 7.3). The kept view
/// decides only where it leads to a write or a notice ([`kept_decides`]): a decision to write
/// nothing on a view that may be behind has no `409 conflict` to correct it. A read the
/// Dispatch refuses for good leaves no claim to write on, as one it holds none of; the kept
/// view still shows the failure the notice needs in both cases.
pub(crate) fn failure_view(
    kept: Option<ClaimView>,
    gone: bool,
    read: Option<DispatchClaim>,
    service_time: Option<u64>,
    attempt: &AttemptId,
) -> FailureView {
    match (kept, read) {
        (kept, Some(DispatchClaim::Read(current))) => {
            FailureView::View(Box::new(ClaimViews { current, kept }))
        }
        (kept, Some(DispatchClaim::Refused)) => FailureView::View(Box::new(ClaimViews {
            current: None,
            kept,
        })),
        (Some(view), None)
            if !past_window(&view, service_time) && kept_decides(&view, gone, attempt) =>
        {
            FailureView::View(Box::new(ClaimViews {
                current: Some(view.clone()),
                kept: Some(view),
            }))
        }
        (_, None) => FailureView::ReadDispatch,
    }
}

/// Whether `conflict`, the `current` of a `409 conflict` on a claim, shows that the Dispatch
/// holds none (Dispatch wire 7.6).
fn shows_no_claim(conflict: Option<&Value>) -> bool {
    conflict
        .and_then(|current| current.get("claim"))
        .is_some_and(Value::is_null)
}

/// Whether the kept view `view` decides a receipt for `attempt` without the Dispatch's
/// answer: it shows the attempt on a claim neither gone nor SETTLED, where the receipt
/// writes `done`, which meets `409 conflict` if the claim has moved on, or on a SETTLED
/// claim, done or failed, which no later entry changes (Dispatch spec 10.2). A view
/// without the attempt, or SETTLED with it still open or `unknown`, may be behind an
/// entry the receipt needs.
fn kept_decides(view: &ClaimView, gone: bool, attempt: &AttemptId) -> bool {
    view.attempt(&attempt.to_bytes())
        .is_some_and(|shown| match view.status {
            ClaimStatus::Settled => matches!(shown.outcome, Outcome::Done | Outcome::Failed),
            ClaimStatus::Free | ClaimStatus::Attempting => !gone,
        })
}

/// Whether `view`'s pinned deadline plus the reconciliation window is at or before
/// `service_time`, after which the Dispatch may have deleted the claim (Dispatch spec 6.3).
fn past_window(view: &ClaimView, service_time: Option<u64>) -> bool {
    view.deadline.is_some_and(|deadline| {
        service_time.is_some_and(|t| deadline.saturating_add(RECONCILIATION_MS) <= t)
    })
}

/// The payer record of the signed receipt's request, Billing Period or unrequested payment.
pub(crate) fn receipt_target(
    stored: &StoredMessage,
    own: &[u8; 32],
    attempt_id: &AttemptId,
) -> ActivityTarget {
    let sender = stored.sender();
    let key = match (stored.message().refs.get(1), stored.body().billing_period()) {
        (Some(request), Some(period)) => {
            natural_key::period_record(&sender, request, period.start_secs())
        }
        (Some(request), None) => natural_key::request_record(&sender, request),
        (None, _) => natural_key::payer_payment_record(own, attempt_id),
    };
    ActivityTarget::payer(key)
}

/// The separate request record that authenticates a receipt's Billing Period.
pub(crate) fn receipt_parent(stored: &StoredMessage) -> Option<ActivityTarget> {
    stored.body().billing_period()?;
    Some(ActivityTarget::payer(natural_key::request_record(
        &stored.sender(),
        stored.message().refs.get(1)?,
    )))
}

/// A refused payer record, or a recovered write by a removed wallet that nothing
/// dates, can't establish the proof of the requested payment (Dispatch spec 8.2, 12.2).
pub(crate) fn waits_for_requested_record(
    receipt: &StoredMessage,
    held: Option<&SharedRecord>,
) -> bool {
    receipt.message().refs.get(1).is_some()
        && receipt.body().billing_period().is_none()
        && held.is_some_and(|record| record.flagged || record.not_taken || record.doubtful)
}

/// The signed evidence for a receipt naming a Billing Period (Paykit wire 4.11).
pub(crate) enum PeriodReceipt {
    Matched,
    /// The period record holds another proof than the one the receipt names
    /// ([`ReceiptOnRecord::beside_another_proof`]).
    AnotherProof,
    /// As [`ReceiptFinds::AnotherProofOfAttempt`].
    AnotherProofOfAttempt,
    Missing,
    Different,
}

pub(crate) fn period_receipt(
    receipt: &StoredMessage,
    period: &ActivityRecord,
    parent: &ActivityRecord,
) -> PeriodReceipt {
    let Some((signed, request)) = crate::requests::request_of(parent) else {
        return PeriodReceipt::Missing;
    };
    if receipt.message().refs.get(1) != Some(&signed.hash())
        || !matches!(crate::periods::named_period(request, receipt), Ok(Some(_)))
        || receipt.check_payee_sender(request).is_err()
    {
        return PeriodReceipt::Different;
    }
    let Some(proof) = &period.proof else {
        return PeriodReceipt::Missing;
    };
    if receipt.message().refs.first() != Some(&proof.hash()) {
        return if names_another_proof_of_attempt(period, receipt) {
            PeriodReceipt::AnotherProofOfAttempt
        } else {
            PeriodReceipt::AnotherProof
        };
    }
    let (Body::PaymentProof(paid), Body::PaymentReceipt(confirmed)) =
        (proof.body(), receipt.body())
    else {
        return PeriodReceipt::Different;
    };
    if paid.attempt_id != confirmed.attempt_id
        || paid.billing_period != confirmed.billing_period
        || proof.message().refs.first() != receipt.message().refs.get(1)
        || !period.binding().ok().is_some_and(|binding| {
            crate::periods::request_for_payment(parent, period, &binding).is_some()
        })
    {
        return PeriodReceipt::Different;
    }
    PeriodReceipt::Matched
}

/// Whether `receipt` names the attempt of the proof the payer's `record` holds, but the hash of
/// another proof: one an own app sent in place of a removed app's. The record shows that payment
/// already, so nothing is written for the receipt (Paykit spec 7.3, "A removed app's proof").
fn names_another_proof_of_attempt(record: &ActivityRecord, receipt: &StoredMessage) -> bool {
    let (Some(proof), Body::PaymentReceipt(confirmed)) = (&record.proof, receipt.body()) else {
        return false;
    };
    receipt.message().refs.first() != Some(&proof.hash())
        && matches!(proof.body(), Body::PaymentProof(paid) if paid.attempt_id == confirmed.attempt_id)
}

/// What a receipt finds in the payer's record it names ([`receipt_on_record`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReceiptOnRecord {
    /// A one-time requested receipt stays in custody until its signed request and proof match.
    pub(crate) waits_for_proof: bool,
    /// The record holds the proof the receipt names, so the receipt goes beside it.
    pub(crate) names_held_proof: bool,
    /// The record holds the receipt's one-time request, or is of its Billing Period, and holds
    /// another proof than the one the receipt names: only the app that sent that proof can
    /// check the receipt.
    pub(crate) beside_another_proof: bool,
    /// The record holds the proof the receipt names and no receipt yet: this receipt is the
    /// first of that payment.
    pub(crate) first_receipt: bool,
}

/// What a receipt finds in a payer's record, at the Dispatch or in the file it moved to
/// ([`receipt_finds`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiptFinds {
    /// Nothing that it is for.
    Nothing,
    /// The payment of its attempt, by another proof than the one it names: an own app sent that
    /// one in place of a removed app's. The record shows the payment already, so nothing is left
    /// to do for the receipt (Paykit spec 7.3, "A removed app's proof").
    AnotherProofOfAttempt,
    /// What [`ReceiptOnRecord`] says.
    Record(ReceiptOnRecord),
}

/// What of the payer's `record` the receipt `stored` is to be placed by, or `None` where nothing is
/// to do for it ([`receipt_finds`]).
pub(crate) fn receipt_on_record(
    record: &ActivityRecord,
    stored: &StoredMessage,
) -> Option<ReceiptOnRecord> {
    match receipt_finds(record, stored) {
        ReceiptFinds::Record(found) => Some(found),
        ReceiptFinds::Nothing | ReceiptFinds::AnotherProofOfAttempt => None,
    }
}

/// Match the signed receipt to its counterparty, request and proof before placing it
/// beside that proof or using it to resolve the requested attempt (Paykit
/// spec 3.4, 7.3, Paykit wire 4.11). A period's signed parent is read separately.
pub(crate) fn receipt_finds(record: &ActivityRecord, stored: &StoredMessage) -> ReceiptFinds {
    let Body::PaymentReceipt(receipt) = stored.body() else {
        return ReceiptFinds::Nothing;
    };
    if record.counterparty != stored.sender() {
        return ReceiptFinds::Nothing;
    }
    let requested = stored.message().refs.get(1);
    let terms = crate::requests::request_of(record);
    if let Some((signed, request)) = terms {
        if request.is_recurring()
            || requested != Some(&signed.hash())
            || stored.check_payee_sender(request).is_err()
        {
            return ReceiptFinds::Nothing;
        }
    }
    if names_another_proof_of_attempt(record, stored) {
        return ReceiptFinds::AnotherProofOfAttempt;
    }
    let named = record
        .proof
        .as_ref()
        .filter(|proof| stored.message().refs.first() == Some(&proof.hash()));
    if let Some(proof) = named {
        let Body::PaymentProof(paid) = proof.body() else {
            return ReceiptFinds::Nothing;
        };
        if paid.attempt_id != receipt.attempt_id
            || paid.billing_period != receipt.billing_period
            || proof.message().refs.first() != requested
        {
            return ReceiptFinds::Nothing;
        }
    }
    let names_held_proof = named.is_some()
        && (requested.is_none() || receipt.billing_period.is_some() || terms.is_some());
    let waits_for_proof =
        requested.is_some() && receipt.billing_period.is_none() && !names_held_proof;
    ReceiptFinds::Record(ReceiptOnRecord {
        waits_for_proof,
        names_held_proof,
        beside_another_proof: requested.is_some()
            && (terms.is_some() || receipt.billing_period.is_some())
            && record.proof.is_some()
            && named.is_none(),
        first_receipt: names_held_proof && record.receipt.is_none(),
    })
}

/// The claim a receipt settles: its request's obligation, blinded by `request_obligation`;
/// or, for a payment without a request, the attempt's own obligation, blinded by
/// `payment_obligation` (Paykit wire 1.5).
pub(crate) fn receipt_claim(
    stored: &StoredMessage,
    attempt_id: &AttemptId,
    request_obligation: impl FnOnce(&[u8; 32], u64) -> [u8; 32],
    payment_obligation: impl FnOnce(&AttemptId) -> [u8; 32],
) -> [u8; 32] {
    match stored.message().refs.get(1) {
        Some(request) => request_obligation(
            request,
            stored
                .body()
                .billing_period()
                .map_or(0, |period| period.start_secs()),
        ),
        None => payment_obligation(attempt_id),
    }
}

/// The deadline of a receipt's claim: its request's attempt deadline; or, for a payment
/// without a request, the deadline its journal entry kept, `journaled` read bound to the
/// claim ([`JournalEntry::on_claim`]).
pub(crate) fn receipt_deadline(
    stored: &StoredMessage,
    record: &ActivityRecord,
    journaled: Option<&JournalEntry>,
) -> ObligationDeadline {
    match stored.message().refs.get(1) {
        Some(_) => crate::requests::request_of(record)
            .and_then(|(_, body)| {
                let period = stored
                    .body()
                    .billing_period()
                    .map(|named| body.named_period(named))
                    .transpose()
                    .ok()?;
                body.attempt_deadline(period.as_ref()).ok()
            })
            .map_or(ObligationDeadline::NotKnown, crate::pay::own_deadline),
        None => journaled.map_or(ObligationDeadline::NotKnown, |entry| {
            crate::pay::own_deadline(entry.deadline)
        }),
    }
}

/// What [`receipt_settles`] decides from.
pub(crate) struct ReceiptClaim<'a> {
    pub(crate) stored: &'a StoredMessage,
    pub(crate) attempt_id: AttemptId,
    pub(crate) obligation: [u8; 32],
    pub(crate) deadline: ObligationDeadline,
    /// The claim the receipt is decided on, `None` when the Dispatch holds none or refuses
    /// its read for good ([`failure_view`]).
    pub(crate) view: Option<&'a ClaimView>,
    /// The view the app keeps, which can show the attempt failed once the Dispatch holds
    /// no claim.
    pub(crate) kept: Option<&'a ClaimView>,
    /// The highest service time verified.
    pub(crate) service_time: Option<u64>,
    /// The attempt's journal entry, if this app holds it.
    pub(crate) journaled: Option<JournalEntry>,
    /// This is the first receipt of the proof held in the payer's record.
    pub(crate) first_receipt: bool,
}

/// Whether a receipt is a later copy of one its record holds already, for an attempt whose
/// journal entry, if any, waits for no receipt, on a claim whose `done` the view the app
/// keeps, `kept`, shows written: the claim SETTLED or the named attempt `done`. The copy then
/// has nothing left to decide and reads no claim. The record holding a receipt alone doesn't
/// show the claim written: the app that placed it may have written nothing on it, its read
/// refused for good, or under an older build (Dispatch spec 10.2 row 3).
pub(crate) fn receipt_repeats(
    found: &ReceiptOnRecord,
    journaled: Option<&JournalEntry>,
    kept: Option<&ClaimView>,
    attempt: &AttemptId,
) -> bool {
    found.names_held_proof
        && !found.first_receipt
        && !journaled.is_some_and(|entry| entry.failed_on_claim)
        && kept.is_some_and(|view| {
            view.status == ClaimStatus::Settled
                || view
                    .attempt(&attempt.to_bytes())
                    .is_some_and(|shown| shown.outcome == Outcome::Done)
        })
}

/// What a receipt does beside its placing ([`receipt_settles`]), each part in the batch that
/// places it.
#[derive(Debug, Default)]
pub(crate) struct ReceiptSettles {
    /// The attempt settled by evidence, and the obligation's deadline.
    pub(crate) claim: Option<(ClaimOp, ObligationDeadline)>,
    /// The notice "marked failed, was paid", kept unless one is held at its key already.
    pub(crate) notice: Option<KeptNotice>,
    /// The attempt's journal entry, kept as no longer waiting for a receipt.
    pub(crate) received: Option<JournalEntry>,
}

/// What a receipt does on its claim and in the journal, the same at its first read and at
/// a stored entry's later write (Paykit spec 7.2, 7.3, 8.1; Dispatch spec 10.2 row 3).
///
/// The claim is gone when the Dispatch holds none, as [`failure_view`] decides from the
/// Dispatch's answer whenever the time alone could suggest it: the receipt can't be recorded
/// on it. While the Dispatch shows the claim not SETTLED, the receipt is
/// recorded on it as evidence (Dispatch spec 10.2 row 3). For a payment made after
/// `failed` was written on it, the user is told it was paid (Paykit spec 7.2, "What a
/// payment method declares"), and the entry no longer waits. An app that gets the receipt
/// and holds the failure tells the user: it holds the failure when it has it from a stable
/// source, the attempt's owner from its own journal (`failed_on_claim`), or any own app,
/// the owner included, from a view of the claim, kept or read, that shows the attempt
/// `failed`, for the first receipt of the proof the record holds. An owner restored from a
/// backup that predates the failure has no journal entry for it, and uses such a view. The record's `status` is informational and never
/// decides it (Paykit wire 5.3). An own app that never saw the failure, such as one that
/// joined after the service deleted the claim, can't tell and raises nothing. Either way
/// the receipt goes into the record, by the caller. A claim SETTLED holds the
/// payment, and one with the attempt open, unknown or failed is settled by this receipt's
/// evidence: either way an entry waiting for its receipt no longer waits.
///
/// A claim SETTLED that shows the named attempt `failed` takes no write from the receipt,
/// and the user is told that a payment marked failed was paid, inside the window as past
/// it: the receipt is verified and names an attempt the claim holds as failed. Nothing more
/// is said or written for it: what a receipt on a claim another attempt settled writes and
/// tells is not decided yet (Dispatch spec 10.2 row 3 records it as a `duplicate`).
///
/// The notice is raised once per attempt: an entry waiting for its receipt no longer waits
/// once the batch that raises it applies, a later copy of the receipt isn't the first
/// receipt of the proof the record holds, and the caller keeps no second notice at the key
/// of the attempt's notice.
///
/// # Errors
///
/// The client's refusal of the claim operation as built.
pub(crate) fn receipt_settles(claim: &ReceiptClaim<'_>) -> Result<ReceiptSettles, AppError> {
    let waiting = claim
        .journaled
        .clone()
        .filter(|entry| entry.failed_on_claim)
        .map(|mut entry| {
            entry.failed_on_claim = false;
            entry
        });
    let mut out = ReceiptSettles::default();
    let failed_on = |view: Option<&ClaimView>| {
        view.and_then(|view| view.attempt(&claim.attempt_id.to_bytes()))
            .is_some_and(|attempt| attempt.outcome == Outcome::Failed)
    };
    let late = || {
        KeptNotice::late(
            claim.attempt_id,
            claim.stored.sender(),
            claim.stored.message().refs.get(1),
            claim.service_time.unwrap_or(0),
        )
    };
    let Some(view) = claim.view else {
        if waiting.is_some() || (claim.first_receipt && failed_on(claim.kept)) {
            out.notice = Some(late());
        }
        out.received = waiting;
        return Ok(out);
    };
    if view.status == ClaimStatus::Settled {
        if failed_on(Some(view)) && (waiting.is_some() || claim.first_receipt) {
            out.notice = Some(late());
        }
        out.received = waiting;
        return Ok(out);
    }
    if view.attempt(&claim.attempt_id.to_bytes()).is_some_and(|a| {
        matches!(
            a.outcome,
            Outcome::Open | Outcome::Unknown | Outcome::Failed
        )
    }) {
        let op = ClaimOp::done(
            claim.obligation,
            view.step,
            claim.attempt_id.to_bytes(),
            Basis::Evidence,
            Some(claim.stored.hash()),
        )?;
        out.claim = Some((op, claim.deadline));
        out.received = waiting;
    }
    Ok(out)
}

/// The `status` of a payer's record whose payment was made after `failed` was written on its
/// claim, which stays `failed` until a receipt settles it (Paykit wire 5.3: informational,
/// written for display and never read for a decision).
pub(crate) const PAID_AFTER_FAILED: &str = "failed";

/// The obligation ID of a request or Billing Period, blinded through the receive context
/// (Paykit wire 1.5).
pub(crate) fn obligation(
    cx: &ReceiveContext<'_>,
    payee: &[u8; 32],
    request_hash: &[u8; 32],
    period_start_secs: u64,
) -> [u8; 32] {
    request_obligation_blinded(&cx.blind(payee), &cx.blind(request_hash), period_start_secs)
}

/// A Private Payment List (Paykit spec 5, 8.4; Paykit wire 5.4): the latest list of its
/// publishing app replaces an older one, keeping the single-use endpoints marked used.
///
/// A `payment_lists` record that doesn't read, such as a value a faulty own app wrote that
/// this app never saw read before (else the client refuses it as a regression and keeps
/// what it saw, Dispatch spec 8.2), or one sealed at an epoch whose key the app lacks, is
/// never written over: its single-use marks can't be seen, and a list written without them
/// would let an endpoint already paid be paid again. The same holds when the key is absent
/// and history at the key is not continuous (Paykit spec 6, "Continuous history" and
/// "Missing history"). The list is held instead ([`key::held_list`], the newest version
/// kept), a durable notice ([`Paykit::held_lists`]), and placed only onto a readable write
/// that keeps the marks this app saw, or onto an absent key once history is continuous for
/// it ([`Paykit::place_held_lists`]). Nothing places it without them, by confirmation or
/// otherwise. Payments meanwhile don't use the record: lists that don't read, or are held,
/// are never paid to. The SDK never deletes a record. A record absent on a continuous
/// history is a payee's first list's, which is written afresh.
/// Whether the Dispatch client's write condition for a held record shows the service reported
/// the key absent (`gone`, base version `{0, 0}`; Dispatch spec 10.3.1).
fn record_gone(condition: &Condition) -> bool {
    matches!(
        condition,
        Condition::RecordVersion { version, .. }
            if *version == pubky_dispatch_core::ops::RecordVersion::NONE
    )
}

/// Whether `held` is a live record that disappeared from the service with no delete and no
/// covering provider loss (Paykit spec 6, "A record that disappears"). Not one whose finished
/// records move to the Homeserver: the service forgets their deletes, and the copy is written
/// back (Paykit spec 6.1, "A copy over a delete").
pub(crate) fn record_disappeared_without_loss(
    held: &pubky_dispatch_client::app::SharedRecord,
    condition: &Condition,
    recovery_from: Option<u64>,
) -> bool {
    record_gone(condition)
        && !crate::history::is_over_a_delete(held)
        && held.content.value().is_some()
        && !recovery_from.is_some_and(|from| held.version.generation <= from)
}

fn list_effect(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    seq: u64,
    continuity: crate::loss::Continuity,
) -> Result<(), Fail> {
    let payee = stored.sender();
    let app_id = stored.message().from.app_id;
    if !matches!(stored.body(), Body::PrivatePaymentList(_)) {
        return Ok(());
    }
    let own = cx.identity();
    let target = list_target(&payee, &app_id);
    // Over a divergent record its user hasn't confirmed, or while a list kept over it waits
    // to be written, the list is kept, and written once the user confirms (Paykit spec 6).
    let existing = cx.record(&target)?;
    if let Some(held) = &existing {
        if crate::divergent::step_write_waits(cx, held, stored, seq)? {
            return crate::divergent::step_keep(cx, held, stored, seq, None, true);
        }
    }
    let record_key = cx.record_key(&target)?;
    let bound = existing.as_ref().and_then(|held| {
        let value = held.content.value()?;
        crate::records::bind_list(value, &own, &record_key, |t| cx.record_key(t).ok())
    });
    let condition = cx.record_condition(&record_key)?;
    let recovery_from = continuity.recovery_from;
    let next = match list_place(existing.as_ref(), bound, &condition, recovery_from, stored) {
        ListPlace::Reflected => return Ok(()),
        ListPlace::Unread => return hold_list(cx, &target, stored, false),
        ListPlace::Disappeared => return hold_list(cx, &target, stored, true),
        // Rather than a fresh record with empty single-use marks (Paykit spec 6, "Missing
        // history").
        ListPlace::NotHere(next) => {
            match crate::loss::history_for_list_in_cx(cx, continuity, stored)? {
                ListHistory::Continuous => next,
                ListHistory::Untold => return hold_list(cx, &target, stored, false),
                ListHistory::Missing => return hold_list(cx, &target, stored, true),
            }
        }
        ListPlace::Here(next) => next,
    };
    cx.put_record(&target, &next.to_json()?, Vec::new())?;
    Ok(())
}

/// What becomes of a Private Payment List that arrives, or is held, for its `payment_lists`
/// record ([`list_place`]).
enum ListPlace {
    /// The record is at the Dispatch, and becomes this one.
    Here(PaymentListRecord),
    /// The record isn't at the Dispatch: never written, deleted, or gone in a provider loss.
    /// It becomes this one only while the history at its key is continuous for the list
    /// (Paykit spec 6, "Continuous history"; 6.1, "Not here").
    NotHere(PaymentListRecord),
    /// Nothing changes: the list is no newer than the one the app holds. It isn't held either,
    /// since its user could never confirm it.
    Reflected,
    /// The record's value doesn't open, read or bind (Paykit wire 5.4): the list is held.
    Unread,
    /// The record disappeared from the service with no delete and no loss that covers it: the
    /// list is held until the user confirms it (Paykit spec 6, "A record that disappears").
    Disappeared,
}

/// Where `list` goes: `held` is what the app holds of its record, `bound` its value where that
/// binds at the key, and `condition` the one a write of it carries.
fn list_place(
    held: Option<&SharedRecord>,
    bound: Option<PaymentListRecord>,
    condition: &Condition,
    recovery_from: Option<u64>,
    list: &StoredMessage,
) -> ListPlace {
    let away = match held {
        None => true,
        Some(held) if matches!(held.content, RecordContent::Unreadable(_)) => {
            return ListPlace::Unread
        }
        Some(held) => record_gone(condition) || crate::history::read_deleted(held),
    };
    if bound.is_none() && !away {
        return ListPlace::Unread;
    }
    let Some(next) = next_list_record(bound, list) else {
        return ListPlace::Reflected;
    };
    if held.is_some_and(|held| record_disappeared_without_loss(held, condition, recovery_from)) {
        ListPlace::Disappeared
    } else if away {
        ListPlace::NotHere(next)
    } else {
        ListPlace::Here(next)
    }
}

/// The `payment_lists` record after `stored`, a list, on `held`; `None` when nothing
/// changes: the list is reflected already, or of a version no newer than the one held
/// (Paykit wire 4.13). The marks of single-use endpoints used go with the list they
/// belong to: the record is written without those of the older one (Paykit wire 5.4).
pub(crate) fn next_list_record(
    held: Option<PaymentListRecord>,
    stored: &StoredMessage,
) -> Option<PaymentListRecord> {
    let Body::PrivatePaymentList(list) = stored.body() else {
        return None;
    };
    let msg_id = &stored.message().msg_id;
    let mut record = match held {
        Some(held) => {
            if held.list.message().msg_id == *msg_id || held.msg_ids.contains(msg_id) {
                return None;
            }
            if Some(list.version) <= list_version(&held.list) {
                return None;
            }
            held
        }
        None => PaymentListRecord {
            payee: stored.sender(),
            app_id: stored.message().from.app_id,
            list: stored.clone(),
            used: Vec::new(),
            msg_ids: Vec::new(),
            unknown: Default::default(),
        },
    };
    record.list = stored.clone();
    record.msg_ids =
        paykit_lib::records::bounded_msg_ids(std::slice::from_ref(msg_id), &record.msg_ids);
    Some(record)
}

/// A list's version; `None`, ordered below every version, for a message that isn't one.
pub(crate) fn list_version(stored: &StoredMessage) -> Option<ListVersion> {
    match stored.body() {
        Body::PrivatePaymentList(list) => Some(list.version),
        _ => None,
    }
}

/// Hold `stored`, a list whose `payment_lists` record doesn't read, with the cursor move
/// ([`list_effect`]). A newer list replaces the held one and an older one changes nothing. At an
/// equal version the held signed message stays selected while the copies' Missing history
/// protections are merged. Local state is written only when the selected hold or its protection
/// changes.
fn hold_list(
    cx: &mut ReceiveContext<'_>,
    target: &pubky_dispatch_client::app::RecordTarget,
    stored: &StoredMessage,
    missing_history: bool,
) -> Result<(), Fail> {
    let kept = key::held_list(&cx.record_key(target)?);
    if let Some(mut held) = state::cx_get::<KeptMessage>(cx, &kept)? {
        let held_message = held.stored(&cx.identity()).map_err(|_| Fail::corrupt())?;
        let held_version = list_version(&held_message);
        if held_version > list_version(stored) {
            return Ok(());
        }
        if held_version == list_version(stored) {
            let merged = held.missing_history || missing_history;
            if merged == held.missing_history {
                return Ok(());
            }
            held.missing_history = merged;
            keep_local(cx, local(&kept, &held)?);
            return Ok(());
        }
    }
    keep_local(
        cx,
        local(&kept, &KeptMessage::of_held_list(stored, missing_history))?,
    );
    Ok(())
}

/// Whether `error`, from placing a held list, is an outcome the next receive tries again,
/// the list staying held: the Dispatch's answer, a request that didn't reach it, either also
/// when the batch was kept or sent behind kept ones, or a refusal of the write, the
/// client's, such as of a value past its seen-mark size or a batch kept behind earlier
/// ones, or Paykit's. A failure of the app's own, a local or store one above all, is not.
fn placement_retryable(error: &crate::error::PaykitError) -> bool {
    use pubky_dispatch_client::app::AppError;
    match error {
        crate::error::PaykitError::Client(error) => matches!(
            error.unkept(),
            AppError::Dispatch(_) | AppError::Transport(_) | AppError::Refused(_)
        ),
        crate::error::PaykitError::Refused(_) => true,
        _ => false,
    }
}

/// How many payer's replies to requests this app holds no record of it keeps from one
/// sender identity, as Dispatch spec 8.2 bounds the entries of an unverified sender: past it,
/// that sender's earliest reply is dropped. The payees' cancellations kept as stops for
/// requests the app holds no record of, and the counterparties' Allowance ends kept as stops
/// for Allowances it holds no record of, are bounded the same way, counted together and
/// apart from the replies.
pub const MAX_KEPT_REPLIES_PER_SENDER: usize = 64;

/// How many such replies it keeps in all: past it, the earliest reply of the sender holding
/// the most is dropped.
pub const MAX_KEPT_REPLIES: usize = 128;

/// A kept reply, as the bounds count it: its sender and the order its inbox accepted it in
/// ([`crate::records::KeptOrder`]).
pub(crate) type CountedReply = ([u8; 32], crate::records::KeptOrder);

/// The sender whose counted reply must make room for another entry.
pub(crate) fn overflow_sender(
    counts: &std::collections::BTreeMap<[u8; 32], usize>,
    sender: &[u8; 32],
    additional: usize,
) -> Option<[u8; 32]> {
    if counts.get(sender).copied().unwrap_or(0) + additional > MAX_KEPT_REPLIES_PER_SENDER {
        return Some(*sender);
    }
    if counts.values().sum::<usize>() + additional <= MAX_KEPT_REPLIES {
        return None;
    }
    counts
        .iter()
        .max_by_key(|(from, count)| (**count, std::cmp::Reverse(**from)))
        .map(|(from, _)| *from)
}

/// Which of `kept` goes for a new reply from `sender`, accepted at `new`, to be kept (Dispatch
/// spec 8.2's rule): past the sender's [`MAX_KEPT_REPLIES_PER_SENDER`], its reply accepted
/// earliest; past [`MAX_KEPT_REPLIES`] in all, the one accepted earliest of the sender
/// holding the most, a tie going against the lower sender identity. The new reply counts
/// among its sender's: when it was accepted before the one so picked, it is that sender's
/// earliest, and it can't be dropped as one never processed, since the step's outcome
/// writes its pair, so it is kept over the bound, by one for each such reply, and nothing
/// goes. `None` while there is room, and then.
pub(crate) fn kept_reply_evicted(
    kept: &[CountedReply],
    sender: &[u8; 32],
    new: crate::records::KeptOrder,
) -> Option<usize> {
    stop_victim(kept, sender, Some(new))
}

fn stop_victim(
    kept: &[CountedReply],
    sender: &[u8; 32],
    incoming: Option<crate::records::KeptOrder>,
) -> Option<usize> {
    let mut counts = std::collections::BTreeMap::new();
    for (from, _) in kept {
        *counts.entry(*from).or_default() += 1;
    }
    let donor = overflow_sender(&counts, sender, usize::from(incoming.is_some()))?;
    let index = kept
        .iter()
        .enumerate()
        .filter(|(_, (from, _))| *from == donor)
        .min_by_key(|(_, (_, at))| *at)?
        .0;
    let (from, at) = kept[index];
    (from != *sender || incoming.is_none_or(|new| at < new)).then_some(index)
}

/// Make room for a new reply from `sender`, accepted at `new`, among the kept replies, in
/// the step: the earliest counted reply of the selected sender goes, and counts in its sender's mark
/// (`pd/<sender>`, `marks.rs`) with its acceptance time, so the sender is asked to send it
/// again as soon as sends to it are permitted. The reply is dropped as one never processed
/// (Paykit spec 8.1, "Replies before their record"). The client marked it processed when
/// it was kept, so the step forgets its pair
/// ([`ReceiveContext::forget_processed`]), in the commit that drops it and writes the mark,
/// and a re-sent copy is taken as a new message. This is the one pair a Paykit App forgets
/// (Dispatch spec 11); a reply a later copy brings again is never applied twice, since a
/// record that reflects its `msg_id` isn't written again.
pub(crate) fn make_room_for_reply(
    cx: &mut ReceiveContext<'_>,
    incoming: &StoredMessage,
    evidence: &KeptMessage,
    protected: Option<[u8; 32]>,
) -> Result<(), Fail> {
    let sender = incoming.sender();
    let existing = state::cx_scan::<KeptMessage>(cx, key::KEPT_REPLIES)?;
    if existing.len() < MAX_KEPT_REPLIES_PER_SENDER {
        return Ok(());
    }
    let mut entries = Vec::with_capacity(existing.len());
    for (key, kept) in existing {
        let (reply, _) = kept_with_time(cx, &kept)?;
        let Some(crate::state::StateKey::KeptReply { record, .. }) =
            crate::state::StateKey::parse(key.as_bytes())
        else {
            return Err(Fail::corrupt());
        };
        let opens_now = opens_record_in_step(cx, &record, &reply)?;
        let answers_held = if crate::allowances::is_allowance_response(reply.body()) {
            Some(
                kept.pending_source.is_some()
                    || cx.record_at(&record)?.is_some()
                    || crate::allowances::holds_pending_answer(cx, &reply)?,
            )
        } else {
            None
        };
        entries.push(PoolEntry {
            key,
            sender: reply.sender(),
            msg_id: reply.message().msg_id.clone(),
            at: kept.received_at().map_err(|_| Fail::corrupt())?,
            record,
            opens_now,
            answers_held,
        });
    }
    let arriving = Arriving {
        sender,
        at: evidence.received_at().map_err(|_| Fail::corrupt())?,
        protected,
    };
    let Some(drops) = pool_drops(&entries, Some(&arriving), |x, y| cx.received_order(x, y))? else {
        return Ok(());
    };
    let mut marks = Vec::with_capacity(drops.dropped.len() + 1);
    for index in drops.dropped {
        let gone = &entries[index];
        match cx.forget_processed(gone.sender, &gone.msg_id) {
            Ok(_) => {}
            // Its earlier effect is still owed, whoever's excess it is: it is protected, so
            // the pair and the reply stay, and the incoming entry waits for admission (Paykit
            // spec 8.1, "Replies before their record"), never admitted over a later drop.
            Err(AppError::Refused(ClientRefusal::NotNow(_))) => return Err(Fail::AwaitAdmission),
            // Past the step's bound on local writes: the context marks the step, and the
            // client stores the entry as too large, applying none of it (`keep_local`).
            Err(AppError::Refused(ClientRefusal::Usage(_))) => {}
            Err(error) => return Err(error.into()),
        }
        keep_local(cx, evicted_reply_write(gone));
        marks.push((gone.sender, (gone.at.0, gone.at.0)));
    }
    if drops.arriving_dropped {
        marks.push((sender, (arriving.at.0, arriving.at.0)));
        mark_dropped(cx, marks)?;
        return Err(Fail::Consume);
    }
    mark_dropped(cx, marks)
}

/// The local write that evicts `gone`, a kept reply dropped for the bounds: the delete of its
/// copy (`pr/`) (Paykit spec 8.1, "Replies before their record"; 9). The one eviction both
/// the receive step's admission ([`make_room_for_reply`]) and the trim after a read
/// (`Paykit::keep_replies_in_bounds`) commit with the processed pair forgotten.
pub(crate) fn evicted_reply_write(gone: &PoolEntry) -> LocalWrite {
    let kept_key = &gone.key;
    LocalWrite::Delete {
        key: kept_key.as_bytes().to_vec(),
    }
}

/// One kept reply as the bounds on kept replies count it ([`pool_drops`]), read by whichever
/// view decides: a receive step's ([`make_room_for_reply`]) or the app's after a read
/// (`Paykit::keep_replies_in_bounds`).
pub(crate) struct PoolEntry {
    /// Its key (`pr/`).
    pub(crate) key: String,
    pub(crate) sender: [u8; 32],
    pub(crate) msg_id: String,
    /// When its inbox accepted it, and its feed position.
    pub(crate) at: (u64, FeedPosition),
    /// The record it is kept for.
    pub(crate) record: [u8; 32],
    /// Whether it is the proof that opens its record now ([`opens_record_now`]).
    pub(crate) opens_now: bool,
    /// For an Allowance answer: whether it answers a proposal this app keeps or holds, so
    /// the earliest such answer of its record counts out of the pool. `None` for any other
    /// reply.
    pub(crate) answers_held: Option<bool>,
}

/// A reply the admission is for ([`pool_drops`]).
pub(crate) struct Arriving {
    pub(crate) sender: [u8; 32],
    pub(crate) at: (u64, FeedPosition),
    /// The held record whose first answer it is, kept out of the pool unless that record
    /// already has one.
    pub(crate) protected: Option<[u8; 32]>,
}

/// Which kept replies go so the pool is within both bounds ([`pool_drops`]).
pub(crate) struct PoolDrops {
    /// Indexes into the entries, each its sender's earliest counted reply at its turn.
    pub(crate) dropped: Vec<usize>,
    /// Whether the arriving reply goes itself, as its sender's earliest.
    pub(crate) arriving_dropped: bool,
}

/// The one rule of the bounds on kept replies, 64 per sender and 128 in all (Paykit spec
/// 8.1, "Replies before their record"; Dispatch spec 8.2): which of `entries`, and whether
/// `arriving`, go so the pool, `arriving` in it, is within both. The proof that opens its
/// record now counts no more (Paykit spec 8.4, "Opened once verified"), and nor does the
/// earliest answer of each Allowance proposal this app keeps or holds. Past a sender's bound
/// its earliest counted reply goes; past the total, the earliest of the sender holding the
/// most, a tie going against the lower identity: "Past a sender's 64, the app drops that
/// sender's reply accepted earliest; past 128 in all, the reply accepted earliest of the
/// sender identity that holds the most such replies" (Paykit spec 8.1, "Replies before their
/// record"). Nothing local changes the order: the sender of a reply evicted is asked to
/// send again. As many go as bring the pool within
/// both, so a pool left over them, as by an exemption that ended, comes back within them.
/// `None` when nothing goes or `arriving` is a first answer outside the pool;
/// [`Fail::AwaitAdmission`] when the reply that must go can't be told apart now. Admission
/// applies it in a receive step, and the app after a read with no reply arriving.
pub(crate) fn pool_drops(
    entries: &[PoolEntry],
    arriving: Option<&Arriving>,
    order: impl Fn(FeedPosition, FeedPosition) -> Option<std::cmp::Ordering>,
) -> Result<Option<PoolDrops>, Fail> {
    use std::collections::{BTreeMap, BTreeSet};
    // Members: the counted entries, by sender, time and index, then the arriving reply last.
    type Member = ([u8; 32], (u64, FeedPosition), Option<usize>);
    let mut members: Vec<Member> = Vec::new();
    let mut groups = BTreeMap::<[u8; 32], Vec<usize>>::new();
    let mut counts = BTreeMap::<[u8; 32], usize>::new();
    for (index, entry) in entries.iter().enumerate() {
        if entry.opens_now {
            continue;
        }
        *counts.entry(entry.sender).or_default() += 1;
        if entry.answers_held == Some(true) {
            let group = groups.entry(entry.record).or_default();
            if group.is_empty() {
                *counts.entry(entry.sender).or_default() -= 1;
            }
            group.push(members.len());
        }
        members.push((entry.sender, entry.at, Some(index)));
    }
    if let Some(record) = arriving.and_then(|a| a.protected) {
        let Some(group) = groups.get_mut(&record) else {
            // One first answer for a held record is outside the pool.
            return Ok(None);
        };
        group.push(members.len());
    }
    let arriving_at = members.len();
    if let Some(arriving) = arriving {
        members.push((arriving.sender, arriving.at, None));
    }
    let compare = |a: &usize, b: &usize| {
        crate::records::compare_received(members[*a].1, members[*b].1, &order)
    };
    let mut dropped = Vec::new();
    let mut arriving_dropped = false;
    loop {
        // The arriving reply's own bounds first; then a sender left over its bound, then
        // over the total, as by an exemption that ended, comes back within them.
        let first = arriving
            .and_then(|a| overflow_sender(&counts, &a.sender, usize::from(!arriving_dropped)));
        let donor = match first.or_else(|| {
            counts
                .iter()
                .find(|(_, count)| **count > MAX_KEPT_REPLIES_PER_SENDER)
                .map(|(from, _)| *from)
                .or_else(|| {
                    (counts.values().sum::<usize>() > MAX_KEPT_REPLIES)
                        .then(|| {
                            counts
                                .iter()
                                .max_by_key(|(from, count)| (**count, std::cmp::Reverse(**from)))
                                .map(|(from, _)| *from)
                        })
                        .flatten()
                })
        }) {
            Some(donor) => donor,
            None => break,
        };
        let mut exempt = BTreeSet::new();
        let mut uncertain = BTreeSet::<usize>::new();
        for group in groups.values().filter(|g| members[g[0]].0 == donor) {
            let live: Vec<usize> = group
                .iter()
                .copied()
                .filter(|i| !dropped.contains(i))
                .collect();
            if live.is_empty() {
                continue;
            }
            if let Some(first) = crate::records::first_received(&live, compare) {
                exempt.insert(live[first]);
            } else {
                uncertain.extend(live.iter().copied());
            }
        }
        let candidates: Vec<_> = (0..members.len())
            .filter(|i| {
                members[*i].0 == donor
                    && !exempt.contains(i)
                    && !dropped.contains(i)
                    && !(arriving_dropped && *i == arriving_at)
            })
            .collect();
        // The reply that must go can't be told apart now: the admission waits, whoever's
        // excess it is (Paykit spec 8.1, "Replies before their record").
        let index = match crate::records::first_received(&candidates, compare) {
            Some(first) if !uncertain.contains(&candidates[first]) => candidates[first],
            _ => return Err(Fail::AwaitAdmission),
        };
        // The arriving reply counts in `overflow_sender`'s `additional` while it is to be
        // kept, never in `counts`.
        if arriving.is_some() && index == arriving_at {
            arriving_dropped = true;
            continue;
        }
        if let Some(count) = counts.get_mut(&donor) {
            *count = count.saturating_sub(1);
        }
        dropped.push(index);
    }
    if dropped.is_empty() && !arriving_dropped {
        return Ok(None);
    }
    Ok(Some(PoolDrops {
        dropped: dropped
            .into_iter()
            .filter_map(|member| members[member].2)
            .collect(),
        arriving_dropped,
    }))
}

/// The key of a marker that a batch the client keeps opens a record with a proof
/// ([`opens_record_now`]).
pub(crate) enum OpeningMarker {
    /// The proof's own later write (`hw/`): the kept batch ID.
    HeldWrite(String),
    /// A receipt's batch naming the proof (`ob/`, [`crate::waiting::OpeningBatch`]); one
    /// whose value doesn't read counts as present: an opening may be pending.
    OpeningBatch(String),
}

/// Whether `reply` is the proof that opens its record now, so is outside the bounds on kept
/// replies, 64 per sender and 128 in all (Paykit spec 8.1, "Replies before their record";
/// 8.4, "Opened once verified"): a proof of a payment without a request whose opening batch
/// the client keeps, by its own later write or a receipt's naming it, while its record holds
/// nothing. `record_holds` tells whether the record holds a value; `marked` whether a marker
/// is present. Every count of the bounds decides by this one function, in a receive step
/// ([`opens_record_in_step`]) or outside one (`Paykit::opens_record_now`), each reading its
/// own view of the same state.
///
/// Which proof can open a record is the judgement of the pass over the waiting proofs
/// ([`Paykit::open_waiting_proofs`]), which runs after each read, never before it: a proof
/// it found able to open opened then, so the only one still kept that will open is the one
/// whose opening batch the client keeps. Any other proof counts, in
/// the order of [`pool_drops`]. A later write to a record
/// already open counts too, as it updates it. Neither view asks the method, nor the client
/// about the batch, so a marker that names one counts as kept.
pub(crate) fn opens_record_now<E>(
    reply: &StoredMessage,
    record_holds: impl FnOnce() -> Result<bool, E>,
    mut marked: impl FnMut(OpeningMarker) -> Result<bool, E>,
) -> Result<bool, E> {
    if !matches!(reply.body(), Body::PaymentProof(_)) || !reply.message().refs.is_empty() {
        return Ok(false);
    }
    if record_holds()? {
        return Ok(false);
    }
    let (sender, msg_id) = (reply.sender(), &reply.message().msg_id);
    Ok(
        marked(OpeningMarker::HeldWrite(key::held_write(&sender, msg_id)))?
            || marked(OpeningMarker::OpeningBatch(key::opening_batch(
                &sender, msg_id,
            )))?,
    )
}

/// [`opens_record_now`] in a receive step, on the step's view of the record and markers.
fn opens_record_in_step(
    cx: &mut ReceiveContext<'_>,
    record: &[u8; 32],
    reply: &StoredMessage,
) -> Result<bool, Fail> {
    // A proof with no record yet opens none: no batch of it was ever built.
    if no_record_yet(record) {
        return Ok(false);
    }
    let holds = holds_activity(cx.record_at(record)?.as_ref());
    opens_record_now(
        reply,
        || Ok(holds),
        |marker| {
            Ok(match marker {
                OpeningMarker::HeldWrite(at) => state::cx_get::<[u8; 16]>(cx, &at)?.is_some(),
                OpeningMarker::OpeningBatch(at) => {
                    state::cx_get_or_damaged::<crate::waiting::OpeningBatch>(cx, &at)?.is_some()
                }
            })
        },
    )
}

/// Count the drops from one receive effect together. Each victim is selected against the
/// marks left by earlier drops in this effect. The receive context itself exposes only
/// preceding effects until this one commits.
pub(crate) fn mark_dropped(
    cx: &mut ReceiveContext<'_>,
    dropped: impl IntoIterator<Item = ([u8; 32], (u64, u64))>,
) -> Result<(), Fail> {
    let dropped: Vec<_> = dropped.into_iter().collect();
    if dropped.is_empty() {
        return Ok(());
    }
    let held: Vec<_> = state::cx_scan::<crate::marks::DropMark>(cx, MarkFamily::Replies.prefix())?
        .into_iter()
        .map(|(_, mark)| mark)
        .collect();
    let asks: std::collections::BTreeMap<String, crate::reply_asks::ReplyAsks> =
        if marks_fit(&held, &dropped) {
            Default::default()
        } else {
            state::cx_scan(cx, key::REPLY_ASKS)?.into_iter().collect()
        };
    let (writes, retired) = drop_marks(held, &asks, dropped)?;
    crate::reply_asks::retire_in_receive(cx, asks, &retired)?;
    for write in writes {
        keep_local(cx, write);
    }
    Ok(())
}

/// A window of a sender's drops the bound on marks retires: sender, earliest and latest
/// acceptance time.
pub(crate) type RetiredWindow = ([u8; 32], u64, u64);

/// Whether the marks `held` and those of `dropped`'s senders stay within the bound on marks,
/// so that none goes and [`drop_marks`] needs no asks read.
pub(crate) fn marks_fit(
    held: &[crate::marks::DropMark],
    dropped: &[([u8; 32], (u64, u64))],
) -> bool {
    let senders: std::collections::BTreeSet<_> = held
        .iter()
        .map(|mark| mark.sender)
        .chain(dropped.iter().map(|(sender, _)| *sender))
        .collect();
    senders.len() <= crate::marks::MAX_DROPPED_MARKS
}

/// The one count of replies dropped for the bounds on kept replies, in their marks
/// (`pd/<sender>`, Paykit spec 9), from the marks `held`: the writes of the marks that
/// change, and the windows the bound on marks retires, each of which ends the recovery its
/// re-send would have made and is told to the host (`DroppedMessagesLost`,
/// `reply_asks::retire_in_receive`, `Paykit::retire_windows`). A mark whose window one of its
/// sender's `asks`, by their keys, was delivered for goes first, and has nothing to tell.
/// Used by a receive step ([`mark_dropped`]) and by the app after a read
/// (`Paykit::keep_replies_in_bounds`).
pub(crate) fn drop_marks(
    held: Vec<crate::marks::DropMark>,
    asks: &std::collections::BTreeMap<String, crate::reply_asks::ReplyAsks>,
    dropped: impl IntoIterator<Item = ([u8; 32], (u64, u64))>,
) -> Result<(Vec<LocalWrite>, Vec<RetiredWindow>), Fail> {
    let family = MarkFamily::Replies;
    let mut held: std::collections::BTreeMap<_, _> =
        held.into_iter().map(|mark| (mark.sender, mark)).collect();
    let mut changed = std::collections::BTreeSet::new();
    let mut retired = Vec::new();
    for (sender, (earliest, latest)) in dropped {
        let prior = held.remove(&sender);
        let others = if prior.is_none() {
            held.values()
                .map(|m| crate::marks::Standing {
                    owed: asks
                        .get(&key::reply_asks(&m.sender))
                        .is_none_or(|asks| !asks.delivered_in_time(m.earliest_ms, m.latest_ms)),
                    latest_ms: m.latest_ms,
                    sender: m.sender,
                })
                .collect()
        } else {
            Vec::new()
        };
        let counted = count_dropped(prior, &others, sender, earliest, true);
        if let Some(gone) = counted.evicted {
            let old = held.remove(&gone).ok_or_else(Fail::corrupt)?;
            retired.push((gone, old.earliest_ms, old.latest_ms));
            changed.insert(gone);
        } else if counted.put.is_none() {
            retired.push((sender, earliest, latest));
        }
        if let Some(mut mark) = counted.put {
            mark.latest_ms = mark.latest_ms.max(latest);
            held.insert(sender, mark);
            changed.insert(sender);
        }
    }
    let mut writes = Vec::with_capacity(changed.len());
    for sender in changed {
        let key = family.key(&sender);
        writes.push(match held.get(&sender) {
            Some(mark) => local(&key, mark)?,
            None => LocalWrite::Delete {
                key: key.into_bytes(),
            },
        });
    }
    Ok((writes, retired))
}

/// How long a message kept to be written into its record later is tried: 30 days from its
/// acceptance, the time its sender keeps it to send again (Paykit spec 9). While its record
/// decides nothing yet, it waits without this limit and is never given up: the record's
/// value is sealed at a key the app doesn't hold yet (`Unopened::KeyNotHeld`), the app
/// lacks the current data epoch's key of the record's scope, or the record is absent while
/// the copy of its side may lack records (Paykit spec 8.1, "Records not listed yet").
pub const KEPT_MESSAGE_MS: u64 = 30 * pubky_dispatch_core::records::DAY_MS;

/// How long an app holding `paykit_contacts` goes between its reads of the lists, the flagged
/// senders among them (Paykit wire 4.1: at most every 10 minutes).
pub const LISTS_REFRESH_MS: u64 = 10 * 60_000;

/// Where a provider loss's list upload stands ([`Paykit::loss_lists`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LossLists {
    /// No upload owed: no loss, or its list step done.
    Settled,
    /// Before the list step: registering or uploading the evidence.
    Before,
    /// At the list step.
    During,
}

/// Put in `tx` that the lists were read at `read_at`, unless the read came before a provider
/// loss's list step: the read time goes then, so no copy is taken as fresh. A read at the list
/// step holds the loss's owed deny entries, and stays right once they land
/// ([`Paykit::loss_lists`]).
fn put_lists_read(
    tx: &mut Tx,
    loss: LossLists,
    read_at: u64,
    recovery_from: Option<u64>,
) -> crate::error::Result<()> {
    if loss != LossLists::Before {
        tx.put(key::LISTS_READ, &read_at)?
            .put(key::LISTS_READ_UNDER, &loss_stamp(recovery_from))?;
    } else {
        tx.delete(key::LISTS_READ);
    }
    Ok(())
}

/// The stamp of the provider loss the identity's current `identity.json` names
/// (`recovery_from`): its lost generation plus one, or 0 for none.
fn loss_stamp(recovery_from: Option<u64>) -> u64 {
    recovery_from.map_or(0, |lost| lost.saturating_add(1))
}

/// The time the lists were last read, if that read counts: one made under the provider loss
/// the identity's current `identity.json` names, `recovery_from`, if any. A read from before
/// a loss is never taken as fresh once the loss is seen, at any of its steps, since the new
/// service may hold, and the client owe, deny entries that read lacks (Dispatch wire 7.4.14,
/// "Lists"); the next read is made at the list step or after it ([`Paykit::loss_lists`]).
pub(crate) fn lists_read_counts(
    read: Option<u64>,
    under: Option<u64>,
    recovery_from: Option<u64>,
) -> Option<u64> {
    read.filter(|_| under == Some(loss_stamp(recovery_from)))
}

/// [`lists_read_counts`] as a delivery's hook reads it.
pub(crate) fn delivery_lists_read(
    delivery: &pubky_dispatch_client::app::DeliveryView<'_>,
) -> crate::error::Result<Option<u64>> {
    let read = state::delivery_get::<u64>(delivery, key::LISTS_READ)?;
    let under = state::delivery_get::<u64>(delivery, key::LISTS_READ_UNDER)?;
    Ok(lists_read_counts(read, under, delivery.recovery_from()))
}

pub(crate) fn lists_read_is_fresh(read: u64, now: u64) -> bool {
    now.checked_sub(read)
        .is_some_and(|age| age < LISTS_REFRESH_MS)
}

/// Whether the user keeps an identity as a contact, as this device knows it
/// ([`Paykit::kept_peer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeptPeer {
    /// The user keeps it ([`Paykit::keep_peer`]) and doesn't block it.
    Kept,
    /// The user blocks it ([`Paykit::counterparty_blocked`]), whether kept or not.
    Blocked,
    /// The user doesn't keep it: it was never added, or it was removed, here or by another of
    /// the identity's apps. One that another app has added since can still be told so until a
    /// [`Paykit::receive`] has read that. Also one whose addition here didn't go through
    /// ([`Paykit::keep_peer`] failed).
    NotKept,
    /// Not kept as far as this device knows, but it can't tell until it has read the lists
    /// again, which a [`Paykit::receive`] does, such as after a restore or a provider loss, once
    /// the last read is [`LISTS_REFRESH_MS`] old, after a read that was due failed, or until an
    /// unblock of the user's arrived. A host leaves the contact as it was. An app without
    /// `paykit_contacts` never reads the lists, and knows only the contacts it added itself.
    Unknown,
}

/// A Private Payment List held because its `payment_lists` record doesn't read, is
/// deleted or is absent ([`Paykit::held_lists`]): never written over it, which could drop
/// the single-use marks it holds or held. One held over a record that doesn't read is
/// placed once the record reads again with those marks. One held over an absent key stays
/// held. No payment uses that payee app's list meanwhile; a request's own destination and
/// the payee's public endpoints remain separate choices of the user, as does a list the
/// payee shares from another app.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeldList {
    /// The payee.
    pub payee: [u8; 32],
    /// The payee's app that published the list.
    pub app_id: [u8; 16],
    /// The list's version.
    pub version: ListVersion,
    /// The list message's `msg_id`.
    pub msg_id: String,
}

impl HeldList {
    /// Construct a held-list handle to pass back to [`Paykit::confirm_held_list`].
    pub fn new(payee: [u8; 32], app_id: [u8; 16], version: ListVersion, msg_id: String) -> Self {
        Self {
            payee,
            app_id,
            version,
            msg_id,
        }
    }
}

/// Why a send waits while the copy of the deny list isn't known (Paykit spec 8.1).
pub(crate) const DENY_COPY_UNKNOWN: &str =
    "Paykit spec 8.1: sends to the counterparty are held while the deny list's copy isn't known";

/// Why a send waits while the copy of the deny list holds the counterparty (Paykit spec 8.1).
pub(crate) const SENDS_BLOCKED: &str =
    "Paykit spec 8.1: sends to the counterparty are held while the deny list holds it";

impl Paykit {
    /// The Private Payment Lists held because their `payment_lists` record doesn't read, is
    /// deleted or is absent (Paykit wire 5.4): a durable notice for the host. One held over a
    /// record that doesn't read is placed once the record reads again with the marks this
    /// app saw, at a receive. One over an absent key can wait indefinitely ([`HeldList`]).
    /// Until placed, no payment uses the payee app's list. A list held over a value only waiting for its scope key
    /// isn't listed: that value opens once the key comes, and the list is placed with its
    /// marks then.
    ///
    /// # Errors
    ///
    /// A store failure, or a held list that doesn't read.
    pub async fn held_lists(&self) -> crate::error::Result<Vec<HeldList>> {
        let own = self.identity();
        let mut out = Vec::new();
        for (rest, kept) in self.local_scan::<KeptMessage>(key::HELD_LISTS).await? {
            let record_key = pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                .map_err(|_| crate::error::PaykitError::corrupt())?;
            if self
                .app
                .shared_record(&record_key)
                .await?
                .is_some_and(|r| crate::hold::awaits_key(&r.content))
            {
                continue;
            }
            let list = kept.stored(&own)?;
            out.push(HeldList {
                payee: list.sender(),
                app_id: list.message().from.app_id,
                version: list_version(&list).ok_or_else(crate::error::PaykitError::corrupt)?,
                msg_id: list.message().msg_id.clone(),
            });
        }
        Ok(out)
    }

    /// Confirm a held Private Payment List over an absent or deleted `payment_lists` key (Paykit
    /// spec 6, "Missing history"; 6.1, "Not here"): after showing the user that an earlier list
    /// from this publisher may have been used up or withdrawn across a provider loss, an
    /// unverified chain stretch or a move of the record, places the exact held list `shown` at
    /// version `{0, 0}`, or over the delete, and clears its hold. A list from
    /// before a provider loss stays one: only its reusable endpoints are paid, by hand
    /// (Paykit spec 6, A list from before a provider loss).
    ///
    /// Never overwrites an existing `payment_lists` record (readable, unreadable, or
    /// divergent); the write is conditional on the version named so a concurrent write by
    /// another own app is not clobbered.
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::NotFound`] when no list is held for `(shown.payee, shown.app_id)`;
    /// [`crate::PaykitError::Conflict`] when a newer or different list is now held than
    /// `shown` (show [`Paykit::held_lists`] again); [`crate::Refusal::NotNow`] while the
    /// payer's shared records aren't listed yet; [`crate::Refusal::Usage`] when a
    /// `payment_lists` record already exists at the key (including unreadable or
    /// divergent); or client/store errors.
    pub async fn confirm_held_list(
        &mut self,
        shown: &HeldList,
        _confirmed: pubky_dispatch_client::app::UserConfirmed,
    ) -> crate::error::Result<()> {
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        let own = self.identity();
        let target = list_target(&shown.payee, &shown.app_id);
        let record_key = self.app.record_key(&target)?;
        let hold_key = key::held_list(&record_key);
        let Some(kept) = self.local_get::<KeptMessage>(&hold_key).await? else {
            return Err(crate::Refusal::NotFound.into());
        };
        let list = kept.stored(&own)?;
        if list.sender() != shown.payee
            || list.message().from.app_id != shown.app_id
            || list.message().msg_id != shown.msg_id
            || list_version(&list) != Some(shown.version)
        {
            return Err(crate::error::PaykitError::Conflict(
                "the held list changed since it was shown".into(),
            ));
        }
        if self.side_unlisted(RecordSide::Payer).await? || self.app.listing_owed().await? {
            return Err(crate::Refusal::NotNow(crate::NotNowReason::RecordsNotListed).into());
        }
        let base = match self.app.shared_record(&record_key).await? {
            None => None,
            Some(held) => {
                let condition = self.app.record_condition(&record_key).await?;
                let away = record_gone(&condition) || crate::history::read_deleted(&held);
                if !away || matches!(held.content, RecordContent::Unreadable(_)) {
                    return Err(crate::Refusal::Usage(
                        "Paykit spec 6: only a held list over an absent, deleted or disappeared \
                         payment_lists key can be confirmed; an existing record must read first"
                            .into(),
                    )
                    .into());
                }
                let app = &self.app;
                held.content.value().and_then(|value| {
                    crate::records::bind_list(value, &own, &record_key, |t| app.record_key(t).ok())
                })
            }
        };
        let Some(record) = next_list_record(base, &list) else {
            // The held list is no newer than (or already reflected in) the kept copy: drop
            // the stale hold rather than failing as store corruption.
            let mut tx = Tx::default();
            tx.delete(&hold_key);
            self.local_commit(tx).await?;
            return Ok(());
        };
        let value = record.to_json()?;
        let op = self
            .app
            .record_op(&target, Some(&value), Vec::new())
            .await?;
        let batch = pubky_dispatch_client::app::OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .entry(op);
        self.submit(batch).await?;
        // Only remove the hold if the same list is still held (a newer list arriving in
        // between stays held for normal placement onto the now-present record).
        if let Some(current) = self.local_get::<KeptMessage>(&hold_key).await? {
            if current.stored(&own)?.message().msg_id == shown.msg_id {
                let mut tx = Tx::default();
                tx.delete(&hold_key);
                self.local_commit(tx).await?;
            }
        }
        Ok(())
    }

    /// Place the held lists once their record reads, or create at `{0, 0}` on an absent key
    /// while history is continuous (Paykit spec 6, "First creation" and "Continuous history";
    /// Paykit wire 5.4): the record's update, built on the version held with its marks kept,
    /// and, at a later pass once the record holds the list, the hold's delete in a commit of
    /// its own. A record that still doesn't read, or an absent key whose history is not
    /// continuous (unlisted collection, rollback alarm, or a list not dated past a declared
    /// provider loss's residual window), keeps its list held. A list no newer than the
    /// record's is dropped. A placement that fails now is tried again at the next receive,
    /// with no bound in time: one held list per payee app, replaced by a newer one, and one
    /// write of it per receive.
    pub(crate) async fn place_held_lists(&mut self) -> crate::error::Result<()> {
        for (rest, kept) in self.local_scan::<KeptMessage>(key::HELD_LISTS).await? {
            // One the Dispatch can't take now, or a refusal of its write, stays held for the next
            // receive; the others are still placed, and the receive goes on. Any other
            // failure, a local read, write or commit of its hold above all, is the receive's:
            // a hold not kept must not pass for one kept (Paykit spec 6).
            match self.place_held_list(&rest, &kept).await {
                Ok(()) => {}
                Err(error) if placement_retryable(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Place one held list (`lh/<rest>`), as [`Paykit::place_held_lists`] says.
    async fn place_held_list(
        &mut self,
        rest: &str,
        kept: &KeptMessage,
    ) -> crate::error::Result<()> {
        let own = self.identity();
        let list = kept.stored(&own)?;
        let target = list_target(&list.sender(), &list.message().from.app_id);
        let record_key = self.app.record_key(&target)?;
        if format!("{}{rest}", key::HELD_LISTS) != key::held_list(&record_key) {
            return Err(crate::error::PaykitError::corrupt());
        }
        // A newer list over a divergent record its user hasn't confirmed stays held (Paykit
        // spec 6).
        if Box::pin(self.divergent_write_waits(&record_key, &list, None)).await? {
            return Ok(());
        }
        let recovery_from = self.app.own_identity().body().recovery_from;
        let held = self.app.shared_record(&record_key).await?;
        // Absent while the copy of the payer's side may lack records, as after a join or a
        // restore before the first listing: the absence decides nothing yet, so the list stays
        // held (Paykit spec 8.1, "Records not listed yet").
        if held.is_none() && self.side_unlisted(RecordSide::Payer).await? {
            return Ok(());
        }
        let app = &self.app;
        let bound = held.as_ref().and_then(|held| {
            let value = held.content.value()?;
            crate::records::bind_list(value, &own, &record_key, |t| app.record_key(t).ok())
        });
        let condition = app.record_condition(&record_key).await?;
        let next = match list_place(held.as_ref(), bound, &condition, recovery_from, &list) {
            ListPlace::Unread | ListPlace::Disappeared => return Ok(()),
            // A list held under Missing history (chain gap, alarm, or disappeared record)
            // stays held while its record isn't here even after reconciliation ends, until the
            // user confirms it (`confirm_held_list`), a newer list arrives on a continuous
            // history, or a readable record appears at the key (Paykit spec 6, "Missing
            // history").
            ListPlace::NotHere(_)
                if kept.missing_history || !self.continuous_history_for_list(&list).await? =>
            {
                return Ok(())
            }
            ListPlace::NotHere(next) | ListPlace::Here(next) => Some(next),
            ListPlace::Reflected => None,
        };
        match next {
            // The write carries no local write: a batch that settles late could otherwise
            // drop a newer hold. The hold goes at a later pass, once the record holds the list.
            Some(record) => {
                let value = record.to_json()?;
                let op = self
                    .app
                    .record_op(&target, Some(&value), Vec::new())
                    .await?;
                let batch =
                    pubky_dispatch_client::app::OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
                        .entry(op);
                self.submit(batch).await?;
            }
            // The record holds the list, and reads and binds: the hold goes.
            None => {
                let mut tx = Tx::default();
                tx.delete(&key::held_list(&record_key));
                self.local_commit(tx).await?
            }
        }
        Ok(())
    }

    /// File `reply`, a proof kept with no record yet ([`NO_RECORD_YET`]) at `kept_key` as
    /// `copy`, as the method now reads it (Paykit spec 8.4, "Opened once verified"). One whose
    /// settlement it names goes under that settlement's record, `copy` unchanged, so its
    /// acceptance time and feed position stay, in one commit that drops the copy with no
    /// record ([`Filed::Under`]); when the same message is kept there already, that copy
    /// stays alone ([`Filed::Gone`]). One that names no settlement goes with no notice
    /// ([`Filed::Gone`]). One the method can't say about now stays as it is
    /// ([`Filed::NotNow`]). A proof filed under a record is never filed back, and the count of
    /// kept replies doesn't change: the copy filed is the one dropped.
    pub(crate) async fn file_unnamed_proof(
        &mut self,
        kept_key: &str,
        copy: &KeptMessage,
        reply: &StoredMessage,
    ) -> crate::error::Result<Filed> {
        let Body::PaymentProof(proof) = reply.body() else {
            return Err(crate::error::PaykitError::corrupt());
        };
        match self.settlement_answer_of(reply, &proof.payment_endpoint_identifier, &proof.proof) {
            crate::rail::Settled::Named(settlement) => {
                let target = ActivityTarget::payment_received(
                    &proof.payment_endpoint_identifier,
                    settlement,
                );
                let record = self.activity_key(&target)?;
                let kept = key::kept_reply(&reply.sender(), &record, &reply.message().msg_id);
                let mut tx = Tx::default();
                tx.delete(kept_key);
                let alone = self.local_get::<KeptMessage>(&kept).await?.is_none();
                if alone {
                    tx.put(&kept, copy)?;
                }
                self.local_commit(tx).await?;
                Ok(if alone {
                    Filed::Under(kept, record)
                } else {
                    Filed::Gone
                })
            }
            crate::rail::Settled::NoSettlement => {
                self.end_kept_copy(kept_key, reply, crate::stored::KeptEnd::Retired)
                    .await?;
                Ok(Filed::Gone)
            }
            crate::rail::Settled::NotNow => Ok(Filed::NotNow),
        }
    }

    /// Place the messages kept before their records (Paykit spec 8.1): the payer's replies
    /// kept for requests this app held no record of, or whose record it couldn't read, and
    /// the payee's period details kept for requests whose payer record it didn't hold, each
    /// once the request record is held and reads naming the sender; the receipts kept for
    /// payer records that didn't read, each once the record reads, with the effects of its
    /// first read ([`receipt_over_unread_record`]); and the proofs of payments without a
    /// request kept for settlement records that didn't read, each once its record, as the
    /// rail's settlement names it now, reads naming the sender, and removed with no notice
    /// once it reads naming another. Each goes as a later write of its own with the kept
    /// copy dropped in its batch (Dispatch spec 8.2). A period's details or proof go into the
    /// period record, once checked against the request ([`Paykit::period_destination`]); one
    /// that fails is dropped, as are details the payer doesn't store
    /// ([`crate::periods::stores_details`]). A placement that fails now is tried again at the
    /// next receive. Once [`KEPT_MESSAGE_MS`] have passed since a message's acceptance, on
    /// the highest service time verified:
    /// - with its record absent or deleted, it is dropped, and stays processed: the
    ///   sender re-sends nothing first accepted that long ago (Paykit spec 9), so nothing
    ///   asks for it again, unlike a reply dropped for the bounds on kept replies, whose pair
    ///   is forgotten (`make_room_for_reply`). Never while the copy of its side may lack
    ///   records ([`Paykit::side_unlisted`]): the absence decides nothing then;
    /// - with its record, or the period record it goes into, held but not open, sealed
    ///   under a scope key the app doesn't hold or a value that doesn't read, with a sender
    ///   that isn't the record's counterparty, or with a proof naming period details the
    ///   period record doesn't hold, it is given up, and the host told
    ///   ([`crate::NoticeKind::MessageGivenUp`]) in the commit that drops it, as a stored
    ///   entry's message (`stored.rs`).
    ///
    /// A receipt whose payer record reads paused as divergent moves over that record
    /// (`dw/`, [`Paykit::keep_over_paused`]): it is then one of the messages kept over it,
    /// holds the record's gates, and is written once the user has confirmed it.
    ///
    /// A message over a held record goes through the stored entries' later write
    /// ([`Paykit::place_note`]) and its one rule ([`crate::stored::later_write`]), so the
    /// record it goes into is never written over while its value isn't open or doesn't bind,
    /// nor created while its side may lack records: a write the Dispatch refuses, for good or
    /// over a quota, past the window gives the message up with the notice; a write that
    /// can't be built or sent now, for a store failure or a Dispatch that doesn't answer, is an
    /// error, returned, and the message stays kept. Every kept message is read with a
    /// restore's check, and one that fails it fails the call as a corrupt store.
    ///
    /// The Allowance answers kept go by their own placement
    /// ([`Paykit::place_kept_allowance_responses`]), which no payer's wait holds.
    ///
    /// Every kept reply is taken in the order its inbox accepted it
    /// ([`crate::records::KeptOrder`]), so the replies of one record are placed in that
    /// order, never in the order of their `msg_id`s.
    pub(crate) async fn place_kept_replies(&mut self) -> crate::error::Result<()> {
        use crate::stored::{PeriodPlace, Placed};
        // Proofs of payments without a request open their records first, once they may, so
        // the later proofs kept for a record opened here are placed below (Paykit spec 8.4).
        Box::pin(self.open_waiting_proofs()).await?;
        let own = self.identity();
        // Every kept reply in the order its inbox accepted it (`records::KeptOrder`), never
        // in the order of the keys, which end in a `msg_id` its sender chooses: the replies
        // of one record are placed in that order, and those that move over a record paused
        // as divergent are kept there in it (Paykit spec 8.1).
        let mut held = Vec::new();
        for (rest, kept) in self.local_scan::<KeptMessage>(key::KEPT_REPLIES).await? {
            held.push((kept.order()?, rest, kept));
        }
        held.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let mut asks_read = false;
        for (order, rest, mut kept) in held {
            // Read bound to its key, as a restore reads it: a message that fails it is a
            // corrupt store, so the receive fails rather than drop, give up or place it.
            let reply = kept.stored(&own)?;
            let kept_key = format!("{}{rest}", key::KEPT_REPLIES);
            // Kept Allowance proposals and answers are placed against their own records.
            if crate::allowances::placed_with_allowance(reply.body()) {
                continue;
            }
            let (Some(role), Some(accepted_at)) =
                (crate::activity::Role::of(reply.body()), reply.accepted_at())
            else {
                return Err(crate::error::PaykitError::corrupt());
            };
            let mut tx = Tx::default();
            if !kept.cancellation_counted
                && Box::pin(self.count_later_reply(&reply, &mut tx)).await?
            {
                kept.cancellation_counted = true;
                tx.put(&kept_key, &kept)?;
                self.local_commit(tx).await?;
            }
            let request = reply.message().refs.first().copied();
            let unrequested = matches!(reply.body(), Body::PaymentProof(_)) && request.is_none();
            // A receipt kept for the payer's record it names, which didn't read
            // ([`receipt_over_unread_record`]); a proof of a payment without a request kept for
            // the payee's record of its settlement, which didn't read, as the rail names that
            // record now; a reply for this app's payee record, and details for the payer's
            // record of their request ([`kept_request_target`]).
            let target = match (reply.body(), request) {
                (Body::PaymentReceipt(receipt), _) => {
                    receipt_target(&reply, &own, &receipt.attempt_id)
                }
                (Body::PaymentProof(proof), None) => {
                    let Some(crate::state::StateKey::KeptReply { record, .. }) =
                        crate::state::StateKey::parse(kept_key.as_bytes())
                    else {
                        return Err(crate::error::PaykitError::corrupt());
                    };
                    // The receive's one answer for the proof: one the method can't name now
                    // names no record. One still kept with no record yet isn't asked again:
                    // the receive's first scan of the waiting proofs asked about it and filed
                    // it if it could (`Paykit::waiting`).
                    let mut not_named = no_record_yet(&record);
                    let target = if not_named {
                        None
                    } else {
                        match self.settlement_answer_of(
                            &reply,
                            &proof.payment_endpoint_identifier,
                            &proof.proof,
                        ) {
                            crate::rail::Settled::Named(settlement) => {
                                Some(ActivityTarget::payment_received(
                                    &proof.payment_endpoint_identifier,
                                    settlement,
                                ))
                            }
                            crate::rail::Settled::NotNow => {
                                not_named = true;
                                None
                            }
                            crate::rail::Settled::NoSettlement => None,
                        }
                    };
                    match target {
                        Some(target) if self.activity_key(&target)? == record => target,
                        // Kept for another record than the rail's settlement names now, or
                        // while the method can't name its settlement: never written, and
                        // given up at its 30 days, the host told. One filed under its record
                        // stays there whatever the method says later. One the method can't
                        // name now, with no record yet or under a record key the app doesn't
                        // hold, is a message whose record the app's copy may lack while the
                        // payee's records aren't listed, so it isn't given up meanwhile, as a
                        // kept reply whose record is absent isn't (Paykit spec 8.1, "Records
                        // not listed yet").
                        _ => {
                            if crate::stored::later_write(
                                crate::stored::Placed::Not,
                                accepted_at,
                                self.service_time(),
                            ) == crate::stored::LaterWrite::GiveUp
                                && !(not_named
                                    && self.side_unlisted(RecordSide::Payee).await?
                                    && (no_record_yet(&record)
                                        || !holds_activity(
                                            self.app.shared_record(&record).await?.as_ref(),
                                        )))
                            {
                                self.give_up(&kept_key, &reply).await?;
                            }
                            continue;
                        }
                    }
                }
                (_, Some(request)) => kept_request_target(&own, &reply, &request),
                _ => return Err(crate::error::PaykitError::corrupt()),
            };
            // The files say what one about a record that moved does (Paykit spec 6.1, "A late
            // message or payment").
            if let Some(into) = late_target(&own, &reply) {
                if on_heap(|| self.take_late(&reply, &into)).await? {
                    self.end_kept_copy(&kept_key, &reply, crate::stored::KeptEnd::Retired)
                        .await?;
                    continue;
                }
            }
            let record_key = self.activity_key(&target)?;
            let held = self.app.shared_record(&record_key).await?;
            let present = holds_activity(held.as_ref());
            // No record yet: the message waits for it within its window, and past it is
            // dropped with no notice, its sender keeping it no longer either, but never while
            // the copy of its side may lack records. A proof of a payment without a request
            // whose record never opened is given up, the host told (Paykit spec 8.4).
            if !present {
                if crate::stored::past_window(accepted_at, self.service_time())
                    && !self
                        .side_unlisted(crate::stored::record_side(&target))
                        .await?
                {
                    let end = if unrequested {
                        crate::stored::KeptEnd::GivenUp(crate::notices::GivenUpOrigin::KeptReply)
                    } else {
                        crate::stored::KeptEnd::Retired
                    };
                    // Never while a batch of its write may still land (`end_kept_copy`).
                    self.end_kept_copy(&kept_key, &reply, end).await?;
                }
                continue;
            }
            let disappeared = match held.as_ref() {
                Some(h) if h.content.value().is_some() => {
                    let condition = self.app.record_condition(&record_key).await?;
                    record_disappeared_without_loss(h, &condition, self.recovery_from())
                }
                _ => false,
            };
            let record = if disappeared {
                None
            } else {
                // Bound with the receive's one answer for the record's own proof
                // (`Paykit::bind_held`), as every other reader of the record binds it.
                held.filter(|h| {
                    matches!(h.content, RecordContent::Value(_))
                        && !h.different_write_at_held_version
                })
                .and_then(|h| self.bind_held(&h, target.side.side(), target.label().as_ref()))
            };
            // A message the record can't take, its sender not the record's counterparty,
            // isn't written: kept no longer than any other.
            let placed = match record {
                // A proof of a payment without a request from anyone but the record's
                // counterparty goes now, with no notice: the record names who paid.
                Some(record) if unrequested && record.counterparty != reply.sender() => {
                    self.end_kept_copy(&kept_key, &reply, crate::stored::KeptEnd::Retired)
                        .await?;
                    continue;
                }
                Some(record) if record.counterparty != reply.sender() => Placed::Not,
                // A receipt kept for a payer record that didn't read, once that record reads
                // paused as divergent, counts as a message kept over it (Paykit spec 6): it
                // moves there, in one commit, and from then on holds the record's gates,
                // waits for the user's confirmation and is written in the order the inbox
                // accepted the messages kept over the record, as they are.
                Some(_)
                    if role == crate::activity::Role::Receipt
                        && Box::pin(self.pause_at(&record_key))
                            .await?
                            .kept_writes_wait() =>
                {
                    let held = self
                        .app
                        .shared_record(&record_key)
                        .await?
                        .ok_or_else(crate::error::PaykitError::corrupt)?;
                    Box::pin(self.keep_over_paused(
                        &held,
                        &reply,
                        order,
                        &kept_key,
                        &mut asks_read,
                    ))
                    .await?;
                    continue;
                }
                // A receipt goes into the payer's record it names, which now reads, and a
                // proof of a payment without a request into its settlement's record.
                Some(_) if matches!(reply.body(), Body::PaymentReceipt(_)) || unrequested => {
                    let mut tx = Tx::default();
                    tx.delete(&kept_key);
                    Box::pin(self.place_note(&target, role, false, reply.clone(), order, tx))
                        .await?
                }
                Some(record) => {
                    // Every message kept but a receipt and a proof without a request names its
                    // request first.
                    let Some(request) = request else {
                        return Err(crate::error::PaykitError::corrupt());
                    };
                    // The decision goes on the heap, as `receive`'s steps do: it nests deep.
                    let judged = self.request_to_judge_by(&target, record, &reply, &request);
                    let Some(record) = Box::pin(judged).await? else {
                        continue;
                    };
                    match Box::pin(self.period_destination(&target, &record, &reply, &request))
                        .await?
                    {
                        PeriodPlace::Record { into, creates } => {
                            Box::pin(self.note_kept_proof(&reply)).await?;
                            let mut tx = Tx::default();
                            tx.delete(&kept_key);
                            // The write goes on the heap, as `receive`'s steps do: it nests
                            // deep.
                            Box::pin(self.place_note(
                                &into,
                                role,
                                creates,
                                reply.clone(),
                                order,
                                tx,
                            ))
                            .await?
                        }
                        // Invalid against its request, or details the payer doesn't store:
                        // dropped, as at receive.
                        PeriodPlace::Invalid | PeriodPlace::Taken => {
                            self.end_kept_copy(&kept_key, &reply, crate::stored::KeptEnd::Retired)
                                .await?;
                            continue;
                        }
                        // Credited already: taken with no effect, the user told of a second
                        // payment.
                        PeriodPlace::Credited(period) => {
                            Box::pin(self.note_kept_proof(&reply)).await?;
                            let taken = self.take_proof_of_noted(&period, &reply);
                            let taken = Box::pin(taken).await?;
                            if taken == Placed::Done {
                                let end = crate::stored::KeptEnd::Retired;
                                self.end_kept_copy(&kept_key, &reply, end).await?;
                                continue;
                            }
                            taken
                        }
                        // A proof naming details the period record doesn't hold waits for
                        // them, within its window.
                        PeriodPlace::AwaitsWrite => Placed::Not,
                        // Details whose storing can't be decided yet wait.
                        PeriodPlace::Undecided => Placed::Waits,
                    }
                }
                // A request record that doesn't open or bind is never written over: the
                // later write waits ([`Paykit::place_note`]).
                None => {
                    let mut tx = Tx::default();
                    tx.delete(&kept_key);
                    Box::pin(self.place_note(&target, role, false, reply.clone(), order, tx))
                        .await?
                }
            };
            if crate::stored::later_write(placed, accepted_at, self.service_time())
                == crate::stored::LaterWrite::GiveUp
            {
                self.give_up(&kept_key, &reply).await?;
            }
        }
        Ok(())
    }

    /// How many messages from `sender` the spam rule only counted (Paykit wire 4.1): those
    /// that would have created state while the user had blocked it or the service flagged
    /// it.
    ///
    /// # Errors
    ///
    /// A store failure, or a kept count that doesn't read.
    pub async fn spam_count(&self, sender: &[u8; 32]) -> crate::error::Result<u64> {
        Ok(self
            .local_get::<u64>(&key::spam(sender))
            .await?
            .unwrap_or(0))
    }

    /// Read the lists again (`GET /allow`, [`pubky_dispatch_client::app::App::allow_list`]) when the
    /// last read is [`LISTS_REFRESH_MS`] old or more on the host's clock, or none is kept, at an
    /// app holding `paykit_contacts`, so the flagged senders the spam rule reads stay fresh (Paykit
    /// wire 4.1). A clock that went back reads as due, and so does an own unblock that settled
    /// since ([`Paykit::lists_due_after_unblocks`]), however new the last read is.
    ///
    /// It fails closed: a refused or failed read drops the time of the last one
    /// ([`key::LISTS_READ`]), so the copy of the lists isn't known to be complete, and the
    /// receive step defers every message that would create state until a read succeeds, at
    /// a later receive. Updates to held records still apply meanwhile. So it does while a
    /// block floor raise the read owed got no answer: the caller goes on, on a copy not known,
    /// and is never told of that batch, which isn't its own. A store failure or an alarm is an
    /// error.
    pub(crate) async fn refresh_lists_when_due(&mut self) -> crate::error::Result<()> {
        // A read that failed is no error of the caller's: the copy it leaves unknown decides.
        self.read_lists_when_due(&mut None).await
    }

    /// [`Paykit::refresh_lists_when_due`], with why the read failed in `failed`, also when the
    /// store then fails.
    pub(crate) async fn read_lists_when_due(
        &mut self,
        failed: &mut Option<AppError>,
    ) -> crate::error::Result<()> {
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(());
        }
        self.lists_due_after_unblocks().await?;
        let now = self.now();
        // Before a provider loss's list step no copy is fresh, and a read only adds to it
        // ([`Paykit::loss_lists`]).
        if !self.lists_read_adds().await? {
            return Ok(());
        }
        let last = self.lists_read_at().await?;
        // A read time that no longer counts, from before the identity's current provider loss,
        // goes at once, so no check that a read time is held, the receive step's included,
        // takes it for a read whether or not the next read succeeds.
        if last.is_none() {
            self.local_delete(key::LISTS_READ).await?;
        }
        // A raise owed that can be written goes at the next receive, whatever the copy's age,
        // with one read of the lists in a pass, and so does a read after a deny change the
        // client told (Paykit spec 8.1).
        if last.is_some_and(|read| lists_read_is_fresh(read, now))
            && !self.raise_owed().await?
            && !Box::pin(self.missed_widening_unread()).await?
            && self.local_get::<u64>(key::LISTS_TOLD).await?.is_none()
        {
            return Ok(());
        }
        if self.floor_write_is_kept().await? {
            return Ok(());
        }
        match self.read_lists().await? {
            Ok(lists) => match self.record_lists(lists, now).await {
                Err(error) if crate::floor::is_unreadable_floor(&error) => Ok(()),
                result => result.map(|_| ()),
            },
            Err(error) if lists_not_kept(&error) => {
                *failed = Some(error);
                self.lists_read_not_kept().await
            }
            Err(error @ (AppError::Alarm(_) | AppError::Store(_))) => Err(error.into()),
            Err(error) => {
                *failed = Some(error);
                // The call reads the time no more ([`crate::send_holds::DeliveryClock`]).
                self.protocol.delivery.read_failed();
                if last.is_some() {
                    self.local_delete(key::LISTS_READ).await?;
                }
                Ok(())
            }
        }
    }

    /// Read the lists now, whatever the copy's age, as [`Paykit::refresh_lists_when_due`]
    /// does when the copy is due: the copy of the deny list, of the flagged senders and
    /// the widenings owed follow the answer. Whether the read succeeded: one that fails
    /// leaves the copy not known, so every send it gates is held. A block mark's ask reads
    /// the lists so, after the receive's steps (`marks.rs`).
    ///
    /// # Errors
    ///
    /// A store failure or an alarm.
    pub(crate) async fn read_lists_now(&mut self) -> crate::error::Result<bool> {
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(false);
        }
        let now = self.now();
        if self.floor_write_is_kept().await? || !self.lists_read_adds().await? {
            return Ok(false);
        }
        match self.read_lists().await? {
            Ok(lists) => match self.record_lists(lists, now).await {
                Err(error) if crate::floor::is_unreadable_floor(&error) => Ok(false),
                result => result.map(|_| true),
            },
            Err(error) if lists_not_kept(&error) => {
                self.lists_read_not_kept().await?;
                Ok(false)
            }
            Err(error @ (AppError::Alarm(_) | AppError::Store(_))) => Err(error.into()),
            Err(_) => {
                self.protocol.delivery.read_failed();
                self.local_delete(key::LISTS_READ).await?;
                Ok(false)
            }
        }
    }

    /// A read of the lists whose answer this app can't keep: too large for one commit of
    /// the client's copy ([`lists_not_kept`]). It is taken as a read that failed: the copy
    /// isn't known complete (`lr` goes) and the flagged senders' copy is behind (`lf`), so
    /// the receive goes on, no stored request is judged on the copy, and one waiting is
    /// given up at its days (Paykit spec 8.1, "When it is judged"; Paykit wire 4.1).
    pub(crate) async fn lists_read_not_kept(&mut self) -> crate::error::Result<()> {
        self.protocol.delivery.read_failed();
        let mut tx = Tx::default();
        tx.delete(key::LISTS_READ).put(key::FLAGGED_BEHIND, &true)?;
        self.local_commit(tx).await
    }

    /// Whether the identity's deny list holds `pubky` (Paykit spec 8.1, "Blocked
    /// counterparties"), read from the Dispatch now (`GET /allow`); the copy kept for the views
    /// is replaced with it. Every paying app holds `paykit_contacts`, which reads the lists (Paykit
    /// spec 3.1).
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::DispatchUnavailable`] when the own Dispatch doesn't answer; the
    /// client's errors: a read that fails is never taken as a payee not blocked.
    pub(crate) async fn denied(&mut self, pubky: &[u8; 32]) -> crate::error::Result<bool> {
        Ok(self.deny_list_now().await?.0.contains(pubky))
    }

    /// The deny list as this app judges payments by ([`Paykit::judged_deny`]), read from the
    /// Dispatch now, as [`Paykit::denied`] reads it, sorted and without repeats, with the
    /// position of the signed head its answer was verified at (Dispatch wire 6.7).
    ///
    /// # Errors
    ///
    /// As [`Paykit::denied`].
    pub(crate) async fn deny_list_now(
        &mut self,
    ) -> crate::error::Result<(Vec<[u8; 32]>, Option<FeedPosition>)> {
        self.before_deny_list(false).await?;
        let answer = self.app.allow_list_with_head().await;
        self.take_deny_list(answer).await
    }

    /// What goes before the request of a [`Paykit::deny_list_now`]. A caller that may drop the
    /// answer has the copy count as not known until one is kept (`unknown_until_kept`): the next
    /// send or payment that would go by it reads the lists first (Paykit spec 8.1, "Messages
    /// already queued").
    ///
    /// # Errors
    ///
    /// What refuses the read: nothing is asked then.
    pub(crate) async fn before_deny_list(
        &mut self,
        unknown_until_kept: bool,
    ) -> crate::error::Result<()> {
        if self.floor_write_is_kept().await? {
            return Err(crate::floor::unreadable_floor());
        }
        self.before_lists(unknown_until_kept).await
    }

    /// Take the `answer` to the request of a [`Paykit::deny_list_now`]. The copy is as old as
    /// the request, however long others beside it took.
    pub(crate) async fn take_deny_list(
        &mut self,
        answer: std::result::Result<
            (
                pubky_dispatch_client::client::answers::AllowList,
                Option<FeedPosition>,
            ),
            AppError,
        >,
    ) -> crate::error::Result<(Vec<[u8; 32]>, Option<FeedPosition>)> {
        let (lists, head) = self.with_owed_denies(answer).await.map_err(|error| {
            if crate::pay::dispatch_unavailable(&error) {
                crate::error::Refusal::DispatchUnavailable(error.to_string()).into()
            } else {
                crate::error::PaykitError::from(error)
            }
        })?;
        Ok((self.record_lists(lists, self.lists_asked_at).await?, head))
    }

    /// Read the lists, after [`Paykit::before_lists`], with the denies owed
    /// ([`Paykit::with_owed_denies`]).
    ///
    /// # Errors
    ///
    /// The outer error is [`crate::Refusal::AppRemoved`] in a removed app, or the mark's
    /// commit; the inner one the read's.
    pub(crate) async fn read_lists(
        &mut self,
    ) -> crate::error::Result<
        std::result::Result<pubky_dispatch_client::client::answers::AllowList, AppError>,
    > {
        self.before_lists(false).await?;
        let answer = self.app.allow_list_with_head().await;
        Ok(self.with_owed_denies(answer).await.map(|(lists, _)| lists))
    }

    /// What goes before every read of the lists made by Paykit. The client replaces its own
    /// copy with the answer before Paykit can keep it, in another commit, so this app's copy is
    /// marked behind the lists first (`lf`), and only the commit that keeps the read
    /// (`record_lists`) clears the mark: a read that fails, isn't kept, or is kept only by the
    /// client never leaves a stored request judged on a copy older than the client's (Paykit
    /// spec 8.1, "When it is judged"; Paykit wire 4.1). With `unknown_until_kept` nothing at all
    /// is judged on the copy until then ([`Paykit::before_deny_list`]).
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::AppRemoved`] in a removed app, or the mark's commit.
    async fn before_lists(&mut self, unknown_until_kept: bool) -> crate::error::Result<()> {
        self.refuse_removed()?;
        let mut behind = Tx::default();
        behind.put(key::FLAGGED_BEHIND, &true)?;
        if unknown_until_kept {
            behind.delete(key::LISTS_READ);
        }
        self.local_commit(behind).await?;
        self.lists_asked_at = self.now();
        Ok(())
    }

    /// The Dispatch's lists as Paykit judges senders and payees by: the `answer` of
    /// `GET /allow`, with the deny entries a provider loss's list upload still owes the new
    /// service added to its deny list ([`App::recovery_deny_entries`]). Until a page carrying
    /// them is accepted the new service doesn't hold them, and the client's own admission
    /// counts them as denying (Dispatch wire 7.4.14, "Lists"). Paykit counts them blocked the
    /// same way, so a read during the list step never takes their absence for an unblock,
    /// and never pays a peer the user blocked (Paykit spec 8.1, "Blocked identities").
    ///
    /// [`App::recovery_deny_entries`]: pubky_dispatch_client::app::App::recovery_deny_entries
    async fn with_owed_denies(
        &mut self,
        answer: std::result::Result<
            (
                pubky_dispatch_client::client::answers::AllowList,
                Option<FeedPosition>,
            ),
            AppError,
        >,
    ) -> std::result::Result<
        (
            pubky_dispatch_client::client::answers::AllowList,
            Option<FeedPosition>,
        ),
        AppError,
    > {
        let (mut lists, head) = answer?;
        let owed = self.app.recovery_deny_entries().await?;
        lists.deny.extend(owed.into_iter().map(|entry| entry.pubky));
        Ok((lists, head))
    }

    /// Fetch the Dispatch admission lists (`GET /allow`, requires `lists.read`) with Paykit's
    /// effective deny list: the service's deny list plus any owed provider-loss deny entries
    /// ([`App::recovery_deny_entries`], or saved local denies before a loss's list step) and
    /// this app's pending own block/unblock changes (`bk/`, Paykit spec 8.1).
    ///
    /// [`App::recovery_deny_entries`]: pubky_dispatch_client::app::App::recovery_deny_entries
    ///
    /// The answer is a full read of both lists, so this app keeps it as its own read of
    /// them (`record_lists`, the one writer of its copy): the deny list, the
    /// flagged senders and the read's time in one commit.
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::AppRemoved`] in a removed app; the client's and the store's errors.
    pub async fn allow_list(
        &mut self,
    ) -> crate::error::Result<pubky_dispatch_client::client::answers::AllowList> {
        self.refuse_removed()?;
        let keeps = reads_lists(self.app.cert().scopes());
        let now = self.now();
        let mut lists = self.read_lists().await??;
        if keeps && !self.floor_write_is_kept().await? && self.lists_read_adds().await? {
            match self.record_lists(lists.clone(), now).await {
                Err(error) if crate::floor::is_unreadable_floor(&error) => {}
                result => {
                    result?;
                }
            }
        }
        if self.loss_lists().await? == LossLists::Before {
            if let Some(saved) = self.local_get::<Vec<[u8; 32]>>(key::DENIED).await? {
                lists.deny.extend(saved);
            }
        }
        let (mut deny, _) = self.judged_deny(lists.deny).await?;
        deny.sort_unstable();
        deny.dedup();
        lists.deny = deny;
        Ok(lists)
    }

    /// Whether `pubky` is currently admitted (kept or holding a reply grant) and not denied
    /// under Paykit's effective block state, including pending local blocks (`bk/`, Paykit
    /// spec 8.1) and provider-loss deny entries.
    pub async fn admits(&self, pubky: &[u8; 32]) -> crate::error::Result<bool> {
        if let Some(mark) = self
            .local_get::<OwnBlockMark>(&key::own_block(pubky))
            .await?
        {
            if self.own_change(&mark).await? == Some(true) {
                return Ok(false);
            }
        }
        if self.loss_lists().await? == LossLists::Before {
            if let Some(saved) = self.local_get::<Vec<[u8; 32]>>(key::DENIED).await? {
                if saved.contains(pubky) {
                    return Ok(false);
                }
            }
        }
        Ok(self.app.admits(pubky).await?)
    }

    /// Whether the user keeps `pubky` as a contact ([`Paykit::keep_peer`]), as this device knows
    /// it: it asks no service, so what another of the identity's apps changed counts from the
    /// [`Paykit::receive`] that reads it.
    ///
    /// [`Paykit::admits`] doesn't tell this. It can stay true after the user removed the contact,
    /// since a message to it adds a reply grant.
    ///
    /// Block and unblock with [`Paykit::block`] and [`Paykit::unblock`]. A block made through the
    /// client directly ([`Paykit::manage_contacts`]) isn't known here until the lists are read
    /// again, and a contact blocked so is [`KeptPeer::NotKept`] until then.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn kept_peer(&self, pubky: &[u8; 32]) -> crate::error::Result<KeptPeer> {
        if self.counterparty_blocked(pubky).await? {
            return Ok(KeptPeer::Blocked);
        }
        if self.app.is_kept_peer(pubky).await? {
            return Ok(KeptPeer::Kept);
        }
        // A missing row says that the contact was removed only in a copy of the lists that is
        // known and current. An unblock still on its way leaves the client's copy denying it, and
        // while a provider loss's list upload is owed, the new service lacks contacts of it.
        let current = reads_lists(self.app.cert().scopes())
            && self.loss_lists().await? == LossLists::Settled
            && self.counterparty_blocked_as_read(pubky).await? == Some(false)
            && !self.local_holds(&key::own_block(pubky)).await?;
        Ok(if current {
            KeptPeer::NotKept
        } else {
            KeptPeer::Unknown
        })
    }

    /// Record a payer's observed unblock together with the shared floor it requires. A raise
    /// the client keeps unanswered is [`crate::NotNowReason::FloorUnreadable`]
    /// ([`crate::floor::raise_kept`]).
    pub(crate) async fn record_lists(
        &mut self,
        lists: pubky_dispatch_client::client::answers::AllowList,
        read_at: u64,
    ) -> crate::error::Result<Vec<[u8; 32]>> {
        // The read's answer verified a service time: the current delivery operation's.
        self.observe_service_time();
        self.lists_read_this_pass = true;
        self.raise_tried_in_read = false;
        let loss = self.loss_lists().await?;
        if loss == LossLists::Before {
            // Before a provider loss's list step the new service holds none of the loss's
            // deny entries, and the client names none of them yet: the copy only takes what
            // the answer adds, such as another own app's block there, and drops nothing, so
            // no unblock is read and no floor raised; and no copy is taken as fresh until the
            // list step (Dispatch wire 7.4.14, "Lists").
            let Some(mut deny) = self.local_get::<Vec<[u8; 32]>>(key::DENIED).await? else {
                self.local_delete(key::LISTS_READ).await?;
                return Err(crate::error::Refusal::DispatchUnavailable(
                    "the deny list isn't known before a provider loss's upload".into(),
                )
                .into());
            };
            let (added, _) = self.judged_deny(lists.deny).await?;
            deny.extend(added);
            deny.sort_unstable();
            deny.dedup();
            let mut tx = Tx::default();
            tx.delete(key::LISTS_READ).put(key::DENIED, &deny)?;
            self.local_commit(tx).await?;
            return Ok(deny);
        }
        let (mut deny, mut tx) = self.judged_deny(lists.deny).await?;
        deny.sort_unstable();
        deny.dedup();
        let verified = self.service_time();
        self.keep_missed_list(&deny).await?;
        let previous = self
            .local_get::<Vec<[u8; 32]>>(key::DENIED)
            .await?
            .unwrap_or_default();
        let mut owed = self
            .local_get::<crate::floor::PendingUnblocks>(key::BLOCK_FLOOR)
            .await?;
        if self.holds("paykit_pay") {
            let closed: Vec<_> = previous
                .into_iter()
                .filter(|peer| deny.binary_search(peer).is_err())
                .collect();
            let unblocked = !closed.is_empty();
            if unblocked {
                let cutoff = self.unblock_floor()?;
                let pending = owed.get_or_insert_with(|| crate::floor::PendingUnblocks {
                    to_ms: cutoff,
                    senders: Vec::new(),
                });
                pending.to_ms = pending.to_ms.max(cutoff);
                pending.senders.extend(closed);
                pending.senders.sort_unstable();
                pending.senders.dedup();
            }
            if let Some(pending) = &owed {
                // The timestamp and affected senders survive failed writes and reloads.
                // Freshness is restored only in the commit covered by the shared floor.
                let mut stage = std::mem::take(&mut tx);
                put_flagged(&mut stage, &lists.flagged)?;
                stage
                    .delete(key::LISTS_READ)
                    .put(key::DENIED, &deny)?
                    .put(key::BLOCK_FLOOR, pending)?;
                // An unblock closed now is a raise not tried yet: its tries start anew, the
                // same sender's again included (`crate::floor::RaiseRetry`).
                if unblocked {
                    stage.delete(key::RAISE_RETRY);
                }
                self.local_commit(stage).await?;
            }
        }
        // A widening must finish before this view becomes usable for asks. Its first
        // verified time belongs to the list read, even if a floor write later advances it.
        Box::pin(self.apply_block_widenings(&deny, verified)).await?;
        if let Some(pending) = owed.filter(|_| self.holds("paykit_pay")) {
            tx.delete(key::BLOCK_FLOOR);
            if self.first_read_pending() {
                return Err(crate::floor::unreadable_floor());
            }
            // Only the pending hold clears with the raise. A late answer cannot replace
            // a newer deny list or delete a block the user has made since this read.
            match Box::pin(self.commit_with_floor(pending.to_ms, tx)).await {
                Ok(()) => {}
                // A raise that can't be written now, or that still conflicts after its retry,
                // leaves the unblock's senders held
                // (`bf`) and is tried again at the next read; it never leaves the lists unread,
                // which would hold every payment, intake and send (Paykit spec 8.1; Paykit
                // wire 5.6).
                Err(error) if crate::floor::is_raise_left_owed(&error) => {}
                // One the client keeps unanswered leaves the copy not known until it settles.
                Err(error) => return Err(crate::floor::raise_kept(error)),
            }
            // The copy of the flagged senders went with the deny list above, from this read.
            let mut read = Tx::default();
            put_lists_read(&mut read, loss, read_at, self.recovery_from())?;
            read.delete(key::LISTS_TOLD).delete(key::FLAGGED_BEHIND);
            self.put_service_time(&mut read).await?;
            self.local_commit(read).await?;
        } else {
            // The deny list, the flagged senders and the read's time, all from this read.
            put_lists_read(&mut tx, loss, read_at, self.recovery_from())?;
            tx.put(key::DENIED, &deny)?
                .delete(key::LISTS_TOLD)
                .delete(key::FLAGGED_BEHIND);
            put_flagged(&mut tx, &lists.flagged)?;
            self.put_service_time(&mut tx).await?;
            self.local_commit(tx).await?;
        }
        if let Some(at) = verified {
            self.protocol.delivery.lists_read(at);
        }
        Ok(deny)
    }

    /// The deny list as this app judges payments by, from `deny` as read from the dispatch:
    /// with this app's own blocks and unblocks not yet shown by it (`bk/`), which count at
    /// once (Paykit spec 8.1, "a block or unblock the app wrote counts at once"): a block
    /// adds its counterparty, an unblock whose batch the client still keeps takes it out.
    /// The marks the list shows landed go, in the returned commit, and so does an unblock
    /// that counts no more ([`Paykit::own_change`]), so a block another own app made since
    /// isn't overridden by it. So does a block applied before the list was asked for that
    /// the list doesn't show: another own app lifted it since, and the list decides.
    pub(crate) async fn judged_deny(
        &self,
        mut deny: Vec<[u8; 32]>,
    ) -> crate::error::Result<(Vec<[u8; 32]>, Tx)> {
        let mut tx = Tx::default();
        for (rest, mark) in self.local_scan::<OwnBlockMark>(key::OWN_BLOCKS).await? {
            let pubky = pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                .map_err(|_| crate::error::PaykitError::corrupt())?;
            let listed = deny.contains(&pubky);
            match self.own_change(&mark).await? {
                None => {
                    tx.delete(&key::own_block(&pubky));
                }
                Some(blocked) if listed == blocked => {
                    tx.delete(&key::own_block(&pubky));
                }
                Some(true) if self.block_landed(&mark).await? => {
                    tx.delete(&key::own_block(&pubky));
                }
                Some(true) => deny.push(pubky),
                Some(false) => deny.retain(|other| *other != pubky),
            }
        }
        Ok((deny, tx))
    }

    /// Whether the client applied the batch `mark`, a block, rides on before the newest read
    /// of the lists was asked. Applied later, or at that very time, it may be missing from that
    /// read's list though it stands.
    async fn block_landed(&self, mark: &OwnBlockMark) -> crate::error::Result<bool> {
        let Some(batch) = mark.batch() else {
            return Ok(false);
        };
        Ok(matches!(
            self.app.kept_batch(batch).await?,
            Some(KeptBatchStatus::Applied { applied_at_ms }) if applied_at_ms < self.lists_asked_at
        ))
    }

    /// What this app's own mark of a block or unblock counts as now
    /// ([`OwnBlockMark::counts`]): an unblock counts only while the client still keeps the
    /// batch it rides on ([`pubky_dispatch_client::app::App::kept_batch`]); once the client
    /// dropped it unapplied, or applied it, or keeps nothing of it, as after a restore, the
    /// list decides.
    pub(crate) async fn own_change(
        &self,
        mark: &OwnBlockMark,
    ) -> crate::error::Result<Option<bool>> {
        let kept = match mark.unblock_batch() {
            Some(batch) => matches!(
                self.app.kept_batch(batch).await?,
                Some(KeptBatchStatus::Kept { .. })
            ),
            None => false,
        };
        Ok(mark.counts(kept))
    }

    /// Drop the lists' read time while an own unblock counts no more ([`Paykit::own_change`]):
    /// the copy of the deny list dropped its counterparty at the unblock, so the lists are read
    /// again before anything is judged by the copy: until then new activity waits and sends are
    /// held (Paykit wire 4.1, spec 8.1). The unblock's mark goes only with that read
    /// ([`Paykit::judged_deny`]): until then its counterparty counts as blocked, however many
    /// reads fail.
    pub(crate) async fn lists_due_after_unblocks(&mut self) -> crate::error::Result<()> {
        for (_, mark) in self.local_scan::<OwnBlockMark>(key::OWN_BLOCKS).await? {
            if self.own_change(&mark).await?.is_none() {
                if self.local_holds(key::LISTS_READ).await? {
                    self.local_delete(key::LISTS_READ).await?;
                }
                break;
            }
        }
        Ok(())
    }

    /// Whether the identity's deny list holds `pubky`, for a payment the user starts (Paykit
    /// spec 8.1): as read at most [`LISTS_REFRESH_MS`] ago, on the device clock, so the
    /// payment makes no call of its own for it; read first ([`Paykit::denied`]) when the copy
    /// doesn't tell ([`Paykit::deny_copy_for_user`]), and a read that fails then never counts
    /// as not blocked.
    ///
    /// # Errors
    ///
    /// As [`Paykit::denied`].
    pub(crate) async fn denied_for_user(&mut self, pubky: &[u8; 32]) -> crate::error::Result<bool> {
        match self.deny_copy_for_user(pubky).await? {
            Some(denied) => Ok(denied),
            None => self.denied(pubky).await,
        }
    }

    /// Whether the copy of the deny list this app holds names `pubky`, for a payment the user
    /// starts, with no request (Paykit spec 8.1, "How fresh the deny list is"). The app's own
    /// block or unblock is in the copy at once. `None` when the list has to be read: the copy
    /// is [`LISTS_REFRESH_MS`] old or missing, a provider loss's lists aren't settled, or an
    /// own unblock that counts no more took `pubky` out of it.
    pub(crate) async fn deny_copy_for_user(
        &self,
        pubky: &[u8; 32],
    ) -> crate::error::Result<Option<bool>> {
        if let Some(mark) = self
            .local_get::<OwnBlockMark>(&key::own_block(pubky))
            .await?
        {
            if self.own_change(&mark).await?.is_none() {
                return Ok(None);
            }
        }
        if self.loss_lists().await? == LossLists::Before {
            return Ok(None);
        }
        let read = self.lists_read_at().await?;
        let copy = self.local_get::<Vec<[u8; 32]>>(key::DENIED).await?;
        // The age is judged on the clock after the last wait.
        let now = self.now();
        Ok(copy
            .filter(|_| read.is_some_and(|read| lists_read_is_fresh(read, now)))
            .map(|denied| denied.contains(pubky)))
    }

    /// Block `pubky`: the identity's deny list takes it (`deny.put`, the client's
    /// [`pubky_dispatch_client::app::App::deny`]), and the copy of the list this app judges
    /// payments by holds it at once, whatever its age (Paykit spec 8.1). A `deny.put` the
    /// client keeps unanswered ([`AppError::Kept`]) counts at once all the same: the copy
    /// holds it, and so does every fresh read of the list before an automatic payment until
    /// the list shows it, or a list asked for once the block was applied doesn't, another own
    /// app having lifted it (`bk/`). A block made through the client directly is seen at the
    /// next read of the lists.
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::ScopeMissing`] without `paykit_manage_contacts`, asked after a
    /// restore's first read, with nothing sent and the copy as it was (Paykit spec 3.1). The
    /// block counts from the call on, during that read too, only under a certificate that holds
    /// the scope already; without it the read comes first, and its failure is the call's, with
    /// nothing marked. A read that fails once it took a renewal without the scope is the call's
    /// failure too, with the copy as it was. The client's errors but a kept batch. On an
    /// answer that shows the block was neither applied nor kept, such as the Dispatch's
    /// refusal for good, the copy is then as it was; on any other, such as a store failure or
    /// an alarm, whose fate is unknown, the block stays counted and is written again at a later
    /// receive. If this call makes a restore's first read, its deferred processing runs
    /// even when the block fails. A failure of that processing takes precedence over the
    /// block's error; otherwise the original error is returned and the completed read's
    /// summary remains for the next [`Paykit::receive`]. That read first tells a change of
    /// the public endpoints saved earlier and not signed: while it can't, the call ends
    /// before the read with the store's failure, an alarm or [`crate::Refusal::HeldForUser`]
    /// as itself, or otherwise with [`crate::Refusal::NotNow`]
    /// ([`crate::NotNowReason::EndpointChangeUntold`]), the block counted and written again
    /// at a later receive (Paykit spec 4, "Changes saved and not yet signed").
    pub async fn block(&mut self, pubky: &[u8; 32]) -> crate::error::Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        // Without the scope nothing may count before a restore's first read, which may bring
        // the scope: a mark would stay if that read fails, and the next ones would drop the
        // messages of a sender the user may not block here.
        if self.require_manage_contacts().is_err() {
            Box::pin(self.first_read_before_writing()).await?;
            self.refresh_own()?;
        }
        self.list_own(pubky, true).await
    }

    /// Unblock `pubky`, as [`Paykit::block`] blocks: the deny list drops it, and the copy at
    /// once. Unblocking ends the pause (Paykit spec 8.1). A `deny.delete` the client keeps
    /// unanswered counts at once all the same, as a kept block does: the copy drops `pubky`,
    /// and so does every fresh read of the list before an automatic payment until the list
    /// shows it dropped (`bk/`), but only while the client keeps its batch: once the client
    /// drops the batch unapplied, or after a restore, which keeps none, the unblock counts no
    /// more and the list decides, so a block another own app made since stands. One whose
    /// batch lands leaves the views and held sends showing `pubky` blocked until the lists are
    /// read again, by the next call that reads them when due. The spam rule never counts an
    /// unblock, kept or not: a message from `pubky` creates new activity only once the
    /// client's copy of the lists drops it, as it does when the Dispatch applies the unblock
    /// (Paykit wire 4.1). An unblock made through the client directly is seen at the next
    /// read of the lists.
    ///
    /// A payer applies the shared block floor before removing a sender. A refused or
    /// unanswered raise leaves the sender blocked until the caller retries.
    ///
    /// An app without `paykit_manage_contacts` may only leave `pubky` out of a provider loss's
    /// list upload that still carries it (Dispatch wire 7.4.14, "Lists"), and only while no
    /// other protocol's scope gives its certificate `lists.manage`.
    ///
    /// # Errors
    ///
    /// As [`Paykit::block`]; [`crate::Refusal::NotNow`]
    /// ([`crate::NotNowReason::FloorUnreadable`]) for a raise that got no answer, until it
    /// settles.
    pub async fn unblock(&mut self, pubky: &[u8; 32]) -> crate::error::Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        // Before a provider loss's list step the client names none of the loss's deny
        // entries, so neither an unblock at the new service nor leaving one out of the upload
        // can be told apart from a removal of nothing: the unblock waits for the step.
        if self.loss_lists().await? == LossLists::Before {
            return Err(crate::error::Refusal::NotNow(crate::NotNowReason::ReadAgain(
                "a provider loss's list upload isn't ready: unblock again after the next receive",
            ))
            .into());
        }
        Box::pin(self.first_read_before_writing()).await?;
        self.refresh_own()?;
        // A payer raises the shared floor before every removal of a deny entry it makes
        // (Paykit spec 8.1, Paykit wire 5.6): one at the service, and, during a provider
        // loss's list step, leaving an owed deny entry out of the upload, which the client
        // lets an app with `lists.read` alone do (Dispatch wire 7.4.14, "Lists").
        if let Err(refused) = self.require_manage_contacts() {
            // Under `lists.manage`, here another protocol's, the client removes the entry at
            // the service instead of leaving it out, which Paykit may not ask for.
            if self.app.cert().has_permission(Permission::ListsManage)
                || !self.owed_deny_entry(pubky).await?
            {
                return Err(refused);
            }
        }
        if self.holds("paykit_pay") {
            if !Box::pin(self.denied(pubky)).await? {
                return Ok(());
            }
            Box::pin(self.apply_floor_before_unblock()).await?;
        }
        self.list_own(pubky, false).await
    }

    /// The provider loss the identity's current `identity.json` names (`recovery_from`).
    fn recovery_from(&self) -> Option<u64> {
        self.app.own_identity().body().recovery_from
    }

    /// The time the lists were last read, if that read counts ([`lists_read_counts`]).
    pub(crate) async fn lists_read_at(&self) -> crate::error::Result<Option<u64>> {
        let read = self.local_get::<u64>(key::LISTS_READ).await?;
        let under = self.local_get::<u64>(key::LISTS_READ_UNDER).await?;
        Ok(lists_read_counts(read, under, self.recovery_from()))
    }

    /// Whether a read of the lists can add to the copy now. Before a provider loss's list step
    /// no copy is fresh ([`Paykit::loss_lists`]), and with no copy kept there is nothing to
    /// add to: the copy stays unknown, so every reader waits for a read, and the receive goes
    /// on to the recovery's upload rather than stopping at a read that can't be taken.
    async fn lists_read_adds(&mut self) -> crate::error::Result<bool> {
        if self.loss_lists().await? != LossLists::Before {
            return Ok(true);
        }
        self.local_delete(key::LISTS_READ).await?;
        Ok(self
            .local_get::<Vec<[u8; 32]>>(key::DENIED)
            .await?
            .is_some())
    }

    /// Where a provider loss's list upload stands (Dispatch spec 12.6, Dispatch wire 7.4.14,
    /// "Lists"). While it is owed, the client counts the loss's deny entries as denying, but
    /// the new service holds them only once their page is accepted, and the client names them
    /// only at the list step ([`App::recovery_deny_entries`]). So no copy read before the loss
    /// or before the list step is taken as fresh, a read before the list step only adds to
    /// the copy, and a read at the list step, which holds the owed entries, is complete.
    ///
    /// [`App::recovery_deny_entries`]: pubky_dispatch_client::app::App::recovery_deny_entries
    pub(crate) async fn loss_lists(&self) -> crate::error::Result<LossLists> {
        use pubky_dispatch_client::app::RecoveryStep;
        Ok(match self.app.recovery_info().await? {
            Some(info) if info.step < RecoveryStep::Lists => LossLists::Before,
            Some(info) if info.step == RecoveryStep::Lists => LossLists::During,
            _ => LossLists::Settled,
        })
    }

    /// Whether a provider loss's owed list upload still carries a deny entry for `pubky`,
    /// which the client's `undeny` leaves out of it, with `lists.read` alone too.
    async fn owed_deny_entry(&self, pubky: &[u8; 32]) -> crate::error::Result<bool> {
        Ok(self
            .app
            .recovery_deny_entries()
            .await?
            .iter()
            .any(|entry| entry.pubky == *pubky))
    }

    /// Write `pubky` to the deny list (`blocked`) or drop it, and the copy with it; a batch
    /// the client keeps unanswered is marked (`bk/`) as [`Paykit::block`] says. The mark and
    /// the copy go in one commit, so no crash leaves the one without the other. Each fails
    /// closed: a block counts, marked and in the copy, before the Dispatch is asked, and an
    /// unblock only once the Dispatch took it or keeps it, so a commit that fails or a crash
    /// between the call and the commit leaves `pubky` counted as blocked.
    async fn list_own(&mut self, pubky: &[u8; 32], blocked: bool) -> crate::error::Result<()> {
        if blocked {
            return self.block_own(pubky).await;
        }
        let manage = self.app.cert().has_permission(Permission::ListsManage);
        let sent = self.undeny_at_dispatch(pubky).await;
        let mut tx = Tx::default();
        match sent {
            // Without `lists.manage` the unblock only left `pubky` out of this app's owed list
            // upload (Dispatch wire 7.4.14, "Lists"): the new service may deny it all the same,
            // as after another own app's upload or block, so the copy is read again rather
            // than dropping it. A read that fails leaves it blocked.
            Ok(()) if !manage => {
                tx.delete(&key::own_block(pubky));
                self.local_commit(tx).await?;
                return match Box::pin(self.deny_list_now()).await {
                    Err(crate::error::PaykitError::Refused(
                        crate::error::Refusal::DispatchUnavailable(_),
                    )) => Ok(()),
                    result => result.map(|_| ()),
                };
            }
            Ok(()) => {
                tx.delete(&key::own_block(pubky));
            }
            Err(error) if error.kept_batch().is_some() => {
                let mark = OwnBlockMark {
                    blocked,
                    batch: error.kept_batch(),
                };
                tx.put(&key::own_block(pubky), &mark)?;
            }
            Err(error) => return Err(error.into()),
        }
        self.copy_denied(&mut tx, pubky, blocked).await?;
        self.local_commit(tx).await
    }

    /// The block of [`Paykit::list_own`]: marked and in the copy first, then sent. The mark
    /// goes once the Dispatch took it, and names the batch the client keeps it in. Only an
    /// answer that shows the block was neither applied nor kept puts the mark and the copy
    /// back as they were; any other leaves the block counted, to be written again
    /// ([`Paykit::send_own_blocks_again`]).
    async fn block_own(&mut self, pubky: &[u8; 32]) -> crate::error::Result<()> {
        self.require_manage_contacts()?;
        let mark = key::own_block(pubky);
        let held = self.local_get::<OwnBlockMark>(&mark).await?;
        let copy = self.local_get::<Vec<[u8; 32]>>(key::DENIED).await?;
        let mut tx = Tx::default();
        tx.put(
            &mark,
            &OwnBlockMark {
                blocked: true,
                batch: None,
            },
        )?;
        self.copy_denied(&mut tx, pubky, true).await?;
        self.local_commit(tx).await?;
        // The user's block counts before receiving can recover any old replies. Only the
        // client's read runs here; the SDK's outgoing recovery follows the block below. The
        // read may take a renewal without the scope, and the block is then taken back. What it
        // dropped of the sender until then comes back only by a re-send, as after any unblock
        // (Paykit spec 8.1).
        // The first read and the passes after it share one answer of the method per proof,
        // as in a receive.
        let _answers = self.begin_read_answers();
        let first_read = if self.first_read_pending() {
            match Box::pin(self.read_before_effects(None, None)).await {
                Ok(read) => Some(read),
                Err(error) => {
                    // One that fails may have taken such a renewal before it did. With the
                    // scope still held the block stays counted, to be written again.
                    if self.require_manage_contacts().is_err() {
                        self.take_back_block(pubky, held, copy).await?;
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        // Keep every fallible step after the page inside this result. Finishing the read
        // runs once even when the block or its rollback fails. A finalization error takes
        // precedence: the host must know that the SDK's recovery work did not finish.
        let blocked = async {
            if first_read.is_some() {
                self.refresh_own()?;
                // While the first read is still owed, the block waits and stays counted, but not
                // without the scope: this app could no longer lift it, so that refusal takes
                // it back below.
                if self.require_manage_contacts().is_ok() {
                    self.require_first_read()?;
                }
            }
            let mut tx = Tx::default();
            match self.deny_at_dispatch(pubky).await {
                Ok(()) => {
                    tx.delete(&mark);
                }
                Err(error) if error.kept_batch().is_some() => {
                    let kept = OwnBlockMark {
                        blocked: true,
                        batch: error.kept_batch(),
                    };
                    tx.put(&mark, &kept)?;
                }
                // Put back only on an answer that shows the block was neither applied nor kept:
                // Paykit's own refusal, before the client is asked, and, of the client's
                // `App::submit_batch`, `Refused`, before anything was signed or
                // kept (the app stopped, the cap on kept batches); `Dispatch`, a
                // refusal for good of this batch, after which nothing of it is kept, or an
                // earlier kept batch that still can't be sent, before this one is signed;
                // `Transport`, only that earlier batch's send, since a failed send of this one
                // leaves it kept. Any other error is of unknown fate, such as a store failure or
                // an alarm, which may follow an applied block: the block stays counted.
                Err(error)
                    if !matches!(
                        error,
                        crate::error::PaykitError::Refused(_)
                            | crate::error::PaykitError::Client(
                                AppError::Refused(_)
                                    | AppError::Dispatch(_)
                                    | AppError::Transport(_)
                            )
                    ) =>
                {
                    return Err(error);
                }
                Err(error) => {
                    if first_read.is_some() {
                        self.take_back_block(pubky, held, copy).await?;
                        return Err(error);
                    }
                    match held {
                        Some(held) => tx.put(&mark, &held)?,
                        None => tx.delete(&mark),
                    };
                    match copy {
                        Some(copy) => tx.put(key::DENIED, &copy)?,
                        None => tx.delete(key::DENIED),
                    };
                    self.local_commit(tx).await?;
                    return Err(error);
                }
            }
            self.local_commit(tx).await
        }
        .await;
        if let Some(read) = first_read {
            Box::pin(self.finish_first_read(read)).await?;
        }
        blocked
    }

    /// Take back the block of `pubky` that [`Paykit::block_own`] counted before a restore's
    /// first read, to the mark and the copy it found, `held` and `copy`. The read may have
    /// taken a newer deny list: this restores only that call's unchanged provisional mark and
    /// its counterparty, and never overwrites unrelated new blocks or a mark the authenticated
    /// list settled.
    async fn take_back_block(
        &mut self,
        pubky: &[u8; 32],
        held: Option<OwnBlockMark>,
        copy: Option<Vec<[u8; 32]>>,
    ) -> crate::error::Result<()> {
        let mark = key::own_block(pubky);
        let current = self.local_get::<OwnBlockMark>(&mark).await?;
        if !current.is_some_and(|m| m.blocked() && m.batch().is_none()) {
            return Ok(());
        }
        let mut tx = Tx::default();
        match held {
            Some(held) => tx.put(&mark, &held)?,
            None => tx.delete(&mark),
        };
        self.copy_denied(&mut tx, pubky, copy.is_some_and(|d| d.contains(pubky)))
            .await?;
        self.local_commit(tx).await
    }

    /// Write again, at a receive, each block this app counts (`bk/`) that may not reach the
    /// Dispatch otherwise: one whose batch the client neither keeps nor applied (Paykit spec
    /// 8.1). Such a block counts here, but until the identity's list holds it the other own
    /// apps don't pause for the counterparty. It is one marked before a crash before the
    /// call, or whose answer left its fate unknown, or whose kept batch the client dropped,
    /// or one a restore brought back: the client's kept batch that would have sent it
    /// belongs to the device that kept it. An unblock isn't written again: it counts only
    /// while its batch is kept ([`Paykit::own_change`]). Each is one call per receive until
    /// the client keeps or applies it, or a read of the lists settles it and its mark goes
    /// ([`Paykit::judged_deny`]). One the Dispatch refuses, or that can't be sent now, such as
    /// while the app doesn't hold `paykit_manage_contacts`, keeps its mark, so it still counts.
    /// Only a store failure or an alarm is an error.
    pub(crate) async fn send_own_blocks_again(&mut self) -> crate::error::Result<()> {
        for (rest, mark) in self.local_scan::<OwnBlockMark>(key::OWN_BLOCKS).await? {
            if !mark.blocked() {
                continue;
            }
            if let Some(batch) = mark.batch() {
                if matches!(
                    self.app.kept_batch(batch).await?,
                    Some(KeptBatchStatus::Kept { .. } | KeptBatchStatus::Applied { .. })
                ) {
                    continue;
                }
            }
            let pubky = pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                .map_err(|_| crate::error::PaykitError::corrupt())?;
            match self.list_own(&pubky, true).await {
                // Neither written nor kept: tried again at the next receive.
                Err(crate::error::PaykitError::Refused(crate::error::Refusal::ScopeMissing(_))) => {
                }
                Err(crate::error::PaykitError::Client(error))
                    if !matches!(error.unkept(), AppError::Store(_) | AppError::Alarm(_)) => {}
                other => other?,
            }
        }
        Ok(())
    }

    /// The copy of the deny list with `pubky` held or not, put in `tx`.
    async fn copy_denied(
        &self,
        tx: &mut Tx,
        pubky: &[u8; 32],
        held: bool,
    ) -> crate::error::Result<()> {
        let mut denied = self
            .local_get::<Vec<[u8; 32]>>(key::DENIED)
            .await?
            .unwrap_or_default();
        denied.retain(|other| other != pubky);
        if held {
            denied.push(*pubky);
        }
        tx.put(key::DENIED, &denied)?;
        Ok(())
    }

    /// Whether every send to `pubky` is held back now (Paykit spec 8.1, "Blocked
    /// counterparties"): no list, renewal, answer or re-send request goes to it while the
    /// copy of the deny list holds it, nor while the copy isn't known, at an app holding
    /// `paykit_contacts`: no read of the lists succeeded since the last that failed, or since a
    /// restore (`lr` absent). An unknown copy decides nothing, so what is owed to that
    /// counterparty is kept, never dropped, and goes once a read shows it not blocked.
    pub(crate) async fn sends_held(&self, pubky: &[u8; 32]) -> crate::error::Result<bool> {
        Ok(!self.deny_copy_known().await? || self.denied_as_last_read(pubky).await?)
    }

    /// Whether a message to `pubky` that the counterparty hold governs would wait at its
    /// delivery now, on the deny decision the delivery takes
    /// ([`crate::send_holds::deny_decision`]): while the copy holds `pubky`, and while it
    /// isn't known, is [`LISTS_REFRESH_MS`] old or more, or a deny change told awaits a read
    /// (Paykit spec 8.1, "Messages already queued"). An answer released from its record on
    /// this judgement is never queued only to wait as one not known.
    pub(crate) async fn delivery_held(&self, pubky: &[u8; 32]) -> crate::error::Result<bool> {
        // An app that doesn't read the lists can never decide `pubky` isn't blocked
        // (Paykit spec 3.1).
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(true);
        }
        if !self.deny_copy_is_fresh().await?
            || self
                .local_get::<Vec<[u8; 32]>>(key::DENIED)
                .await?
                .is_none()
        {
            return Ok(true);
        }
        self.denied_as_last_read(pubky).await
    }

    /// Refuse a send the user asks for to `pubky` while sends to it are held
    /// ([`Paykit::sends_held`]): a due or unknown deny list is read first
    /// ([`Paykit::refresh_lists_when_due`]), and a read that fails leaves it held. Called
    /// before anything of the send is signed, recorded or queued.
    pub(crate) async fn refuse_while_sends_held(
        &mut self,
        pubky: &[u8; 32],
    ) -> crate::error::Result<()> {
        self.refresh_lists_when_due().await?;
        self.require_sends_allowed(pubky).await
    }

    /// Refuse a new request the user makes to `pubky` while the copy of the deny list shows it
    /// blocked (Paykit spec 8.1, "Blocked counterparties"). An old copy that shows it is read
    /// again first ([`Paykit::refuse_while_sends_held`]). A copy that can't tell, for an own
    /// unblock that settled since, is read again too, and refuses only if it then shows the
    /// block. A copy that doesn't show it lets the request be recorded and queued with no read,
    /// however old it is, and so does one that isn't known, also after that read failed: each
    /// delivery judges the message ([`crate::send_holds::may_deliver`]), so it reaches no one
    /// before a fresh copy shows them not blocked.
    pub(crate) async fn refuse_request_while_blocked(
        &mut self,
        pubky: &[u8; 32],
    ) -> crate::error::Result<()> {
        if !self.denied_as_last_read(pubky).await? {
            return Ok(());
        }
        let own = self
            .local_get::<OwnBlockMark>(&key::own_block(pubky))
            .await?;
        if let Some(mark) = own {
            if self.own_change(&mark).await?.is_none() {
                self.refresh_lists_when_due().await?;
                if self.deny_decides(pubky).await? != Some(true) {
                    return Ok(());
                }
            }
        }
        self.refuse_while_sends_held(pubky).await
    }

    /// Check the deny list after this operation has already tried its due read (Paykit spec
    /// 8.1, "Blocked counterparties"): [`crate::Refusal::NotNow`] while the copy isn't known,
    /// which a read of the lists clears, or the client's `Paused` in a paused app, which reads
    /// none ([`Paykit::wait_unless_paused`]), and [`crate::Refusal::HeldForUser`] while the
    /// copy holds `pubky`, which the user unblocking it clears.
    pub(crate) async fn require_sends_allowed(&self, pubky: &[u8; 32]) -> crate::error::Result<()> {
        match self.deny_decides(pubky).await? {
            // A copy that can't tell: an own block or unblock settled since, or a block in a
            // copy due for a read. A read of the lists judges it; no block for the user to
            // lift.
            None => Err(self.deny_copy_unknown()),
            Some(true) => Err(crate::error::Refusal::HeldForUser(
                crate::HeldForUserReason::CounterpartyBlocked(SENDS_BLOCKED),
            )
            .into()),
            Some(false) => Ok(()),
        }
    }

    /// Refused while the copy of the deny list can't tell, which a read of the lists clears.
    pub(crate) fn deny_copy_unknown(&self) -> crate::PaykitError {
        let again = crate::NotNowReason::ReadAgain(DENY_COPY_UNKNOWN);
        self.wait_unless_paused(crate::error::Refusal::NotNow(again).into())
    }

    /// Whether the copy of the deny list decides `pubky` blocked: `Some(true)` only from a
    /// copy read at most [`LISTS_REFRESH_MS`] ago, with no deny change the client told since
    /// and no own block or unblock of `pubky` that counts no more ([`Paykit::own_change`]);
    /// `None` while the copy can't tell, not known, an own change settled since, or a block
    /// in a copy due for a read or overtaken by a deny change told; `Some(false)`
    /// when the copy doesn't hold `pubky` (Paykit spec 8.1). A definite block is never told
    /// from stale state.
    pub(crate) async fn deny_decides(
        &self,
        pubky: &[u8; 32],
    ) -> crate::error::Result<Option<bool>> {
        if !self.deny_copy_known().await? {
            return Ok(None);
        }
        if let Some(mark) = self
            .local_get::<OwnBlockMark>(&key::own_block(pubky))
            .await?
        {
            if self.own_change(&mark).await?.is_none() {
                return Ok(None);
            }
        }
        if !self.denied_as_last_read(pubky).await? {
            return Ok(Some(false));
        }
        // A block only from a fresh copy that no deny change the client told since has
        // overtaken (Paykit spec 8.1, "Messages already queued").
        Ok(self.deny_copy_is_fresh().await?.then_some(true))
    }

    /// Whether the copy of the deny list was read at most [`LISTS_REFRESH_MS`] ago, with no deny
    /// change the client told since: always at an app that doesn't read the lists.
    pub(crate) async fn deny_copy_is_fresh(&self) -> crate::error::Result<bool> {
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(true);
        }
        let told = self.local_get::<u64>(key::LISTS_TOLD).await?.is_some();
        let read = self.lists_read_at().await?;
        Ok(!told && read.is_some_and(|read| lists_read_is_fresh(read, self.now())))
    }

    /// Whether the copy of the deny list is known ([`Paykit::sends_held`]): always at an app
    /// that doesn't read the lists, which blocks no one.
    pub(crate) async fn deny_copy_known(&self) -> crate::error::Result<bool> {
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(true);
        }
        Ok(self.lists_read_at().await?.is_some())
    }

    /// Whether the copy of the deny list kept from the last read holds `pubky`, at an app
    /// holding `paykit_contacts`, for the views, which read nothing from the Dispatch, and for the
    /// re-sends, which send a blocked counterparty nothing ([`Paykit::sends_held`]). The copy
    /// holds this app's own blocks and unblocks at once, kept unanswered included
    /// ([`Paykit::block`]), and a receive reads it again first once it is
    /// [`LISTS_REFRESH_MS`] old.
    pub(crate) async fn denied_as_last_read(&self, pubky: &[u8; 32]) -> crate::error::Result<bool> {
        self.denied_with(&mut None, pubky).await
    }

    /// Whether this app's own copy of the deny list names `pubky`: the user blocked it. Nothing
    /// is read from the Dispatch, and an app that doesn't read the lists knows of no block. For
    /// another protocol the app runs, which gives a blocked counterparty no reply grant.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn counterparty_blocked(&self, pubky: &[u8; 32]) -> crate::error::Result<bool> {
        self.denied_as_last_read(pubky).await
    }

    /// Every identity for which [`Paykit::counterparty_blocked`] answers `true`, sorted, from this
    /// app's own copy of the deny list as last read: nothing is read from the Dispatch. A
    /// `receive` reads the list again once it is due; for a fresh answer use
    /// [`Paykit::allow_list`].
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn blocked_counterparties(&self) -> crate::error::Result<Vec<[u8; 32]>> {
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(Vec::new());
        }
        let mut blocked: std::collections::BTreeSet<[u8; 32]> = self
            .local_get::<Vec<[u8; 32]>>(key::DENIED)
            .await?
            .unwrap_or_default()
            .into_iter()
            .collect();
        // An own mark decides before the copy, as in `denied_with`.
        for (rest, mark) in self.local_scan::<OwnBlockMark>(key::OWN_BLOCKS).await? {
            let pubky = pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                .map_err(|_| crate::error::PaykitError::corrupt())?;
            if self.own_change(&mark).await?.unwrap_or(true) {
                blocked.insert(pubky);
            } else {
                blocked.remove(&pubky);
            }
        }
        Ok(blocked.into_iter().collect())
    }

    /// As [`Paykit::counterparty_blocked`], on a copy of the deny list read again first when it
    /// is due: `None` while the copy can't tell, as after a read that failed, when nothing that
    /// admits `pubky` may be written (Paykit spec 8.1, "Blocked counterparties"). An app that
    /// doesn't read the lists knows of no block.
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::AppRemoved`] in a removed app that reads the lists; a store failure or
    /// an alarm.
    pub async fn counterparty_blocked_now(
        &mut self,
        pubky: &[u8; 32],
    ) -> crate::error::Result<Option<bool>> {
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(Some(false));
        }
        self.refuse_removed()?;
        self.refresh_lists_when_due().await?;
        self.counterparty_blocked_as_read(pubky).await
    }

    /// As [`Paykit::counterparty_blocked_now`], on the copy as its last call left it, for a pass
    /// over several counterparties: it reads nothing from the Dispatch, so a read that fails is
    /// made once, not once for each.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn counterparty_blocked_as_read(
        &self,
        pubky: &[u8; 32],
    ) -> crate::error::Result<Option<bool>> {
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(Some(false));
        }
        match self.deny_decides(pubky).await? {
            // The refresh can leave the copy as it is, as while a batch it waits for is kept:
            // one no longer fresh, or that a deny change told since overtook, admits no one.
            Some(false) if self.delivery_held(pubky).await? => Ok(None),
            decided => Ok(decided),
        }
    }

    /// [`Paykit::denied_as_last_read`], with the copy of the deny list taken from `denied`,
    /// read into it once when first needed: a list read shares it across its records.
    pub(crate) async fn denied_with(
        &self,
        denied: &mut Option<std::collections::HashSet<[u8; 32]>>,
        pubky: &[u8; 32],
    ) -> crate::error::Result<bool> {
        if !reads_lists(self.app.cert().scopes()) {
            return Ok(false);
        }
        // An own unblock that counts no more took `pubky` out of the copy: held, failing
        // closed, until a read of the lists judges it again.
        if let Some(mark) = self
            .local_get::<OwnBlockMark>(&key::own_block(pubky))
            .await?
        {
            return Ok(self.own_change(&mark).await?.unwrap_or(true));
        }
        if denied.is_none() {
            *denied = Some(
                self.local_get::<Vec<[u8; 32]>>(key::DENIED)
                    .await?
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
            );
        }
        Ok(denied.as_ref().is_some_and(|denied| denied.contains(pubky)))
    }

    /// Answer the `resend_request`s the receive step kept, oldest first, each once (Paykit
    /// spec 9). One from a requester the copy of the deny list holds is dropped unanswered,
    /// as v0.1 ran no send for a blocked peer (Paykit spec 8.1); while the copy isn't known
    /// ([`Paykit::deny_copy_known`]), none is answered or dropped: they wait for a read of
    /// the lists. Returns how many were answered.
    pub(crate) async fn answer_kept_resends(&mut self) -> crate::error::Result<u64> {
        let mut answered = 0u64;
        // An own unblock that counts no more, such as one the read just applied, makes the
        // copy unknown: the answers wait for the next read of the lists, never dropped.
        self.lists_due_after_unblocks().await?;
        if !self.deny_copy_known().await? {
            return Ok(answered);
        }
        // Each read bound to its key, as a restore reads it: one that fails it is a corrupt
        // store, never an answer dropped.
        for (rest, queued) in self.local_scan::<QueuedAnswer>(key::ANSWERS).await? {
            let answer_key = format!("{}{rest}", key::ANSWERS);
            // A requester blocked since the request was kept is sent nothing (Paykit spec 8.1).
            let blocked = self.denied_as_last_read(&queued.requester).await?;
            if let (false, Ok(request)) = (blocked, ResendRequest::from_body(&queued.body)) {
                self.answer_resend(&queued.requester, &queued.cert, &request)
                    .await?;
                answered = answered.saturating_add(1);
            }
            self.local_delete(&answer_key).await?;
        }
        Ok(answered)
    }
}

/// The request record a message kept before its record waits for (Paykit spec 8.1): the
/// payer's, of the sender's request, for period details; the payee's, under the message's
/// label, for a payer's reply.
pub(crate) fn kept_request_target(
    own: &[u8; 32],
    kept: &StoredMessage,
    request: &[u8; 32],
) -> ActivityTarget {
    match kept.body() {
        Body::PaymentPeriodDetails(_) => {
            ActivityTarget::payer(natural_key::request_record(&kept.sender(), request))
        }
        body => ActivityTarget::payee(natural_key::request_record(own, request), body.label()),
    }
}

/// Whether `stored`, a proof, waits for the period details it names: `period`, the period
/// record of `side` it goes into (`None` while absent or not read), doesn't hold them, so
/// placed now the record wouldn't bind (Paykit wire 5.3). The one check of every path that
/// places a period's proof: the receive step, a stored entry's later write and a message
/// kept before its record ([`crate::Paykit::period_destination`]).
pub(crate) fn awaits_named_details(
    period: Option<&paykit_lib::records::ActivityRecord>,
    side: ActivitySide,
    stored: &StoredMessage,
) -> bool {
    match period {
        Some(held) => activity::names_details_not_held(held, stored),
        None => activity::names_details_not_held(&activity::empty(side, stored.sender()), stored),
    }
}

/// The record `kept`, a message naming `request`, goes into now that `record`, the request
/// record at `target`, is held: the period record of the Billing Period it names, checked
/// against the request (Paykit wire 4.4, 4.9), or else the request record itself. `None`
/// for a message that fails that check, a payee's message at the payer from an app the
/// request's label doesn't let send it (Paykit spec 3.4), or a request record that holds
/// another request. The one rule of the receive step and of every later write that places
/// such a message.
pub(crate) fn period_or_request(
    own: &[u8; 32],
    target: &ActivityTarget,
    record: &paykit_lib::records::ActivityRecord,
    kept: &StoredMessage,
    request: &[u8; 32],
) -> Option<ActivityTarget> {
    let (held, body) = crate::requests::request_of(record)?;
    if held.hash() != *request {
        return None;
    }
    if target.side == crate::activity::SideTag::Payer && kept.check_payee_sender(body).is_err() {
        return None;
    }
    let period = match kept.body() {
        Body::PaymentPeriodDetails(details) => Some(details.check_against(body).ok()?.into()),
        _ => crate::periods::named_period(body, kept).ok()?,
    };
    let Some(period) = period else {
        return Some(target.clone());
    };
    let payee = match target.side {
        crate::activity::SideTag::Payer => kept.sender(),
        crate::activity::SideTag::Payee => *own,
    };
    let natural = crate::periods::period_key(&payee, request, &period);
    Some(match target.side {
        crate::activity::SideTag::Payer => ActivityTarget::payer(natural),
        crate::activity::SideTag::Payee => ActivityTarget::payee(natural, target.label().as_ref()),
    })
}

/// The `unrequested` member of a payer's record of a payment without a request: its
/// destination, and the asset and amount being paid, which every app writes with the
/// `attempt` and the stored proof carries the same (Paykit wire 5.3).
pub(crate) fn unrequested_of(
    destination: &crate::journal::Destination,
    amount: &paykit_lib::PaymentAmount,
) -> crate::error::Result<UnrequestedDestination> {
    Ok(UnrequestedDestination {
        app_id: destination.app_id,
        endpoint_id: destination.endpoint_id()?,
        payload: destination.payload()?,
        source: destination.source()?,
        list_version: destination.list_version,
        single_use: destination.single_use,
        amount: amount.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kept_replies_no_record_yet_is_only_the_all_zero_key() {
        assert!(no_record_yet(&NO_RECORD_YET));
        let mut record = NO_RECORD_YET;
        record[31] = 1;
        assert!(!no_record_yet(&record));
    }

    /// A kept reply from `sender` accepted at `at`, for `record`, an Allowance answer of a
    /// held proposal when `answers`.
    fn entry(sender: u8, at: u64, record: u8, answers: bool) -> PoolEntry {
        PoolEntry {
            key: format!("pr/{sender}/{at}"),
            sender: [sender; 32],
            msg_id: format!("{sender}-{at}"),
            at: (
                at,
                FeedPosition {
                    generation: 0,
                    seq: at,
                },
            ),
            record: [record; 32],
            opens_now: false,
            answers_held: answers.then_some(true),
        }
    }

    fn by_seq(a: FeedPosition, b: FeedPosition) -> Option<std::cmp::Ordering> {
        Some(a.seq.cmp(&b.seq))
    }

    /// What the rule drops from `entries` with no reply arriving, by key.
    fn dropped(entries: &[PoolEntry]) -> Vec<String> {
        match pool_drops(entries, None, by_seq) {
            Ok(Some(drops)) => {
                assert!(!drops.arriving_dropped);
                drops
                    .dropped
                    .iter()
                    .map(|i| entries[*i].key.clone())
                    .collect()
            }
            Ok(None) => Vec::new(),
            Err(_) => panic!("the rule waits"),
        }
    }

    #[test]
    fn test_pool_drops_sender_over_its_bound_loses_its_earliest() {
        let n = MAX_KEPT_REPLIES_PER_SENDER;
        let mut entries: Vec<_> = (1..=n as u64).map(|at| entry(1, at, 9, false)).collect();
        assert!(dropped(&entries).is_empty());
        entries.push(entry(1, 1_000, 9, false));
        assert_eq!(dropped(&entries), vec!["pr/1/1".to_owned()]);
        // The proof that opens its record now counts no more.
        entries[5].opens_now = true;
        assert!(dropped(&entries).is_empty());
    }

    #[test]
    fn test_pool_drops_total_over_its_bound_loses_the_largest_senders_earliest() {
        // 129 kept, 64 from one sender and 65 spread over others below their bound.
        let n = MAX_KEPT_REPLIES_PER_SENDER as u64;
        let mut entries: Vec<_> = (1..=n).map(|at| entry(1, 100 + at, 9, false)).collect();
        for at in 1..=n {
            entries.push(entry(2, at, 9, false));
        }
        entries.push(entry(3, 1, 9, false));
        assert_eq!(entries.len(), MAX_KEPT_REPLIES + 1);
        // Sender 1 and 2 hold 64 each: the tie goes against the lower identity.
        assert_eq!(dropped(&entries), vec!["pr/1/101".to_owned()]);
        entries.pop();
        assert!(dropped(&entries).is_empty());
    }

    #[test]
    fn test_pool_drops_allowance_answers_count_as_admission_counts_them() {
        // 64 plain replies and two answers of one held proposal: the earliest answer is
        // outside the pool, the later counts, so one goes, the sender's earliest counted.
        let n = MAX_KEPT_REPLIES_PER_SENDER as u64;
        let mut entries: Vec<_> = (1..=n).map(|at| entry(1, 10 + at, 9, false)).collect();
        entries.push(entry(1, 1, 7, true));
        assert!(dropped(&entries).is_empty());
        entries.push(entry(1, 2, 7, true));
        assert_eq!(dropped(&entries), vec!["pr/1/2".to_owned()]);
        // An answer of no held proposal counts as any reply.
        let mut plain: Vec<_> = (1..=n).map(|at| entry(1, 10 + at, 9, false)).collect();
        let mut unheld = entry(1, 1, 7, true);
        unheld.answers_held = Some(false);
        plain.push(unheld);
        assert_eq!(dropped(&plain), vec!["pr/1/1".to_owned()]);
    }

    #[test]
    fn test_pool_drops_arriving_reply_goes_when_it_is_the_earliest() {
        let n = MAX_KEPT_REPLIES_PER_SENDER as u64;
        let entries: Vec<_> = (1..=n).map(|at| entry(1, 10 + at, 9, false)).collect();
        let arriving = Arriving {
            sender: [1; 32],
            at: (
                1,
                FeedPosition {
                    generation: 0,
                    seq: 1,
                },
            ),
            protected: None,
        };
        let Ok(Some(drops)) = pool_drops(&entries, Some(&arriving), by_seq) else {
            panic!("one goes")
        };
        assert!(drops.arriving_dropped && drops.dropped.is_empty());
        let later = Arriving {
            at: (
                1_000,
                FeedPosition {
                    generation: 0,
                    seq: 1_000,
                },
            ),
            ..arriving
        };
        let Ok(Some(drops)) = pool_drops(&entries, Some(&later), by_seq) else {
            panic!("one goes")
        };
        assert!(!drops.arriving_dropped);
        assert_eq!(drops.dropped, vec![0]);
    }

    #[test]
    fn test_pool_drops_waits_when_the_order_is_unknown() {
        let n = MAX_KEPT_REPLIES_PER_SENDER as u64;
        // The two earliest share their millisecond, and the feed can't order them now.
        let mut entries: Vec<_> = (1..=n + 1).map(|at| entry(1, at, 9, false)).collect();
        entries[1].at.0 = 1;
        assert!(matches!(
            pool_drops(&entries, None, |_, _| None),
            Err(Fail::AwaitAdmission)
        ));
    }

    /// Every answer of the Dispatch to a receipt's claim read, each classified here by name:
    /// refused for good only where no later read by this app passes without its user.
    #[test]
    fn test_receive_claim_read_refused_only_when_no_later_read_passes() {
        use super::ClaimReadAfter as After;
        use pubky_dispatch_core::http::ErrorCode;
        for code in ErrorCode::ALL {
            // No wildcard: a code the Dispatch adds fails to build here until it is classified.
            // The first read's answer, and the stored receipt's later read's, by name.
            let (refused, later) = match code {
                ErrorCode::BadRequest
                | ErrorCode::BadSignature
                | ErrorCode::TooLarge
                | ErrorCode::NotAdmitted
                | ErrorCode::PermissionMissing
                | ErrorCode::NotFound => (true, After::Refused),
                // Wallet-wide stops: the later write's read returns them.
                ErrorCode::NotCurrent | ErrorCode::CertExpired | ErrorCode::RecoveryRequired => {
                    (false, After::Error)
                }
                // A Dispatch that doesn't answer: returned.
                ErrorCode::Unavailable | ErrorCode::Staged => (false, After::Error),
                ErrorCode::StaleIdentity
                | ErrorCode::Moved
                | ErrorCode::StaleTimestamp
                | ErrorCode::Conflict
                | ErrorCode::StaleEpoch
                | ErrorCode::StaleGeneration
                | ErrorCode::StaleKey
                | ErrorCode::IdentityNeeded
                | ErrorCode::RateLimited
                | ErrorCode::QuotaExceeded => (false, After::ReadAgain),
            };
            assert_eq!(
                super::claim_read_refused_for_good(code),
                refused,
                "{code:?}"
            );
            let answer = pubky_dispatch_client::app::AppError::Dispatch(
                pubky_dispatch_client::error::ClientError::Dispatch {
                    status: code.status(),
                    code,
                    message: String::new(),
                    current: serde_json::Value::Null,
                    known_version: None,
                    retry_after: None,
                    head_present: false,
                },
            );
            assert_eq!(super::claim_read_after(&answer), later, "{code:?}");
        }
        // A code the client doesn't know says nothing of the claim (Dispatch wire 7.6): never
        // refused for good, whatever its status. One like `503` is no answer now.
        for (status, later) in [
            (400, After::ReadAgain),
            (403, After::ReadAgain),
            (404, After::ReadAgain),
            (409, After::ReadAgain),
            (429, After::ReadAgain),
            (408, After::Error),
            (503, After::Error),
        ] {
            let answer = pubky_dispatch_client::app::AppError::Dispatch(
                pubky_dispatch_client::error::ClientError::UnknownCode {
                    status,
                    code: "a_later_code".into(),
                    retry_after: None,
                },
            );
            assert_eq!(super::claim_read_after(&answer), later, "{status}");
        }
        // A failure that isn't the Dispatch's answer decides nothing.
        assert_eq!(
            super::claim_read_after(&pubky_dispatch_client::app::AppError::Transport(
                pubky_dispatch_client::error::TransportError::Timeout
            )),
            After::Error
        );
    }

    #[test]
    fn test_receive_placement_passes_over_a_refused_write_not_a_store_failure() {
        use crate::error::PaykitError;
        use pubky_dispatch_client::app::{AppError, Refusal};
        // A write the client refuses, such as one over its seen-mark limit, keeps the list
        // held like one the Dispatch refuses (Paykit spec 6); a store failure is the receive's.
        let usage = PaykitError::Client(AppError::Refused(Refusal::Usage("too large".into())));
        assert!(placement_retryable(&usage));
        let store = PaykitError::Client(AppError::Store(StoreError::Unavailable));
        assert!(!placement_retryable(&store));
    }

    #[test]
    fn test_receipt_names_the_attempt_of_its_signed_proof() {
        use crate::testkit::{object, Party};
        use paykit_lib::bodies::PaymentReceipt;
        use serde_json::json;

        let alice = Party::new("alice", "wallet", &["paykit_contacts", "paykit_pay"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_contacts", "paykit_request", "paykit_settlements"],
        );
        let attempt = AttemptId::from_bytes([3; 16]);
        let request = bob.message(
            &alice,
            "paykit.payment_request",
            vec![],
            object(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order", "proposal_expires_at": null
            })),
        );
        let proof = alice.message(
            &bob,
            "paykit.payment_proof",
            vec![request.hash()],
            object(json!({
                "attempt_id": attempt.to_text(),
                "payment_endpoint_identifier": "btc-lightning-bolt11",
                "payment_app_id": pubky_dispatch_core::enc::zbase32_encode(&bob.app_id()),
                "proof": {"reference": "paid"}
            })),
        );
        let refs = vec![proof.hash(), request.hash()];
        let mut record = ActivityRecord::new(paykit_lib::records::ActivitySide::Payer, bob.id());
        record.request = Some(request);
        record.proof = Some(proof);
        for id in [attempt, AttemptId::from_bytes([4; 16])] {
            let receipt = bob.message(
                &alice,
                "paykit.payment_receipt",
                refs.clone(),
                PaymentReceipt {
                    attempt_id: id,
                    billing_period: None,
                    metadata: None,
                    payment_reference: None,
                }
                .to_body(2)
                .unwrap(),
            );
            assert_eq!(
                receipt_on_record(&record, &receipt).is_some_and(|found| found.names_held_proof),
                id == attempt
            );
        }
    }

    fn current_answer() -> QueuedAnswer {
        let requester = crate::testkit::Party::new("alice", "wallet", &["paykit_pay"]);
        let id = "123e4567-e89b-42d3-a456-426614174000";
        QueuedAnswer {
            seq: 1,
            msg_id: id.into(),
            requester: requester.id(),
            cert: requester.cert.signed().clone(),
            body: crate::testkit::object(serde_json::json!({"msg_ids": [id]})),
        }
    }

    #[test]
    fn test_answer_state_answer_unknown_member() {
        let mut value = serde_json::to_value(current_answer()).unwrap();
        value["extra"] = serde_json::json!({"nested": [7]});
        assert!(serde_json::from_value::<QueuedAnswer>(value).is_err());
    }

    #[test]
    fn test_answer_state_answer_current_structure() {
        let value = serde_json::to_value(current_answer()).unwrap();
        let decoded: QueuedAnswer = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), value);
        for member in ["seq", "msg_id", "requester", "cert", "body"] {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(member).unwrap();
            assert!(
                serde_json::from_value::<QueuedAnswer>(missing).is_err(),
                "{member}"
            );
            let duplicate = serde_json::to_string(&value).unwrap().replacen(
                "{",
                &format!("{{\"{member}\":{},", value[member]),
                1,
            );
            assert!(
                serde_json::from_str::<QueuedAnswer>(&duplicate).is_err(),
                "{member}"
            );
        }
        let mut wrong = value;
        wrong["seq"] = serde_json::json!("1");
        assert!(serde_json::from_value::<QueuedAnswer>(wrong).is_err());
    }

    /// `n` replies from `sender`, accepted from `from` on.
    fn replies(sender: u8, n: usize, from: u64) -> Vec<CountedReply> {
        (0..n)
            .map(|i| ([sender; 32], (from + u64::try_from(i).unwrap(), 0)))
            .collect()
    }

    /// The order of a new reply accepted after every one kept.
    const LATEST: crate::records::KeptOrder = (u64::MAX, 0);

    #[test]
    fn test_kept_reply_evicted_none_within_both_bounds() {
        let kept = replies(1, MAX_KEPT_REPLIES_PER_SENDER - 1, 10);
        assert_eq!(kept_reply_evicted(&kept, &[1; 32], LATEST), None);
        let mut kept = replies(1, MAX_KEPT_REPLIES_PER_SENDER, 10);
        kept.extend(replies(
            2,
            MAX_KEPT_REPLIES - MAX_KEPT_REPLIES_PER_SENDER - 1,
            5,
        ));
        assert_eq!(kept_reply_evicted(&kept, &[3; 32], LATEST), None);
    }

    #[test]
    fn test_kept_reply_evicted_past_a_senders_bound_its_earliest() {
        let mut kept = replies(2, 3, 1);
        kept.extend(replies(1, MAX_KEPT_REPLIES_PER_SENDER, 10));
        assert_eq!(kept_reply_evicted(&kept, &[1; 32], LATEST), Some(3));
    }

    #[test]
    fn test_kept_reply_evicted_past_the_total_the_earliest_of_the_largest() {
        // Bob holds 64, alice 63 and carol 1: a reply from carol drops bob's earliest.
        let mut kept = replies(1, MAX_KEPT_REPLIES_PER_SENDER - 1, 100);
        kept.extend(replies(2, MAX_KEPT_REPLIES_PER_SENDER, 500));
        kept.push(([3; 32], (7, 0)));
        assert_eq!(
            kept_reply_evicted(&kept, &[3; 32], LATEST),
            Some(MAX_KEPT_REPLIES_PER_SENDER - 1)
        );
        // Tied, the lower sender identity gives, wherever its replies come.
        let mut tied = replies(2, MAX_KEPT_REPLIES_PER_SENDER, 100);
        tied.extend(replies(1, MAX_KEPT_REPLIES_PER_SENDER, 500));
        assert_eq!(
            kept_reply_evicted(&tied, &[3; 32], LATEST),
            Some(MAX_KEPT_REPLIES_PER_SENDER)
        );
        let mut tied = replies(1, MAX_KEPT_REPLIES_PER_SENDER, 500);
        tied.extend(replies(2, MAX_KEPT_REPLIES_PER_SENDER, 100));
        assert_eq!(kept_reply_evicted(&tied, &[3; 32], LATEST), Some(0));
    }

    #[test]
    fn test_kept_reply_evicted_none_for_a_new_reply_earliest_of_its_sender() {
        // A stored entry tried again, read at an earlier `seq` of the millisecond of the
        // sender's earliest kept reply: it is that sender's earliest, kept one over the
        // bound, and none of the later ones goes.
        let kept = replies(1, MAX_KEPT_REPLIES_PER_SENDER, 10);
        assert_eq!(kept_reply_evicted(&kept, &[1; 32], (10, 1)), Some(0));
        let kept: Vec<CountedReply> = kept.into_iter().map(|(s, (at, _))| (s, (at, 5))).collect();
        assert_eq!(kept_reply_evicted(&kept, &[1; 32], (10, 4)), None);
        assert_eq!(kept_reply_evicted(&kept, &[1; 32], (9, 9)), None);
        assert_eq!(kept_reply_evicted(&kept, &[1; 32], (10, 6)), Some(0));
        // Past the total, as the earliest of the sender holding the most.
        let mut kept = replies(1, MAX_KEPT_REPLIES_PER_SENDER - 1, 100);
        kept.extend(replies(2, MAX_KEPT_REPLIES_PER_SENDER, 500));
        kept.push(([3; 32], (7, 0)));
        assert_eq!(kept_reply_evicted(&kept, &[2; 32], (400, 0)), None);
        // Another sender's new reply drops the earliest of the largest, however early it is.
        assert_eq!(
            kept_reply_evicted(&kept, &[3; 32], (1, 0)),
            Some(MAX_KEPT_REPLIES_PER_SENDER - 1)
        );
    }

    fn flagged(n: usize) -> Vec<pubky_dispatch_client::client::answers::Flagged> {
        (0..n)
            .map(|i| pubky_dispatch_client::client::answers::Flagged {
                pubky: [u8::try_from(i % 256).unwrap(); 32],
                hits: 1,
            })
            .collect()
    }

    #[test]
    fn test_put_flagged_kept_within_its_bound() {
        let mut tx = Tx::default();
        put_flagged(&mut tx, &flagged(crate::marks::MAX_FLAGGED_COPY)).unwrap();
        let writes = tx.into_writes();
        assert!(matches!(
            writes.as_slice(),
            [LocalWrite::Put { key, .. }] if key == key::FLAGGED.as_bytes()
        ));
    }

    #[test]
    fn test_put_flagged_past_its_bound_not_known() {
        // A copy cut to the bound would read a flagged sender as not flagged: none is kept,
        // which holds every block mark's ask.
        let mut tx = Tx::default();
        put_flagged(&mut tx, &flagged(crate::marks::MAX_FLAGGED_COPY + 1)).unwrap();
        let writes = tx.into_writes();
        assert!(matches!(
            writes.as_slice(),
            [LocalWrite::Delete { key }] if key == key::FLAGGED.as_bytes()
        ));
    }

    /// A stored receipt, and a claim view pinned to `NOW` whose first attempt, the one the
    /// receipt names, failed and whose second is `second`.
    fn receipt_and_claim(second: &str) -> (StoredMessage, ClaimView) {
        use crate::testkit::Party;
        let payer = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let payee = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let body = paykit_lib::bodies::PaymentReceipt {
            attempt_id: AttemptId::from_bytes([1; 16]),
            billing_period: None,
            metadata: None,
            payment_reference: None,
        }
        .to_body(2)
        .unwrap();
        let receipt = payee.message(
            &payer,
            "paykit.payment_receipt",
            vec![[3; 32], [4; 32]],
            body,
        );
        let attempt = |id: &str, outcome: &str| {
            serde_json::json!({ "attempt_id": id, "duplicate": false,
                "opened_at": "2026-01-01T00:00:00.000Z", "orphan_after": 86400,
                "orphaned": false, "outcome": outcome, "owner": "4ppx81nsrtmpoke6yjfueg957h",
                "possibly_duplicate": false })
        };
        let mut view = ClaimView::from_value(&serde_json::json!({
            "attempt_id": null, "owner": null, "state": "ATTEMPTING", "step": 2,
            "attempts": [attempt("AQEBAQEBAQEBAQEBAQEBAQ", "failed"),
                attempt("AgICAgICAgICAgICAgICAg", second)],
            "claim_key": "QZGfAHpm0NnUuyVE9zAHkr-1o0_2ofsJwVJJ2KQ8NCU",
            "deadline": null, "divergent": false, "next_possibly_duplicate": false,
            "tombstone": false
        }))
        .unwrap();
        view.deadline = Some(crate::testkit::NOW);
        (receipt, view)
    }

    const PAST_WINDOW: u64 = crate::testkit::NOW + RECONCILIATION_MS + 1;

    /// What the receipt does on `views`, as the first read decides it.
    fn settles_on(receipt: &StoredMessage, views: FailureView, at: u64) -> ReceiptSettles {
        settles_for(receipt, views, at, [1; 16], true)
    }

    /// What a receipt naming `attempt` does on `views`, the first receipt of the record's
    /// proof or a later copy.
    fn settles_for(
        receipt: &StoredMessage,
        views: FailureView,
        at: u64,
        attempt: [u8; 16],
        first_receipt: bool,
    ) -> ReceiptSettles {
        let FailureView::View(views) = views else {
            panic!("not decided: {views:?}");
        };
        let ClaimViews { current, kept } = *views;
        receipt_settles(&ReceiptClaim {
            stored: receipt,
            attempt_id: AttemptId::from_bytes(attempt),
            obligation: [7; 32],
            deadline: ObligationDeadline::At(crate::testkit::NOW),
            view: current.as_ref(),
            kept: kept.as_ref(),
            service_time: Some(at),
            journaled: None,
            first_receipt,
        })
        .unwrap()
    }

    /// Past the window, a claim the Dispatch still holds, every attempt final or one still
    /// open or `unknown`, takes the receipt as evidence: `done` is written and the user isn't
    /// told a payment marked failed was paid (Dispatch spec 6.3, 10.2 row 3).
    #[test]
    fn test_receive_late_receipt_on_a_claim_the_dispatch_holds_is_recorded() {
        for second in ["failed", "open", "unknown"] {
            let (receipt, view) = receipt_and_claim(second);
            let read = Some(DispatchClaim::Read(Some(view.clone())));
            let views = failure_view(
                Some(view),
                false,
                read,
                Some(PAST_WINDOW),
                &AttemptId::from_bytes([1; 16]),
            );
            let settles = settles_on(&receipt, views, PAST_WINDOW);
            let (op, _) = settles.claim.expect("no done written");
            assert_eq!(
                op,
                ClaimOp::done([7; 32], 2, [1; 16], Basis::Evidence, Some(receipt.hash())).unwrap(),
                "{second}"
            );
            assert!(settles.notice.is_none(), "{second}: told paid after failed");
        }
    }

    /// The journal shows the payment a receipt names by its payee, its claim and the proof sent:
    /// for a payment without a request the claim names no payee.
    #[test]
    fn test_receive_receipt_names_an_own_payment_by_payee_claim_and_proof() {
        let (receipt, _) = receipt_and_claim("failed");
        let made = JournalEntry {
            payee: receipt.sender(),
            obligation: [7; 32],
            proof_msg_id: Some("proof".into()),
            ..crate::journal::tests::paying([5; 32], [4; 32])
        };
        assert!(is_receipt_of(&receipt, &made, &[7; 32]));
        assert!(!is_receipt_of(&receipt, &made, &[8; 32]));
        for other in [
            JournalEntry {
                payee: [5; 32],
                ..made.clone()
            },
            JournalEntry {
                proof_msg_id: None,
                ..made.clone()
            },
        ] {
            assert!(!is_receipt_of(&receipt, &other, &[7; 32]));
        }
    }

    /// Once the Dispatch holds no claim, the receipt writes nothing on it, and the app that
    /// keeps a view showing the attempt failed tells the user it was paid.
    #[test]
    fn test_receive_late_receipt_on_a_claim_the_dispatch_dropped_is_told() {
        let (receipt, view) = receipt_and_claim("failed");
        let views = failure_view(
            Some(view),
            false,
            Some(DispatchClaim::Read(None)),
            Some(PAST_WINDOW),
            &AttemptId::from_bytes([1; 16]),
        );
        let settles = settles_on(&receipt, views, PAST_WINDOW);
        assert!(settles.claim.is_none());
        assert!(settles.notice.is_some());
    }

    /// Past the window the time alone never shows the claim gone: the receipt asks for the
    /// Dispatch's answer.
    #[test]
    fn test_receive_late_receipt_past_the_window_asks_the_dispatch() {
        let (_, view) = receipt_and_claim("failed");
        let views = failure_view(
            Some(view),
            false,
            None,
            Some(PAST_WINDOW),
            &AttemptId::from_bytes([1; 16]),
        );
        assert!(matches!(views, FailureView::ReadDispatch), "{views:?}");
    }

    /// Inside the window the view the app keeps decides, with no read of the Dispatch: the
    /// receipt is recorded on it.
    #[test]
    fn test_receive_receipt_inside_the_window_reads_nothing_more() {
        let (receipt, view) = receipt_and_claim("failed");
        let inside = crate::testkit::NOW + RECONCILIATION_MS - 1;
        let views = failure_view(
            Some(view),
            false,
            None,
            Some(inside),
            &AttemptId::from_bytes([1; 16]),
        );
        assert!(matches!(views, FailureView::View(_)), "{views:?}");
        let settles = settles_on(&receipt, views, inside);
        assert!(settles.claim.is_some());
        assert!(settles.notice.is_none());
    }

    /// A claim another attempt settled, the first attempt `failed` and the second `done`.
    fn settled_by_second() -> (StoredMessage, ClaimView) {
        let (receipt, mut view) = receipt_and_claim("done");
        view.status = ClaimStatus::Settled;
        (receipt, view)
    }

    #[test]
    fn test_receive_receipt_inside_the_window_of_a_gone_claim() {
        let at = crate::testkit::NOW;
        let attempt = AttemptId::from_bytes([1; 16]);
        let (receipt, view) = receipt_and_claim("open");
        let current = failure_view(Some(view.clone()), false, None, Some(at), &attempt);
        assert!(settles_on(&receipt, current, at).claim.is_some());

        let gone = failure_view(Some(view.clone()), true, None, Some(at), &attempt);
        assert!(matches!(gone, FailureView::ReadDispatch), "{gone:?}");
        let absent = failure_view(
            Some(view),
            true,
            Some(DispatchClaim::Read(None)),
            Some(at),
            &attempt,
        );
        let settles = settles_on(&receipt, absent, at);
        assert!(settles.claim.is_none());
        assert_eq!(settles.notice.unwrap().kind, NoticeKind::PaidAfterFailed);

        let (receipt, settled) = settled_by_second();
        let gone = failure_view(Some(settled), true, None, Some(at), &attempt);
        let settles = settles_on(&receipt, gone, at);
        assert!(settles.claim.is_none());
        assert_eq!(settles.notice.unwrap().kind, NoticeKind::PaidAfterFailed);
    }

    /// On a claim SETTLED that shows the named attempt failed, the receipt writes nothing on
    /// the claim and the user is told a payment marked failed was paid, inside the window as
    /// past it.
    #[test]
    fn test_receive_receipt_on_a_settled_claim_with_the_attempt_failed_is_told() {
        let inside = crate::testkit::NOW + RECONCILIATION_MS - 1;
        for at in [inside, PAST_WINDOW] {
            let (receipt, view) = settled_by_second();
            let read = Some(DispatchClaim::Read(Some(view.clone())));
            let views = failure_view(
                Some(view),
                false,
                read,
                Some(at),
                &AttemptId::from_bytes([1; 16]),
            );
            let settles = settles_on(&receipt, views, at);
            assert!(settles.claim.is_none(), "{at}: wrote on a settled claim");
            assert!(settles.received.is_none(), "{at}: changed the journal");
            let notice = settles.notice.expect("not told");
            assert_eq!(notice.kind, NoticeKind::PaidAfterFailed);
        }
    }

    /// A receipt for the attempt that settled the claim tells nothing.
    #[test]
    fn test_receive_receipt_for_the_attempt_that_settled_is_not_told() {
        let (receipt, view) = settled_by_second();
        let views = failure_view(
            Some(view),
            false,
            None,
            Some(crate::testkit::NOW),
            &AttemptId::from_bytes([2; 16]),
        );
        let settles = settles_for(&receipt, views, crate::testkit::NOW, [2; 16], true);
        assert!(settles.claim.is_none());
        assert!(settles.notice.is_none());
    }

    /// A later copy of the receipt, once the record holds the first, tells nothing again.
    #[test]
    fn test_receive_receipt_on_a_settled_claim_is_told_once() {
        let (receipt, view) = settled_by_second();
        let views = failure_view(
            Some(view),
            false,
            None,
            Some(crate::testkit::NOW),
            &AttemptId::from_bytes([1; 16]),
        );
        let settles = settles_for(&receipt, views, crate::testkit::NOW, [1; 16], false);
        assert!(settles.claim.is_none());
        assert!(settles.notice.is_none());
    }

    /// Inside the window a kept view that doesn't show the named attempt, or shows the claim
    /// SETTLED with it still open or `unknown`, may be behind an entry the receipt needs: the
    /// receipt asks for the Dispatch's answer.
    #[test]
    fn test_receive_receipt_on_a_kept_view_that_cant_decide_asks_the_dispatch() {
        let inside = crate::testkit::NOW + RECONCILIATION_MS - 1;
        let (_, view) = receipt_and_claim("failed");
        let unknown_attempt = AttemptId::from_bytes([9; 16]);
        let views = failure_view(Some(view), false, None, Some(inside), &unknown_attempt);
        assert!(matches!(views, FailureView::ReadDispatch), "{views:?}");
        for outcome in ["open", "unknown"] {
            let (_, mut view) = receipt_and_claim("done");
            view.status = ClaimStatus::Settled;
            view.attempts[0].outcome = if outcome == "open" {
                Outcome::Open
            } else {
                Outcome::Unknown
            };
            let named = AttemptId::from_bytes([1; 16]);
            let views = failure_view(Some(view), false, None, Some(inside), &named);
            assert!(
                matches!(views, FailureView::ReadDispatch),
                "{outcome}: {views:?}"
            );
        }
    }

    /// A read the Dispatch refuses for good writes nothing on the claim, and the app whose kept
    /// view shows the attempt failed tells the user it was paid.
    #[test]
    fn test_receive_late_receipt_refused_read_with_a_kept_failure_is_told() {
        let (receipt, view) = receipt_and_claim("failed");
        let views = failure_view(
            Some(view),
            false,
            Some(DispatchClaim::Refused),
            Some(PAST_WINDOW),
            &AttemptId::from_bytes([1; 16]),
        );
        let settles = settles_on(&receipt, views, PAST_WINDOW);
        assert!(settles.claim.is_none());
        assert!(settles.notice.is_some());
    }

    #[tokio::test]
    async fn test_deny_copy_age_decides_a_block_and_a_waiting_delivery() {
        use crate::testkit::Dispatches;

        let w = Dispatches::new();
        let scopes = crate::AppScopes::new().pay().manage_contacts();
        let mut wallet = Box::pin(w.join(&w.alice, "wallet", scopes.build().unwrap())).await;
        let (blocked, other) = ([7; 32], [8; 32]);
        wallet.local_put(key::DENIED, &[blocked]).await.unwrap();
        let now = wallet.now();
        let (yes, no) = (Some(true), Some(false));
        // By the copy's read time, the provider loss it was read under and a deny change told:
        // whether the copy decides the one it holds blocked, and the other, and whether a
        // message to the other waits. One to a counterparty it holds always does.
        for (name, read, under, told, expected) in [
            ("no copy", None, 0u64, false, (None, None, true)),
            ("read now", Some(now), 0, false, (yes, no, false)),
            (
                "under",
                Some(now - LISTS_REFRESH_MS + 1),
                0,
                false,
                (yes, no, false),
            ),
            (
                "over",
                Some(now - LISTS_REFRESH_MS),
                0,
                false,
                (None, no, true),
            ),
            ("clock back", Some(now + 1), 0, false, (None, no, true)),
            ("change told", Some(now), 0, true, (None, no, true)),
            ("other loss", Some(now), 1, false, (None, None, true)),
        ] {
            let mut tx = Tx::default();
            tx.delete(key::LISTS_READ).delete(key::LISTS_TOLD);
            if let Some(read) = read {
                tx.put(key::LISTS_READ, &read).unwrap();
            }
            if told {
                tx.put(key::LISTS_TOLD, &now).unwrap();
            }
            tx.put(key::LISTS_READ_UNDER, &under).unwrap();
            wallet.local_commit(tx).await.unwrap();
            let answers = (
                wallet.deny_decides(&blocked).await.unwrap(),
                wallet.deny_decides(&other).await.unwrap(),
                wallet.delivery_held(&other).await.unwrap(),
            );
            assert_eq!(answers, expected, "{name}");
            assert!(wallet.delivery_held(&blocked).await.unwrap(), "{name}");
        }
    }

    #[test]
    fn test_receive_app_error_parks_instead_of_dropping() {
        assert!(matches!(
            Fail::from(AppError::Refused(ClientRefusal::NotNow("need key".into()))),
            Fail::NotNow
        ));
        assert!(matches!(
            Fail::from(AppError::Store(StoreError::Unavailable)),
            Fail::Store(failure) if *failure.error() == StoreError::Unavailable
        ));
        assert!(matches!(
            Fail::from(AppError::Protocol(StoreFailure::of_entry(
                StoreError::Unavailable
            ))),
            Fail::Store(failure) if *failure.error() == StoreError::Unavailable
        ));
        for error in [
            AppError::InvalidData("corrupt kept claim view".into()),
            AppError::Refused(ClientRefusal::Usage("batch full".into())),
            AppError::ExpiredUnsent,
            AppError::NotAnsweringAsAccount { since_ms: 1 },
        ] {
            assert!(
                matches!(
                    Fail::from(error),
                    Fail::Store(failure) if *failure.error() == StoreError::Corrupt
                ),
                "unexpected AppError must park as corrupt, never drop"
            );
        }
    }
}
