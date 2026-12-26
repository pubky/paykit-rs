//! The counterparty send hold at each delivery attempt (Paykit spec 8.1, "Blocked
//! counterparties", "Messages already queued").
//!
//! The client asks [`crate::PaykitProtocol`] before every delivery or re-send of an
//! outbox message: direct, flushed, resumed, from a kept batch, or carried by reload or
//! restore. A message the hold governs goes only while the current deny decision
//! permits it, so one queued or signed before a block waits once the block is recorded.
//! An exception goes from the signed message and the durable state that establishes its
//! role, never from its kind alone: a payee's cancellation by its kept side, a payment's
//! acceptance by the evidence written before it was queued. An exception covers the first
//! delivery and its retries only: a re-send answering a `resend_request` goes only while
//! the deny decision permits it, whatever its kind (Paykit spec 9).
//!
//! A request its payee cancelled isn't held but given up, with its period details: the
//! commit that takes the cancelled record marks the request ([`observe_cancelled`]), no
//! first delivery passes the mark ([`may_deliver`]), and each copy is then ended with the
//! host told nothing ([`Paykit::end_untold`]; Paykit spec 8.1, "Cancelled before
//! delivery").

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::derive::natural_key;
use paykit_lib::kinds::Kind;
use paykit_lib::records::ActivityRecord;
use paykit_lib::Label;
use pubky_dispatch_client::app::{
    AppError, AppEvent, Delivery, DeliveryOrigin, DeliveryView, KeptBatchStatus, LocalWrite,
    QueuedMessage, ReceiveContext, RecordObservation, StoreFailure, SENT_RETENTION_MS,
};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
use serde::{Deserialize, Serialize};

use crate::activity::{ActivityTarget, KeptSide, SideTag};
use crate::error::{PaykitError, Result};
use crate::hold::AnswerRecord;
use crate::notices::{GivenUpFrom, GivenUpOrigin, KeptNotice};
use crate::paykit::Paykit;
use crate::receive;
use crate::state::{self, key, Tx};

/// Why an outgoing acceptance may go while sends to its payee are held, kept at
/// `ex/<msg_id>` before or with the batch that queues it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendExemption {
    pub(crate) msg_id: String,
    pub(crate) reason: ExemptionReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ExemptionReason {
    /// The acceptance reports a payment the payment method was already asked to make.
    DispatchedPayment,
    /// The user confirmed accepting this subscription of a blocked payee. Only its
    /// original delivery and retries of it go, never a re-send or a copy reconstructed
    /// from a shared record.
    ConfirmedWhileBlocked {
        #[serde(with = "serde_b64")]
        payee: [u8; 32],
        #[serde(with = "serde_b64")]
        request_hash: [u8; 32],
    },
}

impl SendExemption {
    pub(crate) fn handed_off(msg_id: &str) -> Self {
        Self {
            msg_id: msg_id.to_owned(),
            reason: ExemptionReason::DispatchedPayment,
        }
    }

    pub(crate) fn confirmed_while_blocked(
        msg_id: &str,
        payee: [u8; 32],
        request_hash: [u8; 32],
    ) -> Self {
        Self {
            msg_id: msg_id.to_owned(),
            reason: ExemptionReason::ConfirmedWhileBlocked {
                payee,
                request_hash,
            },
        }
    }
}

/// The deny decision for the recipient, as the app's own block, unblock and copy of the
/// deny list give it (Paykit spec 8.1, "How fresh the deny list is").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DenyDecision {
    Permits,
    Blocked,
    /// The copy is older than its refresh interval, never read, an own change is
    /// undecided, or a deny change or gap the client told isn't followed by a read yet: the
    /// send waits for a read of the lists.
    Unknown,
}

pub(crate) fn deny_decision(delivery: &DeliveryView<'_>) -> Result<DenyDecision> {
    let read = receive::delivery_lists_read(delivery)?;
    if !read.is_some_and(|at| receive::lists_read_is_fresh(at, delivery.now_ms()))
        || state::delivery_get::<u64>(delivery, key::LISTS_TOLD)?.is_some()
    {
        return Ok(DenyDecision::Unknown);
    }
    let Some(denied) = state::delivery_get::<Vec<[u8; 32]>>(delivery, key::DENIED)? else {
        return Ok(DenyDecision::Unknown);
    };
    let to = &delivery.message().to;
    if let Some(mark) = state::delivery_get::<state::OwnBlockMark>(delivery, &key::own_block(to))? {
        let kept = match mark.unblock_batch() {
            Some(batch) => matches!(
                delivery.kept_batch(batch)?,
                Some(KeptBatchStatus::Kept { .. })
            ),
            None => false,
        };
        return Ok(match mark.counts(kept) {
            Some(false) => DenyDecision::Permits,
            Some(true) => DenyDecision::Blocked,
            None => DenyDecision::Unknown,
        });
    }
    Ok(if denied.contains(to) {
        DenyDecision::Blocked
    } else {
        DenyDecision::Permits
    })
}

/// Whether an app holding `scopes` still sends a cancellation whose side it keeps as `kept`:
/// `paykit_pay` for the payer's, the selling scope of its sale for the payee's. One whose side
/// isn't kept, as one queued through the client directly, is sent only under a certificate
/// that sends it from either side (Paykit spec 3.3, 3.4).
pub(crate) fn sends_cancellation(kept: Option<&KeptSide>, scopes: &[String]) -> bool {
    use paykit_lib::kinds::Side;
    let (sides, label) = match kept {
        Some(kept) if kept.side == SideTag::Payer => (&[Side::Payer][..], None),
        Some(kept) => (&[Side::Payee][..], kept.label.as_deref()),
        None => (&[Side::Payer, Side::Payee][..], None),
    };
    label.map(Label::parse).transpose().is_ok_and(|label| {
        sides.iter().all(|side| {
            paykit_lib::kinds::may_send(
                Kind::PaymentRequestCancellation,
                *side,
                scopes,
                label.as_ref(),
            )
        })
    })
}

/// Whether a message of `kind` that the counterparty hold governs may go now. Every
/// delivery needs a certificate Paykit takes that still sends the kind, an exception
/// included: the exceptions bypass the send hold only (Paykit spec 3.1, 8.1, "Messages
/// already queued"). An app whose certificate doesn't read the lists can never decide that
/// the counterparty isn't blocked, so it holds every message the hold governs; the
/// exceptions still go, under a certificate that sends them, which reads the lists.
///
/// What ends a message held here:
/// - no held kind is sent past its window ([`held_past_window`]); a rejection's or a
///   payer's cancellation's outbox copy is then ended by the receive step, which tells the
///   host ([`Paykit::give_up_expired_stops`], Paykit spec 8.1). Both judge the window on
///   the service time verified, the device clock only while none is known;
/// - a re-send ends at the client's replay deadline, its first acceptance plus 30 days
///   (Dispatch spec 11);
/// - a request, period details, a list request, a subscription acceptance not confirmed
///   while blocked and a `resend_request` are never sent past the same window either: the
///   receive step ends the copy as it does a stop's, and tells the host when an activity
///   record holds the message ([`QueuedStop`]). Its record keeps its effect (Paykit spec
///   8.1): a subscription it accepted stays accepted, and its periods may still be paid,
///   each payment reported by its proof.
pub(crate) fn may_deliver(delivery: &DeliveryView<'_>, kind: Kind) -> Result<bool> {
    let cert = delivery.cert();
    if paykit_lib::kinds::check_sender_scopes(delivery.message(), cert.scopes()).is_err() {
        return Ok(false);
    }
    let message = delivery.message();
    // A cancellation goes only while the role of the side it was sent from still sends it,
    // before a re-send's rule or the payee's exception.
    let mut payee_cancellation = false;
    if kind == Kind::PaymentRequestCancellation {
        let kept = state::delivery_get::<KeptSide>(delivery, &key::side(&message.msg_id))?;
        if !sends_cancellation(kept.as_ref(), cert.scopes()) {
            return Ok(false);
        }
        payee_cancellation = kept.is_some_and(|kept| kept.side == SideTag::Payee);
    }
    let reads_lists = receive::reads_lists(cert.scopes());
    // Re-sending an answer requires `paykit_contacts` and a known deny copy that permits
    // the counterparty, what settles a payment included (Paykit spec 3.1, 8.1, 9).
    if delivery.resend() {
        return Ok(reads_lists && deny_decision(delivery)? == DenyDecision::Permits);
    }
    // The exceptions go as their owed delivery from the outbox or a kept batch: never a copy
    // reconstructed from shared records or signed plaintext, which the deny decision
    // judges (Paykit spec 8.1, "Messages already queued").
    let original = delivery.origin() == DeliveryOrigin::Original;
    match kind {
        // A proof and a receipt report a payment already made (Paykit spec 8.1).
        Kind::PaymentProof | Kind::PaymentReceipt if original => return Ok(true),
        // A cancelled request never goes, nor do its period details, whichever batch queues
        // them and whenever it settles (Paykit spec 8.1, "Cancelled before delivery").
        Kind::PaymentRequest | Kind::PaymentPeriodDetails => {
            let request = match kind {
                Kind::PaymentRequest => Some(delivery.hash()),
                _ => message.refs.first().copied(),
            };
            if let Some(request) = request {
                if state::delivery_get::<bool>(delivery, &key::cancelled_request(&request))?
                    .is_some()
                {
                    return Ok(false);
                }
            }
        }
        Kind::PaymentRequestCancellation if payee_cancellation && original => return Ok(true),
        Kind::PaymentRequestAcceptance => {
            let exemption = state::delivery_get::<SendExemption>(
                delivery,
                &key::send_exemption(&message.msg_id),
            )?;
            match exemption.map(|e| e.reason) {
                Some(ExemptionReason::DispatchedPayment) if original => return Ok(true),
                Some(ExemptionReason::ConfirmedWhileBlocked {
                    payee,
                    request_hash,
                }) if payee == message.to
                    && message.refs.as_slice() == [request_hash]
                    && delivery.origin() == DeliveryOrigin::Original =>
                {
                    return Ok(deny_decision(delivery)? != DenyDecision::Unknown);
                }
                _ => {}
            }
        }
        _ => {}
    }
    // A certificate that sends it holds `paykit_contacts` (Paykit spec 3.1, checked
    // above), so its deny decision is never taken without the lists. Its window is
    // judged for every held kind before this ([`held_past_window`]).
    Ok(deny_decision(delivery)? == DenyDecision::Permits)
}

/// The service time a Paykit delivery operation observed from a response it got, shared in
/// memory between [`Paykit`] and its protocol's delivery hook and never stored: the first
/// delivery, or a retry of it, of a message the counterparty hold governs goes only inside
/// such an operation, on the time it observed (Paykit spec 8.1, "Messages already queued").
/// A flush no Paykit operation started, by another protocol or through the client directly,
/// observed nothing, so such a message waits, kept, for the next one. A re-send needs no
/// observed time: the client's replay deadline ends it, and it goes, inside an operation or
/// not, only on a deny decision that permits it, which a deny change told makes unknown
/// until the lists are read again (Dispatch spec 11; Paykit spec 8.1, 9).
#[derive(Debug, Default)]
pub(crate) struct DeliveryClock {
    state: std::sync::Mutex<ClockState>,
    /// The last gap's deny list, while no change followed it ([`Paykit::take_learned_lists`]).
    gap: std::sync::Mutex<Option<Vec<[u8; 32]>>>,
    /// The first deliveries the hook holds back, in the order it was asked, while a step of the
    /// sends notes them ([`Paykit::peer_step`]).
    held_back: std::sync::Mutex<Option<Vec<String>>>,
}

#[derive(Debug, Default)]
struct ClockState {
    /// The operations begun so far, which names each.
    begun: u64,
    /// The operation under way, if any.
    current: Option<u64>,
    /// The operation that observed a service time, that time, and the device clock then.
    observed: Option<(u64, u64, u64)>,
    /// The operation whose read of the time or of the lists failed: it reads the time no
    /// more ([`Paykit::observe_for_delivery`]).
    failed: Option<u64>,
    /// The operation that read the lists, and the service time its answer verified.
    lists_read: Option<(u64, u64)>,
}

/// The time an operation observed with the device clock then, by which it ages, and whether
/// its read failed, so none of those that go on with it reads again.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CarriedTime {
    pub(crate) observed: Option<(u64, u64)>,
    pub(crate) failed: bool,
}

impl DeliveryClock {
    /// Begin an operation unless one is under way. Whether this call began it.
    fn begin(&self) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.current.is_some() {
            return false;
        }
        state.begun = state.begun.saturating_add(1);
        state.current = Some(state.begun);
        true
    }

    /// The operation under way, by its number.
    pub(crate) fn current(&self) -> Option<u64> {
        self.state.lock().ok().and_then(|state| state.current)
    }

    fn end(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.current = None;
            state.observed = None;
        }
    }

    /// Note that a read the current operation made failed: it reads the time no more, and
    /// what waits on it waits for the next operation (Paykit wire 4.1).
    pub(crate) fn read_failed(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.failed = state.current;
        }
    }

    /// Whether a read the current operation made failed.
    pub(crate) fn has_failed(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.current.is_some() && state.failed == state.current)
    }

    /// Note that the current operation read the lists, its answer verifying `at_ms`.
    pub(crate) fn lists_read(&self, at_ms: u64) {
        if let Ok(mut state) = self.state.lock() {
            state.lists_read = state.current.map(|op| (op, at_ms));
        }
    }

    /// The service time the current operation's read of the lists verified, if it read them.
    fn lists_read_at(&self) -> Option<u64> {
        let state = self.state.lock().ok()?;
        match (state.current, state.lists_read) {
            (Some(op), Some((read, at_ms))) if op == read => Some(at_ms),
            _ => None,
        }
    }

    /// Note from now on which first deliveries the hook holds back, or no more. Returns those
    /// noted until now.
    pub(crate) fn note_held_back(&self, notes: bool) -> Vec<String> {
        let held_back = self.held_back.lock();
        let earlier = held_back
            .ok()
            .and_then(|mut held| std::mem::replace(&mut *held, notes.then(Vec::new)));
        earlier.unwrap_or_default()
    }

    /// The hook holds back the first delivery of the message `msg_id`.
    pub(crate) fn held_back(&self, msg_id: &str) {
        if let Ok(mut held_back) = self.held_back.lock() {
            if let Some(noted) = held_back.as_mut() {
                noted.push(msg_id.to_owned());
            }
        }
    }

    /// Keep what the client last told of the deny list: a gap's list, or `None`.
    pub(crate) fn learned(&self, gap: Option<&Vec<[u8; 32]>>) {
        if let Ok(mut kept) = self.gap.lock() {
            *kept = gap.cloned();
        }
    }

    /// The gap's list kept, which this takes.
    fn take_gap(&self) -> Option<Vec<[u8; 32]>> {
        self.gap.lock().ok().and_then(|mut kept| kept.take())
    }

    /// Keep `at_ms`, a service time from a response, as the current operation's, at
    /// `now_ms` on the device clock.
    pub(crate) fn observe(&self, at_ms: u64, now_ms: u64) {
        let earlier = self.observed(now_ms);
        if let Ok(mut state) = self.state.lock() {
            if let Some(op) = state.current {
                let at_ms = earlier.map_or(at_ms, |earlier| earlier.max(at_ms));
                state.observed = Some((op, at_ms, now_ms));
            }
        }
    }

    /// What the current operation knows of the service time, for the sends it leaves to later
    /// ones ([`Paykit::peer_step`]).
    pub(crate) fn carried(&self) -> CarriedTime {
        let observed = self.state.lock().ok().and_then(|state| {
            let (op, at_ms, then) = state.observed?;
            (state.current == Some(op)).then_some((at_ms, then))
        });
        CarriedTime {
            observed,
            failed: self.has_failed(),
        }
    }

    /// Let the current operation go on with `time`, such as what an earlier one knew, and with
    /// nothing else it knows of the service time.
    pub(crate) fn carry(&self, time: CarriedTime) {
        if let Ok(mut state) = self.state.lock() {
            let op = state.current;
            state.observed = op
                .zip(time.observed)
                .map(|(op, (at_ms, then))| (op, at_ms, then));
            state.failed = op.filter(|_| time.failed);
        }
    }

    /// The service time the current operation observed, aged by the device time since, at
    /// `now_ms`, so a call that runs on, through retries or a slow payment, never sends past
    /// a window it crossed meanwhile; `None` outside an operation, or before it observed
    /// one, which holds every governed message.
    pub(crate) fn observed(&self, now_ms: u64) -> Option<u64> {
        let state = self.state.lock().ok()?;
        match (state.current, state.observed) {
            (Some(op), Some((seen, at_ms, then))) if op == seen => {
                Some(at_ms.saturating_add(now_ms.saturating_sub(then)))
            }
            _ => None,
        }
    }
}

/// A Paykit delivery operation under way ([`DeliveryClock`]); it ends when dropped, on every
/// path out of the call that began it. One begun inside another is the outer one's.
pub(crate) struct DeliveryOperation {
    protocol: std::sync::Arc<crate::protocol::PaykitProtocol>,
    began: bool,
}

impl Drop for DeliveryOperation {
    fn drop(&mut self) {
        if self.began {
            self.protocol.delivery.end();
        }
    }
}

/// Whether `delivery` is the first delivery, or a retry of it, of a message the
/// counterparty hold governs that is past its window: 30 days past its `created_at`, less
/// the clock tolerance, by the highest service time the app verified that its state holds
/// (written before every delivery Paykit starts), and by the device clock only while it
/// holds none, so neither a slow device clock sends late nor a fast one ends a message
/// early. Such a message is never sent, whatever its kind and its other rules (Paykit spec
/// 8.1, "Messages already queued"), a subscription acceptance the user confirmed while its
/// payee was blocked included. What still goes when first sent while sends are held keeps
/// the client's own deadline instead, as the hold doesn't govern it: a payment's proof, a
/// receipt, a payee's cancellation and the acceptance of a handed off payment, each as its
/// original delivery only, the user's `allowance_end`, a list's withdrawal and an own app's
/// `executor_notice`. A copy of one reconstructed from signed plaintext is governed, a proof
/// signed in place of a removed app's among them, which has that one's 30 days (Paykit spec
/// 7.3). A re-send keeps the client's replay deadline from its first acceptance (Dispatch spec
/// 11).
///
/// Not every window has this rule: the client judges one it queues again from signed
/// plaintext (`App::queue_stored`), which ends a held answer released from its record
/// ([`Paykit::queue_own_again`]), by the later of the device clock and the service time,
/// as `window_now` mirrors. Under a fast device clock such an answer can be given up while
/// a stop already queued still goes.
pub(crate) fn held_past_window(delivery: &DeliveryView<'_>, observed: Option<u64>) -> Result<bool> {
    if delivery.resend() {
        return Ok(false);
    }
    let message = delivery.message();
    // The payment reports and the payee's cancellation keep no window only as their owed
    // delivery, never as a reconstructed copy ([`may_deliver`]; Paykit spec 8.1).
    let original = delivery.origin() == DeliveryOrigin::Original;
    let goes = match paykit_lib::kinds::MessageKind::parse(&message.kind) {
        Ok(paykit_lib::kinds::MessageKind::Paykit(kind)) => match kind {
            Kind::ExecutorNotice => true,
            Kind::PaymentProof | Kind::PaymentReceipt => original,
            Kind::PaymentRequestCancellation => {
                original
                    && state::delivery_get::<KeptSide>(delivery, &key::side(&message.msg_id))?
                        .is_some_and(|kept| kept.side == SideTag::Payee)
            }
            Kind::PaymentRequestAcceptance => {
                original
                    && state::delivery_get::<SendExemption>(
                        delivery,
                        &key::send_exemption(&message.msg_id),
                    )?
                    .is_some_and(|e| e.reason == ExemptionReason::DispatchedPayment)
            }
            Kind::AllowanceEnd => crate::allowances::user_end(delivery)?,
            Kind::PrivatePaymentList => {
                paykit_lib::bodies::PrivatePaymentList::from_body(&message.body)
                    .is_ok_and(|list| list.payment_endpoints.is_empty())
            }
            _ => false,
        },
        _ => false,
    };
    if goes {
        return Ok(false);
    }
    // Governed, it goes only on a service time its delivery operation observed, never
    // below the one kept (Paykit spec 8.1).
    let Some(observed) = observed else {
        return Ok(true);
    };
    let kept = state::delivery_get::<u64>(delivery, key::SERVICE_TIME)?.unwrap_or(0);
    // A proof signed in place of a removed app's has that one's window (Paykit spec 7.3).
    let mut signed_ms = message.created_at_ms;
    if message.kind == Kind::PaymentProof.as_str() {
        let at = key::queued_stop(&message.msg_id);
        if let Some(entry) = state::delivery_get::<QueuedStop>(delivery, &at)? {
            signed_ms = signed_ms.min(entry.created_at_ms);
        }
    }
    Ok(past_replay_window(signed_ms, observed.max(kept)))
}

/// Whether a message signed at `created_at_ms` is past its 30 days, less the clock
/// tolerance, at `now_ms`: held until then, it is never sent (Paykit spec 8.1, "Blocked
/// counterparties", "Messages already queued").
pub(crate) fn past_replay_window(created_at_ms: u64, now_ms: u64) -> bool {
    now_ms
        > created_at_ms
            .saturating_sub(CLOCK_TOLERANCE_MS)
            .saturating_add(SENT_RETENTION_MS)
}

/// A held message this app queued, kept at `qs/<msg_id>` in the commit that queues it, for as
/// long as its outbox copy is owed: a rejection or payer's cancellation, a payment request,
/// period details, a list request, a subscription acceptance, a `resend_request` or a payment
/// proof in place of a removed app's. It holds what the receive step needs to end that copy
/// past its 30 days and tell the host, which the outbox doesn't show (Paykit spec 8.1,
/// "Messages already queued"): its counterparty, its request, its signed hash and time, and
/// the activity record that holds it, if any.
/// `given_up` is set before the client ends the copy, with whether the host is told; for a
/// `resend_request` only a backup carries, by its restore ([`QueuedStop::at_restore`]). The
/// entry stays, a backup and restore included, until neither the outbox nor an
/// unacknowledged report names its message and, once told, the host has acknowledged its
/// given-up notice and its activity record no longer holds the message, so a report a
/// restore carries is taken again as it was decided, and acknowledged (Paykit spec 9), an
/// in-place restore keeps that notice with it, and a later backup's restore takes the
/// message as told. `told` is set in the commit that takes the report, or that raises the
/// notice of a held answer the client won't queue, and restored with the entry, so a
/// report taken again, after a restore in place included, tells the host nothing twice
/// (Paykit spec 8.1). The `resend_request` to a newly added contact is `told` when it is
/// queued ([`QueuedStop::is_contact_ask`]).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueuedStop {
    pub(crate) msg_id: String,
    pub(crate) held: HeldKind,
    #[serde(with = "serde_b64")]
    pub(crate) to: [u8; 32],
    #[serde(with = "serde_b64_opt")]
    pub(crate) request_hash: Option<[u8; 32]>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) record: Option<HeldRecord>,
    #[serde(with = "serde_b64")]
    pub(crate) hash: [u8; 32],
    pub(crate) created_at_ms: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) given_up: Option<GivenUp>,
    pub(crate) told: bool,
}

/// The message whose first delivery `event` says ended, and whether no try of it can have
/// reached its recipient's Dispatch (Dispatch spec 11).
pub(crate) fn first_delivery_end(event: &AppEvent) -> Option<(&str, bool)> {
    match event {
        AppEvent::MessageUndelivered {
            msg_id,
            resend: false,
            ..
        } => Some((msg_id, true)),
        AppEvent::DeliveryUnknown { msg_id, .. } => Some((msg_id, false)),
        _ => None,
    }
}

/// The kind of held message a `qs/` entry keeps, which decides what its give-up tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HeldKind {
    /// A rejection or a payer's cancellation: a stop.
    Stop,
    /// A payment request.
    Request,
    /// Period details.
    PeriodDetails,
    /// A `private_payment_list_request`, which no activity record holds.
    ListRequest,
    /// A subscription acceptance that reports no payment.
    SubscriptionAcceptance,
    /// A `resend_request`, which no activity record holds and whose end the host is never
    /// told of (Paykit spec 9, "Deliveries of unknown outcome").
    ResendRequest,
    /// A payment proof signed in place of a removed app's, which no activity record holds: its
    /// entry's `created_at_ms` is that proof's (Paykit spec 7.3).
    ProofAnew,
}

/// The activity record a held message was recorded in, as kept: its side, natural key and
/// label (Paykit wire 5.1).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HeldRecord {
    pub(crate) side: SideTag,
    #[serde(with = "pubky_dispatch_core::enc::serde_b64_vec")]
    pub(crate) natural_key: Vec<u8>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) label: Option<String>,
}

impl HeldRecord {
    pub(crate) fn of(target: &ActivityTarget) -> Self {
        Self {
            side: target.side,
            natural_key: target.natural_key.clone(),
            label: target.label().map(|label| label.as_str().to_owned()),
        }
    }

    /// The record's target; a label that doesn't parse is a corrupt store.
    fn target(&self) -> Result<ActivityTarget> {
        let label = self
            .label
            .as_deref()
            .map(paykit_lib::scopes::Label::parse)
            .transpose()
            .map_err(|_| crate::error::PaykitError::corrupt())?;
        // A held message was recorded in its record: the target opens none, so it carries no
        // settlement.
        Ok(ActivityTarget {
            side: self.side,
            natural_key: self.natural_key.clone(),
            label,
            settlement: None,
        })
    }
}

/// An optional 32-byte value as base64url, or null.
mod serde_b64_opt {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<[u8; 32]>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => serializer.serialize_some(&pubky_dispatch_core::enc::b64(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Option<[u8; 32]>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| {
                pubky_dispatch_core::enc::unb64_array::<32>(&text).map_err(serde::de::Error::custom)
            })
            .transpose()
    }
}

/// How a held message's outbox copy past its window is ended, by what its activity record
/// says of it ([`crate::hold::AnswerRecord`], Paykit spec 8.1, "Undelivered messages").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GivenUp {
    /// The record holds it, or, for a stop, lost it with a write: the host is told.
    Told,
    /// No record holds it, it is gone, or another stop covers it: nothing is told of it
    /// as given up, though a possible delivery still is.
    Silent,
}

/// Mark the request of the payee record `activity` as cancelled once the record holds a
/// cancellation, in the client's commit that takes the record (Paykit spec 8.1, "Cancelled
/// before delivery"): this app's own cancellation, a kept batch of it settled later, or
/// another own app's read from the Dispatch. The mark is written whatever this app owes of
/// the request, since a batch it keeps can still queue a message; the receive step deletes
/// it once nothing can ([`Paykit::give_up_expired_stops`]). A signed cancellation stands
/// whatever else the record's views show, so a divergent one counts.
pub(crate) fn observe_cancelled(
    observation: &RecordObservation<'_>,
    activity: &ActivityRecord,
    label: Option<&Label>,
    cx: &ReceiveContext<'_>,
) -> std::result::Result<Option<LocalWrite>, StoreFailure> {
    let (Some(request), Some(_)) = (&activity.request, &activity.cancellation) else {
        return Ok(None);
    };
    let hash = request.hash();
    let target = ActivityTarget::payee(natural_key::request_record(&cx.identity(), &hash), label);
    if cx.record_key(&target.record_target()).ok() != Some(observation.record.key) {
        return Ok(None);
    }
    state::local_put(&key::cancelled_request(&hash), &true)
        .map(Some)
        .map_err(crate::protocol::view_failure)
}

impl QueuedStop {
    /// How far its end has gone: undecided, decided, then told.
    pub(crate) fn progress(&self) -> (bool, bool) {
        (self.given_up.is_some(), self.told)
    }

    /// Whether this names a `resend_request` whose delivery is still owed, unless it ended
    /// since the last receive.
    pub(crate) fn owes_an_ask(&self) -> bool {
        self.held == HeldKind::ResendRequest && self.given_up.is_none()
    }

    /// The entry of a message only a backup carries, as its restore keeps it: a
    /// `resend_request` is given up, so its copy is taken out of the restored outbox, and what
    /// it asked for is asked anew (Paykit spec 7.2, "What a restore loses").
    pub(crate) fn at_restore(mut self) -> Self {
        if self.held == HeldKind::ResendRequest {
            self.given_up = Some(GivenUp::Silent);
        }
        self
    }

    /// The request of this identity's the message belongs to: the message is given up once
    /// that request is cancelled ([`observe_cancelled`]). `None` for a message about a
    /// counterparty's request or none.
    fn own_request(&self) -> Option<[u8; 32]> {
        self.record
            .as_ref()
            .filter(|record| record.side == SideTag::Payee)
            .and(self.request_hash)
    }

    /// The entry of `signed`, a held message of `held` just signed, about the request
    /// `request_hash` and recorded in `record`, if any.
    pub(crate) fn signed(
        signed: &pubky_dispatch_client::app::SignedMessage,
        held: HeldKind,
        request_hash: Option<[u8; 32]>,
        record: Option<&ActivityTarget>,
    ) -> Result<Self> {
        let message = pubky_dispatch_core::message::Message::parse(
            signed.plaintext().json(),
            paykit_lib::kinds::OPAQUE_MEMBERS,
        )?;
        Ok(Self {
            msg_id: message.msg_id,
            held,
            to: message.to,
            request_hash,
            record: record.map(HeldRecord::of),
            hash: signed.hash(),
            created_at_ms: message.created_at_ms,
            given_up: None,
            told: false,
        })
    }

    /// Put in `tx` the entry of `signed`, a `resend_request` just signed, in the commit that
    /// queues it: held past its window it is never sent (Paykit spec 8.1), and the entry tells
    /// the client's report of its end as one the host isn't shown.
    pub(crate) fn put_resend_request(
        tx: &mut Tx,
        signed: &pubky_dispatch_client::app::SignedMessage,
    ) -> Result<()> {
        let stop = Self::signed(signed, HeldKind::ResendRequest, None, None)?;
        tx.put(&key::queued_stop(&stop.msg_id), &stop)?;
        Ok(())
    }

    /// The entry of `stored`, a payment proof signed in place of a removed app's, which was
    /// signed at `first_ms` (Paykit spec 7.3).
    pub(crate) fn proof_anew(stored: &paykit_lib::records::StoredMessage, first_ms: u64) -> Self {
        let message = stored.message();
        Self {
            msg_id: message.msg_id.clone(),
            held: HeldKind::ProofAnew,
            to: message.to,
            request_hash: None,
            record: None,
            hash: stored.hash(),
            created_at_ms: first_ms,
            given_up: None,
            told: false,
        }
    }

    /// Put in `tx` the entry of `signed`, the `resend_request` to a newly added contact, in the
    /// commit that queues it: `told` from the start, which tells it from any other
    /// ([`QueuedStop::is_contact_ask`]; Paykit spec 9, "A newly added contact").
    pub(crate) fn put_contact_ask(
        tx: &mut Tx,
        signed: &pubky_dispatch_client::app::SignedMessage,
    ) -> Result<()> {
        let mut stop = Self::signed(signed, HeldKind::ResendRequest, None, None)?;
        stop.told = true;
        tx.put(&key::queued_stop(&stop.msg_id), &stop)?;
        Ok(())
    }

    /// Whether this is the `resend_request` to a newly added contact: any other is `told` only
    /// once it was given up.
    pub(crate) fn is_contact_ask(&self) -> bool {
        self.held == HeldKind::ResendRequest && self.told && self.given_up.is_none()
    }

    /// The entry of `answer`, a held answer given up with no copy ever queued: its hash and
    /// time name no copy, so no outbox copy is ever taken for it.
    pub(crate) fn never_queued(answer: &crate::hold::HeldAnswer) -> Self {
        Self {
            msg_id: answer.msg_id.clone(),
            held: HeldKind::Stop,
            to: answer.payee,
            request_hash: Some(answer.request_hash),
            record: None,
            hash: [0; 32],
            created_at_ms: 0,
            given_up: None,
            told: false,
        }
    }

    /// The entry of `stored`, a stop answering the request `request_hash`, queued again
    /// from the payer's request record.
    pub(crate) fn stored(
        stored: &paykit_lib::records::StoredMessage,
        request_hash: [u8; 32],
    ) -> Self {
        let message = stored.message();
        let record = ActivityTarget::payer(paykit_lib::derive::natural_key::request_record(
            &message.to,
            &request_hash,
        ));
        Self {
            msg_id: message.msg_id.clone(),
            held: HeldKind::Stop,
            to: message.to,
            request_hash: Some(request_hash),
            record: Some(HeldRecord::of(&record)),
            hash: stored.hash(),
            created_at_ms: message.created_at_ms,
            given_up: None,
            told: false,
        }
    }
}

impl Paykit {
    /// Keep the highest service time the app verified where the delivery hook reads it
    /// (`sv`), so a held message's window is judged by it ([`held_past_window`]). It only
    /// goes up.
    pub(crate) async fn note_service_time(&mut self) -> Result<()> {
        let mut tx = Tx::default();
        self.put_service_time(&mut tx).await?;
        self.local_commit(tx).await
    }

    /// Put in `tx` the highest service time verified as `sv`, when it is higher than the one
    /// kept: the one writer of `sv`.
    pub(crate) async fn put_service_time(&self, tx: &mut Tx) -> Result<()> {
        let Some(at) = self.service_time() else {
            return Ok(());
        };
        if self
            .local_get::<u64>(key::SERVICE_TIME)
            .await?
            .is_some_and(|kept| kept >= at)
        {
            return Ok(());
        }
        tx.put(key::SERVICE_TIME, &at)?;
        Ok(())
    }

    /// Begin a delivery operation, unless one is under way ([`DeliveryClock`]).
    pub(crate) fn delivery_operation(&self) -> DeliveryOperation {
        DeliveryOperation {
            protocol: std::sync::Arc::clone(&self.protocol),
            began: self.protocol.delivery.begin(),
        }
    }

    /// The client's owed deliveries of Paykit's kinds, with the protocol's verdict on each as
    /// a delivery operation that observed the highest service time verified gives it, with
    /// no read: test builds only.
    ///
    /// # Errors
    ///
    /// The client's errors, as for `App::queued_messages`.
    #[cfg(feature = "test-support")]
    pub async fn queued_in_delivery(
        &self,
    ) -> std::result::Result<Vec<QueuedMessage>, pubky_dispatch_client::app::AppError> {
        let _delivery = self.delivery_operation();
        self.observe_service_time();
        self.app.queued_messages(crate::protocol::BACKUP_NAME).await
    }

    /// Try every queued message once, as [`Paykit::flush`] has it done, but without the steps
    /// before it and before this returns: test builds only.
    ///
    /// # Errors
    ///
    /// The client's errors, and Paykit's own from recording what a carried list owes before
    /// the flush.
    #[cfg(feature = "test-support")]
    pub async fn flush_outbox_in_delivery(&mut self) -> crate::Result<()> {
        self.send_outbox().await?;
        self.send_now().await
    }

    /// Keep the highest service time verified, which a response just brought, as the current
    /// delivery operation's.
    pub(crate) fn observe_service_time(&self) {
        if let Some(at) = self.service_time() {
            self.protocol.delivery.observe(at, self.now());
        }
    }

    /// Make the current delivery operation observe a service time for a message the hook held
    /// back, when it hasn't yet: one read of the lists, which a response answers (Paykit spec
    /// 8.1). Whether it did, so that such a message may go now. After a read that fails, or one
    /// that leaves the copy of the lists not to go by, the operation makes no other: what still
    /// waits then waits for the next operation.
    pub(crate) async fn observe_for_delivery(&mut self) -> Result<bool> {
        if self.protocol.delivery.has_failed() || !receive::reads_lists(self.app.cert().scopes()) {
            return Ok(false);
        }
        // An own unblock that settled with the batches just sent holds its messages back too.
        self.lists_due_after_unblocks().await?;
        // A time observed spares the read only while the copy of the lists is fresh: a due
        // copy is read before a governed send all the same (Paykit spec 8.1).
        let fresh = self
            .lists_read_at()
            .await?
            .is_some_and(|at| receive::lists_read_is_fresh(at, self.now()));
        if self.protocol.delivery.observed(self.now()).is_some() && fresh {
            return Ok(false);
        }
        // The lists read is the cheap authenticated read: its answer is observed whatever
        // becomes of the copy it carries, which a kept floor write leaves as it is.
        let now = self.now();
        // The copy carries the deny entries a provider loss's list upload still owes, as every
        // read of it does (`Paykit::read_lists`).
        match self.read_lists().await? {
            Ok(lists) => {
                self.observe_service_time();
                if !Box::pin(self.floor_write_is_kept()).await? {
                    match Box::pin(self.record_lists(lists, now)).await {
                        Ok(_) => {}
                        // A store failure or an alarm is the call's, one a kept batch carries
                        // included, as the raise's write can leave it.
                        Err(PaykitError::Client(error))
                            if matches!(
                                error.unkept(),
                                AppError::Alarm(_) | AppError::Store(_)
                            ) =>
                        {
                            return Err(error.into())
                        }
                        // Any other failure, such as an unreadable floor or a refusal,
                        // leaves the lists' read time as it was, so a governed message
                        // waits on the deny decision as before (Paykit spec 8.1). The
                        // receive step's own read reports it.
                        Err(_) => {}
                    }
                }
            }
            Err(error) if crate::receive::lists_not_kept(&error) => {
                self.lists_read_not_kept().await?;
            }
            Err(error @ (AppError::Alarm(_) | AppError::Store(_))) => return Err(error.into()),
            // A read that fails observes nothing, and leaves the copy of the lists not
            // known, as any failed read of them does (Paykit wire 4.1).
            Err(_) => {
                self.protocol.delivery.read_failed();
                self.local_delete(key::LISTS_READ).await?;
                return Ok(false);
            }
        }
        // Not every read leaves a copy to go by: not one whose lists a kept floor write leaves out,
        // nor one before a provider loss's list step. Another read brings no more.
        let fresh = self
            .lists_read_at()
            .await?
            .is_some_and(|at| receive::lists_read_is_fresh(at, self.now()));
        if !fresh || self.local_get::<u64>(key::LISTS_TOLD).await?.is_some() {
            self.protocol.delivery.read_failed();
        }
        Ok(true)
    }

    /// Take a deny change or gap the client told (`lt`), after the read of the feed that
    /// told it: a gap whose list is the copy's, as this app's own reads of the lists owe one,
    /// or changes no later than the service time a read of the lists in this call verified,
    /// leave the copy as it is; anything else, a restart included, reads the lists again,
    /// so the change takes effect before the sends that follow (Paykit spec 8.1, "Messages
    /// already queued"). A read that fails leaves the copy not known, as any does; one whose
    /// floor raise isn't answered leaves the raise owed (Paykit wire 5.6): neither ends the
    /// receive, only a store failure or an alarm does.
    pub(crate) async fn take_learned_lists(&mut self) -> Result<()> {
        let gap = self.protocol.delivery.take_gap();
        let Some(told) = self.local_get::<u64>(key::LISTS_TOLD).await? else {
            return Ok(());
        };
        // Changes before a read this call already made are in the copy it took: that read
        // isn't made again, nor the raise it left owed tried twice in one call (Paykit wire
        // 5.6, Raising). One at the read's own time may not be, so it is read again.
        if self
            .protocol
            .delivery
            .lists_read_at()
            .is_some_and(|read| told < read)
        {
            return self.local_delete(key::LISTS_TOLD).await;
        }
        if let Some(list) = gap {
            let mut list = self.judged_deny(list).await?.0;
            list.sort_unstable();
            list.dedup();
            if self.local_get::<Vec<[u8; 32]>>(key::DENIED).await? == Some(list) {
                return self.local_delete(key::LISTS_TOLD).await;
            }
        }
        // A read this call made that failed is not tried again in it (Paykit wire 4.1).
        if self.protocol.delivery.has_failed() {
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

    /// End the outbox copies of this app's held messages ([`QueuedStop`]) that are past 30
    /// days from their `created_at`, less the clock tolerance, by the service time
    /// verified, or the device clock while none is: such a message is never sent, and a
    /// client original carries no deadline of its own (Paykit spec 8.1, "Messages already
    /// queued"). As for an answer held in its record ([`Paykit::queue_own_again`]), it is
    /// decided at the first receive past that time at which the copy of the deny list is
    /// known and doesn't hold the counterparty, with the records listed and no scope key
    /// awaited ("Blocked counterparties"), on what its activity record says of it
    /// ([`Paykit::record_outcome`]): nothing is decided while the record doesn't read or is
    /// paused as divergent. The host is told it was given up when the record holds it, or,
    /// for a stop, lost it with a write, so the user may answer again; not when the record is
    /// gone, another stop covers it or no record holds its kind, such as a list request,
    /// since that notice requires a record that holds the message ("Undelivered
    /// messages"). A possible delivery is always told. Each is ended through the client's
    /// withdrawal, which reports it undelivered when no try of it can have reached the
    /// payee's Dispatch, and unknown otherwise; that report is taken at once, the host told
    /// in the commit that takes it ([`crate::NoticeKind::MessageGivenUp`] or
    /// [`crate::NoticeKind::PossiblyDelivered`]). An entry whose copy the outbox no longer
    /// holds, delivered, refused or ended otherwise, goes, and so does an acceptance's
    /// exemption once the outbox no longer holds the acceptance. A copy of a cancelled
    /// request or of its period details is ended whatever its age
    /// ([`Paykit::end_untold`]), and the request's mark goes once no entry names it and
    /// no kept batch holds a message it stops: a batch writes the entry of the message it
    /// queues only when it settles.
    pub(crate) async fn give_up_expired_stops(&mut self) -> Result<()> {
        let kept = self.local_scan::<QueuedStop>(key::QUEUED_STOPS).await?;
        let exemptions = self
            .local_scan::<SendExemption>(key::SEND_EXEMPTIONS)
            .await?;
        let cancelled = self.local_scan::<bool>(key::CANCELLED_REQUESTS).await?;
        if kept.is_empty() && exemptions.is_empty() && cancelled.is_empty() {
            return Ok(());
        }
        let queued: BTreeMap<String, QueuedMessage> = self
            .app
            .queued_messages(crate::protocol::BACKUP_NAME)
            .await?
            .into_iter()
            .filter(|queued| !queued.resend)
            .map(|queued| (queued.msg_id.clone(), queued))
            .collect();
        // The window's clock, as the delivery hook judges it ([`held_past_window`]).
        let now = self.service_time().unwrap_or_else(|| self.now());
        let mut reported: Option<std::collections::BTreeSet<String>> = None;
        let mut gone = Tx::default();
        // An exemption covers its acceptance's first delivery and the retries of it only:
        // once the outbox holds neither, it goes, so the state doesn't grow with each
        // payment (Paykit spec 8.1, "Messages already queued").
        for (_, exemption) in exemptions {
            if !queued.contains_key(&exemption.msg_id) {
                gone.delete(&key::send_exemption(&exemption.msg_id));
            }
        }
        // The marks of cancelled requests: each goes once no entry names its request and no
        // kept batch holds a request or period details, whose entry it writes only when it
        // settles.
        let marked: std::collections::BTreeSet<String> = cancelled
            .into_iter()
            .map(|(request, _)| format!("{}{request}", key::CANCELLED_REQUESTS))
            .collect();
        let named = kept
            .iter()
            .filter_map(|(_, stop)| stop.own_request())
            .map(|request| key::cancelled_request(&request))
            .collect();
        let unsettled = queued.values().any(|copy| {
            copy.kept_batch.is_some()
                && [Kind::PaymentRequest, Kind::PaymentPeriodDetails]
                    .iter()
                    .any(|kind| copy.kind == kind.as_str())
        });
        if !unsettled {
            for mark in marked.difference(&named) {
                gone.delete(mark);
            }
        }
        let mut expired = Vec::new();
        let mut ended = Vec::new();
        let mut asks = Vec::new();
        for (_, stop) in kept {
            let at = key::queued_stop(&stop.msg_id);
            let cancelled = stop
                .own_request()
                .is_some_and(|request| marked.contains(&key::cancelled_request(&request)));
            let owed = queued
                .get(&stop.msg_id)
                .is_some_and(|copy| copy.hash == stop.hash && copy.to == stop.to);
            if !owed {
                // One told keeps its entry while the host hasn't acknowledged its notice,
                // so an in-place restore keeps that notice with it (Paykit spec 8.1,
                // "Undelivered messages").
                if stop.told
                    && self
                        .local_get::<KeptNotice>(&key::message_notice(&stop.to, &stop.msg_id))
                        .await?
                        .is_some()
                {
                    continue;
                }
                // One given up keeps its entry while a report of its end isn't
                // acknowledged, which is taken, or taken again after a restore, as it was
                // decided; a `resend_request` or a proof in place of a removed app's whoever
                // ended it, since the entry is what says that the host isn't told.
                if stop.given_up.is_some()
                    || cancelled
                    || matches!(stop.held, HeldKind::ResendRequest | HeldKind::ProofAnew)
                {
                    if reported.is_none() {
                        reported = Some(self.reported_ends().await?);
                    }
                    if reported
                        .as_ref()
                        .is_some_and(|ids| ids.contains(&stop.msg_id))
                    {
                        continue;
                    }
                }
                // A cancellation never sent keeps its entry as long as the client keeps what
                // became of one sent, so a restore from a backup taken meanwhile raises no
                // notice that it may have been delivered; and past that, until such a
                // restore has looked at its records.
                if cancelled
                    && stop.held == HeldKind::Stop
                    && (!past_replay_window(stop.created_at_ms, now)
                        || self.local_holds(key::OWN_RESEND_OWED).await?)
                {
                    continue;
                }
                // One told keeps its entry while its record may hold the message, so a
                // backup taken later carries the decision and its restore takes the message
                // as told, not as possibly delivered (Paykit spec 8.1, 9).
                if stop.told {
                    let may_hold = match &stop.record {
                        Some(record) => matches!(
                            Box::pin(self.record_outcome(&record.target()?, &stop.msg_id)).await?,
                            AnswerRecord::Holds | AnswerRecord::Undecided
                        ),
                        None => false,
                    };
                    if may_hold {
                        continue;
                    }
                }
                gone.delete(&at);
                continue;
            }
            if cancelled {
                ended.push(stop);
                continue;
            }
            // One an earlier load queued, or this one couldn't withdraw, never goes.
            if stop.is_contact_ask() {
                if !self.has_contact_ask(&stop.msg_id) {
                    asks.push(stop);
                }
                continue;
            }
            // A copy a restore holds is the restore's to end (`restore_held.rs`), on verified
            // service time: this step judges on the device clock when none is verified, so
            // it could end a held stop early, with none of the restore's notices.
            let restore_held = queued
                .get(&stop.msg_id)
                .is_some_and(|copy| copy.restore_held);
            if !restore_held
                && past_replay_window(stop.created_at_ms, now)
                && !self.delivery_held(&stop.to).await?
            {
                expired.push(stop);
            }
        }
        self.local_commit(gone).await?;
        for stop in ended {
            self.end_untold(&stop).await?;
        }
        for ask in asks {
            self.withdraw_contact_ask(&ask.msg_id).await?;
        }
        for mut stop in expired {
            let at = key::queued_stop(&stop.msg_id);
            let outcome = match &stop.record {
                Some(record) => {
                    Some(Box::pin(self.record_outcome(&record.target()?, &stop.msg_id)).await?)
                }
                None => None,
            };
            stop.given_up = match (stop.held, outcome) {
                // Nothing is decided, and no decision left by an end that didn't happen
                // applies to a report the host causes meanwhile. One told keeps its
                // decision: its notice is out, and a report of its end is still taken by it.
                (_, Some(AnswerRecord::Undecided)) => {
                    if !stop.told && stop.given_up.take().is_some() {
                        self.local_put(&at, &stop).await?;
                    }
                    continue;
                }
                (_, Some(AnswerRecord::Holds)) | (HeldKind::Stop, Some(AnswerRecord::Lacks)) => {
                    Some(GivenUp::Told)
                }
                _ => Some(GivenUp::Silent),
            };
            self.local_put(&at, &stop).await?;
            if self
                .app
                .withdraw_message(crate::protocol::BACKUP_NAME, &stop.msg_id)
                .await?
            {
                self.take_delivery_duty(&stop.msg_id).await?;
            } else {
                self.local_delete(&at).await?;
            }
        }
        Ok(())
    }

    /// Take the `resend_request`s only a backup carried out of the restored outbox, `queued` as
    /// it lists it, with nothing told to the host: a mark one was made for asks anew (Paykit
    /// spec 7.2, "What a restore loses").
    pub(crate) async fn end_restored_asks(&mut self, queued: &[QueuedMessage]) -> Result<()> {
        for copy in queued
            .iter()
            .filter(|copy| copy.kind == Kind::ResendRequest.as_str())
        {
            let stop = self
                .local_get::<QueuedStop>(&key::queued_stop(&copy.msg_id))
                .await?;
            if let Some(stop) = stop.filter(|stop| stop.given_up.is_some()) {
                self.end_untold(&stop).await?;
            }
        }
        Ok(())
    }

    /// End what this app still owes of the cancelled request `request_hash`
    /// ([`Paykit::end_untold`]), as the next receive would.
    pub(crate) async fn end_cancelled_request(&mut self, request_hash: &[u8; 32]) -> Result<()> {
        for (_, stop) in self.local_scan::<QueuedStop>(key::QUEUED_STOPS).await? {
            if stop.own_request().as_ref() == Some(request_hash)
                && self.given_up_with_request(&stop).await?
            {
                self.end_untold(&stop).await?;
            }
        }
        Ok(())
    }

    /// The keys of the activity records whose message this app still has to send, or to tell the
    /// host that it never went. One told waits for its record itself
    /// ([`Paykit::give_up_expired_stops`]), so it isn't counted.
    pub(crate) async fn records_with_unsent_messages(&self) -> Result<BTreeSet<[u8; 32]>> {
        let mut records = BTreeSet::new();
        for (_, stop) in self.local_scan::<QueuedStop>(key::QUEUED_STOPS).await? {
            if let Some(record) = stop.record.as_ref().filter(|_| !stop.told) {
                records.insert(self.activity_key(&record.target()?)?);
            }
        }
        Ok(records)
    }

    /// Whether the message of `stop` is given up with its request, which is cancelled
    /// ([`observe_cancelled`]).
    pub(crate) async fn given_up_with_request(&self, stop: &QueuedStop) -> Result<bool> {
        let Some(request) = stop.own_request() else {
            return Ok(false);
        };
        Ok(self
            .local_get::<bool>(&key::cancelled_request(&request))
            .await?
            .is_some())
    }

    /// End the outbox copy of `stop`, given up with its request
    /// ([`Paykit::given_up_with_request`]) or by a restore ([`QueuedStop::at_restore`]), with
    /// nothing told to the host; the next receive
    /// acknowledges the client's report. When that shows that no try of the request can have
    /// reached the payer's Dispatch, this app's own cancellation of it has nothing to stop
    /// and, while it is still owed, is ended as well. A crash before that leaves the
    /// cancellation to go, which a payer without the request keeps.
    async fn end_untold(&mut self, stop: &QueuedStop) -> Result<()> {
        if !self
            .app
            .withdraw_message(crate::protocol::BACKUP_NAME, &stop.msg_id)
            .await?
        {
            return Ok(());
        }
        let undelivered = self.take_delivery_duty(&stop.msg_id).await? == Some(true);
        if !undelivered || stop.held != HeldKind::Request {
            return Ok(());
        }
        let (Some(record), Some(request_hash)) = (&stop.record, stop.request_hash) else {
            return Ok(());
        };
        let held = self.held_activity(&record.target()?).await?;
        // Another own app's, and a payer's, whose `msg_id` it chose, isn't in this outbox.
        let own = |stored: &paykit_lib::records::StoredMessage| {
            crate::hold::own_signed(stored, &self.identity(), &self.app_id())
        };
        let Some(cancellation) = held.and_then(|held| held.cancellation).filter(own) else {
            return Ok(());
        };
        let msg_id = &cancellation.message().msg_id;
        if !matches!(
            self.app.delivery(msg_id).await?,
            Some(Delivery::Queued { .. } | Delivery::Kept { .. })
        ) {
            return Ok(());
        }
        let entry = QueuedStop {
            record: stop.record.clone(),
            ..QueuedStop::stored(&cancellation, request_hash)
        };
        self.local_put(&key::queued_stop(msg_id), &entry).await?;
        if self
            .app
            .withdraw_message(crate::protocol::BACKUP_NAME, msg_id)
            .await?
        {
            self.take_delivery_duty(msg_id).await?;
        }
        Ok(())
    }

    /// Whether `event` is the end of a delivery the host is never told of: one given up with
    /// its request, unless the host was told of it before the cancellation (Paykit spec 8.1,
    /// "Cancelled before delivery"), a `resend_request`, which changes no request, record or
    /// claim whether it arrived or not (Paykit spec 9, "Deliveries of unknown outcome"), and a
    /// proof in place of a removed app's, whose payment the record shows (Paykit spec 7.3).
    pub(crate) async fn ended_untold(&self, event: &AppEvent) -> Result<bool> {
        let Some((msg_id, _)) = first_delivery_end(event) else {
            return Ok(false);
        };
        match self
            .local_get::<QueuedStop>(&key::queued_stop(msg_id))
            .await?
        {
            Some(stop) if matches!(stop.held, HeldKind::ResendRequest | HeldKind::ProofAnew) => {
                Ok(true)
            }
            Some(stop) if !stop.told => self.given_up_with_request(&stop).await,
            _ => Ok(false),
        }
    }

    /// The events of `events` the host is shown: all but the ends of deliveries it is never
    /// told of ([`Paykit::ended_untold`]), as taken, or as they will be, and the acceptances of
    /// asks to new contacts.
    pub(crate) async fn shown_events(&self, events: Vec<AppEvent>) -> Result<Vec<AppEvent>> {
        let mut shown = Vec::with_capacity(events.len());
        for event in events {
            if let AppEvent::MessageAccepted { msg_id, .. } = &event {
                // Its entry stands until a later step of the receive that reports this.
                let at = key::queued_stop(msg_id);
                let stop = self.local_get::<QueuedStop>(&at).await?;
                if stop.is_some_and(|stop| stop.is_contact_ask()) {
                    continue;
                }
            }
            let show = match (first_delivery_end(&event), event.id()) {
                (Some(_), Some(id)) => match self.local_get(&key::taken(&id)).await? {
                    // Also once Paykit acknowledged it, when it has no owner any more.
                    Some(show) => show,
                    None if self.app.event_is_for(&event, crate::protocol::BACKUP_NAME) => {
                        !self.ended_untold(&event).await?
                    }
                    None => true,
                },
                _ => true,
            };
            if show {
                shown.push(event);
            }
        }
        Ok(shown)
    }

    /// The messages Paykit owns whose end a report the host hasn't acknowledged names.
    async fn reported_ends(&mut self) -> Result<std::collections::BTreeSet<String>> {
        Ok(self
            .app
            .pending_duty_events()
            .await?
            .into_iter()
            .filter(|duty| {
                duty.owners
                    .iter()
                    .any(|owner| owner == crate::protocol::BACKUP_NAME)
            })
            .filter_map(|duty| match duty.event {
                AppEvent::MessageUndelivered { msg_id, .. }
                | AppEvent::DeliveryUnknown { msg_id, .. } => Some(msg_id),
                _ => None,
            })
            .collect())
    }

    /// Take, in `tx`, the client's report that the outbox copy of a stop ended past its 30
    /// days ([`Paykit::give_up_expired_stops`]): the host is told it was given up when no
    /// try of it can have reached the payee's Dispatch, unless its record left nothing to tell
    /// of, and always that it may have been delivered otherwise. Whether `event` is such a
    /// report: one about a stop the receive step didn't give up stays for the host.
    pub(crate) async fn take_expired_stop(&self, tx: &mut Tx, event: &AppEvent) -> Result<bool> {
        let Some((msg_id, undelivered)) = first_delivery_end(event) else {
            return Ok(false);
        };
        let at = key::queued_stop(msg_id);
        let Some((mut stop, given_up)) = self
            .local_get::<QueuedStop>(&at)
            .await?
            .and_then(|stop| stop.given_up.map(|given_up| (stop, given_up)))
        else {
            return Ok(false);
        };
        // Told once: a report taken again tells nothing more.
        if stop.told {
            return Ok(true);
        }
        stop.told = true;
        tx.put(&at, &stop)?;
        // Only a stop never delivered goes untold once its record is gone or covered: one
        // that may have been delivered is always told, with or without a record (Paykit spec
        // 8.1, "Undelivered messages"; 9).
        if undelivered && given_up == GivenUp::Silent {
            return Ok(true);
        }
        let now = self.service_time().unwrap_or(0);
        let origin = match stop.held {
            HeldKind::Stop => GivenUpOrigin::HeldAnswer,
            _ => GivenUpOrigin::HeldSend,
        };
        let (notice_key, notice) = if undelivered {
            (
                key::message_notice(&stop.to, &stop.msg_id),
                KeptNotice::given_up(
                    stop.to,
                    &stop.msg_id,
                    stop.request_hash,
                    now,
                    GivenUpFrom::Origin(origin),
                ),
            )
        } else {
            (
                key::restored_delivery(&stop.to, &stop.msg_id, &stop.hash),
                KeptNotice::delivery_unknown(&stop.to, &stop.msg_id, &stop.hash, now),
            )
        };
        if self.kept_notice(&notice_key).await?.is_none() {
            tx.put(&notice_key, &notice)?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_send_exemption_current_structure() {
        let confirmed = SendExemption::confirmed_while_blocked(
            "123e4567-e89b-42d3-a456-426614174000",
            [1; 32],
            [2; 32],
        );
        for value in [
            SendExemption::handed_off("123e4567-e89b-42d3-a456-426614174000"),
            confirmed,
        ] {
            let json = serde_json::to_value(&value).unwrap();
            assert_eq!(
                serde_json::from_value::<SendExemption>(json.clone()).unwrap(),
                value
            );
            let mut extra = json.clone();
            extra
                .as_object_mut()
                .unwrap()
                .insert("extra".into(), serde_json::json!(1));
            assert!(serde_json::from_value::<SendExemption>(extra).is_err());
        }
    }

    #[test]
    fn test_send_holds_queued_stop_names_its_decision() {
        let stop = QueuedStop {
            msg_id: "123e4567-e89b-42d3-a456-426614174000".into(),
            held: HeldKind::PeriodDetails,
            to: [1; 32],
            request_hash: Some([2; 32]),
            record: Some(HeldRecord {
                side: SideTag::Payee,
                natural_key: vec![5; 3],
                label: Some("shop1".into()),
            }),
            hash: [3; 32],
            created_at_ms: 4,
            given_up: Some(GivenUp::Silent),
            told: true,
        };
        let json = serde_json::to_value(&stop).unwrap();
        assert_eq!(
            serde_json::from_value::<QueuedStop>(json.clone()).unwrap(),
            stop
        );
        // A decision is always written, `null` for none: one missing is refused.
        let mut missing = json.clone();
        missing.as_object_mut().unwrap().remove("given_up");
        assert!(serde_json::from_value::<QueuedStop>(missing).is_err());
        let mut undecided = json;
        undecided["given_up"] = serde_json::Value::Null;
        assert_eq!(
            serde_json::from_value::<QueuedStop>(undecided)
                .unwrap()
                .given_up,
            None
        );
    }
}
