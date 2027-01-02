//! One-time payment requests and their answers (Paykit spec 3.4, 8.1; Paykit wire 4.5 to
//! 4.11): the payee sends a request and, once it has verified a proof, a receipt; the payer
//! sees the request and accepts it by paying, or rejects or cancels it; either side may
//! cancel.
//!
//! - **The payee's record** of a request is written in the batch that queues the request
//!   (Paykit spec 8.1 step 1): the request is signed first, and the record's key derives from
//!   its hash. The payee's receipt and cancellation go into the record the same way.
//! - **A payer's rejection or cancellation** is recorded in the request record, in the batch
//!   that queues it, conditioned on the request's claim having no open or paid attempt
//!   (`claim_step`); it goes out only once that batch is applied (Paykit spec 8.1). The batch
//!   writes the request record, so an attempt conditioned on the version read fails.
//! - **Labels:** a labelled selling app sends every request under its label, and the payer's
//!   replies copy it (Paykit spec 3.1, 3.3).

use paykit_lib::bodies::{
    Conversion, PaymentDeadline, PaymentProof, PaymentReceipt, PaymentRequest,
    PaymentRequestAcceptance, PeriodDetails, RequestDestination, RequestReply,
};
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::identifiers::SettlementId;
use paykit_lib::kinds::Kind;
use paykit_lib::periods::{PeriodRef, Recurrence};
use paykit_lib::records::{
    ActivityRecord, ActivitySide, RecordBinding, RecordedSettlement, StoredMessage,
};
use paykit_lib::scopes::{PaykitScope, ScopeName};
use paykit_lib::{
    AttemptId, Body, Label, PaymentAmount, PaymentEndpointIdentifier, PaymentReference,
};
use pubky_dispatch_client::app::{
    claim_conflict, AppError, Delivery, FeedPosition, Initiator, KeptBatchDrop, KeptBatchStatus,
    KeptReason, LocalWrite, OpBatch, OutgoingMessage, RecordContent, RecordRead, RecordTarget,
    SignedMessage, UndeliverableReason,
};
use pubky_dispatch_client::error::{ClientError, StoreError};
use pubky_dispatch_core::claims::{ClaimStatus, Outcome};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::http::{ErrorCode, Retry};
use pubky_dispatch_core::ops::Condition;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::activity::{self, ActivityTarget, KeptSide, Role, SideTag};
use crate::deletions::RetainedCredit;
use crate::error::{PaykitError, Refusal, Result};
use crate::heap::on_heap;
use crate::history::{CreditByHand, FiledRecords, ShownRecord};
use crate::pay::{claim_deleted_by_age, counted_view, BlockedPayment};
use crate::paykit::Paykit;
use crate::periods::PeriodView;
use crate::publish::offers::OfferNamed;
use crate::rail::{ProofCheck, ShownProof};
use crate::receipts::{displayed_receipt, received_receipt, ReceiptDetails, ReceivedReceipt};
use crate::receive::KEPT_MESSAGE_MS;
use crate::records::{
    compare_received, conflict, first_received, KeptMessage, ReceivedAt, WrittenWith,
};
use crate::settlements::{SettlementCredit, SettlementWrite};
use crate::state::{key, Tx};
use crate::waiting::KeptProof;

/// How many times a payee's write is built again after its record changed meanwhile.
const WRITE_TRIES: usize = 3;

/// The proof and occurrence the payment method verified, with the signed Dispatch
/// revisions a receipt must still find when it is recorded and queued.
struct VerifiedCredit {
    paid_at: u64,
    target: ActivityTarget,
    activity: ActivityRecord,
    parent: Option<ActivityTarget>,
    conditions: Vec<Condition>,
    /// The settlement the receipt is for, as the record names it from the credit on (Paykit
    /// wire 5.3, Settlement credited): the one this app's own method names for the proof.
    named: RecordedSettlement,
    settlement: Option<SettlementWrite>,
    /// The kept proof this credit writes its record with: one that opens the record of a
    /// payment without a request, at version 0 (Paykit spec 8.4, "Opened once verified"), or
    /// one credited by hand ([`Paykit::credits_by_hand`]).
    kept: Option<KeptProof>,
    /// Whether the record isn't here and may have been credited already, so its user credits
    /// it by hand (Paykit spec 6.1, "A late message or payment").
    may_be_moved: bool,
}

/// What the payee's list is made of ([`Paykit::read_payee_records`]).
#[derive(Default)]
struct PayeeRecords {
    bound: Vec<ShownRecord>,
    /// The keys of those that moved and are credited though the app's copy lacks the receipt
    /// ([`Paykit::credited_after`]).
    credited: std::collections::BTreeSet<[u8; 32]>,
    /// [`ActivityList::left_out`].
    left_out: usize,
    /// [`ActivityList::not_loaded`].
    not_loaded: usize,
}

/// What the payer's lists are made of ([`Paykit::read_payer_records`]).
pub(crate) struct PayerRecords {
    pub(crate) bound: Vec<ShownRecord>,
    /// The keys of the moved requests that nobody paid ([`FiledRecords::unpaid`]).
    unpaid: std::collections::BTreeSet<[u8; 32]>,
    /// [`ActivityList::left_out`].
    pub(crate) left_out: usize,
    /// [`ActivityList::not_loaded`].
    pub(crate) not_loaded: usize,
}

impl ShownRecord {
    /// The record `one` would write, over what the client holds at its key.
    fn by_hand(one: CreditByHand, held: Option<pubky_dispatch_client::app::SharedRecord>) -> Self {
        Self {
            key: one.record,
            label: one.target.label(),
            held,
            record: one.activity,
        }
    }
}

/// A request, by its payee and its request hash (Paykit wire 1.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestRef {
    /// The payee identity.
    pub payee: [u8; 32],
    /// The request hash.
    pub request_hash: [u8; 32],
}

impl RequestRef {
    /// The payer's record of the request (Paykit wire 5.2).
    pub(crate) fn record(&self) -> ActivityTarget {
        ActivityTarget::payer(natural_key::request_record(&self.payee, &self.request_hash))
    }
}

/// The user's cancellation of a subscription, not recorded yet (`uc/<record key>`): written
/// before the batch that records it is submitted, and gone in the commit that applies it.
/// Whatever cuts the call off or becomes of its batch, the request stays cancelled for the
/// user ([`Paykit::finish_cancellations`]; Paykit spec 8.2, "Ending"). The batch's ID, while
/// the client keeps one, is beside it ([`key::cancellation_batch`]).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnCancellation {
    #[serde(with = "serde_b64")]
    pub(crate) payee: [u8; 32],
    #[serde(with = "serde_b64")]
    pub(crate) request_hash: [u8; 32],
    pub(crate) reason: Option<String>,
}

/// A request this app cancelled whose cancellation the payer may not have (`cg/<record key>`;
/// [`Paykit::send_cancellations_again`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancellationAgain {
    /// The payer accepted or paid since: the cancellation goes again once the last one is
    /// settled.
    pub(crate) owed: bool,
    /// The last one sent again, by its message ID; `None` while only the recorded one went.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) sent: Option<String>,
}

impl CancellationAgain {
    /// The row once the payer accepted or paid again, `held` before it.
    pub(crate) fn owed_beside(held: Option<Self>) -> Self {
        Self {
            owed: true,
            sent: held.and_then(|held| held.sent),
        }
    }
}

/// What [`Paykit::cancellation_anew`] makes of a cancellation owed again.
enum Anew {
    /// It goes, signed anew.
    Signed(Box<(SignedMessage, Tx)>),
    /// Not yet: the delivery of the recorded one isn't settled.
    Later,
    /// It doesn't go.
    Never,
}

/// The user's rejection of a request, or cancellation of a one-time one, not recorded yet
/// (`us/<record key>`): written before the batch that records it is submitted, and gone in the
/// commit that applies it. While it is kept, this app makes no automatic payment of the
/// request and doesn't accept it under an Allowance; what the user does by hand goes (Paykit
/// spec 8.1, "An answer not recorded yet"). Only one refused for a full limit is written again
/// ([`Paykit::finish_unrecorded_answers`]): a batch refused for another reason after its call
/// returned leaves the request to the user. What else ends it is
/// [`settles_unrecorded_answer`]. The user's cancellation of a subscription is an
/// [`OwnCancellation`] instead, which is finished.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AnswerNotRecorded {
    #[serde(with = "serde_b64")]
    pub(crate) payee: [u8; 32],
    #[serde(with = "serde_b64")]
    pub(crate) request_hash: [u8; 32],
    /// The answer as it was last written; `None` for one refused before it had a batch.
    pub(crate) written: Option<WrittenAnswer>,
}

/// What it takes to write an [`AnswerNotRecorded`] again.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WrittenAnswer {
    /// Whether it cancels the request; it rejects it otherwise.
    pub(crate) cancels: bool,
    pub(crate) reason: Option<String>,
    /// The step of a one-time request's claim read when the user answered, which every later
    /// write is conditioned on: an attempt made since, by any own app, refuses it. `None` for
    /// a recurring request, which has no attempt before it is accepted.
    pub(crate) claim_step: Option<u64>,
    /// The provider the identity had last lost when the user answered. After a later loss the
    /// claim's step can't tell whether an attempt was made since, so the answer isn't written
    /// again.
    pub(crate) recovery_from: Option<u64>,
    /// The `msg_id` of the message last signed for it, whose batch the client may still keep
    /// ([`key::end_batch`]).
    pub(crate) msg_id: String,
    /// Whether a full limit refused it (`429 quota_exceeded`): it is written again until that
    /// is refused for another reason ([`goes_again`]).
    pub(crate) refused_full: bool,
}

impl AnswerNotRecorded {
    fn request(&self) -> RequestRef {
        RequestRef {
            payee: self.payee,
            request_hash: self.request_hash,
        }
    }
}

/// An [`AnswerNotRecorded`] whose place a later answer of the user's takes, for the case that
/// the later one comes to nothing.
struct EarlierAnswer {
    answer: AnswerNotRecorded,
    /// What puts the marker of its batch back ([`key::end_batch`]), which goes with it.
    batch: Option<LocalWrite>,
}

/// A request to send (Paykit wire 4.5): one-time, or recurring with a
/// [`RequestDraft::recurrence`]. Its `Debug` shows neither the payment reference nor the
/// metadata, endpoint payload or invitation code.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestDraft {
    /// The amount requested, for each Billing Period of a recurring request.
    pub amount: PaymentAmount,
    /// The reference copied into the payment where the method allows it.
    pub payment_reference: PaymentReference,
    /// Until when the payer may pay a one-time request, or accept a recurring one; `None`
    /// for no expiry.
    pub proposal_expires_at_ms: Option<u64>,
    /// A one-time request's payment deadline, `None` for none.
    pub payment_deadline_ms: Option<u64>,
    /// A recurring request's Billing Periods (Paykit spec 8.2); `None` for a one-time
    /// request.
    pub recurrence: Option<Recurrence>,
    /// A recurring request's payment deadline for each Billing Period, in seconds after the
    /// period's start; `None` for none.
    pub period_deadline_s: Option<u64>,
    /// With a recurrence: the request's endpoints serve only the first Billing Period, and
    /// each later one is paid only to the endpoints of its period details (Paykit spec 8.2).
    pub per_period_endpoints: bool,
    /// Where it is paid: endpoints of this app, an app of this identity, or any.
    ///
    /// For Bitcoin, an endpoint's payload is the bare address, BOLT11 invoice or LNURL, never
    /// a payment URI or a JSON object (`specs/bitcoin-payment-proofs.md`, "Payment Endpoint
    /// Payload"). Paykit carries it without reading it, so a wrong form shows only at the
    /// payer.
    pub destination: RequestDestination,
    /// The only identifiers the payer may use.
    pub accepted_endpoint_identifiers: Option<Vec<PaymentEndpointIdentifier>>,
    /// The conversion terms (Paykit wire 4.4): fixed rates pricing the endpoints of other
    /// assets, or `per_period` on a recurring request, each Billing Period's rates coming
    /// with its period details; `None` for none.
    pub conversion: Option<Conversion>,
    /// Opaque metadata.
    pub metadata: Option<Map<String, Value>>,
    /// An invitation to present when delivering this request to the payer's Dispatch
    /// (Dispatch spec 7). It is transport data, outside the signed payment request body,
    /// and grants no payment approval. `None` uses ordinary admission. Once a delivery that
    /// presented the code is answered `403 not_admitted`, later tries present no code: the
    /// request is delivered only by ordinary admission, and arrives with no invitation
    /// reference (Dispatch spec 11).
    pub invite_code: Option<String>,
}

impl std::fmt::Debug for RequestDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestDraft")
            .field("amount", &self.amount)
            .field("payment_reference", &self.payment_reference)
            .field("proposal_expires_at_ms", &self.proposal_expires_at_ms)
            .field("payment_deadline_ms", &self.payment_deadline_ms)
            .field("recurrence", &self.recurrence)
            .field("period_deadline_s", &self.period_deadline_s)
            .field("per_period_endpoints", &self.per_period_endpoints)
            .field("destination", &self.destination)
            .field(
                "accepted_endpoint_identifiers",
                &self.accepted_endpoint_identifiers,
            )
            .field("conversion", &self.conversion)
            .field(
                "metadata",
                &self
                    .metadata
                    .as_ref()
                    .map(|m| format!("<{} members>", m.len())),
            )
            .finish()
    }
}

impl RequestDraft {
    /// A one-time request for `amount`, with the reference copied into the payment where the
    /// method allows it, paid to `destination`. It has no expiry, no payment deadline, no
    /// limit on the identifiers the payer may use, no recurrence, no metadata and no
    /// invitation until a `with_` setter adds one.
    pub fn new(
        amount: PaymentAmount,
        payment_reference: PaymentReference,
        destination: RequestDestination,
    ) -> Self {
        Self {
            amount,
            payment_reference,
            proposal_expires_at_ms: None,
            payment_deadline_ms: None,
            recurrence: None,
            period_deadline_s: None,
            per_period_endpoints: false,
            destination,
            accepted_endpoint_identifiers: None,
            conversion: None,
            metadata: None,
            invite_code: None,
        }
    }

    /// Until when the payer may pay it; no expiry when not set.
    #[must_use]
    pub fn with_proposal_expires_at_ms(mut self, expires_at_ms: u64) -> Self {
        self.proposal_expires_at_ms = Some(expires_at_ms);
        self
    }

    /// The payment deadline; none when not set.
    #[must_use]
    pub fn with_payment_deadline_ms(mut self, deadline_ms: u64) -> Self {
        self.payment_deadline_ms = Some(deadline_ms);
        self
    }

    /// Recurring, with `recurrence`'s Billing Periods (Paykit spec 8.2): the payer accepts
    /// it once, and pays `amount` for each period.
    #[must_use]
    pub fn with_recurrence(mut self, recurrence: Recurrence) -> Self {
        self.recurrence = Some(recurrence);
        self
    }

    /// A recurring request's payment deadline: each Billing Period is paid at the latest
    /// `seconds` after its start (Paykit wire 4.4).
    #[must_use]
    pub fn with_period_deadline_s(mut self, seconds: u64) -> Self {
        self.period_deadline_s = Some(seconds);
        self
    }

    /// A recurring request whose endpoints serve only the first Billing Period: each later
    /// one is paid to the endpoints of its period details (Paykit spec 8.2,
    /// [`Paykit::send_period_details`]).
    #[must_use]
    pub fn with_per_period_endpoints(mut self) -> Self {
        self.per_period_endpoints = true;
        self
    }

    /// The only identifiers the payer may use.
    #[must_use]
    pub fn with_accepted_endpoint_identifiers(
        mut self,
        identifiers: Vec<PaymentEndpointIdentifier>,
    ) -> Self {
        self.accepted_endpoint_identifiers = Some(identifiers);
        self
    }

    /// The conversion terms (Paykit wire 4.4): with fixed rates, a payer pays an endpoint a
    /// rate prices the amount that rate gives, rounded up once to the endpoint's smallest
    /// unit, only once its user confirms it, and the payee credits that amount and no other
    /// (Paykit spec 7.2 step 1).
    #[must_use]
    pub fn with_conversion(mut self, conversion: Conversion) -> Self {
        self.conversion = Some(conversion);
        self
    }

    /// Opaque metadata.
    #[must_use]
    pub fn with_metadata(mut self, metadata: Map<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Present `code` when the Dispatch delivers this request. Queuing and retrying keep
    /// the same signed request; the code is not payment consent (Dispatch spec 7, 11).
    /// Once a delivery that presented the code is answered `403 not_admitted`, later tries
    /// present no code: the request is delivered only by ordinary admission, and arrives
    /// with no invitation reference (Dispatch spec 11).
    #[must_use]
    pub fn with_invite_code(mut self, code: String) -> Self {
        self.invite_code = Some(code);
        self
    }
}

/// Where a message this app sent is, such as a request, a proof or an acceptance, as the
/// user sees it (Dispatch spec 11).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageDelivery {
    /// The batch that records and queues it was signed and kept, the Dispatch not answering
    /// now: it is sent, the same bytes, by [`Paykit::send_kept`] or at the app's next write or
    /// read, and the message is queued once it is answered (Dispatch wire 6.4 step 5). Calling
    /// again would send a second message.
    Kept {
        /// The kept batch's ID.
        batch_id: [u8; 16],
    },
    /// In the outbox, to be tried again.
    Queued {
        /// How many times it was tried. A try that finds the recipient still out of reach may
        /// not count.
        tries: u64,
        /// The last failure, as the client's text. Show its [`delivery_code`] instead.
        last_error: Option<String>,
    },
    /// "Waiting for them to admit you": the recipient's Dispatch answered `403 not_admitted`,
    /// first at `since_ms` (app clock), as a payee's does to a payer it doesn't admit yet,
    /// or a payer's to a payee it hasn't invited. The message stays queued, and goes once
    /// the recipient keeps this identity as a peer or invites it (Dispatch spec 7), or is
    /// given up after [`pubky_dispatch_client::app::UNDELIVERABLE_MS`] (Dispatch spec 11).
    WaitingForAdmission {
        /// The first such answer, app clock, in Unix milliseconds.
        since_ms: u64,
        /// How many times it was tried.
        tries: u64,
    },
    /// This app's own certificate isn't current: a delivery was answered `403 not_current`,
    /// first at `since_ms` (app clock). Nothing about the recipient: the message stays
    /// queued until a renewal makes the certificate current again (Dispatch wire 3.8), or is given up
    /// after [`pubky_dispatch_client::app::UNDELIVERABLE_MS`] (Dispatch spec 11).
    CertificateNotCurrent {
        /// The first such answer, app clock, in Unix milliseconds.
        since_ms: u64,
        /// How many times it was tried.
        tries: u64,
    },
    /// The recipient's inbox accepted it.
    Accepted {
        /// The acceptance time.
        accepted_at_ms: u64,
    },
    /// Refused for good, given up, or never queued: the kept batch that would have queued
    /// it was dropped. A batch dropped after a send whose answer can't tell whether it was
    /// applied may have been applied all the same: the request's record may then be at the
    /// Dispatch although the message was never sent, and the host reads the request's state
    /// ([`Paykit::payee_activity`]) before it sends it again.
    Failed {
        /// Why, as the client's text. Show its [`delivery_code`] instead.
        reason: String,
        /// When, app clock: when it was refused or given up, or its batch dropped.
        failed_at_ms: u64,
    },
    /// A state of the client's this version of the SDK doesn't name, as the client reports
    /// it.
    Other(Delivery),
}

impl MessageDelivery {
    /// The client's [`Delivery`] as the user sees it. The last answer that made a delivery
    /// wait names which wait it is: the payee not admitting this identity, or this app's
    /// certificate not current.
    pub(crate) fn of(delivery: Delivery) -> Self {
        match delivery {
            Delivery::Queued {
                tries,
                last_error,
                undeliverable_since_ms,
                undeliverable_reason,
                ..
            } => match (undeliverable_since_ms, undeliverable_reason) {
                (Some(since_ms), Some(UndeliverableReason::NotAdmitted)) => {
                    Self::WaitingForAdmission { since_ms, tries }
                }
                (Some(since_ms), Some(UndeliverableReason::NotCurrent)) => {
                    Self::CertificateNotCurrent { since_ms, tries }
                }
                // A refusal with a code the client doesn't know (`UnknownCode`), and a service
                // that no longer hosts the recipient (`NotHosted`), name no wait: the message
                // stays queued for a time, `last_error` naming the code and its status
                // (Dispatch spec 11, Dispatch wire 7.6).
                _ => Self::Queued { tries, last_error },
            },
            Delivery::Accepted { accepted_at_ms, .. } => Self::Accepted { accepted_at_ms },
            Delivery::Failed {
                reason,
                failed_at_ms,
                ..
            } => Self::Failed {
                reason,
                failed_at_ms,
            },
            Delivery::Kept { batch_id, .. } => Self::Kept { batch_id },
            // A state a later client adds, which this SDK doesn't name.
            other => Self::Other(other),
        }
    }
}

/// The code of a delivery failure, from the text a [`MessageDelivery`] keeps of it: the
/// `last_error` of [`MessageDelivery::Queued`] or the `reason` of [`MessageDelivery::Failed`].
///
/// It is `batch_dropped`, `not_sealed`, `timeout` or an error code of the Dispatch, such as
/// `rate_limited` (Dispatch wire 7.6), and `unknown` for every other text. The client keeps a
/// failure only as text, which can hold what the service said after its error code, so a host
/// shows, logs or passes on this code and never the text.
#[must_use]
pub fn delivery_code(error: &str) -> &'static str {
    match error {
        "the batch carrying it was dropped" => "batch_dropped",
        "not sealed" => "not_sealed",
        "timed out" => "timeout",
        _ => {
            let error = error
                .strip_prefix("the batch carrying it was refused: ")
                .unwrap_or(error);
            let header = error.split_once(':').map_or(error, |(header, _)| header);
            let checked = |name: &str, status: &str| {
                ErrorCode::parse(name)
                    .filter(|code| Some(code.status()) == status.parse::<u16>().ok())
            };
            // `<status> <name> before the body was read (status <status>)`: both statuses
            // name the same answer.
            if let Some((answer, status)) = header
                .strip_suffix(')')
                .and_then(|s| s.split_once(" before the body was read (status "))
            {
                return answer
                    .split_once(' ')
                    .filter(|(named, _)| *named == status)
                    .and_then(|(_, name)| checked(name, status))
                    .map_or("unknown", ErrorCode::as_str);
            }
            let code = match header.split_once(' ') {
                Some((status, name)) => checked(name, status),
                None => ErrorCode::parse(header),
            };
            code.map_or("unknown", ErrorCode::as_str)
        }
    }
}

/// A request this app sent.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SentRequest {
    /// The message ID.
    pub msg_id: String,
    /// Where the message is.
    pub delivery: MessageDelivery,
    /// The request: its record is written in the batch that queues it, so it is known once
    /// the call returns, and written once that batch is answered.
    pub request: Option<RequestRef>,
    /// Whether the first try gave way to another call, without an answer of the Dispatch
    /// ([`Paykit::requests_give_way_to`]).
    pub gave_way: bool,
}

/// A message this app sent that its record holds, such as an acceptance or period details:
/// written in the batch that queues it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SentMessage {
    /// The message ID.
    pub msg_id: String,
    /// Where the message is. [`MessageDelivery::Kept`] when the batch that records and queues
    /// it is kept, to go at the app's next write or read: calling again would send a second
    /// message.
    pub delivery: MessageDelivery,
}

/// What the user confirmed before accepting a subscription ([`Paykit::accept_subscription_with`]),
/// as the guards of paying take it (Paykit spec 7.2, 8.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AcceptOptions {
    /// The user has seen that the payee may have cancelled this request since the backup the
    /// app was restored from, and accepts it anyway ([`Refusal::HeldAfterRestore`]; Paykit
    /// spec 7.2, "What a restore loses"). It ends the request's hold; it never overrides a
    /// cancellation the app holds. The value must be the exact hold shown: another restore
    /// or missed item requires a new confirmation.
    pub possibly_cancelled_confirmed: Option<crate::HeldRequest>,
    /// The subscription of a blocked payee the user was shown and chose to accept, as a
    /// [`Refusal::Blocked`] gave it (Paykit spec 8.1): only that same request is accepted.
    pub blocked_confirmed: Option<BlockedPayment>,
}

impl AcceptOptions {
    /// The user has seen that the payee may have cancelled this request since the backup the
    /// app was restored from, and accepts it anyway ([`Refusal::HeldAfterRestore`]).
    #[must_use]
    pub fn with_possibly_cancelled_confirmed(mut self, confirmed: crate::HeldRequest) -> Self {
        self.possibly_cancelled_confirmed = Some(confirmed);
        self
    }

    /// The subscription of a blocked payee the user was shown and chose to accept, as a
    /// [`Refusal::Blocked`] gave it: only that same request is accepted.
    #[must_use]
    pub fn with_blocked_confirmed(mut self, payment: BlockedPayment) -> Self {
        self.blocked_confirmed = Some(payment);
        self
    }
}

/// What the payer sees for a request (Paykit spec 8.5).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestStatus {
    /// Nothing done yet.
    Open,
    /// This app's attempt is open, and no restore left it in doubt.
    BeingPaidHere,
    /// "Being handled by your other wallet": another own app's attempt is open and not
    /// orphaned, and no restore left an attempt of this app's in doubt.
    BeingHandledByOtherWallet,
    /// An `unknown` or orphaned attempt, a `failed` attempt another own app made, an own
    /// open attempt a restore left in doubt, also while another own app's attempt is open,
    /// an own attempt that failed though the method had shown its payment running, unless the
    /// method's history settled that since, or a one-time request whose payer record lost its
    /// payment history to deletion (Paykit spec 6, 7.1, 7.2, 8.3).
    MayBePaid,
    /// SETTLED, now or as this app saw it before; or the record holds the proof of a payment,
    /// or this app keeps that it made the payment, as after a restore that didn't bring the
    /// claim back (Paykit spec 7.1, No new attempt once paid): "Paid" only then.
    Paid,
    /// Rejected by this identity.
    Rejected,
    /// Cancelled by either side.
    Cancelled,
    /// Its proposal expired unpaid.
    Expired,
    /// Held after a restore or a `missed` item: the payee may have cancelled it since the
    /// backup, or among the entries the service deleted, and it is paid only once the user
    /// has seen that (Paykit spec 7.2, [`crate::PayOptions::possibly_cancelled_confirmed`],
    /// [`crate::Paykit::confirm_possibly_cancelled`]).
    Held,
    /// Received, but its record couldn't be written: the Dispatch refused the write for good,
    /// such as over a quota (Dispatch spec 8.2). It is shown from the app's own copy and
    /// written into its record by a later write as room frees; it can't be paid, rejected or
    /// cancelled until then ([`Refusal::NotFound`]).
    Unrecorded,
    /// From a payee the identity's deny list holds, as the app last read it: paused, and
    /// paid only once the user confirms (Paykit spec 8.1, [`Refusal::Blocked`]).
    Blocked,
    /// Its request record is divergent after a provider loss, or was seen so, and the user
    /// hasn't confirmed it: the payee may have cancelled it. Paid only once the user has
    /// seen that ([`Paykit::confirm_divergent`], Paykit spec 6).
    Divergent,
    /// A recurring request this identity accepted, the subscription running: each Billing
    /// Period is paid on its own (Paykit spec 8.2). Either side's cancellation ends it, the
    /// payer's ([`Paykit::cancel_request`]) also while a period's payment is under way
    /// (Paykit spec 8.2, "Ending").
    Subscribed,
    /// An accepted recurring request whose last Billing Period has ended, on the highest
    /// service time verified: no period is left to come, though a payment of an earlier one
    /// may still arrive, as in v0.1. Only a request whose recurrence has an `ends_at` ends.
    Ended,
}

/// A request the payer holds. Its `Debug` shows only the length of the payment reference,
/// the stop reason and the metadata.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestView {
    /// The request.
    pub request: RequestRef,
    /// The record key of the payer's request record.
    pub record: [u8; 32],
    /// The amount requested.
    pub amount: PaymentAmount,
    /// The payment reference.
    pub payment_reference: String,
    /// The label of the selling scope it was sent under.
    pub label: Option<String>,
    /// The proposal expiry.
    pub proposal_expires_at_ms: Option<u64>,
    /// The request's signed `created_at`, in Unix milliseconds: the time the payee's app put
    /// on it, by its own clock, informational (Dispatch spec 5.3). Always present. It and
    /// [`crate::AllowanceView::acceptance_created_at_ms`] are signed claims from two
    /// different clocks, so a host comparing them chooses its own clock tolerance; a
    /// payee can always date its own request later, so the comparison keeps older requests
    /// out of automatic payment and is no proof. The SDK compares neither.
    pub created_at_ms: u64,
    /// Whether it is recurring.
    pub recurring: bool,
    /// A recurring request's Billing Periods (Paykit spec 8.2).
    pub recurrence: Option<Recurrence>,
    /// Where the request is paid (Paykit wire 4.5). Unless
    /// [`RequestView::per_period_endpoints`] is set, it serves every Billing Period of a
    /// recurring request (Paykit spec 8.2): before the user accepts, the host checks that its
    /// payment method can pay one of these endpoints more than once, since otherwise only one
    /// period could be credited.
    pub destination: RequestDestination,
    /// Whether a recurring request's endpoints serve only its first Billing Period, each later
    /// one being paid to the endpoints of its period details (Paykit spec 8.2). `false` when
    /// the request doesn't say, and for a one-time request.
    pub per_period_endpoints: bool,
    /// The signed `created_at` of this identity's acceptance, in Unix milliseconds: the time
    /// the accepting app put on it, by its own clock, informational (Dispatch spec 5.3). Read
    /// from the request record, so it is the same at every own app and after a restore.
    /// `None` while the record holds no acceptance.
    pub acceptance_created_at_ms: Option<u64>,
    /// The payee's reason, if any, when the status is [`RequestStatus::Cancelled`] and the
    /// payee cancelled the request (Paykit wire 4.8). Otherwise `None`. Show it as free text
    /// from the payee and never take it as proof of a payment.
    pub stop_reason: Option<String>,
    /// Who stopped the request, when the status is [`RequestStatus::Rejected`], which is
    /// always the payer, or [`RequestStatus::Cancelled`] (Paykit spec 8.1): the side whose
    /// message the status comes from, never which of its apps. Otherwise `None`, and while
    /// this app's own cancellation of a subscription isn't recorded yet.
    pub stopped_by: Option<StoppedBy>,
    /// The payment deadline (Paykit wire 4.4), `None` for none. Enforced: no attempt starts
    /// after it, and the payee credits no payment dated after it (Paykit spec 7.1).
    pub payment_deadline: Option<PaymentDeadline>,
    /// The only identifiers the payer may use, `None` for no limit (Paykit wire 4.5).
    pub accepted_endpoint_identifiers: Option<Vec<PaymentEndpointIdentifier>>,
    /// The signed conversion terms (Paykit wire 4.4), `None` for none. With
    /// [`Conversion::PerPeriod`], each period's rates are in [`PeriodView::details`].
    pub conversion: Option<Conversion>,
    /// The payee's opaque metadata: untrusted, whatever the payee's app wrote.
    pub metadata: Option<Map<String, Value>>,
    /// What the user sees.
    pub status: RequestStatus,
    /// The current restore or missed-item hold to show before confirmation. A later restore
    /// or missed item requires showing its new hold. A payer deletion marker makes payment
    /// permanently unavailable and carries no confirmation.
    pub held: Option<crate::HeldRequest>,
    /// Its request record is paused after a view showed it divergent, or its latest view
    /// shows it divergent (Paykit spec 6): shown whatever the status
    /// ([`Paykit::divergent_records`]).
    pub divergent: bool,
    /// The payee's receipt the record holds, if any (Paykit wire 4.11), as this app's copy
    /// shows it: for display. While the records aren't listed ([`ActivityList::complete`]), the
    /// copy may lack a receipt the Dispatch holds.
    pub receipt: Option<ReceivedReceipt>,
    /// The record key of the Allowance the request was paid under
    /// ([`crate::AllowanceView::record`]), as the proof its record holds names it (Paykit wire
    /// 4.10), so it is the same at every own app and after a restore. `None` while the record
    /// holds no proof, for a payment by hand, and for a recurring request, whose payments are
    /// in [`RequestView::periods`].
    pub allowance: Option<[u8; 32]>,
    /// The proof the payment method gave of the payment, as the proof message its record holds
    /// has it (Paykit wire 4.10), so it is the same at every own app, after a restore and once the
    /// record moved to the user's Homeserver. Only the method can read it. `None` while the record
    /// holds no proof, also where the user said that the payment was made, where the
    /// [`RequestView::receipt`] is for another payment than the proof held, and for a recurring
    /// request, whose payments are in [`RequestView::periods`].
    pub proof: Option<ShownProof>,
    /// The request is paid only by hand: its record holds `manual_only` (Paykit wire 5.3),
    /// which is never lifted (Paykit spec 8.3, "Manual only"). A one-time request that came
    /// back after the user's block is opened so (Paykit spec 8.1, "Blocked counterparties"):
    /// the host shows that it came from a sender the user had blocked. No app pays it
    /// automatically, a resume's repeat of a payment the user started included; the user
    /// pays it with [`Paykit::pay_request`]. After a restore that isn't clean, or a `missed`
    /// item, it is also set for a request past the hold that may be an old one sent again:
    /// one the inbox accepted more than 5 minutes before or after its `created_at` (Paykit
    /// spec 7.2, "What a restore loses"). This app never pays or accepts that one
    /// automatically; the user does, with no confirmation for the hold. A request 30 days old or
    /// older opens so too, unless the inbox accepted it before that and this app reads it for
    /// the first time (Paykit spec 6.1, "A request that arrives"). This app also sets it while
    /// the user's rejection of the request, or cancellation of a one-time one, isn't
    /// recorded ([`Paykit::reject_request`]).
    pub manual_only: bool,
    /// A recurring request's period records this app holds, in period order, as its copy
    /// shows them, and each period attempted with no record the app can read that is or may be
    /// paid ([`PeriodView::paid`], [`PeriodView::may_be_paid`]): for display.
    pub periods: Vec<PeriodView>,
    /// Whether a payment of a one-time request is open or in doubt, which
    /// [`RequestView::status`] doesn't show over a cancellation that isn't recorded yet. Not set
    /// once the cancellation is in the request's record.
    pub(crate) payment_open: bool,
}

impl RequestView {
    /// Whether the payee is asked to send again what a restore or a `missed` item may have
    /// lost (Paykit spec 7.2): the request isn't over, or it shows a cancellation that isn't
    /// recorded yet while a payment of it is open or in doubt.
    pub(crate) fn asks_payee_again(&self) -> bool {
        self.payment_open
            || !matches!(
                self.status,
                RequestStatus::Paid
                    | RequestStatus::Cancelled
                    | RequestStatus::Rejected
                    | RequestStatus::Expired
            )
    }
}

impl std::fmt::Debug for RequestView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestView")
            .field("request", &self.request)
            .field("record", &self.record)
            .field("amount", &self.amount)
            .field(
                "payment_reference",
                &format_args!("<{} chars>", self.payment_reference.chars().count()),
            )
            .field("label", &self.label)
            .field("proposal_expires_at_ms", &self.proposal_expires_at_ms)
            .field("created_at_ms", &self.created_at_ms)
            .field("recurring", &self.recurring)
            .field("recurrence", &self.recurrence)
            .field("destination", &self.destination)
            .field("per_period_endpoints", &self.per_period_endpoints)
            .field("acceptance_created_at_ms", &self.acceptance_created_at_ms)
            .field("stop_reason", &self.stop_reason.as_ref().map(String::len))
            .field("stopped_by", &self.stopped_by)
            .field("payment_deadline", &self.payment_deadline)
            .field(
                "accepted_endpoint_identifiers",
                &self.accepted_endpoint_identifiers,
            )
            .field("conversion", &self.conversion)
            .field("metadata", &self.metadata.as_ref().map(Map::len))
            .field("status", &self.status)
            .field("held", &self.held)
            .field("divergent", &self.divergent)
            .field("receipt", &self.receipt)
            .field("allowance", &self.allowance)
            .field("proof", &self.proof)
            .field("manual_only", &self.manual_only)
            .field("periods", &self.periods)
            .finish()
    }
}

/// What the payee sees of a request it sent or a payment it received.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayeeStatus {
    /// Sent; no answer yet.
    Requested,
    /// Accepted: the payer is paying, or, for a recurring request, has subscribed.
    Accepted,
    /// Rejected by the payer.
    Rejected,
    /// Cancelled by either side.
    Cancelled,
    /// A proof is held, not credited: the payee verifies it by its own method. One whose
    /// settlement credits another occurrence already stays so (Paykit spec 8.4); the app
    /// that finds this raises [`crate::NoticeKind::SettlementCreditedElsewhere`] for it.
    ProofReceived,
    /// Credited: the record holds the payee's receipt and the payer's proof it confirms. Or the
    /// record moved to the user's Homeserver, and its file or the settlement's mark shows the
    /// credit that this app's copy lacks (Paykit spec 6.1).
    Receipted,
}

/// A message recorded and queued that nothing more is known of now: the next flush tries it.
const QUEUED: MessageDelivery = MessageDelivery::Queued {
    tries: 0,
    last_error: None,
};

/// The entries of an activity collection this app holds, and how many of its records they
/// leave out, both from one read: what [`Paykit::payee_activity`], [`Paykit::requests`] and
/// [`Paykit::receipts`] return. It reads as the slice of its entries.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActivityList<T> {
    /// The entries, one for each request, and on the payee's side for each payment without
    /// one.
    pub entries: Vec<T>,
    /// How many records of the collection this app holds and can't open or bind (Paykit wire 5.3),
    /// or whose copy of an unpaid one it keeps though another own app deleted the record (Paykit
    /// spec 6.1, "A copy over a delete"), which no entry shows. One of them may be a request's, so
    /// only while this is zero does a request's absence from the entries show that this app holds
    /// no record of it. Every such record counts, whether it is a request's, a Billing Period's or
    /// a payment's without a request: the count doesn't tell which.
    ///
    /// A record held under a policy that isn't Paykit's doesn't count. A record's key derives
    /// from its policy (Dispatch wire 1.5), so it isn't the record of any request, and the
    /// client doesn't read it. Nor does a write the client didn't take and keeps no record of,
    /// nor a Billing Period's record that opens and binds while the record of its request
    /// isn't held: no entry shows that period, and it is no request of its own.
    pub left_out: usize,
    /// How many payments whose records moved to the user's Homeserver this device hasn't loaded
    /// from there yet, as after a restore (Paykit spec 6.1). The idle work loads them
    /// ([`crate::HistoryWork::idle`]), and the entries show them from then on. It is for display
    /// only, and may be too high: the index at the Homeserver lists every kind of record together,
    /// and it is one at least on a device that has read no index yet, as right after another app's
    /// first move. Nothing waits for it, and it may never be zero again, as with a file that can't
    /// be read. No request that is still open is among them.
    pub not_loaded: usize,
    /// Whether this app has listed the identity's records. While `false`, as right after a
    /// restore or a provider loss, once its certificate reads more than before, or after a feed
    /// item that it missed, the entries are what the device has: others may be missing, and one
    /// may be behind its record. Then nothing here says that something wasn't paid or doesn't
    /// exist: show no Billing Period as due or unpaid, and decide nothing by the list. The
    /// [`Paykit::receive`] that finishes the listing ends it, and no event says so: read the list
    /// again after each. A paused app ([`Paykit::paused`]) lists nothing more, so there it stays as
    /// it is.
    pub complete: bool,
}

impl<T> std::ops::Deref for ActivityList<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.entries
    }
}

impl<T> IntoIterator for ActivityList<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a ActivityList<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

/// The side of a request that stopped it, by a rejection or a cancellation (Paykit spec 8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoppedBy {
    /// The payer rejected or cancelled the request.
    Payer,
    /// The payee cancelled the request.
    Payee,
}

/// A request this identity sent, or a payment without a request it received, as the payee
/// sees it. The request's own terms are `None` for a payment without a request. Its `Debug`
/// shows only the length of the stop reason and the metadata.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PayeeActivity {
    /// The record key of the payee's record.
    pub record: [u8; 32],
    /// The payer.
    pub payer: [u8; 32],
    /// The request, `None` for a payment without one.
    pub request_hash: Option<[u8; 32]>,
    /// The signed request's Payment Reference (Paykit wire 4.5), `None` for a payment
    /// without a request.
    pub payment_reference: Option<PaymentReference>,
    /// Where the signed request is paid (Paykit wire 4.5), `None` for a payment without a
    /// request.
    pub destination: Option<RequestDestination>,
    /// The amount: the request's, or the proof's for a payment without a request.
    pub amount: Option<PaymentAmount>,
    /// The label the request was sent under.
    pub label: Option<String>,
    /// The attempt the proof reports.
    pub attempt_id: Option<AttemptId>,
    /// Where it stands.
    pub status: PayeeStatus,
    /// Its record is paused after a view showed it divergent, or its latest view shows it
    /// divergent (Paykit spec 6): a proof is credited only once the user confirms it
    /// ([`Paykit::confirm_divergent`]).
    pub divergent: bool,
    /// Whether the request is recurring.
    pub recurring: bool,
    /// A recurring request's Billing Periods (Paykit spec 8.2).
    pub recurrence: Option<Recurrence>,
    /// Whether a recurring request's endpoints serve only its first Billing Period, each later
    /// one being paid to the endpoints of its period details (Paykit spec 8.2). `false` when
    /// the request doesn't say, and without a recurring request.
    pub per_period_endpoints: bool,
    /// The request's signed `created_at`, in Unix milliseconds: the time the app that sent it
    /// put on it, by its own clock, informational (Dispatch spec 5.3).
    pub created_at_ms: Option<u64>,
    /// The signed `created_at` of the payer's acceptance, in Unix milliseconds: the time the
    /// payer's app put on it, by its own clock, informational (Dispatch spec 5.3). `None`
    /// while the record holds no acceptance.
    pub acceptance_created_at_ms: Option<u64>,
    /// The payer's reason, if any, for [`PayeeStatus::Rejected`] or for
    /// [`PayeeStatus::Cancelled`] when the payer cancelled the request (Paykit wire 4.7,
    /// 4.8). Otherwise `None`. Show it as free text from the payer and never take it as
    /// proof of a payment.
    pub stop_reason: Option<String>,
    /// Who stopped the request, for [`PayeeStatus::Rejected`], which is always the payer, or
    /// [`PayeeStatus::Cancelled`] (Paykit spec 8.1): the side whose message the status comes
    /// from, never which of its apps. Otherwise `None`.
    pub stopped_by: Option<StoppedBy>,
    /// The proposal expiry. It bounds when the payer may start paying a one-time request or
    /// accept a recurring one, never the credit of a payment (Paykit wire 4.5).
    pub proposal_expires_at_ms: Option<u64>,
    /// The payment deadline (Paykit wire 4.4). Enforced: a payment dated after it isn't
    /// credited (Paykit spec 7.1).
    pub payment_deadline: Option<PaymentDeadline>,
    /// The only identifiers the payer may use, `None` for no limit (Paykit wire 4.5).
    pub accepted_endpoint_identifiers: Option<Vec<PaymentEndpointIdentifier>>,
    /// The signed conversion terms (Paykit wire 4.4).
    pub conversion: Option<Conversion>,
    /// The request's opaque metadata, as the app of this identity that sent it wrote it.
    pub metadata: Option<Map<String, Value>>,
    /// A recurring request's period records this app holds, in period order, each with
    /// its details, proof and receipt.
    pub periods: Vec<PeriodView>,
}

impl std::fmt::Debug for PayeeActivity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PayeeActivity")
            .field("record", &self.record)
            .field("payer", &self.payer)
            .field("request_hash", &self.request_hash)
            .field("payment_reference", &self.payment_reference)
            .field("destination", &self.destination)
            .field("amount", &self.amount)
            .field("label", &self.label)
            .field("attempt_id", &self.attempt_id)
            .field("status", &self.status)
            .field("divergent", &self.divergent)
            .field("recurring", &self.recurring)
            .field("recurrence", &self.recurrence)
            .field("per_period_endpoints", &self.per_period_endpoints)
            .field("created_at_ms", &self.created_at_ms)
            .field("acceptance_created_at_ms", &self.acceptance_created_at_ms)
            .field("stop_reason", &self.stop_reason.as_ref().map(String::len))
            .field("stopped_by", &self.stopped_by)
            .field("proposal_expires_at_ms", &self.proposal_expires_at_ms)
            .field("payment_deadline", &self.payment_deadline)
            .field(
                "accepted_endpoint_identifiers",
                &self.accepted_endpoint_identifiers,
            )
            .field("conversion", &self.conversion)
            .field("metadata", &self.metadata.as_ref().map(Map::len))
            .field("periods", &self.periods)
            .finish()
    }
}

/// Whether the cancellation `message` can be a payee's, which stops a payment of this identity:
/// it names no label, and its app sells. Any other is a payer's, of a request this identity
/// sent (Paykit spec 3.3, 3.4).
pub(crate) fn payee_cancels(message: &StoredMessage) -> bool {
    message.body().label().is_none() && paykit_lib::scopes::acts_as_payee(message.cert().scopes())
}

/// Whether `stop`, a payee's cancellation kept as the stop for the payer's request record that
/// `record` reads as, stops that request (Paykit spec 3.4, 8.1): the one rule of every reader
/// of a kept stop, the attempts, the request's view, the period details' window and the later
/// write that places it. A stop from an app whose certificate holds neither `paykit_request`
/// nor the request's label stops nothing once the record reads, and that write drops it. While
/// the record is absent or doesn't read (`None`), the stop stands: a denial, never a payment.
pub(crate) fn stop_applies(stop: &StoredMessage, record: Option<&ActivityRecord>) -> bool {
    !record
        .and_then(request_of)
        .is_some_and(|(_, request)| stop.check_payee_sender(request).is_err())
}

/// Place the first authorized original only if its acceptance order is known.
fn first_kept_stop(
    copies: impl Iterator<Item = (ReceivedAt, StoredMessage)>,
    record: Option<&ActivityRecord>,
    order: impl Fn(FeedPosition, FeedPosition) -> Option<std::cmp::Ordering>,
) -> Result<Option<StoredMessage>> {
    let mut applicable: Vec<_> = copies
        .filter(|(_, stop)| stop_applies(stop, record))
        .collect();
    if applicable.is_empty() {
        return Ok(None);
    }
    let first = first_received(&applicable, |a, b| compare_received(a.0, b.0, &order)).ok_or(
        Refusal::HeldForUser(crate::HeldForUserReason::CancellationOrderUnknown),
    )?;
    Ok(Some(applicable.swap_remove(first).1))
}

/// The values a list read of the requests shares across its records, each read once when
/// first needed: the hold's own values, the copy of the deny list, the block floor with the
/// raise owed, what this app keeps of its own payments, and the cancellations it keeps.
/// Nothing is written between the reads, as the list reads take `&self`.
#[derive(Default)]
pub(crate) struct ListReads {
    hold: crate::hold::HoldReads,
    denied: Option<std::collections::HashSet<[u8; 32]>>,
    floor: Option<crate::floor::FloorReads>,
    /// The record keys of the requests with an [`AnswerNotRecorded`], for a read of several;
    /// without it, one request's is read by its key.
    answers_not_recorded: Option<std::collections::HashSet<[u8; 32]>>,
    payments: Option<OwnPayments>,
    /// Given by a list of every request; one request alone is looked up by itself.
    stops: Option<KeptStops>,
    /// As the stops.
    pauses: Option<crate::divergent::KeptPauses>,
    /// The record keys of the moved requests that nobody paid ([`FiledRecords::unpaid`]).
    unpaid: std::collections::BTreeSet<[u8; 32]>,
}

/// The cancellations this app keeps that no record shows yet, for [`ListReads`].
struct KeptStops {
    /// The payees' ([`Paykit::kept_stop_copies`]).
    payees: crate::state::ByRecord<KeptMessage>,
    /// The user's own of subscriptions ([`Paykit::own_cancellation_kept`]).
    own: crate::state::ByRecord<OwnCancellation>,
}

/// What this app keeps of its payments, for [`ListReads`].
struct OwnPayments {
    /// The journal entries still open.
    open: Vec<crate::journal::JournalEntry>,
    /// The obligations paid whatever their claim shows (Paykit spec 7.1, No new attempt once
    /// paid): by an entry of this app ([`crate::journal::JournalEntry::shows_paid`]), a strong
    /// sighting of an attempt's payment ([`crate::journal::PaidSource::is_strong`]), or the
    /// mark of a claim seen SETTLED ([`crate::state::SettledObligation`]).
    paid: std::collections::HashSet<[u8; 32]>,
    /// The attempts in doubt as the method showed them running
    /// ([`crate::journal::AttemptFacts::running_doubt`]), each with its obligation and whether
    /// a finished journal entry holds it.
    running: Vec<([u8; 16], [u8; 32], bool)>,
    /// The starts of the Billing Periods the journal's entries pay, open or finished, by the
    /// payee and the request.
    periods: std::collections::HashMap<([u8; 32], [u8; 32]), Vec<u64>>,
}

/// The request in a record, with its body.
pub(crate) fn request_of(record: &ActivityRecord) -> Option<(&StoredMessage, &PaymentRequest)> {
    let stored = record.request.as_ref()?;
    match stored.body() {
        Body::PaymentRequest(request) => Some((stored, request)),
        _ => None,
    }
}

/// The payer's proof in `record`.
pub(crate) fn proof_of(record: &ActivityRecord) -> Option<&PaymentProof> {
    match record.proof.as_ref().map(StoredMessage::body) {
        Some(Body::PaymentProof(proof)) => Some(proof),
        _ => None,
    }
}

/// The proof in `record` that the lists show beside `receipt`, the one they show of it: none of
/// another attempt than the receipt confirms (Paykit wire 4.11). No record holds two such, but
/// one joined from two copies can (Paykit spec 6.1, "Joining").
fn shown_proof<'a>(
    record: &'a ActivityRecord,
    receipt: Option<&ReceivedReceipt>,
) -> Option<&'a PaymentProof> {
    proof_of(record)
        .filter(|proof| receipt.is_none_or(|receipt| receipt.attempt_id == proof.attempt_id))
}

/// The period details of `record`, valid against `request`, that the proof `stored` names
/// beside its request (Paykit wire 4.10), with their body.
fn named_details<'a>(
    record: &'a ActivityRecord,
    request: &PaymentRequest,
    stored: &StoredMessage,
) -> Option<(&'a StoredMessage, &'a PeriodDetails)> {
    let named = stored.message().refs.get(1)?;
    crate::periods::valid_details(record, request)
        .into_iter()
        .find_map(|details| match details.body() {
            Body::PaymentPeriodDetails(body) if details.hash() == *named => Some((details, body)),
            _ => None,
        })
}

/// The payer's acceptance the record holds (Paykit spec 8.1).
fn acceptance(record: &ActivityRecord) -> Option<&StoredMessage> {
    record
        .response
        .as_ref()
        .filter(|response| matches!(response.body(), Body::PaymentRequestAcceptance(_)))
}

/// The record holds this identity's acceptance (Paykit spec 8.1).
pub(crate) fn accepted(record: &ActivityRecord) -> bool {
    acceptance(record).is_some()
}

/// The counterparty's reason for the stop shown in this view (Paykit wire 4.7, 4.8).
fn stop_reason(record: &ActivityRecord, stop: Option<&StoredMessage>) -> Option<String> {
    let stop = stop?;
    match stop.body() {
        Body::PaymentRequestCancellation(reply) | Body::PaymentRequestRejection(reply)
            if stop.sender() == record.counterparty =>
        {
            reply.reason.clone()
        }
        _ => None,
    }
}

/// Who sent the stop shown in this view (Paykit spec 8.1).
fn stopped_by(record: &ActivityRecord, stop: Option<&StoredMessage>) -> Option<StoppedBy> {
    let from_counterparty = stop?.sender() == record.counterparty;
    Some(match (record.side, from_counterparty) {
        (ActivitySide::Payer, false) | (ActivitySide::Payee, true) => StoppedBy::Payer,
        (ActivitySide::Payer, true) | (ActivitySide::Payee, false) => StoppedBy::Payee,
    })
}

/// The record holds this identity's rejection (Paykit spec 8.1). Status comes from the
/// messages held, never from `status` (Paykit wire 5.3).
pub(crate) fn rejected(record: &ActivityRecord) -> bool {
    matches!(
        record.response.as_ref().map(StoredMessage::body),
        Some(Body::PaymentRequestRejection(_))
    )
}

/// Whether `record` settles an [`AnswerNotRecorded`] of its request as a stop (Paykit spec 8.1,
/// "An answer not recorded yet"): it shows the request ended ([`ends_unrecorded_answer`]), or
/// holds `manual_only`, which stops every automatic payment by itself. The mark doesn't say
/// that the user answered, so an answer still to be written goes on over it.
fn settles_unrecorded_answer(record: &ActivityRecord) -> bool {
    ends_unrecorded_answer(record) || record.manual_only
}

/// Whether `record` ends an [`AnswerNotRecorded`] of its request, one still to be written too:
/// it shows the request rejected, cancelled or paid, or, for a recurring one, accepted under no
/// Allowance, so by the user. An acceptance under an Allowance ends nothing, nor does a
/// one-time request's, whose payment may have failed.
fn ends_unrecorded_answer(record: &ActivityRecord) -> bool {
    let accepted_by_user = record.allowance_id.is_none()
        && accepted(record)
        && request_of(record).is_some_and(|(_, body)| body.is_recurring());
    rejected(record) || cancelled(record) || record.shows_paid() || accepted_by_user
}

/// The record holds a cancellation from either side (Paykit spec 8.1).
pub(crate) fn cancelled(record: &ActivityRecord) -> bool {
    record.cancellation.is_some()
}

/// A payment stops for a proof, rejection or cancellation. An accepted attempt finishes
/// across its payee's cancellation of the parent request (Paykit spec 8.1).
pub(crate) fn payment_ended(record: &ActivityRecord, crossing_payee: Option<[u8; 32]>) -> bool {
    record.shows_paid()
        || rejected(record)
        || record
            .cancellation
            .as_ref()
            .is_some_and(|stop| Some(stop.sender()) != crossing_payee)
}

impl Paykit {
    // ---------------------------------------------------------------------------------
    // The payee

    /// The label this app sends requests under (Paykit spec 3.1): the configured one, which
    /// it must hold; for an app holding only labelled scopes, its one label when it holds
    /// exactly one.
    fn selling_label(&self) -> Result<Option<Label>> {
        let scopes = self.scopes();
        let plain = scopes.iter().any(|s| s == "paykit_request");
        let labels: Vec<Label> = scopes
            .iter()
            .filter_map(|s| match PaykitScope::classify(s) {
                ScopeName::Paykit(PaykitScope::RequestLabel(label)) => Some(label),
                _ => None,
            })
            .collect();
        match (&self.config.selling_label, plain) {
            (Some(label), true) => Ok(Some(label.clone())),
            (Some(label), false) if labels.contains(label) => Ok(Some(label.clone())),
            (Some(_), false) => Err(Refusal::Label(
                "the configured label isn't one this certificate holds".into(),
            )
            .into()),
            (None, true) => Ok(None),
            (None, false) => match labels.as_slice() {
                [only] => Ok(Some(only.clone())),
                _ => Err(Refusal::Label(
                    "an app holding only labelled scopes sends every request under one of them"
                        .into(),
                )
                .into()),
            },
        }
    }

    /// Send a request to `to` (Paykit spec 8.1 step 1, 8.2; Paykit wire 4.5), under this
    /// app's selling label: one-time, or recurring with a recurrence. The payer must admit
    /// this identity, for example with [`RequestDraft::invite_code`] (Paykit spec 1).
    /// The request is signed, and
    /// its record written in the batch that queues it, then it is sent. Nothing is signed,
    /// written or queued at an app holding `paykit_contacts` while its copy of the deny list
    /// shows `to` blocked. While that copy isn't known, or is 10 minutes old or more, the
    /// request is recorded and queued all the same, and only its message waits, until a read
    /// of the lists shows `to` not blocked (Paykit spec 8.1, "Blocked counterparties"). An
    /// app without `paykit_contacts` reads no lists, and holds nothing.
    ///
    /// A host that stopped during the call finds the request by its Payment Reference, so it
    /// gives each order a reference of its own. It loads the app again and calls
    /// [`Paykit::receive`] until a read reaches the end of the feed and reports no
    /// [`pubky_dispatch_client::app::AppEvent::KeptBatchesWaiting`]. A record in
    /// [`Paykit::payee_activity`] with that reference then means the request is recorded: the
    /// host doesn't send it again. With no such record and
    /// [`ActivityList::left_out`] at zero, the request never went out and won't.
    /// While that count isn't zero, the request's record may be one the list leaves out, so
    /// the host doesn't send it again.
    ///
    /// A replacement for a cancelled request needs a fresh reference, which the host saves
    /// before it sends the replacement: with the same one, the cancelled request is the only
    /// match after a stop. The host keeps the first request's hash for a late proof.
    ///
    /// # Errors
    ///
    /// [`Refusal::HeldForUser`] while the deny list holds `to`, and [`Refusal::NotNow`] while
    /// an old copy that holds it can't be read again, with nothing recorded or queued;
    /// [`Refusal::ScopeMissing`] without `paykit_request` or a label; [`Refusal::Label`];
    /// [`PaykitError::Lib`] with `Validation` for a draft that breaks Paykit wire 4.5, such
    /// as a payment deadline of the other kind of request, or both kinds;
    /// [`Refusal::MessageTooLarge`] for a draft whose request message is over 16 KiB, with
    /// nothing recorded or queued; the client's errors; [`PaykitError::MaybeSent`].
    ///
    /// The error says whether the request can exist or still go out:
    ///
    /// | The call's answer | The request |
    /// |---|---|
    /// | `Ok`, whatever its [`MessageDelivery`] | Recorded, or kept to be recorded by the next write or read ([`MessageDelivery::Kept`], after the network, `429` or `503`). It goes out by itself: never send a second one. |
    /// | [`PaykitError::MaybeSent`] | The store failed and can't say whether it is recorded: it may be, and may still go out with the next write or read. Look for it as after a stop, above, before sending again. |
    /// | Any other error, a store failure included | It doesn't exist and never goes out. The host may make the call again once the error's cause is gone. |
    pub async fn send_request(&mut self, to: [u8; 32], draft: RequestDraft) -> Result<SentRequest> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        match on_heap(|| self.send_request_inner(to, draft)).await {
            Ok(sent) => Ok(sent),
            Err(error) => Err(self.told_if_removed(error).await),
        }
    }

    async fn send_request_inner(
        &mut self,
        to: [u8; 32],
        draft: RequestDraft,
    ) -> Result<SentRequest> {
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.require_payee()?;
        // Nothing new starts with a blocked counterparty (Paykit spec 8.1, "Blocked
        // counterparties"), refused before anything is signed, written or queued.
        self.refuse_request_while_blocked(&to).await?;
        let label = self.selling_label()?;
        // A one-time request's deadline is a time, a recurring one's a delay after each
        // period's start (Paykit wire 4.4); the writer refuses the one that doesn't match.
        let payment_deadline = match (draft.payment_deadline_ms, draft.period_deadline_s) {
            (Some(_), Some(_)) => {
                return Err(paykit_lib::Error::Validation(
                    "Paykit wire 4.5: a request has one payment deadline".into(),
                )
                .into());
            }
            (Some(at), None) => Some(PaymentDeadline::At(at)),
            (None, Some(seconds)) => Some(PaymentDeadline::PeriodStart { seconds }),
            (None, None) => None,
        };
        let request = PaymentRequest {
            amount: draft.amount,
            payment_reference: draft.payment_reference,
            proposal_expires_at: draft.proposal_expires_at_ms,
            payment_deadline,
            recurrence: draft.recurrence,
            destination: draft.destination,
            per_period_endpoints: draft.per_period_endpoints,
            label: label.clone(),
            accepted_payment_endpoint_identifiers: draft.accepted_endpoint_identifiers,
            conversion: draft.conversion,
            metadata: draft.metadata,
        };
        // The writer reads back what it writes by the recipient's rules (Paykit wire 4.5).
        let body = request.to_body()?;
        let mut message = OutgoingMessage::new(to, Kind::PaymentRequest.as_str(), body);
        message.invite_code = draft.invite_code;
        let signed = self.sign_message(message)?;
        let msg_id = signed.msg_id().to_owned();
        let hash = signed.hash();
        // The payee's request record, from the signed request, in the batch that queues it
        // (Paykit spec 8.1 step 1): its key derives from the request's hash.
        let own = self.identity();
        let target =
            ActivityTarget::payee(natural_key::request_record(&own, &hash), label.as_ref());
        self.activity_write_base(&self.activity_key(&target)?)
            .await?;
        let mut record = activity::empty(ActivitySide::Payee, to);
        activity::place(&mut record, Role::Request, self.own_copy(&signed)?);
        let value = record.to_json()?;
        let write = self
            .app
            .record_op(&target.record_target(), Some(&value), Vec::new())
            .await?;
        let mut tx = Tx::default();
        self.note_peer(&mut tx, &to)?;
        // What ends its outbox copy past its 30 days, in the commit that queues it (Paykit
        // spec 8.1).
        tx.put(
            &key::queued_stop(&msg_id),
            &crate::send_holds::QueuedStop::signed(
                &signed,
                crate::send_holds::HeldKind::Request,
                Some(hash),
                Some(&target),
            )?,
        )?;
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .entry(write)
            .queue(signed)
            .locals(tx.into_writes())
            .may_wait();
        if let Some(calls) = &self.requests_give_way_to {
            batch = batch.gives_way_to(calls);
        }
        let request = Some(RequestRef {
            payee: own,
            request_hash: hash,
        });
        if let Err(error) = self.submit(batch).await {
            let gave_way = crate::outbound::gave_way(&error);
            let delivery = match (error.kept_batch(), error) {
                // The client indexes the request by its `msg_id` in the commit that keeps the
                // batch, so `Paykit::message_delivery` answers it from there, after a reload
                // too.
                (Some(batch_id), _) => MessageDelivery::Kept { batch_id },
                // An error that names no kept batch means none was kept, but for a store
                // failure: the client gives it when it can't read whether it kept one, and
                // when the batch applied and saving that failed. The store says which, unless
                // it still can't be read. A delivery that failed is of a batch the client
                // dropped: nothing of it was recorded or queued, so there is no request.
                (None, AppError::Store(store)) => match self.app.delivery(&msg_id).await {
                    Ok(None | Some(Delivery::Failed { .. })) => {
                        return Err(AppError::Store(store).into())
                    }
                    Ok(Some(delivery)) => MessageDelivery::of(delivery),
                    Err(_) => return Err(PaykitError::MaybeSent(store)),
                },
                (None, error) => return Err(error.into()),
            };
            return Ok(SentRequest {
                msg_id,
                delivery,
                request,
                gave_way,
            });
        }
        // The request is recorded and queued: whatever keeps it from being sent now leaves it
        // queued for the next flush, and the call still reports it sent, so the caller
        // doesn't send a second request. A deny list due for a read is read now that the
        // Dispatch has just answered. Left to the step that sends the message, which holds it
        // back for that read, a request made right after this one would go before it.
        let _ = Box::pin(self.refresh_lists_when_due()).await;
        Ok(SentRequest {
            delivery: self.delivered(&msg_id, Initiator::User).await,
            msg_id,
            request,
            gave_way: false,
        })
    }

    /// Have `msg_id`, recorded and queued, sent right after the call, and answer where it is
    /// now. One that can't be sent now stays queued for the next flush, and the call still
    /// reports it sent, so the caller doesn't send a second message. So does a store that can't
    /// say now how far it got: [`Paykit::message_delivery`] says it later.
    pub(crate) async fn delivered(&mut self, msg_id: &str, by: Initiator) -> MessageDelivery {
        let delivery = match self.send_message(msg_id, by).await {
            Ok(Some(delivery)) => Some(delivery),
            _ => self.app.delivery(msg_id).await.ok().flatten(),
        };
        delivery.map_or(QUEUED, MessageDelivery::of)
    }

    /// Where the message this app sent as `msg_id` is now, such as a request after the
    /// flushes since [`Paykit::send_request`], or a payment's proof: for example "waiting for
    /// them to admit you" ([`MessageDelivery::WaitingForAdmission`]), as the client answers
    /// it. A request whose batch the client still keeps is [`MessageDelivery::Kept`]; one
    /// whose kept batch it dropped is [`MessageDelivery::Failed`], with the drop's time,
    /// for [`pubky_dispatch_client::app::SENT_RETENTION_MS`] from that time, whether or not
    /// the host acknowledged the client's event about it.
    ///
    /// `None` is a message the client keeps nothing of: one accepted or ended longer ago
    /// than that retention, or queued before a restore. It never says the message was never
    /// sent, nor that sending it again is safe: the host reads the state it would change
    /// first, such as [`Paykit::payee_activity`] for a request.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn message_delivery(&self, msg_id: &str) -> Result<Option<MessageDelivery>> {
        Ok(self.app.delivery(msg_id).await?.map(MessageDelivery::of))
    }

    /// Have the queued message `msg_id` tried once now, however long [`Paykit::flush`] leaves
    /// it alone: one refused as not admitted or not current is tried by every flush only for
    /// [`pubky_dispatch_client::app::UNDELIVERABLE_QUICK_MS`], and seldom after that. The call
    /// asks no contact's server: the message goes with the steps the host makes next
    /// ([`Paykit::work_due`]). It answers where the message stood before that try, as
    /// [`Paykit::message_delivery`] does.
    ///
    /// Call it only for a message somebody waits for, such as a request whose payment window
    /// is open. A shop's server may call it repeatedly for such a request until the buyer's
    /// inbox accepts it or the window ends; an app calls it when the user says the recipient
    /// has added them. While the recipient doesn't admit the sender, each call is one request
    /// to that contact's Dispatch. So is each call while that Dispatch asked for a wait
    /// (`429 rate_limited`), after which the message goes without one. Don't call it for every
    /// queued message: the flushes try those.
    ///
    /// It is for a message's first delivery. A re-send goes only while the copy of the deny
    /// list is fresh, and nothing reads that list for this call: with an old copy the re-send
    /// waits for the next [`Paykit::flush`] (Paykit spec 8.1).
    ///
    /// Nothing is sent of a message accepted or failed already, or one whose batch the client
    /// still keeps, and the call answers so. A message held, such as one to a contact blocked
    /// since, stays queued (Paykit spec 8.1, "Messages already queued"). `None` is as for
    /// [`Paykit::message_delivery`].
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::AppRemoved`] in a removed app; after a
    /// restore, the first read's failure or the Dispatch client's `NotNow` refusal while that
    /// read can't settle yet; a store failure or an alarm.
    pub async fn retry_delivery(&mut self, msg_id: &str) -> Result<Option<MessageDelivery>> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        // The try can end a message a restore carried: what that owes is recorded first, as
        // before a flush (Paykit spec 7.2).
        on_heap(|| self.carried_lists_owed()).await?;
        on_heap(|| self.give_up_expired_held()).await?;
        let delivery = on_heap(|| self.send_message(msg_id, Initiator::User)).await?;
        Ok(delivery.map(MessageDelivery::of))
    }

    /// The payee's record at `record`, bound under its policy, with its target.
    pub(crate) async fn payee_record(
        &self,
        record: &[u8; 32],
    ) -> Result<(ActivityTarget, ActivityRecord)> {
        let held = self
            .activity_write_base(record)
            .await?
            .ok_or(Refusal::NotFound)?;
        self.bound_payee_record(&held)
    }

    /// The accepted signed contents, bound to this key, for display and for identifying
    /// the immutable recipient of a request even when its mutable activity is disputed.
    pub(crate) fn bound_payee_record(
        &self,
        held: &pubky_dispatch_client::app::SharedRecord,
    ) -> Result<(ActivityTarget, ActivityRecord)> {
        let label = Collection::PayeeActivity
            .policy_label(&held.policy)
            .ok_or(Refusal::NotFound)?;
        let bound = self
            .bind_held(held, ActivitySide::Payee, label.as_ref())
            .ok_or(Refusal::NotFound)?;
        let target = ActivityTarget::of_payee_record(&bound, &self.identity(), label.as_ref())?;
        Ok((target, bound))
    }

    /// Every request this identity sent and payment without a request it received, from the
    /// `payee_activity` records this app holds (Paykit spec 6). A record that doesn't bind is
    /// left out, as a reader doesn't act on it (Paykit wire 5.3), and counted in
    /// [`ActivityList::left_out`].
    ///
    /// Until the records are listed, [`ActivityList::complete`] is `false`: a host that decides by
    /// this list, such as whether an order was paid or a request ever went out, waits for it.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn payee_activity(&self) -> Result<ActivityList<PayeeActivity>> {
        let filed = self.filed_records(ActivitySide::Payee).await?;
        let complete = self.all_listed().await?;
        self.payee_activity_with(filed, complete).await
    }

    /// [`Paykit::payee_activity`] by the records this app holds alone, without the payments that
    /// moved: for the work that looks for open requests, so that it doesn't read them all. Refused
    /// while the records aren't listed.
    pub(crate) async fn held_payee_activity(&self) -> Result<ActivityList<PayeeActivity>> {
        self.refuse_while_unlisted().await?;
        self.payee_activity_with(FiledRecords::default(), true)
            .await
    }

    async fn payee_activity_with(
        &self,
        filed: FiledRecords,
        complete: bool,
    ) -> Result<ActivityList<PayeeActivity>> {
        let PayeeRecords {
            bound,
            credited,
            left_out,
            not_loaded,
        } = self.read_payee_records(filed).await?;
        // Each record was read and bound once, under the label its policy gives it, and its
        // period records are found among the same bound records, as `periods_of` finds them.
        let mut periods = self.group_periods(
            bound
                .iter()
                .map(|one| (one.key, one.label.as_ref(), &one.record)),
        )?;
        let shared = bound.iter().map(|one| (one.key, one.held.as_ref()));
        let shared: std::collections::HashMap<_, _> = shared.collect();
        let pauses = self.kept_pauses().await?;
        let mut out = Vec::new();
        for ShownRecord {
            key, label, record, ..
        } in &bound
        {
            // A period record is shown with its request's.
            if record.request.is_none()
                && record
                    .binding()
                    .is_ok_and(|b| matches!(b, RecordBinding::Period { .. }))
            {
                continue;
            }
            let mut view = payee_view(*key, record, None, credited.contains(key));
            let children = periods.remove(key).unwrap_or_default();
            view.periods = crate::periods::period_views(&children, record);
            if let Some((request, _)) = request_of(record) {
                let (own, hash) = (self.identity(), request.hash());
                crate::periods::show_noted(&mut view.periods, record, |period| {
                    let natural = natural_key::period_record(&own, &hash, period.start_secs());
                    self.activity_key(&ActivityTarget::payee(natural, label.as_ref()))
                })?;
            }
            for period in &mut view.periods {
                if credited.contains(&period.record) {
                    (period.paid, period.credited) = (true, true);
                }
            }
            // Shown divergent when its record, or one of its period records, is paused or
            // its latest view divergent (Paykit spec 6).
            let mut divergent = false;
            for key in std::iter::once(*key).chain(view.periods.iter().map(|p| p.record)) {
                let read;
                let held = match shared.get(&key) {
                    Some(held) => *held,
                    // The app may hold one there that it can't show.
                    None => {
                        read = self.app.shared_record(&key).await?;
                        read.as_ref()
                    }
                };
                let pause = on_heap(|| self.pause_in_list(&pauses, &key, held)).await?;
                divergent |= pause.paused || pause.divergent;
            }
            view.divergent = divergent;
            out.push(view);
        }
        Ok(ActivityList {
            entries: out,
            left_out,
            not_loaded,
            complete,
        })
    }

    /// The `payee_activity` records this app holds that bind, with those its user may credit a
    /// kept proof to by hand ([`Paykit::credits_by_hand`]) and those of `filed`, how many don't,
    /// and how many moved ones aren't loaded.
    async fn read_payee_records(&self, mut filed: FiledRecords) -> Result<PayeeRecords> {
        let mut by_hand: std::collections::BTreeMap<_, _> = on_heap(|| self.credits_by_hand())
            .await?
            .into_iter()
            .map(|one| (one.record, one))
            .collect();
        // A payment that moved is shown by its file, not by a proof that came for it since.
        by_hand.retain(|record, _| !filed.decides(record));
        let mut bound = Vec::new();
        let mut left_out = 0;
        let mut held = self
            .app
            .records_of(Collection::PayeeActivity.name())
            .await?;
        self.make_room(held.len());
        // Before a copy over a delete may count as a record still here, for display.
        let mut credited = self.credited_copies(&held).await?;
        if let Some(side) = filed.side {
            self.show_expired(&mut held, side).await?;
        }
        filed.leave_deleted(&held);
        let here = filed.here(&held);
        for record in by_hand.keys() {
            filed.leave(record);
        }
        for held in held {
            if let Some(one) = by_hand.remove(&held.key) {
                bound.push(ShownRecord::by_hand(one, Some(held)));
                continue;
            }
            // A record that doesn't open or bind isn't acted on (Paykit wire 5.3): it is left out,
            // unless its history file shows it. A failure to read it is not.
            let label = Collection::PayeeActivity.policy_label(&held.policy);
            let record = label
                .as_ref()
                .and_then(|label| self.bind_shown(&held, ActivitySide::Payee, label.as_ref()))
                // A copy over a delete may lack a proof written since: it isn't shown as unpaid,
                // but for an expired request ([`Paykit::show_expired`]). A recurring request's own
                // record never says whether something was paid.
                .filter(|record| {
                    !crate::history::is_over_a_delete(&held)
                        || credited.contains(&held.key)
                        || record.proof.is_some()
                        || rejected(record)
                        || cancelled(record)
                        || request_of(record).is_some_and(|(_, body)| body.is_recurring())
                });
            match self.list_shown(&mut filed, &held, record).await? {
                Some(record) => bound.push(ShownRecord {
                    key: held.key,
                    label: label.flatten(),
                    held: Some(held),
                    record,
                }),
                None => left_out += usize::from(self.is_left_out(&held).await?),
            }
        }
        bound.extend(
            by_hand
                .into_values()
                .map(|one| ShownRecord::by_hand(one, None)),
        );
        bound.extend(self.list_rest(&mut filed).await?);
        let not_loaded = self.not_loaded(here, &bound).await?;
        credited.extend(self.marked_without_a_record(&bound).await?);
        bound.sort_by_cached_key(|one| pubky_dispatch_core::enc::b64(&one.key));
        Ok(PayeeRecords {
            bound,
            credited,
            left_out,
            not_loaded,
        })
    }

    /// The payee's own check of the proof in `record` (Paykit spec 8.1 step 4): the verified
    /// payment time, or `None` when the payment method doesn't confirm it. A Billing Period's
    /// endpoint is the request's, except that with per-period endpoints a later period is
    /// paid only to the destination of the valid details its proof names, so one paid
    /// elsewhere is `None`. An identifier absent from the selected endpoints, excluded by
    /// the request, or naming an app other than that
    /// source's signed owner is refused before the method's check. Named per-period rates
    /// price the payment through the same conversion rule as the payer's. The method's
    /// verified payment time must precede a selected details destination's expiry and, for
    /// a rate-priced payment, lie within those details' inclusive signed rate interval.
    /// Without fixed endpoints, the method verifies the destination itself.
    ///
    /// **One payment, one occurrence**, as in v0.1: a payment whose settlement this app has
    /// credited to another request, Billing Period or payment without a request, of any payer, is
    /// `None` too: that record's receipt is for the settlement the record names, and also for the
    /// one the payment method named for its proof when the app took it, or names now if it
    /// couldn't then (Paykit wire 5.3, Settlement credited). The proof checked stays in its record
    /// and gets no receipt. Its settlement is the one the payment method names
    /// ([`crate::Rail::settlement_id`]): whether one transaction can pay two occurrences is the
    /// method's rule, not Paykit's. A proof without a receipt, such as late evidence, credits
    /// nothing. When two occurrences present one settlement, either may be credited.
    ///
    /// Only a `None` for a settlement credited to another occurrence raises
    /// [`crate::NoticeKind::SettlementCreditedElsewhere`], naming this record and its proof,
    /// once per record and proof (Paykit spec 8.1 step 4), so the host can tell it from any
    /// other `None`: a payment the method doesn't confirm, a proof outside the request's
    /// terms, or an occurrence a retained receipt credits already while its record holds no
    /// receipt. Those raise no notice. The notice tells only that the settlement the
    /// proof names is credited to another occurrence: the app may know that from its
    /// retained receipts or other records before its payment method checks this proof, so
    /// it doesn't say the proof is valid.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] for a record without a proof; [`Refusal::NotNow`] for a record
    /// whose value waits for its key, and for a Billing Period's record whose request record
    /// the app holds but can't open or bind yet; [`Refusal::MaybeCredited`] while whether
    /// another record credits the settlement can't be told, or for a proof of an old payment
    /// whose record may have been moved to the Homeserver, credited (Paykit spec 6.1, "A late
    /// message or payment");
    /// [`Refusal::DispatchUnavailable`] while the settlement's bucket can't be read for now,
    /// or, when its mark names this occurrence, the record another own app credited it in,
    /// with no notice: call again once the Dispatch answers;
    /// [`Refusal::PaymentTimeOutside`] for a payment the method verified at a time the
    /// occurrence doesn't allow: before the request's `created_at` less the method's declared
    /// tolerance, after its payment deadline, or outside the validity of the destination or
    /// rates it was paid by, unless the record holds its receipt already; the rail's errors.
    /// [`Paykit::confirm_payment`] runs these checks too, and refuses further as its own list
    /// says. This call also refuses with [`Refusal::SettlementBucketFull`] when the
    /// settlement's bucket can't take its mark, and [`Refusal::HeldForUser`] with
    /// [`crate::HeldForUserReason::RecordUnreadable`] while the record's current write wasn't
    /// accepted, or the settlement's mark names this occurrence and the record shows no
    /// receipt. It reads the settlement's bucket and can raise
    /// [`crate::NoticeKind::CreditNeedsUser`] and [`crate::NoticeKind::SettlementBucketFull`].
    /// Only [`Paykit::confirm_payment_with`] carries the user's confirmation.
    pub async fn verify_payment(&mut self, record: &[u8; 32]) -> Result<Option<u64>> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        on_heap(|| self.verify_payment_inner(record)).await
    }

    async fn verify_payment_inner(&mut self, record: &[u8; 32]) -> Result<Option<u64>> {
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        // One answer of the method per proof for the rest of the call, begun after the first
        // read, whose receive keeps and then forgets its own.
        let _answers = self.begin_call_answers();
        // A record not open yet opens with its earliest waiting proof that may open it,
        // the proof alone, before the check (Paykit spec 8.4, "Opened once verified").
        if self.credit_input(record).await?.is_none()
            && on_heap(|| self.credit_by_hand(record)).await?.is_none()
            && !on_heap(|| self.open_waiting_at(record)).await?
        {
            return Ok(None);
        }
        // The check goes on the heap, as `receive`'s steps do: it nests deep.
        Ok(on_heap(|| self.verified(record, false, false))
            .await?
            .map(|credit| credit.paid_at))
    }

    /// Credit uses the accepted service write for both the proof and its request.
    /// A newer refused write may have changed the proof, receipt or restriction.
    pub(crate) async fn credit_input(
        &self,
        key: &[u8; 32],
    ) -> Result<Option<pubky_dispatch_client::app::SharedRecord>> {
        let held = self.activity_write_base(key).await?;
        let refused = |r: &pubky_dispatch_client::app::SharedRecord| {
            r.flagged || r.not_taken && !crate::history::is_over_a_delete(r)
        };
        if held.as_ref().is_some_and(refused) {
            return Err(payee_activity_not_accepted());
        }
        Ok(held)
    }

    /// The proof the user may credit by hand to `record` ([`Paykit::credits_by_hand`]).
    pub(crate) async fn credit_by_hand(&self, record: &[u8; 32]) -> Result<Option<CreditByHand>> {
        let all = self.credits_by_hand().await?;
        Ok(all.into_iter().find(|one| one.record == *record))
    }

    /// The amount the payer computed for the endpoint its `proof` names, by the same rule
    /// (Paykit spec 7.2 step 1), with this app's payment method's unit, and the interval its
    /// rates hold in: the request's amount, rounded up once to the unit of an endpoint of its
    /// asset; under fixed rates or those of the period details `named`, only the computed
    /// amount is credited. `None` for an endpoint the terms leave unusable.
    fn amount_owed(
        &self,
        stored_request: &StoredMessage,
        request: &PaymentRequest,
        named: Option<&StoredMessage>,
        proof: &PaymentProof,
    ) -> Option<(PaymentAmount, Option<(u64, u64)>)> {
        let request_ref = RequestRef {
            payee: self.identity(),
            request_hash: stored_request.hash(),
        };
        let mut pricing = crate::pay::Pricing::of_request(
            request,
            request_ref,
            proof.billing_period,
            Initiator::User,
        );
        if let (Some(Conversion::PerPeriod), Some(stored)) = (request.conversion.as_ref(), named) {
            pricing = pricing.with_period_rates(vec![stored]);
        }
        let (price, source) =
            pricing.price(&*self.rail, &proof.payment_endpoint_identifier, |_| true);
        match price {
            crate::conversion::Priced::Plain(amount)
            | crate::conversion::Priced::ByHand(amount) => Some((amount, None)),
            crate::conversion::Priced::ByRate { amount, .. } => {
                Some((amount, source.and_then(crate::periods::rate_window)))
            }
            crate::conversion::Priced::Unusable(_)
            | crate::conversion::Priced::AwaitsPeriodRates => None,
        }
    }

    /// The amount the payment of `proof`, the body of the proof message `stored`, must have
    /// reached: the one its request asks, as a credit expects it, or the proof's own for a
    /// payment without a request. `None` while the app holds no record that shows it.
    pub(crate) async fn amount_proven(
        &self,
        stored: &StoredMessage,
        proof: &PaymentProof,
    ) -> Result<Option<PaymentAmount>> {
        let Some(request_hash) = stored.message().refs.first() else {
            return Ok(proof.amount.clone());
        };
        let own = self.identity();
        let target = ActivityTarget::payee(
            natural_key::request_record(&own, request_hash),
            proof.label.as_ref(),
        );
        let Some(parent) = self.held_activity(&target).await? else {
            return Ok(None);
        };
        let at = crate::receive::period_or_request(&own, &target, &parent, stored, request_hash);
        let period = match at {
            Some(at) if at != target => self.held_activity(&at).await?,
            Some(_) => None,
            None => return Ok(None),
        };
        let Some((stored_request, request)) = request_of(&parent) else {
            return Ok(None);
        };
        let named = named_details(period.as_ref().unwrap_or(&parent), request, stored);
        let owed = self.amount_owed(stored_request, request, named.map(|(d, _)| d), proof);
        Ok(owed.map(|(amount, _)| amount))
    }

    /// [`Paykit::verify_payment`], the "can't tell" hold skipped when the user
    /// `maybe_credited_confirmed`.
    async fn verified(
        &mut self,
        record: &[u8; 32],
        maybe_credited_confirmed: bool,
        unmarked_credit_confirmed: bool,
    ) -> Result<Option<Box<VerifiedCredit>>> {
        let mut conditions = vec![self.app.record_condition(record).await?];
        let held = self.credit_input(record).await?;
        let deleted = held.as_ref().is_some_and(crate::history::read_deleted);
        let by_hand = match deleted || held.is_none() {
            true => on_heap(|| self.credit_by_hand(record)).await?,
            false => None,
        };
        let may_be_moved = deleted || by_hand.is_some();
        // A record not open yet is opened by this credit, at version 0, from its earliest
        // waiting proof that may open it, the receipt and the mark in the same batch (Paykit
        // spec 8.4, "Opened once verified" and "Who paid"; Paykit spec 6, First creation). One
        // that may have been moved is written so too, once its user confirmed.
        let (target, bound, kept) = match (by_hand, held) {
            (Some(one), _) => (one.target, one.activity, Some(one.kept)),
            (None, Some(held)) if crate::hold::awaits_key(&held.content) => {
                return Err(crate::hold::value_awaits_key())
            }
            (None, Some(held)) => {
                let (target, bound) = self.bound_payee_record(&held)?;
                (target, bound, None)
            }
            (None, None) => {
                let Some(one) = on_heap(|| self.opening_for(record)).await? else {
                    return Ok(None);
                };
                let Some(kept_key) = one.kept_key else {
                    return Ok(None);
                };
                let mut bound = activity::opened(&one.target, one.stored.sender());
                activity::place(&mut bound, Role::Proof, one.stored.clone());
                let kept = KeptProof {
                    kept_key,
                    stored: one.stored,
                    order: one.order,
                };
                (one.target, bound, Some(kept))
            }
        };
        let proof_stored = bound.proof.as_ref().ok_or(Refusal::NotFound)?;
        let Body::PaymentProof(proof) = proof_stored.body() else {
            return Err(Refusal::NotFound.into());
        };
        let parent = self.payee_period_parent(&target, &bound);
        let binding = bound.binding()?;
        if let Some(parent) = &parent {
            // After a delete, only the request's record read since shows whether the period was
            // credited (Paykit spec 6.1, "Not here"). With a receipt, the copy shows it.
            if let RecordBinding::Period { billing_period, .. } = &binding {
                if bound.receipt.is_none() {
                    on_heap(|| self.read_note_after_delete(parent, &target, *billing_period))
                        .await?;
                }
            }
            let key = self.activity_key(parent)?;
            conditions.push(self.app.record_condition(&key).await?);
        }
        // A Billing Period's proof is of its request, whose record is the request's own; the
        // request decides whether its own destination or the named period details'
        // destination serves this occurrence (Paykit spec 8.2).
        let request_record = self.payee_request_record(&target, &bound).await?;
        let id = &proof.payment_endpoint_identifier;
        // A payment without a request is credited only to a sender this app's own method
        // states paid it, for the payment it confirms: one that doesn't declare that it
        // states who paid is asked nothing, and nothing is credited, marked, receipted or
        // told (Paykit spec 8.4, "Who paid"; 8.1 step 4).
        let unrequested_credit = binding == RecordBinding::Unrequested && bound.receipt.is_none();
        if unrequested_credit && !self.states_payer(id) {
            return Ok(None);
        }
        let payment = match request_record.as_ref() {
            Some(parent) => {
                let Some((stored_request, request)) =
                    crate::periods::request_for_payment(parent, &bound, &binding)
                else {
                    return Ok(None);
                };
                if request
                    .accepted_payment_endpoint_identifiers
                    .as_ref()
                    .is_some_and(|accepted| !accepted.contains(id))
                {
                    return Ok(None);
                }
                // Named period endpoints do not relax the request's required app
                // (Paykit wire 4.5); this restriction applies to every destination source.
                if matches!(&request.destination, RequestDestination::RequiredApp(app)
                    if *app != proof.payment_app_id)
                {
                    return Ok(None);
                }
                // Invalid details have no effect (Paykit wire 4.9, 5.3). The request
                // still supplies a destination where its period rules permit it.
                let named_details = named_details(&bound, request, proof_stored);
                // With per-period endpoints, the request's own serve only its first Billing
                // Period: a later one is credited only for a payment to the destination of
                // the period details its proof names (Paykit spec 8.2).
                let first = request
                    .recurrence
                    .as_ref()
                    .map(paykit_lib::periods::Recurrence::first)
                    .transpose()?;
                let later_period = request.per_period_endpoints
                    && proof.billing_period.is_some_and(|period| {
                        first.is_none_or(|first| first.starts_at != period.starts_at)
                    });
                // Named rates remain usable independently of the destination. The details'
                // endpoints, owner and expiry apply together, only to those later periods.
                let from_details =
                    named_details
                        .filter(|_| later_period)
                        .and_then(|(stored, details)| {
                            details.payment_endpoints.as_ref().map(|endpoints| {
                                (stored.message().from.app_id, endpoints, details.expires_at)
                            })
                        });
                let destination_expires = from_details.map(|(_, _, expires)| expires);
                if later_period && from_details.is_none() {
                    return Ok(None);
                }
                // An endpoint map and its signed owner are one destination source (Paykit
                // wire 4.4). Select them together before looking up the identifier; neither
                // an absent identifier nor another app falls back to another source.
                let endpoints = match from_details {
                    Some((owner, endpoints, _)) => Some((owner, endpoints)),
                    None => match &request.destination {
                        RequestDestination::Endpoints(endpoints) => {
                            Some((stored_request.message().from.app_id, endpoints))
                        }
                        RequestDestination::RequiredApp(_) | RequestDestination::Any => None,
                    },
                };
                let payload = match endpoints {
                    Some((owner, endpoints)) => {
                        if owner != proof.payment_app_id {
                            return Ok(None);
                        }
                        match endpoints.get(id) {
                            Some(payload) => Some(payload.clone()),
                            None => return Ok(None),
                        }
                    }
                    None => None,
                };
                // The payee checks the method's verified payment time below, even when
                // the proof arrives after the period rate expired.
                let Some((amount, rate_window)) = self.amount_owed(
                    stored_request,
                    request,
                    named_details.map(|(stored, _)| stored),
                    proof,
                ) else {
                    return Ok(None);
                };
                // The last payment time the occurrence allows, inclusive: a Billing Period's
                // deadline, or a one-time request's payment deadline (Paykit spec 7.1). The
                // proposal expiry bounds the attempt only (Paykit wire 4.5), so a payment
                // started inside it and settled just after is still credited, as in v0.1.
                let deadline = match binding {
                    RecordBinding::Period { billing_period, .. } => {
                        request.period_payment_deadline(&billing_period)?
                    }
                    RecordBinding::Request { .. } => request.payment_deadline_ms(),
                    RecordBinding::Unrequested => None,
                };
                // Evidence dated before the request doesn't prove it, less the tolerance the
                // payment method declares for evidence dated early (Paykit spec 7.1, "Not
                // before the request"): the request's signed `created_at`, which every own app
                // reads alike, is the time the payee recorded it.
                let not_before = stored_request
                    .message()
                    .created_at_ms
                    .saturating_sub(self.rail.declaration().payment_time_tolerance_ms);
                (
                    amount,
                    payload,
                    destination_expires,
                    rate_window,
                    deadline,
                    Some(not_before),
                    Some(stored_request.message().created_at_ms),
                )
            }
            // A period record whose request record the app holds but can't open or bind yet,
            // as `payer_request` answers for a request record held but not open: a wait while
            // it is sealed under a scope key the app doesn't hold, a hold on that record while
            // its value doesn't read; the credit is tried again once it opens.
            None if self.request_record_held(&target, &bound).await? => {
                return Err(self.request_record_not_open(&target, &bound).await?.into());
            }
            None if binding == RecordBinding::Unrequested => (
                proof.amount.clone().ok_or(Refusal::NotFound)?,
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            None => return Err(Refusal::NotFound.into()),
        };
        let (
            amount,
            payload,
            destination_expires,
            rate_window,
            deadline,
            not_before,
            request_created_at_ms,
        ) = payment;
        // A proof naming a version of this app's own list is credited only for the payload
        // that version offered its sender, while the app keeps the offer, and the method is
        // handed that payload. A receipt the record holds already stands: another own app
        // checks such a proof by its method alone (Paykit spec 8.4, "Only what it offered").
        let offered = match self.list_offer_of(proof_stored, proof).await? {
            OfferNamed::Payload(offered)
                if payload.as_ref().is_none_or(|named| *named == offered) =>
            {
                Some(offered)
            }
            OfferNamed::Payload(_) | OfferNamed::NotOffered if bound.receipt.is_none() => {
                return Ok(None)
            }
            _ => payload.clone(),
        };
        let mut check = ProofCheck::of(proof_stored, proof, self.identity(), offered, amount);
        // A method that can't say now which settlement the proof names hasn't named none:
        // nothing is credited by the proof until it answers, and the user isn't asked to
        // credit it by hand meanwhile (Paykit wire 1.5).
        let settlement_id = match self.settlement_answer_of(
            proof_stored,
            &proof.payment_endpoint_identifier,
            &proof.proof,
        ) {
            crate::rail::Settled::Named(id) => Some(id),
            crate::rail::Settled::NotNow => return Ok(None),
            crate::rail::Settled::NoSettlement => None,
        };
        // The period is credited by the note in its request's record, under a record that moved:
        // this one, opened since, gets no second credit (Paykit spec 6.1, "Paid periods").
        let noted = match (&request_record, &binding) {
            (Some(parent), RecordBinding::Period { billing_period, .. }) => {
                parent.paid_periods.notes(billing_period.start_secs())
            }
            _ => false,
        };
        if noted && bound.receipt.is_none() {
            let settlement = settlement_id.map_or(
                crate::rail::Settled::NoSettlement,
                crate::rail::Settled::Named,
            );
            on_heap(|| self.tell_second_payment(&target, settlement, bound.counterparty)).await?;
            return Ok(None);
        }
        // The record here may be an older copy than one that was moved: a payment credited there
        // isn't credited again (Paykit spec 6.1, "Here counts").
        if self.credited_in_files(&target, &bound)? {
            return Ok(None);
        }
        // A payment without a request is credited only as the settlement its record names,
        // and only when this app's own method names that one: another own app that recorded a
        // false one gives it no credit (Paykit spec 8.1 step 4).
        if unrequested_credit
            && settlement_id.as_ref() != bound.settlement.as_ref().and_then(RecordedSettlement::id)
        {
            return Ok(None);
        }
        // With a receipt that stands, what the method doesn't confirm for the payload offered
        // is asked without it, as the app that wrote the receipt may have asked. What it does
        // confirm is its answer: it isn't asked the same again.
        let mut confirmed_as_offered = None;
        if bound.receipt.is_some() && check.payload != payload {
            confirmed_as_offered = self.rail.verify(check.clone()).await?;
            if confirmed_as_offered.is_none() {
                check.payload = payload;
            }
        }
        // For a payment without a request, the method confirms the payment and states who
        // paid it before anything is told of its settlement: a proof whose sender it doesn't
        // state paid it is credited nothing and raises no notice, whether or not another
        // occurrence holds the settlement (Paykit spec 8.4, "Who paid").
        let confirmed = if unrequested_credit {
            let Some(paid_at) = self.rail.verify(check.clone()).await? else {
                return Ok(None);
            };
            match self
                .who_paid(proof_stored, check.clone(), bound.counterparty)
                .await
            {
                crate::waiting::WhoPaid::Sender => Some(paid_at),
                crate::waiting::WhoPaid::NotDeclared
                | crate::waiting::WhoPaid::NotSender
                | crate::waiting::WhoPaid::NotNow => return Ok(None),
            }
        } else {
            confirmed_as_offered
        };
        // The settlement this proof names is credited to another occurrence: the record keeps
        // the proof without a receipt, and the user is told, once per record and proof
        // (Paykit spec 8.1 step 4). Before the method's check, this tells only where the
        // settlement is credited, not that this proof is valid.
        let credited_elsewhere = crate::SettlementSubject::CreditedElsewhere {
            record: *record,
            proof: proof_stored.hash(),
        };
        let mut other_uncertain = false;
        if bound.receipt.is_none() {
            // Who the settlement is credited to, the one answer of it, for the retained
            // receipts of other occurrences beside this one's own.
            let standing = match settlement_id.as_ref() {
                Some(settlement) => on_heap(|| self.standing_of(settlement)).await?,
                None => crate::waiting::Standing::default(),
            };
            match on_heap(|| self.retained_credit(record, &standing)).await? {
                RetainedCredit::ThisOccurrence => return Ok(None),
                RetainedCredit::OtherOccurrence => {
                    self.raise_settlement_notice(credited_elsewhere, bound.counterparty)
                        .await?;
                    return Ok(None);
                }
                RetainedCredit::None => {}
            }
            if let Some(settlement) = settlement_id.as_ref() {
                match on_heap(|| {
                    self.other_credit(record, &bound.counterparty, settlement, &standing)
                })
                .await?
                {
                    OtherCredit::Credited => {
                        self.raise_settlement_notice(credited_elsewhere, bound.counterparty)
                            .await?;
                        return Ok(None);
                    }
                    OtherCredit::CantTell => other_uncertain = true,
                    _ => {}
                }
            }
        }
        // The method's evidence dates the payment, never this proof's arrival. It must be
        // no earlier than the request, within the method's tolerance, and no later than the
        // occurrence's deadline. A details destination must be unexpired; rates include both
        // signed interval boundaries (Paykit spec 7.1, 7.2, 8.2, Paykit wire 4.9). Same-asset
        // payments use no rate interval. The tolerance widens only the lower bound.
        let paid_at = match confirmed {
            Some(paid_at) => paid_at,
            None => match self.rail.verify(check).await? {
                Some(paid_at) => paid_at,
                None => return Ok(None),
            },
        };
        let in_time = not_before.is_none_or(|earliest| paid_at >= earliest)
            && deadline.is_none_or(|deadline| paid_at <= deadline)
            && destination_expires.is_none_or(|expires| paid_at < expires)
            && rate_window.is_none_or(|(start, expires)| {
                paykit_lib::periods::rates_apply(start, expires, paid_at)
            });
        // The method verified the payment, but not within what the occurrence allows: the
        // evidence is flagged, never credited on its own (Paykit spec 7.1, "Not before the
        // request"). The funds are the payee's received funds all the same.
        // A record that holds the receipt already is credited: another own app's method may
        // date the evidence differently, and the credit stands (Paykit spec 8.1 step 4).
        if bound.receipt.is_none() && !in_time {
            return Err(Refusal::PaymentTimeOutside {
                paid_at_ms: paid_at,
            }
            .into());
        }
        let settlement = if bound.receipt.is_some() {
            None
        } else {
            let loss_state = self.loss_state().await?;
            let loss = loss_state.real_boundary();
            let unverified = matches!(loss_state, crate::loss::LossState::Unverified { .. });
            // After a provider loss or unproved chain gap, an occurrence whose parent request
            // predates the loss (within the clock tolerance) may already have been credited at
            // the lost service with another settlement, even if this proof settled after
            // `uncertain_until_ms` (Paykit spec 6, "Continuous history" and "Missing history";
            // Paykit spec 7.3).
            let occurrence_uncertain = loss.is_some_and(|loss| match binding {
                RecordBinding::Period { .. } | RecordBinding::Request { .. } => {
                    loss.occurrence_uncertain(request_created_at_ms)
                }
                RecordBinding::Unrequested => false,
            });
            // For a payment without a request the settlement's mark alone decides.
            let uncertain = loss.is_some_and(|loss| loss.settlement_uncertain(paid_at))
                || occurrence_uncertain
                || unverified
                || may_be_moved && binding != RecordBinding::Unrequested;
            // A payment without a request is never credited by hand and raises no
            // `CreditNeedsUser`: while its credit can't be made with its mark it credits
            // nothing, and is credited once the barrier clears, if it can (Paykit spec 8.1
            // step 4). Its bucket is read all the same, so a mark already there decides
            // first (Paykit wire 5.7, "Reading").
            let by_hand = binding != RecordBinding::Unrequested;
            let decision = if let Some(id) = &settlement_id {
                match on_heap(|| {
                    self.settlement_credit(
                        id.as_bytes(),
                        paid_at,
                        &target,
                        bound.counterparty,
                        binding,
                        crate::settlements::CreditConsent {
                            loss,
                            uncertain,
                            maybe_credited: maybe_credited_confirmed && by_hand,
                            unmarked: unmarked_credit_confirmed && by_hand,
                        },
                    )
                })
                .await?
                {
                    SettlementCredit::SameOccurrence => {
                        // A competing app stored the receipt in the same batch as this
                        // mark. Read and verify the signed activity before returning it. A
                        // value that opens and doesn't read shows no receipt either.
                        let read = self.app.read_record_fresh(&target.record_target()).await?;
                        let current = credited_record(read)?;
                        if !self
                            .bound_payee_record(&current)
                            .is_ok_and(|(_, credited)| credited.receipt.is_some())
                        {
                            return Err(credited_without_its_receipt());
                        }
                        return on_heap(|| {
                            self.verified(
                                record,
                                maybe_credited_confirmed,
                                unmarked_credit_confirmed,
                            )
                        })
                        .await;
                    }
                    SettlementCredit::AlreadyCredited => {
                        self.raise_settlement_notice(credited_elsewhere, bound.counterparty)
                            .await?;
                        return Ok(None);
                    }
                    SettlementCredit::Write(write) => Some(*write),
                    SettlementCredit::Uncredited => return Ok(None),
                }
            } else {
                None
            };
            if other_uncertain || uncertain || settlement_id.is_none() {
                // No mark decided it, and the user can't credit it by hand: it waits.
                if !by_hand {
                    return Ok(None);
                }
                let subject = match &settlement_id {
                    Some(id) => crate::SettlementSubject::Tag(paykit_lib::derive::settlement_tag(
                        self.app.naming_key(),
                        id.as_bytes(),
                    )),
                    None => crate::SettlementSubject::RequestedProof {
                        record: *record,
                        proof: proof_stored.hash(),
                    },
                };
                self.raise_settlement_notice(subject, bound.counterparty)
                    .await?;
                if !maybe_credited_confirmed {
                    return Err(Refusal::MaybeCredited.into());
                }
            }
            decision
        };
        // A credit that writes its record with a kept proof checks the proof's 30 days again on
        // the service time the bucket's read verified: a proof whose window ended meanwhile
        // writes nothing (Paykit spec 8.1, "Kept batch").
        if let Some(kept) = &kept {
            if self.past_its_window(kept.order).await? {
                return Ok(None);
            }
        }
        Ok(Some(Box::new(VerifiedCredit {
            paid_at,
            target,
            activity: bound,
            parent,
            conditions,
            named: settlement_id.map_or(RecordedSettlement::NoneNamed, RecordedSettlement::Named),
            settlement,
            kept,
            may_be_moved,
        })))
    }

    /// Whether another `payee_activity` record than `record` credits `settlement` from
    /// any payer, held live or by a retained receipt: the settlement's one answer of who it
    /// is credited to ([`Paykit::standing_of`], Paykit spec 6 and 8.1 step 4), by its
    /// one predicate ([`crate::waiting::Verdict`]). When the app cannot open a held value or
    /// its copy may lack records, it cannot tell whether another occurrence was credited. A
    /// record holding a different write at its held version refuses the credit, unless its key
    /// fixes it to another payer or settlement.
    async fn other_credit(
        &self,
        record: &[u8; 32],
        payer: &[u8; 32],
        settlement: &SettlementId,
        standing: &crate::waiting::Standing,
    ) -> Result<OtherCredit> {
        let verdict = standing.verdict(record);
        if verdict.credited_elsewhere {
            return Ok(OtherCredit::Credited);
        }
        for key in &verdict.disputed {
            // A failure to read it is the call's error, never "no other credit".
            let other = match self.app.shared_record(key).await? {
                Some(held) if held.content.value().is_some() => {
                    match self.bound_payee_record(&held) {
                        Ok(bound) => Some(bound),
                        Err(PaykitError::Refused(Refusal::NotFound) | PaykitError::Lib(_)) => None,
                        Err(error) => return Err(error),
                    }
                }
                _ => None,
            };
            if let Some((target, other)) = &other {
                if self
                    .disputed_credit_unrelated(target, other, payer, settlement)
                    .await?
                {
                    continue;
                }
            }
            return Err(crate::records::activity_base_refusal());
        }
        // Both callers list the records first ([`Paykit::records_known`]), which refuses
        // while the copy may lack records; held here all the same, a copy that may lack
        // records can't tell.
        Ok(
            if verdict.uncertain || self.side_unlisted(crate::hold::RecordSide::Payee).await? {
                OtherCredit::CantTell
            } else {
                OtherCredit::None
            },
        )
    }

    /// Exclude a disputed activity only from evidence fixed by its key. The signed
    /// request fixes the payer even when another write at its version is disputed.
    async fn disputed_credit_unrelated(
        &self,
        target: &ActivityTarget,
        other: &ActivityRecord,
        payer: &[u8; 32],
        settlement: &SettlementId,
    ) -> Result<bool> {
        // The accepted copy still holds this settlement's receipt. Another payer
        // on the requested payment does not resolve the disputed write.
        if self.credits_settlement(other, settlement) {
            return Ok(false);
        }
        if let Some(request) = &other.request {
            return Ok(request.message().to != *payer);
        }
        if let Some(target) = self.payee_period_parent(target, other) {
            let request = self.held_activity(&target).await?;
            return Ok(request
                .as_ref()
                .and_then(request_of)
                .is_some_and(|(signed, _)| signed.message().to != *payer));
        }
        // The key of a record of a payment without a request fixes the settlement it names.
        // This app's own method naming this one for its proof keeps it related all the same.
        Ok(!self.of_settlement(other, settlement))
    }

    /// Verify the proof in `record` and, when the payment method confirms it, send the
    /// payer a receipt (Paykit spec 8.1 step 4, Paykit wire 4.11), recorded in the record in
    /// the batch that queues it: a credit always leaves its receipt in the record. Returns
    /// the receipt's `msg_id`, or `None` when it credits nothing ([`Paykit::verify_payment`]).
    /// A payment credited already, by this or another own app, answers with the receipt the
    /// record holds, also while this app's own payment method can't tell of the payment; a
    /// receipt that doesn't verify, one of a record held as divergent, or one whose settlement
    /// isn't the one this app's method names is answered only once this method confirms the
    /// payment.
    /// Only a `None` whose settlement is credited to another occurrence already raises
    /// [`crate::NoticeKind::SettlementCreditedElsewhere`]; on some paths the app knows it
    /// before the method checks the proof. Any other `None` raises no notice and doesn't say
    /// why: the method may not confirm the payment, the proof may fall outside the request's
    /// terms, or a retained receipt may credit this occurrence already.
    ///
    /// # Errors
    ///
    /// As [`Paykit::verify_payment`]; the client's errors; [`crate::Refusal::Divergent`] while the
    /// record, or another of the same payer, was seen divergent and its user hasn't
    /// confirmed it as the refusal shows it, that it may hold a credit
    /// ([`crate::DivergentRecord::may_hold_credit`]), or the messages kept over it wait to
    /// be written, but never for a payment without a request, whose credit waits then
    /// (`None`), as it is never made by hand (Paykit spec 8.1 step 4);
    /// [`Refusal::SettlementBucketFull`], unless the user confirmed an unmarked credit, when
    /// the Dispatch refuses the write of the settlement's bucket without keeping the batch, as
    /// for its size (`too_large`, Paykit wire 5.7);
    /// [`PaykitError::SettlementNoticeUnavailable`] when a new bucket gets no record slot, so
    /// nothing is credited, and its warning can't be saved; [`PaykitError::Conflict`] when the
    /// record keeps changing under the write;
    /// [`Refusal::NotNow`] with [`crate::NotNowReason::CallAgain`] when the receipt's
    /// message ID was already used in the record.
    pub async fn confirm_payment(&mut self, record: &[u8; 32]) -> Result<Option<String>> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.confirm_payment_with(record, ReceiptDetails::new())
            .await
    }

    /// [`Paykit::confirm_payment`], the receipt carrying `details`: the payee's metadata
    /// and, for a payment without a request, its reference for it (Paykit spec 5, Paykit
    /// wire 4.11). A receipt already sent is not sent again, whatever `details` say.
    ///
    /// # Errors
    ///
    /// As [`Paykit::confirm_payment`]; [`PaykitError::Lib`] for a `payment_reference` on a
    /// receipt of a request, whose reference applies, with nothing sent. With
    /// [`ReceiptDetails::with_maybe_credited_confirmed`], [`Refusal::MaybeCredited`] isn't
    /// given while another record leaves it untold: the payment is credited unless a credit
    /// the app can see refuses it. No confirmation credits one whose bucket can't be read.
    pub async fn confirm_payment_with(
        &mut self,
        record: &[u8; 32],
        details: ReceiptDetails,
    ) -> Result<Option<String>> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        on_heap(|| self.confirm_payment_with_inner(record, details)).await
    }

    /// Read the records a credit of the payee's record at `record` writes over again, for an
    /// identity that has lost a provider ([`Paykit::lost_a_provider`]): the write ends a
    /// divergence at the Dispatch, and no condition of its batch finds one, so one this read is
    /// the first to show waits for the user ([`Paykit::refuse_credit_while_paused`]; Paykit spec
    /// 6, Divergent records). They are the record itself, where the app holds it or its delete,
    /// and for a Billing Period the request's where the app keeps a copy over its delete, which
    /// a credit by hand writes back too (Paykit spec 6.1, "A late message or payment"). A record
    /// the app can't open, or that is credited already, is left to [`Paykit::verified`], as is
    /// one it holds none of with no proof for its user to credit: no receipt goes over it.
    ///
    /// # Errors
    ///
    /// A read that fails: nothing is credited.
    async fn read_before_credit(&mut self, record: &[u8; 32]) -> Result<()> {
        let held = self.credit_input(record).await?;
        // Neither a record that isn't here nor a delete says of what: the proof its user credits
        // by hand does, as for `verified`.
        let by_hand = match held.as_ref().is_none_or(crate::history::read_deleted) {
            true => on_heap(|| self.credit_by_hand(record)).await?,
            false => None,
        };
        let (target, bound) = match (by_hand, &held) {
            (Some(one), _) => (one.target, one.activity),
            (None, Some(held))
                if held.content != RecordContent::Deleted
                    && !crate::hold::awaits_key(&held.content) =>
            {
                self.bound_payee_record(held)?
            }
            (None, _) => return Ok(()),
        };
        if bound.receipt.is_some() {
            return Ok(());
        }
        if held.is_some() {
            self.read_before_write(&target).await?;
        }
        match self.payee_period_parent(&target, &bound) {
            Some(parent) if self.kept_over_a_delete(&parent).await? => {
                self.read_before_write(&parent).await
            }
            _ => Ok(()),
        }
    }

    /// The payee's record at `record` as a credit builds on it ([`Paykit::credit_input`]),
    /// bound to its key: `None` when this app holds none or its delete alone, or can't open its
    /// value yet, which [`Paykit::verified`] decides.
    async fn credit_base(
        &self,
        record: &[u8; 32],
    ) -> Result<Option<(ActivityTarget, ActivityRecord)>> {
        match self.credit_input(record).await? {
            Some(held)
                if held.content != RecordContent::Deleted
                    && !crate::hold::awaits_key(&held.content) =>
            {
                self.bound_payee_record(&held).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// The `msg_id` of the receipt that stands in the payee's record at `record`: the payment
    /// is credited, by this or another own app, and a repeat of its credit answers with that
    /// receipt, whatever this app's own payment method can say of the payment now (Paykit spec
    /// 6, "Verified receipts"; 8.1 step 4). So the second till of a shop, whose method may not
    /// see what the first one's received, says what its list of sales says.
    ///
    /// `None` for a record with no receipt, and for a receipt that doesn't stand by itself:
    /// - it doesn't verify against the proof and the signed request
    ///   ([`Paykit::receipt_status`]);
    /// - the record is held as divergent, until the user has confirmed it
    ///   ([`crate::divergent::Pause::holds_receipt`]);
    /// - this app's method names another settlement for the proof than the record does (Paykit
    ///   wire 5.3, Settlement credited). A method that names none, or can't say now, shows
    ///   nothing against it.
    ///
    /// This never credits: without a receipt that stands, this app's own method decides
    /// ([`Paykit::verified`]).
    ///
    /// # Errors
    ///
    /// As [`Paykit::credit_input`]; a store failure.
    async fn standing_receipt(&mut self, record: &[u8; 32]) -> Result<Option<String>> {
        let Some((target, bound)) = self.credit_base(record).await? else {
            return Ok(None);
        };
        let (Some(receipt), Some(proof_stored)) = (&bound.receipt, &bound.proof) else {
            return Ok(None);
        };
        let status = self.receipt_status(&bound, target.label.as_ref()).await?;
        if status != crate::receipts::ReceiptBinding::Verified {
            return Ok(None);
        }
        let unrequested = bound.binding()? == RecordBinding::Unrequested;
        if self.pause_at(record).await?.holds_receipt(unrequested) {
            return Ok(None);
        }
        let recorded = bound.settlement.as_ref().and_then(RecordedSettlement::id);
        if let (Some(recorded), Body::PaymentProof(proof)) = (recorded, proof_stored.body()) {
            let named = self
                .settlement_answer_of(
                    proof_stored,
                    &proof.payment_endpoint_identifier,
                    &proof.proof,
                )
                .id();
            if named.is_some_and(|named| named != *recorded) {
                return Ok(None);
            }
        }
        Ok(Some(receipt.message().msg_id.clone()))
    }

    /// Read the record at `target` again before a write the user asked for goes over it, so
    /// the pause check that follows meets a divergence only the read shows (Paykit spec 6,
    /// Divergent records). A record the Dispatch doesn't hold, as one no app has uploaded since
    /// a loss, has none.
    ///
    /// # Errors
    ///
    /// A read that says nothing of the record now ([`unread`]).
    pub(crate) async fn read_before_write(&mut self, target: &ActivityTarget) -> Result<()> {
        match self.app.read_record_fresh(&target.record_target()).await? {
            RecordRead::Fresh(_) => Ok(()),
            RecordRead::Kept { reason, .. } => unread(&reason).map_or(Ok(()), Err),
            // A read a later client names.
            _ => Err(says_nothing_now(&KeptReason::Inconclusive)),
        }
    }

    async fn confirm_payment_with_inner(
        &mut self,
        record: &[u8; 32],
        details: ReceiptDetails,
    ) -> Result<Option<String>> {
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        // One answer of the method per proof for each prepared attempt: a retry starts from
        // nothing.
        let _answers = self.begin_call_answers();
        let confirmed = details.maybe_credited_confirmed.is_some();
        let mut tries = 0;
        let msg_id = loop {
            self.prepare_again();
            if self.lost_a_provider() {
                on_heap(|| self.read_before_credit(record)).await?;
            }
            if let Some(receipt) = on_heap(|| self.standing_receipt(record)).await? {
                return Ok(Some(receipt));
            }
            // A failed conditional write can reveal a deletion or a changed proof.
            let Some(credit) = on_heap(|| {
                self.verified(
                    record,
                    confirmed,
                    details.unmarked_credit_confirmed.is_some(),
                )
            })
            .await?
            else {
                return Ok(None);
            };
            let VerifiedCredit {
                target,
                mut activity,
                parent,
                conditions,
                named,
                settlement,
                kept,
                may_be_moved,
                ..
            } = *credit;
            let bound = &activity;
            if let Some(receipt) = &bound.receipt {
                return Ok(Some(receipt.message().msg_id.clone()));
            }
            let binding = bound.binding()?;
            // A credit waits for the user while this record, or another of the same
            // counterparty, is divergent or was seen so: its upload may hold a receipt of the
            // same settlement (Paykit spec 6, 8.1 step 4). A payment without a request is
            // never credited by hand: it waits meanwhile, with nothing to confirm.
            if !on_heap(|| {
                self.refuse_credit_while_paused(
                    record,
                    &bound.counterparty,
                    binding == RecordBinding::Unrequested,
                )
            })
            .await?
            {
                return Ok(None);
            }
            let proof_stored = bound.proof.as_ref().ok_or(Refusal::NotFound)?;
            let Body::PaymentProof(proof) = proof_stored.body() else {
                return Err(Refusal::NotFound.into());
            };
            let mut refs = vec![proof_stored.hash()];
            match binding {
                RecordBinding::Request { request_hash }
                | RecordBinding::Period { request_hash, .. } => refs.push(request_hash),
                RecordBinding::Unrequested => {}
            }
            // The receipt carries the proof's attempt and Billing Period (Paykit wire 4.11).
            let body = PaymentReceipt {
                attempt_id: proof.attempt_id,
                billing_period: proof.billing_period,
                metadata: details.metadata.clone(),
                payment_reference: details.payment_reference.clone(),
            }
            .to_body(refs.len())?;
            // Write the receipt into the same verified activity and queue it in that
            // batch. A changed proof or parent requires a fresh payment-method decision.
            let signed = self.sign_for_sale(
                &target,
                bound.counterparty,
                Kind::PaymentReceipt,
                refs,
                body,
            )?;
            let msg_id = signed.msg_id().to_owned();
            if !activity::place(&mut activity, Role::Receipt, self.own_copy(&signed)?) {
                return Err(Refusal::NotNow(crate::NotNowReason::CallAgain(
                    "the receipt message ID was already used",
                ))
                .into());
            }
            // The record names what its receipt is for in the write that stores it, so no
            // later reader depends on what its own method can answer (Paykit wire 5.3,
            // Settlement credited).
            activity.settlement = Some(named);
            let target = target.record_target();
            let entry = self
                .app
                .record_op(&target, Some(&activity.to_json()?), conditions)
                .await?;
            let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME).entry(entry);
            // A Billing Period's record is written back with its request's, if that isn't here
            // either (Paykit spec 6.1, "A late message or payment").
            if let Some(parent) = parent.as_ref().filter(|_| may_be_moved) {
                if self.kept_over_a_delete(parent).await? {
                    let request = self.held_activity(parent).await?;
                    let request = request.ok_or(Refusal::NotFound)?.to_json()?;
                    let parent = parent.record_target();
                    let write = self.app.record_op(&parent, Some(&request), Vec::new());
                    batch = batch.entry(write.await?);
                }
            }
            let delivery_marker = (!details.store_only)
                .then(|| key::receipt_batch(record, &signed.plaintext().hash(), &msg_id, false));
            // The write takes its kept proof with it (Paykit spec 8.4). Which proof a kept batch of
            // it writes the record with is marked exactly, for the bounds, the give-up and the
            // other proofs of the record: the batch's own ID at the proof's later-write marker when
            // it delivers nothing, otherwise a marker naming where its ID is kept, written before
            // the batch and removed by it.
            let mut opening_marker = None;
            // Where the client keeps this batch's ID: the receipt's delivery marker, or the
            // kept proof's later-write marker when the receipt is only stored.
            let mut kept_at = delivery_marker.clone();
            if let Some(one) = &kept {
                let mut tx = Tx::default();
                tx.delete(&one.kept_key);
                batch = batch.locals(tx.into_writes());
                let held = crate::stored::held_write(&one.stored);
                match &delivery_marker {
                    None => {
                        batch = crate::stored::holding(batch, &one.stored);
                        kept_at = Some(held);
                    }
                    Some(marker) => {
                        let at =
                            key::opening_batch(&one.stored.sender(), &one.stored.message().msg_id);
                        self.local_put(&at, &crate::waiting::OpeningBatch { at: marker.clone() })
                            .await?;
                        batch = batch.local(LocalWrite::Delete {
                            key: at.clone().into_bytes(),
                        });
                        opening_marker = Some(at);
                    }
                }
            }
            if let Some(marker) = &delivery_marker {
                batch = batch
                    .keep_id_at(marker.as_bytes().to_vec())
                    .local(LocalWrite::Delete {
                        key: marker.as_bytes().to_vec(),
                    });
                batch = batch.queue(signed);
            }
            let submitted = match settlement {
                Some(write) => {
                    on_heap(|| {
                        self.submit_settlement_credit(
                            batch,
                            write,
                            // Never by hand for a payment without a request (Paykit spec 8.1
                            // step 4).
                            details.unmarked_credit_confirmed.is_some()
                                && binding != RecordBinding::Unrequested,
                            kept_at.as_deref(),
                        )
                    })
                    .await
                }
                None => self.submit(batch).await.map_err(PaykitError::from),
            };
            let released = match &submitted {
                Ok(_) => Ok(()),
                Err(error) => {
                    on_heap(|| {
                        self.release_failed_receipt(
                            error,
                            &target,
                            kept_at.as_deref(),
                            delivery_marker.as_deref(),
                            opening_marker.as_deref(),
                        )
                    })
                    .await
                }
            };
            match submitted {
                Ok(_) => break msg_id,
                // The batch's own failure is the error, never the store's after it: what is
                // left goes at a later read, as after a stop here.
                Err(error) if released.is_err() => return Err(error),
                // The bucket's write refused for the value limit: a payment without a request
                // keeps its proof without a receipt, never credited by hand (Paykit spec 8.1
                // step 4).
                Err(PaykitError::Refused(Refusal::SettlementBucketFull { .. }))
                    if binding == RecordBinding::Unrequested =>
                {
                    return Ok(None);
                }
                Err(PaykitError::Client(error)) if error.code() == Some(ErrorCode::Conflict) => {
                    self.app.read_record(&target).await?;
                    if let Some(parent) = &parent {
                        self.app.read_record(&parent.record_target()).await?;
                    }
                    tries += 1;
                    if tries >= WRITE_TRIES {
                        return Err(conflict(error.into()));
                    }
                }
                Err(error) => return Err(error),
            }
        };
        if !details.store_only {
            // The receipt is recorded and queued: a failed try leaves it for the next flush.
            self.delivered(&msg_id, Initiator::Automatic).await;
        }
        Ok(Some(msg_id))
    }

    /// Settle what the receipt's batch that failed with `error` left at its markers: the one
    /// the client keeps its ID at, `kept_at`, the receipt's own when it is sent,
    /// `delivery_marker`, and the opening proof's then, `opening_marker`.
    async fn release_failed_receipt(
        &mut self,
        error: &PaykitError,
        target: &RecordTarget,
        kept_at: Option<&str>,
        delivery_marker: Option<&str>,
        opening_marker: Option<&str>,
    ) -> Result<()> {
        match (error.kept_batch(), delivery_marker) {
            // Preserve the original submission's ID even if saving its evidence fails.
            (Some(batch), Some(marker)) => {
                let _ = on_heap(|| self.remember_receipt_application(target, marker, batch)).await;
            }
            // Kept: its ID stays where the client saved it, with the batch.
            (Some(_), None) => {}
            // Not kept: the ID goes from where it was saved, the receipt's delivery marker or,
            // for a receipt only stored, the kept proof's later-write marker, which would
            // otherwise keep that proof outside the bounds on kept replies
            // (`Paykit::submit_holding`, the same rule).
            (None, _) => self.retire_refused_receipt_batch(kept_at).await?,
        }
        // The opening marker goes only once the batch is known not kept: its ID gone with a
        // definite refusal. An error that leaves the outcome uncertain keeps the batch, and
        // the marker with it (`ob/`).
        if let (Some(marker), Some(at)) = (delivery_marker, opening_marker) {
            if self
                .local_get::<crate::receipt_delivery::ReceiptBatch>(marker)
                .await?
                .is_none()
            {
                self.local_delete(at).await?;
            }
        }
        Ok(())
    }

    /// The payee cancels a request it sent (Paykit spec 8.1, Paykit wire 4.8). The
    /// cancellation carries no label and goes only to the payer's apps holding `paykit_pay`
    /// (Paykit spec 3.4). A proof that crosses it still counts as payment.
    ///
    /// A copy of the request, or of its period details, that this app still owes is given up:
    /// it never goes, and the host is told nothing of its delivery. When no try of the
    /// request can have reached the payer's Dispatch, nothing is sent: the cancellation whose
    /// `msg_id` this returns is only recorded, and [`Paykit::message_delivery`] answers
    /// `None` for both.
    ///
    /// The payer of a subscription may never get the cancellation, as one who has the payee
    /// blocked until this app gives it up. When that payer accepts or pays after all, the
    /// [`Paykit::receive`] that brings the message sends the cancellation again.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`]; [`Refusal::Cancelled`] if it was already; the client's errors.
    pub async fn cancel_sent_request(
        &mut self,
        record: &[u8; 32],
        reason: Option<String>,
    ) -> Result<String> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        on_heap(|| self.cancel_sent_request_inner(record, reason)).await
    }

    async fn cancel_sent_request_inner(
        &mut self,
        record: &[u8; 32],
        reason: Option<String>,
    ) -> Result<String> {
        self.ready_for_sent_request().await?;
        let mut tries = 0;
        let (msg_id, request_hash) = loop {
            let (target, bound) = self.payee_record(record).await?;
            let (request, _) = request_of(&bound).ok_or(Refusal::NotFound)?;
            let request_hash = request.hash();
            if bound.cancellation.is_some() {
                return Err(Refusal::Cancelled.into());
            }
            let body = RequestReply {
                reason: reason.clone(),
                label: None,
            }
            .to_body()?;
            let (signed, tx) =
                self.sign_payee_cancellation(&target, bound.counterparty, request_hash, body)?;
            match on_heap(|| {
                self.send_with_record(
                    signed,
                    &target,
                    Role::Cancellation,
                    WrittenWith {
                        local: tx.into_writes(),
                        may_wait: true,
                        ..WrittenWith::default()
                    },
                )
            })
            .await
            {
                Ok(msg_id) => break (msg_id, request_hash),
                Err(error) if error.code() == Some(ErrorCode::Conflict) => {
                    tries += 1;
                    if tries >= WRITE_TRIES {
                        return Err(conflict(error));
                    }
                }
                Err(error) => return Err(error),
            }
        };
        // The cancellation is recorded and queued, so no failure from here on is the call's
        // error. What isn't ended now is ended at the next receive, and a failed try to
        // deliver it leaves it for the next flush. Nothing is left to send when the request
        // never left either.
        if on_heap(|| self.end_cancelled_request(&request_hash))
            .await
            .is_ok()
            && matches!(self.app.delivery(&msg_id).await, Ok(Some(_)))
        {
            self.delivered(&msg_id, Initiator::User).await;
        }
        Ok(msg_id)
    }

    /// What a call on a request the payee sent does before it reads the record: the first read a
    /// restore owes, a list of the records if they aren't listed, and the check of the scope.
    async fn ready_for_sent_request(&mut self) -> Result<()> {
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        self.require_payee()
    }

    /// Whether the request the payee sent in `record` is recurring, for a host that judges it
    /// before it calls [`Paykit::cancel_sent_request`], such as one that shows no recurring
    /// request: that call ends a whole subscription. This one begins as it does: it makes the
    /// first read a restore owes, and lists the records if they aren't listed. It records and
    /// sends nothing.
    ///
    /// # Errors
    ///
    /// Those of [`Paykit::cancel_sent_request`] before it judges whether the request can still
    /// be cancelled: [`Refusal::NotNow`] while the records can't be listed;
    /// [`Refusal::ScopeMissing`] without `paykit_request`; [`Refusal::NotFound`], also for a
    /// record that holds no request, such as a Billing Period's; the client's errors.
    pub async fn sent_request_is_recurring(&mut self, record: &[u8; 32]) -> Result<bool> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.ready_for_sent_request().await?;
        let (_, bound) = self.payee_record(record).await?;
        let (_, request) = request_of(&bound).ok_or(Refusal::NotFound)?;
        Ok(request.is_recurring())
    }

    /// Sign the payee's cancellation of the request `request_hash`, whose record is at
    /// `target`, with the write its delivery needs beside it: the side it is sent from, for
    /// the label rule of senders (Paykit spec 3.4).
    fn sign_payee_cancellation(
        &self,
        target: &ActivityTarget,
        payer: [u8; 32],
        request_hash: [u8; 32],
        body: Map<String, Value>,
    ) -> Result<(SignedMessage, Tx)> {
        let signed = self.sign_for_sale(
            target,
            payer,
            Kind::PaymentRequestCancellation,
            vec![request_hash],
            body,
        )?;
        let mut tx = Tx::default();
        tx.put(
            &key::side(signed.msg_id()),
            &KeptSide {
                msg_id: signed.msg_id().to_owned(),
                side: SideTag::Payee,
                label: target.label().map(|label| label.as_str().to_owned()),
            },
        )?;
        Ok((signed, tx))
    }

    /// Send the cancellations again whose payer still accepts or pays, as the receive step
    /// marked them (`cg/`): the app the payer does so with may not have the last one. The payer
    /// had the payee blocked until the client gave it up, or an app approved since replaced the
    /// one it reached, which was removed before it read it. Otherwise a subscription would go
    /// on, and the payee can't cancel it a second time (Paykit spec 8.1, "Messages that cross").
    ///
    /// - A message given up is never queued again (Paykit spec 9), and one accepted reaches no
    ///   app that came later, so this signs a new cancellation, with the same reason. Signed
    ///   after the payer's reply came, it reaches the app that sent the reply. The payer can't
    ///   act on it twice: a request is cancelled or it isn't. The record keeps the first.
    /// - Nothing tells whether that app has the last one, only that it replied after the payee
    ///   cancelled. So one goes for a reply that merely crossed it too, which changes nothing.
    /// - While the last one is still queued, it goes by itself: the payer's message makes the
    ///   client try it again. The row stays until that delivery settles, since an earlier try
    ///   may have arrived before that app came, with its answer lost.
    /// - The row names the last one sent again. It goes with that one's side (`side/`) once the
    ///   client keeps no copy the payer can still ask for (Paykit spec 9). One followed by
    ///   another before that leaves its side, as the payer's proof leaves its period's record.
    /// - The row changes in the commit that queues the cancellation, so a message of the
    ///   payer's sends at most one. It waits until the record is held and reads, as after a
    ///   restore. A record this app's scopes no longer cover sends none.
    ///
    /// # Errors
    ///
    /// The client's errors. A failed try leaves the cancellation for the next flush.
    pub(crate) async fn send_cancellations_again(&mut self) -> Result<()> {
        let rows = self.local_scan::<CancellationAgain>(key::CANCELLATIONS_AGAIN);
        for (rest, CancellationAgain { owed, sent }) in rows.await? {
            let record = pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                .map_err(|_| PaykitError::corrupt())?;
            let at = key::cancellation_again(&record);
            let mut done = Tx::default();
            done.delete(&at);
            let mut gone = None;
            if let Some(last) = &sent {
                match self.app.delivery(last).await? {
                    None | Some(Delivery::Failed { .. }) => {
                        let side = key::side(last);
                        done.delete(&side);
                        gone = Some(side);
                    }
                    Some(Delivery::Accepted { .. }) if owed => {}
                    Some(_) => continue,
                }
            }
            if !owed {
                self.local_commit(done).await?;
                continue;
            }
            let Some(held) = self.app.shared_record(&record).await? else {
                continue;
            };
            let anew = match self.bound_payee_record(&held) {
                Ok((target, bound)) => self.cancellation_anew(&target, &bound).await?,
                Err(PaykitError::Refused(Refusal::NotFound) | PaykitError::Lib(_)) => continue,
                Err(error) => return Err(error),
            };
            let (signed, mut tx) = match anew {
                Anew::Signed(signed) => *signed,
                Anew::Later => continue,
                Anew::Never => {
                    self.local_commit(done).await?;
                    continue;
                }
            };
            if let Some(side) = &gone {
                tx.delete(side);
            }
            let sent = Some(signed.msg_id().to_owned());
            tx.put(&at, &CancellationAgain { owed: false, sent })?;
            let msg_id = self
                .app
                .queue_signed_with(crate::protocol::BACKUP_NAME, signed, &tx.into_writes())
                .await?;
            self.delivered(&msg_id, Initiator::Automatic).await;
        }
        Ok(())
    }

    /// Make a lost cancellation owed again in `tx`, where `stored`, a payer's reply the receive
    /// step didn't place, shows that the payer may not have it
    /// ([`crate::receive::shows_cancellation_missed`]), as the step does for one it places.
    /// Returns whether it does. Each reply counts once, by what the caller puts in the same
    /// commit:
    ///
    /// - A reply kept to be placed later (`pr/`) counts as soon as this app's record of the
    ///   request reads, whether or not it can be placed then, and is marked
    ///   ([`KeptMessage::cancellation_counted`]).
    /// - A stored entry's (`se/`) counts in the commit that places it, with its note. The note
    ///   can't be marked before: a restore makes it anew from the client's entry.
    pub(crate) async fn count_later_reply(
        &self,
        stored: &StoredMessage,
        tx: &mut Tx,
    ) -> Result<bool> {
        let (Body::PaymentRequestAcceptance(_) | Body::PaymentProof(_), Some(request)) =
            (stored.body(), stored.message().refs.first())
        else {
            return Ok(false);
        };
        let own = self.identity();
        let target = crate::receive::kept_request_target(&own, stored, request);
        let Some(bound) = self.held_activity(&target).await? else {
            return Ok(false);
        };
        // One naming a period that isn't the request's is dropped, as at its first read.
        if !crate::receive::shows_cancellation_missed(&own, &self.app_id(), &bound, stored)
            || crate::receive::period_or_request(&own, &target, &bound, stored, request).is_none()
        {
            return Ok(false);
        }
        let at = key::cancellation_again(&self.activity_key(&target)?);
        let row = CancellationAgain::owed_beside(self.local_get(&at).await?);
        tx.put(&at, &row)?;
        Ok(true)
    }

    /// The cancellation this app recorded in `bound`, the payee's record at `target`, signed
    /// anew, when it is to go again ([`Paykit::send_cancellations_again`]).
    async fn cancellation_anew(
        &self,
        target: &ActivityTarget,
        bound: &ActivityRecord,
    ) -> Result<Anew> {
        let own = |stored: &&StoredMessage| {
            crate::hold::own_signed(stored, &self.identity(), &self.app_id())
        };
        let Some(cancellation) = bound.cancellation.as_ref().filter(own) else {
            return Ok(Anew::Never);
        };
        let Some((request, _)) = request_of(bound) else {
            return Ok(Anew::Never);
        };
        let message = cancellation.message();
        match self.app.delivery(&message.msg_id).await? {
            None | Some(Delivery::Accepted { .. } | Delivery::Failed { .. }) => {}
            Some(_) => return Ok(Anew::Later),
        }
        match self.sign_payee_cancellation(
            target,
            bound.counterparty,
            request.hash(),
            message.body.clone(),
        ) {
            Ok(signed) => Ok(Anew::Signed(Box::new(signed))),
            Err(PaykitError::Refused(Refusal::Label(_))) => Ok(Anew::Never),
            Err(error) => Err(error),
        }
    }

    // ---------------------------------------------------------------------------------
    // The payer

    /// The payer's request record of `request`, read from the Dispatch when not held. A
    /// cancellation this app kept for it (`receive.rs`) is placed in the record first, if it
    /// can be: another own app may have written the record from a copy of the request it got
    /// without the cancellation (Paykit spec 8.1). A placement that fails changes nothing
    /// here: the kept stop still stands, and [`Paykit::kept_stop`] refuses the payment.
    ///
    /// A record held that the app can't open, sealed under a scope key it doesn't hold yet
    /// or a value that doesn't read, is refused as not now, never as no request: it may hold
    /// a response or a cancellation, so no payment and no response is decided from it
    /// (Paykit spec 8.1, one response per request).
    /// The refusal of a call on the payer's request record at `target`, which the app doesn't
    /// hold open: not now for a record held sealed under a scope key it doesn't hold yet, and
    /// for one absent while the copy of the payer's records may lack records (Paykit spec
    /// 8.1, "Records not listed yet"); held for the user for a value that doesn't read:
    /// either may hold a response or a cancellation. [`Refusal::NotFound`] only for a record
    /// absent or deleted from a copy that lacks none.
    pub(crate) async fn request_record_refusal(
        &self,
        target: &ActivityTarget,
    ) -> Result<PaykitError> {
        let content = self
            .app
            .shared_record(&self.activity_key(target)?)
            .await?
            .map(|held| held.content);
        Ok(match content {
            Some(content) if crate::hold::awaits_key(&content) => crate::hold::value_awaits_key(),
            Some(RecordContent::Value(_) | RecordContent::Unreadable(_)) => {
                Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(
                    "Paykit wire 5.3: the request record held doesn't read",
                ))
                .into()
            }
            _ if self.side_unlisted(crate::hold::RecordSide::Payer).await? => {
                crate::hold::unlisted()
            }
            _ => Refusal::NotFound.into(),
        })
    }

    pub(crate) async fn read_payer_request(
        &mut self,
        request: &RequestRef,
    ) -> Result<(ActivityTarget, ActivityRecord)> {
        let target = ActivityTarget::payer(natural_key::request_record(
            &request.payee,
            &request.request_hash,
        ));
        let Some(record) = self.activity(&target).await? else {
            return Err(self.request_record_refusal(&target).await?);
        };
        if request_of(&record).is_none() {
            return Err(Refusal::NotFound.into());
        }
        Ok((target, record))
    }

    pub(crate) async fn payer_request(
        &mut self,
        request: &RequestRef,
    ) -> Result<(ActivityTarget, ActivityRecord)> {
        let (target, record) = self.read_payer_request(request).await?;
        // The kept stop refuses whatever this placement does; it is tried again later. A
        // placement that failed may have sent an earlier one the client kept, which puts the
        // cancellation into the record and drops the kept stop: only the record read again
        // shows it then.
        // It is no write of the call this is for, which only reads so far.
        let reads = self.reads_apart();
        let placed = on_heap(|| self.place_kept_cancellation(&target)).await;
        self.reading = reads;
        match placed {
            Ok(false) => Ok((target, record)),
            Ok(true) | Err(_) => self.read_payer_request(request).await,
        }
    }

    /// Place the cancellation kept for the request record at `target`, if one stops it, and
    /// retire its kept copies: once placed, the record holds a cancellation, one per role
    /// (Paykit spec 6). Further reads retire any keys past the batch's local limit. Copies
    /// none of which stops the request, those its label doesn't let
    /// cancel it once it reads ([`Paykit::kept_stop_message`]), are dropped and nothing is
    /// placed. Returns whether a cancellation was placed.
    async fn place_kept_cancellation(&mut self, target: &ActivityTarget) -> Result<bool> {
        let copies = self.kept_stop_copies(target).await?;
        if copies.is_empty() {
            return Ok(false);
        }
        let record = self.held_activity(target).await?;
        if record.as_ref().and_then(request_of).is_none() {
            return Ok(false);
        }
        let mut tx = Tx::default();
        for key in crate::receive::cancellation_keys_to_retire(copies.keys(), 0) {
            tx.delete(key);
        }
        if record
            .as_ref()
            .is_some_and(|record| record.cancellation.is_some())
        {
            self.local_commit(tx).await?;
            return Ok(false);
        }
        let Some(cancellation) = first_kept_stop(copies.into_values(), record.as_ref(), |a, b| {
            self.app.received_order(a, b)
        })?
        else {
            self.local_commit(tx).await?;
            return Ok(false);
        };
        // Not into a copy over a delete, whose record's file may hold more: the kept stop
        // refuses every new attempt meanwhile (Paykit spec 6.1, "Joining").
        if self.kept_over_a_delete(target).await? {
            return Ok(false);
        }
        let write = on_heap(|| {
            self.placed_write(
                target,
                cancellation.sender(),
                Role::Cancellation,
                cancellation,
                Vec::new(),
            )
        })
        .await?;
        match write {
            Some(entry) => {
                let batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
                    .entry(entry)
                    .locals(tx.into_writes());
                if let Err(error) = self.submit(batch).await {
                    if error.code() == Some(ErrorCode::Conflict) {
                        self.app.read_record(&target.record_target()).await?;
                    }
                    return Err(conflict(error.into()));
                }
            }
            None => self.local_commit(tx).await?,
        }
        Ok(true)
    }

    /// Whether this app keeps a payee's cancellation that stops the request record at
    /// `target`, the kept-copy stop (Paykit spec 8.1), or its user's of a subscription,
    /// not recorded yet ([`Paykit::own_cancellation_kept`]): read by every path that makes a
    /// new attempt on the request, so a stop not yet placed in the record still refuses it,
    /// and before a repeat. A Billing Period's automatic handoff reads the two apart
    /// ([`Paykit::automatic_period_withheld`]): only the payee's may cross a first one.
    pub(crate) async fn kept_stop(&self, target: &ActivityTarget) -> Result<bool> {
        Ok(self.own_cancellation_kept(target).await?
            || self.kept_stop_message(target).await?.is_some())
    }

    /// Whether this app keeps its user's cancellation of the subscription whose request record
    /// is at `target`, from before its batch is submitted until the record shows the request
    /// ended (Paykit spec 8.2, "Ending").
    pub(crate) async fn own_cancellation_kept(&self, target: &ActivityTarget) -> Result<bool> {
        let at = key::own_cancellation(&self.activity_key(target)?);
        Ok(self.local_get::<OwnCancellation>(&at).await?.is_some())
    }

    /// Whether the user stopped the request in `record`, held at `target`, and the record
    /// doesn't show it yet: their cancellation of a subscription
    /// ([`Paykit::own_cancellation_kept`]), or another answer of theirs that no record
    /// settled ([`Paykit::keeps_unrecorded_answer`]). The one rule every automatic payment
    /// and acceptance asks: a new attempt, one that waits before its handoff, and a repeat
    /// (Paykit spec 8.1, 8.2). `record` is `None` where the record isn't there or can't be
    /// read, which settles nothing.
    pub(crate) async fn user_stopped(
        &self,
        target: &ActivityTarget,
        record: Option<&ActivityRecord>,
    ) -> Result<bool> {
        Ok(self.own_cancellation_kept(target).await?
            || self
                .keeps_unrecorded_answer(&self.activity_key(target)?, record)
                .await?)
    }

    /// Whether this app keeps an [`AnswerNotRecorded`] of the request held at `record_key`
    /// that its `record`, if any, doesn't settle: only the user pays or accepts the request
    /// then.
    async fn keeps_unrecorded_answer(
        &self,
        record_key: &[u8; 32],
        record: Option<&ActivityRecord>,
    ) -> Result<bool> {
        if record.is_some_and(settles_unrecorded_answer) {
            return Ok(false);
        }
        let at = key::answer_not_recorded(record_key);
        Ok(self.local_get::<AnswerNotRecorded>(&at).await?.is_some())
    }

    /// The record keys of the requests this app keeps an [`AnswerNotRecorded`] of.
    async fn answers_not_recorded(&self) -> Result<std::collections::HashSet<[u8; 32]>> {
        self.local_scan::<AnswerNotRecorded>(key::ANSWERS_NOT_RECORDED)
            .await?
            .into_iter()
            .map(|(_, answer)| self.activity_key(&answer.request().record()))
            .collect()
    }

    /// Keep the user's answer to `request`, refused before it had a batch, as an
    /// [`AnswerNotRecorded`]. Gives its key when this call wrote it, and `None` when an
    /// earlier one had.
    async fn keep_unrecorded_answer(&mut self, request: &RequestRef) -> Result<Option<String>> {
        let at = key::answer_not_recorded(&self.activity_key(&request.record())?);
        if self.local_get::<AnswerNotRecorded>(&at).await?.is_some() {
            return Ok(None);
        }
        let own = AnswerNotRecorded {
            payee: request.payee,
            request_hash: request.request_hash,
            written: None,
        };
        self.local_put(&at, &own).await?;
        Ok(Some(at))
    }

    /// The step of the claim of `obligation` as last read, 0 where none was (Dispatch wire 6.3).
    async fn claim_step(&self, obligation: &[u8; 32]) -> Result<u64> {
        match self.app.claim_condition(obligation).await? {
            Condition::ClaimStep { step, .. } => Ok(step),
            _ => Err(PaykitError::corrupt()),
        }
    }

    /// Whether an automatic write of this app's own stands on `request`, such as one kept
    /// without an answer that applied just before the user's answer was refused: for a
    /// one-time request, an attempt before its handoff; for a recurring one, its acceptance
    /// under an Allowance. The answer is then kept: the attempt ends `failed`, and nothing
    /// more is paid automatically (Paykit spec 8.1, "An answer not recorded yet").
    async fn automatic_write_went_first(
        &self,
        request: &RequestRef,
        recurring: bool,
    ) -> Result<bool> {
        if !recurring {
            let obligation = self.obligation(&request.payee, &request.request_hash, 0);
            return self.automatic_attempt_waits(&obligation).await;
        }
        let record = self.held_activity(&request.record()).await?;
        Ok(record.is_some_and(|record| {
            record.allowance_id.is_some()
                && acceptance(&record)
                    .is_some_and(|a| a.plaintext().sender_app_id() == self.app_id())
        }))
    }

    /// Finish the user's answers not recorded yet, after each receive and at a resume (Paykit
    /// spec 8.1, "An answer not recorded yet"). None is while this app's copy may lack records
    /// of the payer's (Paykit spec 8.1, "Records not listed yet"). One whose request ended goes
    /// ([`ends_unrecorded_answer`]). One a full limit refused, in its call or when its kept
    /// batch went again, is written again as the user's own call writes it, but conditioned on
    /// the claim as it was when the user answered. It stays for the next run while that can
    /// still pass ([`answer_refused_otherwise`]). Once it can't, it is a stop alone, and goes
    /// as soon as the record settles that ([`settles_unrecorded_answer`]).
    async fn finish_unrecorded_answers(&mut self) -> Result<()> {
        // A renewal without `paykit_pay` says nothing of an answer kept before it.
        if !self.holds("paykit_pay") {
            return Ok(());
        }
        let kept = self
            .local_scan::<AnswerNotRecorded>(key::ANSWERS_NOT_RECORDED)
            .await?;
        if kept.is_empty() || self.side_unlisted(crate::hold::RecordSide::Payer).await? {
            return Ok(());
        }
        let mut reports = crate::divergent::WaitingReports::default();
        for (rest, mut answer) in kept {
            let at = format!("{}{rest}", key::ANSWERS_NOT_RECORDED);
            let request = answer.request();
            let ends = ends_unrecorded_answer;
            if self.drop_settled(&at, &answer, ends, &mut reports).await? {
                continue;
            }
            if let Some(written) = &mut answer.written {
                let marker = key::end_batch(&written.msg_id);
                if let Some(id) = self.local_get::<[u8; 16]>(&marker).await? {
                    let status = self.app.kept_batch(id).await?;
                    if matches!(status, Some(KeptBatchStatus::Kept { .. })) {
                        continue;
                    }
                    // The refusal is the client's to keep, so a stop before this commit
                    // leaves the answer as it was, and the next run finds the same.
                    written.refused_full = goes_again(written.refused_full, status.as_ref());
                    let mut tx = Tx::default();
                    tx.delete(&marker).put(&at, &answer)?;
                    self.local_commit(tx).await?;
                }
            }
            let last_loss = self.last_loss();
            let Some(written) = answer
                .written
                .clone()
                .filter(|written| written.refused_full && written.recovery_from == last_loss)
            else {
                let settles = settles_unrecorded_answer;
                self.drop_settled(&at, &answer, settles, &mut reports)
                    .await?;
                continue;
            };
            let kind = if written.cancels {
                Answer::Cancel
            } else {
                Answer::Reject
            };
            let reason = written.reason.clone();
            let options = AcceptOptions::default();
            let (by, again) = (Initiator::Automatic, Some(&written));
            // The write reads from the Dispatch, which can bring another report.
            reports = crate::divergent::WaitingReports::default();
            let Err(error) =
                on_heap(|| self.record_answer(&request, kind, reason, options, None, by, again))
                    .await
            else {
                continue;
            };
            let over = answer_refused_otherwise(&error);
            crate::pay::unless_stop(error)?;
            if !over {
                continue;
            }
            // Read again: the write put its own message's ID there.
            let Some(mut answer) = self.local_get::<AnswerNotRecorded>(&at).await? else {
                continue;
            };
            let settles = settles_unrecorded_answer;
            if self
                .drop_settled(&at, &answer, settles, &mut reports)
                .await?
            {
                continue;
            }
            let mut tx = Tx::default();
            if let Some(written) = &mut answer.written {
                written.refused_full = false;
                tx.delete(&key::end_batch(&written.msg_id));
            }
            tx.put(&at, &answer)?;
            self.local_commit(tx).await?;
        }
        Ok(())
    }

    /// Drop `answer`, kept at `at`, with the marker of its batch, where the request record
    /// settles it as `settles` judges ([`Paykit::answer_settled`]). Returns whether it did.
    async fn drop_settled(
        &mut self,
        at: &str,
        answer: &AnswerNotRecorded,
        settles: fn(&ActivityRecord) -> bool,
        reports: &mut crate::divergent::WaitingReports,
    ) -> Result<bool> {
        let request = answer.request();
        if !self.answer_settled(&request, settles, reports).await? {
            return Ok(false);
        }
        let mut tx = Tx::default();
        tx.delete(at);
        if let Some(written) = &answer.written {
            tx.delete(&key::end_batch(&written.msg_id));
        }
        self.local_commit(tx).await?;
        Ok(true)
    }

    /// The answer kept at `at`, with the marker of its batch.
    async fn earlier_answer(&self, at: &str) -> Result<Option<EarlierAnswer>> {
        let Some(answer) = self.local_get::<AnswerNotRecorded>(at).await? else {
            return Ok(None);
        };
        let mut batch = None;
        if let Some(written) = &answer.written {
            let marker = key::end_batch(&written.msg_id);
            let id = self.local_get::<[u8; 16]>(&marker).await?;
            batch = id.map(|id| LocalWrite::Put {
                key: marker.into_bytes(),
                value: id.to_vec(),
            });
        }
        Ok(Some(EarlierAnswer { answer, batch }))
    }

    /// The generation the identity last recovered from after losing a provider.
    fn last_loss(&self) -> Option<u64> {
        self.app.own_identity().body().recovery_from
    }

    /// What the batch of the user's answer `own`, kept at `at` and failed with `error`, leaves
    /// kept, `earlier` being what was kept there before (Paykit spec 8.1, "An answer not
    /// recorded yet"):
    ///
    /// - the client keeps it, or the store can't tell: `own`;
    /// - refused for a full limit: `own`, to be written again;
    /// - refused otherwise, or never sent behind a batch kept earlier: `earlier`, with the
    ///   marker of its batch;
    /// - with none earlier, one never sent stays, and one refused goes, unless an automatic
    ///   write of this app's own went first or the app can't tell
    ///   ([`Paykit::automatic_write_went_first`]).
    async fn keep_failed_answer(
        &mut self,
        error: &PaykitError,
        at: &str,
        mut own: AnswerNotRecorded,
        earlier: Option<EarlierAnswer>,
        recurring: bool,
    ) -> Result<()> {
        let request = own.request();
        let ahead = never_sent(error);
        // An earlier answer's batch that applied meanwhile took what was kept with it.
        if may_still_apply(error) || !self.local_holds(at).await? {
            return Ok(());
        }
        let mut tx = Tx::default();
        if let Some(written) = &mut own.written {
            written.refused_full = !ahead && error.code() == Some(ErrorCode::QuotaExceeded);
            tx.delete(&key::end_batch(&written.msg_id));
            if written.refused_full {
                tx.put(at, &own)?;
                return self.local_commit(tx).await;
            }
        }
        if let Some(earlier) = earlier {
            tx.put(at, &earlier.answer)?;
            tx.extend(earlier.batch.into_iter().collect());
        } else if !ahead {
            // An acceptance of this app's own whose batch applied unanswered shows only in the
            // record as it is now: one that can't be read tells nothing.
            let known = !recurring || self.read_anew(&request.record()).await;
            if known && !self.automatic_write_went_first(&request, recurring).await? {
                tx.delete(at);
            }
        }
        self.local_commit(tx).await
    }

    /// Whether the record of `request`, as last read, settles an [`AnswerNotRecorded`] of it: by
    /// what it shows, as `settles` judges ([`ends_unrecorded_answer`] for one that may still be
    /// written, [`settles_unrecorded_answer`] for one that is a stop alone), never on a copy
    /// that a payment couldn't go by ([`Paykit::request_as_read`]), or by being gone, unless an
    /// automatic attempt on it isn't over: the answer is what ends that one. A record that is
    /// divergent, or paused since it was seen so, settles none either way: its upload may hold
    /// the request still open (Paykit spec 6). After a provider loss another own app may still
    /// upload a record that is only absent: a delete alone shows it gone then.
    async fn answer_settled(
        &mut self,
        request: &RequestRef,
        settles: fn(&ActivityRecord) -> bool,
        reports: &mut crate::divergent::WaitingReports,
    ) -> Result<bool> {
        let target = request.record();
        let lost = self.lost_a_provider();
        let settled = match self.request_as_read(&target).await? {
            Fresh::Held(record) => settles(&record),
            Fresh::Missing if lost => false,
            Fresh::Missing | Fresh::Unreadable => {
                let gone = self.request_gone(request).await?
                    && !self.automatic_attempt_left(request).await?;
                // Only an upload after a loss makes a record divergent (Dispatch spec 12.6).
                if !lost {
                    return Ok(gone);
                }
                gone
            }
        };
        if !settled {
            return Ok(false);
        }
        let key = self.activity_key(&target)?;
        Ok(!reports.pause_at(self, &key).await?.blocks_automatic())
    }

    /// Whether the payer's records hold `request` no more: this app's copy, which lacks none
    /// of them, doesn't hold it ([`crate::receive::holds_activity`]), and no stored message of
    /// it is still to be written.
    pub(crate) async fn request_gone(&self, request: &RequestRef) -> Result<bool> {
        let key = self.activity_key(&request.record())?;
        let held = self.app.shared_record(&key).await?;
        Ok(!crate::receive::holds_activity(held.as_ref())
            && !self.side_unlisted(crate::hold::RecordSide::Payer).await?
            && !self
                .keeps_stored_of(&request.payee, &request.request_hash)
                .await?)
    }

    /// The ID of the batch of the user's cancellation at `record_key` the client keeps now,
    /// from the marker beside it ([`crate::records::id_kept_at`]). The client removes the
    /// marker only with a batch that applies, so one whose batch ended any other way goes
    /// here: the next batch needs its key free.
    async fn cancellation_batch(&mut self, record_key: &[u8; 32]) -> Result<Option<[u8; 16]>> {
        let marker = key::cancellation_batch(record_key);
        let Some(id) = self.local_get::<[u8; 16]>(&marker).await? else {
            return Ok(None);
        };
        if matches!(
            self.app.kept_batch(id).await?,
            Some(KeptBatchStatus::Kept { .. })
        ) {
            return Ok(Some(id));
        }
        self.local_delete(&marker).await?;
        Ok(None)
    }

    /// Finish the user's cancellations of subscriptions not recorded yet (Paykit spec 8.2,
    /// "Ending"), after each receive and at a resume: the call was cut off, before its batch
    /// was kept or after, or the batch got no answer. While the client keeps the batch, or
    /// the app doesn't hold the request record, the cancellation waits. Then the record
    /// decides, whatever became of the batch: a request still running is cancelled again,
    /// with nothing told to the user. One that fails now stays for the next run. Only a
    /// request found cancelled or rejected ends it, and until then it refuses every new
    /// attempt ([`Paykit::kept_stop`]). With `only`, that request's alone. `by` started the call
    /// that finishes them.
    async fn finish_cancellations(
        &mut self,
        only: Option<&RequestRef>,
        by: Initiator,
    ) -> Result<()> {
        for (_, own) in self
            .local_scan::<OwnCancellation>(key::OWN_CANCELLATIONS)
            .await?
        {
            let request = RequestRef {
                payee: own.payee,
                request_hash: own.request_hash,
            };
            if only.is_some_and(|only| *only != request) {
                continue;
            }
            let target = request.record();
            let record_key = self.activity_key(&target)?;
            if self.cancellation_batch(&record_key).await?.is_some()
                || !self.held_as_recurring(&target).await?
            {
                continue;
            }
            if let Err(error) = on_heap(|| self.cancel_recorded(&request, own.reason, by)).await {
                crate::pay::unless_stop(error)?;
            }
        }
        Ok(())
    }

    /// A payee's cancellation kept as a stop of the request record at `target` that stops it,
    /// the earliest accepted: of the kept copies, from their original certificates and feed generations, those
    /// [`stop_applies`] takes against the record as the app holds it now. The one place a
    /// kept stop is judged outside the receive step.
    pub(crate) async fn kept_stop_message(
        &self,
        target: &ActivityTarget,
    ) -> Result<Option<StoredMessage>> {
        // No kept copy stops nothing, whatever the record holds: it is read only for copies.
        let copies = self.kept_stop_copies(target).await?;
        self.stop_among(target, copies.into_values().collect())
            .await
    }

    /// Of `copies`, every one kept for the request record at `target`, the one that stops it
    /// ([`Paykit::kept_stop_message`]).
    async fn stop_among(
        &self,
        target: &ActivityTarget,
        copies: Vec<(ReceivedAt, StoredMessage)>,
    ) -> Result<Option<StoredMessage>> {
        if copies.is_empty() {
            return Ok(None);
        }
        let record = self.held_activity(target).await?;
        first_kept_stop(copies.into_iter(), record.as_ref(), |a, b| {
            self.app.received_order(a, b)
        })
    }

    /// Every cancellation kept as a stop, read once for a list of the requests.
    async fn kept_stops(&self) -> Result<KeptStops> {
        Ok(KeptStops {
            payees: self.local_by_record(key::KEPT_CANCELLATIONS).await?,
            own: self.local_by_record(key::OWN_CANCELLATIONS).await?,
        })
    }

    /// [`Paykit::kept_stop_message`], from `stops` where a list read them.
    async fn kept_stop_message_with(
        &self,
        stops: Option<&KeptStops>,
        target: &ActivityTarget,
    ) -> Result<Option<StoredMessage>> {
        let Some(stops) = stops else {
            return self.kept_stop_message(target).await;
        };
        let own = self.identity();
        let copies = stops.payees.of(&self.activity_key(target)?)?;
        let copies = copies
            .into_iter()
            .map(|kept| Ok((kept.received_at()?, kept.stored(&own)?)))
            .collect::<Result<_>>()?;
        self.stop_among(target, copies).await
    }

    /// [`Paykit::own_cancellation_kept`], from `stops` where a list read them.
    async fn own_cancellation_kept_with(
        &self,
        stops: Option<&KeptStops>,
        target: &ActivityTarget,
    ) -> Result<bool> {
        match stops {
            Some(stops) => Ok(!stops.own.of(&self.activity_key(target)?)?.is_empty()),
            None => self.own_cancellation_kept(target).await,
        }
    }

    /// Every cancellation kept as a stop of the request record at `target`, by its key, each
    /// read bound to its key, as a restore reads it (`state::Stored`): one that fails it is a
    /// corrupt store, never no stop.
    pub(crate) async fn kept_stop_copies(
        &self,
        target: &ActivityTarget,
    ) -> Result<std::collections::BTreeMap<String, (ReceivedAt, StoredMessage)>> {
        let prefix = key::kept_cancellations(&self.activity_key(target)?);
        let own = self.identity();
        let mut copies = std::collections::BTreeMap::new();
        for (rest, kept) in self.local_scan::<KeptMessage>(&prefix).await? {
            copies.insert(
                format!("{prefix}{rest}"),
                (kept.received_at()?, kept.stored(&own)?),
            );
        }
        Ok(copies)
    }

    /// Finish the user's cancellations not recorded yet
    /// ([`Paykit::finish_cancellations`]), and the user's other answers
    /// ([`Paykit::finish_unrecorded_answers`]), then place every kept cancellation of a payee
    /// whose request record this app holds, each as a later write of its own with the kept
    /// copy dropped (Paykit spec 8.1). Run after each receive and at a resume; a payee's is
    /// placed before any payment of its request too. One that can't be placed now stays
    /// kept, for the next run; its kept copy refuses every new attempt meanwhile. A stop
    /// for a request the copy doesn't hold ([`crate::receive::holds_record`]) goes once
    /// [`KEPT_MESSAGE_MS`] have passed since the cancellation's acceptance, on the highest
    /// service time verified, but never while the copy of the payer's records may lack
    /// records, when the absence decides nothing, nor while the app keeps a stored message
    /// of that request to write ([`crate::stored::BoundNote::writes_request`]): the request's own entry
    /// may be one, waiting for a write that failed or for a listing, and written without
    /// the stop the request would be payable.
    pub(crate) async fn place_kept_cancellations(&mut self) -> Result<()> {
        self.finish_cancellations(None, Initiator::Automatic)
            .await?;
        on_heap(|| self.finish_unrecorded_answers()).await?;
        let mut placed = std::collections::BTreeSet::new();
        let own = self.identity();
        for (rest, kept) in self
            .local_scan::<KeptMessage>(key::KEPT_CANCELLATIONS)
            .await?
        {
            // Read bound to its key, as a restore reads it: a stop that fails it is a corrupt
            // store, so the receive fails rather than drop or place it.
            let cancellation = kept.stored(&own)?;
            let stop_key = format!("{}{rest}", key::KEPT_CANCELLATIONS);
            let Some(request) = cancellation.message().refs.first().copied() else {
                return Err(PaykitError::corrupt());
            };
            if placed.contains(&(cancellation.sender(), request)) {
                continue;
            }
            let target = ActivityTarget::payer(natural_key::request_record(
                &cancellation.sender(),
                &request,
            ));
            let held = self
                .held_activity(&target)
                .await?
                .is_some_and(|record| request_of(&record).is_some());
            if held {
                // A placement that fails now is tried again at the next run; the kept stop
                // stands meanwhile, so it can't let a payment through.
                placed.insert((cancellation.sender(), request));
                if let Err(error) = on_heap(|| self.place_kept_cancellation(&target)).await {
                    crate::pay::unless_stop(error)?;
                }
                continue;
            }
            // A kept stop always has its acceptance time (the check refuses one without).
            let stale = cancellation.accepted_at().is_some_and(|at| {
                self.service_time()
                    .is_some_and(|t| at.saturating_add(KEPT_MESSAGE_MS) <= t)
            });
            let request = RequestRef {
                payee: cancellation.sender(),
                request_hash: request,
            };
            if stale && self.request_gone(&request).await? {
                self.local_delete(&stop_key).await?;
            }
        }
        Ok(())
    }

    /// Whether the app keeps a stored message from `sender` of `request` still to write
    /// ([`crate::stored::BoundNote::writes_request`]).
    async fn keeps_stored_of(&self, sender: &[u8; 32], request: &[u8; 32]) -> Result<bool> {
        for (_, note) in self
            .local_scan::<crate::stored::BoundNote>(&key::stored_notes_of(sender))
            .await?
        {
            if note.writes_request(request) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every request the payer's apps received, from the `payer_activity` records this app
    /// holds, with what the user sees for each (Paykit spec 8.1 step 2, 8.5).
    ///
    /// The status is as of the app's last read: it comes from the records and the claim
    /// views this app holds and the highest service time it verified, with no network
    /// read. In order: paid, by the record, a SETTLED claim or what this app keeps of its own
    /// payment; rejected or cancelled, by the record or by a cancellation of the payee this
    /// app has yet to record; then the claim's open attempt or doubt, or a doubt this app
    /// keeps of its own payment; then the expiry. [`Paykit::receive`] brings it up to date. A
    /// request kept to write into its record later shows as
    /// [`RequestStatus::Unrecorded`]. It is for display: while [`ActivityList::complete`] is
    /// `false`, after a restore or a certificate that reads more, the app may lack records the
    /// Dispatch holds; a payment of a request reads its record again first. A record this app
    /// holds and can't open or bind is left out, and counted in [`ActivityList::left_out`].
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn requests(&self) -> Result<ActivityList<RequestView>> {
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        let filed = self.filed_records(ActivitySide::Payer).await?;
        let complete = self.all_listed().await?;
        on_heap(|| self.requests_with(filed, complete)).await
    }

    /// [`Paykit::requests`] by the records this app holds alone, without the payments that moved:
    /// for the work that looks for open requests, so that it doesn't read them all. Refused while
    /// the records aren't listed.
    pub(crate) async fn held_requests(&self) -> Result<ActivityList<RequestView>> {
        self.refuse_while_unlisted().await?;
        on_heap(|| self.requests_with(FiledRecords::default(), true)).await
    }

    /// The `payer_activity` records this app holds that bind, with those of `filed`, by their keys.
    pub(crate) async fn read_payer_records(&self, mut filed: FiledRecords) -> Result<PayerRecords> {
        let collection = Collection::PayerActivity;
        let mut bound = Vec::new();
        let mut left_out = 0;
        let mut held = self.app.records_of(collection.name()).await?;
        self.make_room(held.len());
        if let Some(side) = filed.side {
            self.show_expired(&mut held, side).await?;
        }
        let here = filed.here(&held);
        for held in held {
            let record = self.bind_shown(&held, ActivitySide::Payer, None);
            match self.list_shown(&mut filed, &held, record).await? {
                Some(record) => bound.push(ShownRecord {
                    key: held.key,
                    label: None,
                    held: Some(held),
                    record,
                }),
                // A record that doesn't open or bind isn't acted on (Paykit wire 5.3).
                None => left_out += usize::from(self.is_left_out(&held).await?),
            }
        }
        bound.extend(self.list_rest(&mut filed).await?);
        let not_loaded = self.not_loaded(here, &bound).await?;
        bound.sort_by_cached_key(|one| pubky_dispatch_core::enc::b64(&one.key));
        Ok(PayerRecords {
            bound,
            unpaid: filed.unpaid,
            left_out,
            not_loaded,
        })
    }

    async fn requests_with(
        &self,
        filed: FiledRecords,
        complete: bool,
    ) -> Result<ActivityList<RequestView>> {
        // Each record is read and bound once, and its period records are found among the
        // same bound records: under the fixed policy, as `periods_of` finds them.
        let PayerRecords {
            bound,
            unpaid,
            left_out,
            not_loaded,
        } = self.read_payer_records(filed).await?;
        let is_payers = |held: &pubky_dispatch_client::app::SharedRecord| {
            Collection::PayerActivity.policy_label(&held.policy) == Some(None)
        };
        let mut periods = self.group_periods(
            bound
                .iter()
                .filter(|one| one.held.as_ref().is_none_or(is_payers))
                .map(|one| (one.key, None, &one.record)),
        )?;
        let mut reads = ListReads {
            stops: Some(self.kept_stops().await?),
            answers_not_recorded: Some(self.answers_not_recorded().await?),
            pauses: Some(self.kept_pauses().await?),
            unpaid,
            ..ListReads::default()
        };
        let mut out = Vec::new();
        for ShownRecord {
            key, held, record, ..
        } in &bound
        {
            let held_periods = periods.remove(key).unwrap_or_default();
            if let Some(view) = self
                .request_view(*key, record, held_periods, held.as_ref(), &mut reads)
                .await?
            {
                out.push(view);
            }
        }
        let mut shown: std::collections::HashSet<([u8; 32], [u8; 32])> = out
            .iter()
            .map(|view| (view.request.payee, view.request.request_hash))
            .collect();
        for view in on_heap(|| self.unrecorded_requests()).await? {
            if shown.insert((view.request.payee, view.request.request_hash)) {
                out.push(view);
            }
        }
        Ok(ActivityList {
            entries: out,
            left_out,
            not_loaded,
            complete,
        })
    }

    /// One request, as [`Paykit::requests`] shows it. A one-time request is read without the
    /// payer's other request records; a recurring one reads them all to find its periods.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`]; [`Refusal::NotNow`] while the records aren't listed; the client's
    /// `Paused` for a paused app that may lack some of them ([`Paykit::paused`]); a store failure.
    pub async fn request(&self, request: &RequestRef) -> Result<RequestView> {
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        on_heap(|| self.request_inner(request)).await
    }

    async fn request_inner(&self, request: &RequestRef) -> Result<RequestView> {
        self.refuse_while_unlisted().await?;
        let target = ActivityTarget::payer(natural_key::request_record(
            &request.payee,
            &request.request_hash,
        ));
        let key = self.activity_key(&target)?;
        let mut held = self.app.shared_record(&key).await?;
        self.show_expired(held.as_mut_slice(), ActivitySide::Payer)
            .await?;
        let Some((record, unpaid)) = self.shown_activity(&target, held.as_ref()).await? else {
            return on_heap(|| self.unrecorded_requests())
                .await?
                .into_iter()
                .find(|view| view.request == *request)
                .ok_or_else(|| Refusal::NotFound.into());
        };
        // Only a recurring request has Billing Periods (Paykit wire 4.4): a one-time request is
        // shown without reading the payer's other records. A period record's key is a hash of
        // its request and start, so a recurring request's are found only among all of them.
        let periods = if request_of(&record).is_some_and(|(_, body)| body.is_recurring()) {
            self.payer_periods().await?.remove(&key).unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut reads = ListReads {
            unpaid: unpaid.then_some(key).into_iter().collect(),
            ..ListReads::default()
        };
        self.request_view(key, &record, periods, held.as_ref(), &mut reads)
            .await?
            .ok_or_else(|| Refusal::NotFound.into())
    }

    /// The request as the user is about to answer it, for a host that judges it before it calls
    /// [`Paykit::reject_request`], [`Paykit::cancel_request`] or
    /// [`Paykit::confirm_possibly_cancelled`], such as one that answers no recurring request.
    /// [`Paykit::request`] only reads, and waits while the records aren't listed. This call begins
    /// as the rejection and the cancellation do: it makes the first read a restore owes, lists
    /// the records if they aren't listed, and reads a request the app doesn't hold from the
    /// Dispatch. So it refuses no request for a reason that those two would overcome. The
    /// confirmation by itself does none of this, so before one, this call may add a wait for the
    /// listing. It records no answer and sends the payee none.
    ///
    /// # Errors
    ///
    /// Those of [`Paykit::reject_request`] before it judges whether the request can still be
    /// answered: [`Refusal::NotNow`] while the records can't be listed, or while the request's
    /// record waits for its key; [`Refusal::ScopeMissing`] without `paykit_pay`;
    /// [`Refusal::HeldForUser`] for a record that doesn't read; [`Refusal::NotFound`]; the
    /// client's errors.
    pub async fn request_to_answer(&mut self, request: &RequestRef) -> Result<RequestView> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        self.require_pay()?;
        // The refusal for a request the app doesn't hold open is the answer's own: the view
        // would say that there is none, also while its record waits for a key.
        on_heap(|| self.read_payer_request(request)).await?;
        on_heap(|| self.request_inner(request)).await
    }

    /// The view of the request in `record`, held at `record_key` as `held`, with the values
    /// a list read shares across its records taken from `reads`.
    async fn request_view(
        &self,
        record_key: [u8; 32],
        record: &ActivityRecord,
        periods: Vec<([u8; 32], ActivityRecord)>,
        held: Option<&pubky_dispatch_client::app::SharedRecord>,
        reads: &mut ListReads,
    ) -> Result<Option<RequestView>> {
        let Some((stored, request)) = request_of(record) else {
            return Ok(None);
        };
        let payee = record.counterparty;
        let hash = stored.hash();
        let period_records = periods.iter().map(|(key, period)| (*key, period));
        let period_records: std::collections::HashMap<_, _> = period_records.collect();
        let mut periods = crate::periods::period_views(&periods, record);
        for period in &mut periods {
            if let Some(own) = period_records.get(&period.record) {
                let proof = shown_proof(own, period.receipt.as_ref());
                period.allowance = self.paid_under(&payee, proof)?;
                period.proof = proof.map(ShownProof::of);
            }
        }
        let period_target =
            |start: u64| ActivityTarget::payer(natural_key::period_record(&payee, &hash, start));
        crate::periods::show_noted(&mut periods, record, |period| {
            self.activity_key(&period_target(period.start_secs()))
        })?;
        // A period with no record the app can read is shown while it is or may be paid. The
        // request record lists it from its attempt on, until another period's attempt finds its
        // claim with no open one (Paykit spec 8.2, "Attempted periods"). The journal names each
        // this app attempted, also one whose batch never reached the Dispatch.
        let starts = periods.iter().map(|p| p.billing_period.start_secs());
        let recorded: std::collections::HashSet<u64> = starts.collect();
        let mut attempted = record.attempted_periods.clone();
        let journaled = &self.own_payments(reads).await?.periods;
        attempted.extend(journaled.get(&(payee, hash)).into_iter().flatten());
        attempted.retain(|start| !recorded.contains(start));
        attempted.sort_unstable();
        attempted.dedup();
        for start in attempted {
            let recurrence = request.recurrence.as_ref();
            if let Some(period) = recurrence.and_then(|r| r.by_start_secs(start).ok().flatten()) {
                let key = self.activity_key(&period_target(start))?;
                periods.push(PeriodView::unrecorded(key, period.into()));
            }
        }
        // The record of a recurring request that may have been moved puts each of its periods in
        // doubt ([`Paykit::record_shown_as_moved`]); an old one-time request opened again over the
        // place of one is itself in doubt, which is asked below, only for one that isn't paid
        // (Paykit spec 6.1, "Not here").
        let (marked, unpaid) = (Some(record.manual_only), reads.unpaid.contains(&record_key));
        let may_be_moved = request.is_recurring()
            && self
                .record_shown_as_moved(stored, None, held, marked, None, unpaid)
                .await?;
        for period in periods.iter_mut().filter(|period| !period.paid) {
            let named = period.billing_period;
            let obligation = self.obligation(&payee, &hash, named.start_secs());
            let kept = self.app.claim_evidence(&obligation).await?;
            let view = kept.and_then(counted_view);
            let own = period_records.get(&period.record).copied();
            let status =
                self.payment_status(&obligation, view, own, Some(stored), Some(named), reads);
            let status = Box::pin(status).await?;
            period.paid = status == Some(RequestStatus::Paid);
            period.being_paid_here = status == Some(RequestStatus::BeingPaidHere);
            // An open attempt may still pay the period too, whichever own app made it.
            period.may_be_paid = matches!(
                status,
                Some(
                    RequestStatus::MayBePaid
                        | RequestStatus::BeingPaidHere
                        | RequestStatus::BeingHandledByOtherWallet
                )
            );
            if status.is_none() {
                let at = self.app.shared_record(&period.record).await?;
                let at = at.as_ref();
                let by_note = crate::history::request_decides(record, held, at);
                period.may_be_paid = if let Some(own) = own {
                    let marked = Some(own.manual_only);
                    may_be_moved
                        || self
                            .record_shown_as_moved(stored, Some(named), at, marked, by_note, false)
                            .await?
                } else {
                    let of_request = (held, record.manual_only);
                    self.attempt_may_be_moved(stored, of_request, named, at, by_note)
                        .await?
                };
            }
        }
        periods.retain(|p| {
            p.paid || p.may_be_paid || recorded.contains(&p.billing_period.start_secs())
        });
        periods.sort_by_key(|period| period.billing_period.starts_at);
        let mut status = self
            .request_status(record, request, &payee, &hash, reads)
            .await?;
        // A cancellation kept for the request and not placed yet is a cancellation all the
        // same (Paykit spec 8.1), a subscription's included (Paykit spec 8.2), read with a
        // restore's check: like the record's, it comes before an open attempt or a doubt
        // ([`Paykit::request_status`]). So is the user's own of a subscription, not recorded
        // yet, also past its proposal expiry, as once it is recorded. A subscription that has ended is a view
        // of the time (Paykit spec 8.2), so a stop, the restore's hold and the deny list
        // override it as they do an open request's status.
        let live = |status: &RequestStatus| {
            matches!(
                status,
                RequestStatus::Open | RequestStatus::Subscribed | RequestStatus::Ended
            )
        };
        let target = ActivityTarget::payer(natural_key::request_record(&payee, &hash));
        // Once the bound record contains the cancellation, its view no longer needs to
        // order any remaining local copies from before the record was readable.
        let kept_stop = if cancelled(record) {
            None
        } else {
            self.kept_stop_message_with(reads.stops.as_ref(), &target)
                .await?
        };
        // No claim is left to tell of a one-time request that may have been moved. A recurring
        // one is shown as its record says. Check this before `payment_open` so a moved one-time
        // request that also has an unrecorded cancellation keeps `payment_open = true`.
        if !request.is_recurring()
            && matches!(status, RequestStatus::Open | RequestStatus::Expired)
            && self
                .record_shown_as_moved(stored, None, held, marked, None, unpaid)
                .await?
        {
            status = RequestStatus::MayBePaid;
        }
        let payment_open = matches!(
            status,
            RequestStatus::BeingPaidHere
                | RequestStatus::BeingHandledByOtherWallet
                | RequestStatus::MayBePaid
        );
        if (live(&status) || payment_open) && kept_stop.is_some()
            || request.is_recurring()
                && (live(&status) || status == RequestStatus::Expired)
                && self
                    .own_cancellation_kept_with(reads.stops.as_ref(), &target)
                    .await?
        {
            status = RequestStatus::Cancelled;
        }
        // Whether the request is still open, taken before the status is overlaid for display
        // with a restore's hold, a block or a divergent record: none of them ends the request,
        // and the block floor holds an open one whatever its status shows.
        let open = live(&status);
        let shared = held;
        let held = if self.held_with(&mut reads.hold, &record_key, record).await? {
            if live(&status) {
                status = RequestStatus::Held;
            }
            Some(self.held_request_with(&mut reads.hold, &record_key).await?)
        } else {
            None
        };
        if live(&status) && self.denied_with(&mut reads.denied, &payee).await? {
            status = RequestStatus::Blocked;
        }
        // The record's mark, or, for a request still open, the block floor (`crate::floor`) or
        // what a restore or a `missed` item leaves to the user (`crate::hold`): no automatic
        // attempt is made on it either way. The user's answer not recorded yet counts as the
        // record's mark does, also while an attempt it stopped is still to end.
        let manual_only = record.manual_only
            || (open
                && (self.floor_holds_with(&mut reads.floor, stored).await?
                    || self.left_to_the_user_with(&mut reads.hold, record).await?))
            || match &reads.answers_not_recorded {
                Some(kept) => kept.contains(&record_key) && !settles_unrecorded_answer(record),
                None => {
                    self.keeps_unrecorded_answer(&record_key, Some(record))
                        .await?
                }
            };
        // Divergent shows on its own field whatever the status, so a request held after a
        // restore or blocked shows that too; the status says so only when nothing else holds
        // the request.
        let pause = match (&reads.pauses, shared) {
            (Some(kept), held) => on_heap(|| self.pause_in_list(kept, &record_key, held)).await?,
            (None, Some(held)) => on_heap(|| self.pause_seen_held(held)).await?,
            (None, None) => on_heap(|| self.pause_seen(&record_key)).await?,
        };
        let divergent = pause.paused || pause.divergent;
        if status == RequestStatus::Open && pause.paused {
            status = RequestStatus::Divergent;
        }
        // The message the status comes from.
        let stop = match status {
            RequestStatus::Cancelled => record.cancellation.as_ref().or(kept_stop.as_ref()),
            RequestStatus::Rejected => record.response.as_ref(),
            _ => None,
        };
        let receipt = received_receipt(record_key, record, Some(request));
        // The payments of a recurring request are its Billing Periods'.
        let proof = match request.is_recurring() {
            true => None,
            false => shown_proof(record, receipt.as_ref()),
        };
        Ok(Some(RequestView {
            request: RequestRef {
                payee,
                request_hash: hash,
            },
            record: record_key,
            amount: request.amount.clone(),
            payment_reference: request.payment_reference.as_str().to_owned(),
            label: request.label.as_ref().map(|l| l.as_str().to_owned()),
            proposal_expires_at_ms: request.proposal_expires_at,
            created_at_ms: stored.message().created_at_ms,
            recurring: request.is_recurring(),
            recurrence: request.recurrence,
            destination: request.destination.clone(),
            per_period_endpoints: request.per_period_endpoints,
            acceptance_created_at_ms: acceptance(record).map(|a| a.message().created_at_ms),
            stop_reason: stop_reason(record, stop),
            stopped_by: stopped_by(record, stop),
            payment_deadline: request.payment_deadline,
            accepted_endpoint_identifiers: request.accepted_payment_endpoint_identifiers.clone(),
            conversion: request.conversion.clone(),
            metadata: request.metadata.clone(),
            status,
            held,
            divergent,
            receipt,
            allowance: self.paid_under(&payee, proof)?,
            proof: proof.map(ShownProof::of),
            manual_only,
            periods,
            payment_open,
        }))
    }

    /// The key of the Allowance of `payee` that `proof` names, `None` for no proof or one of a
    /// payment by hand (Paykit wire 4.10).
    fn paid_under(
        &self,
        payee: &[u8; 32],
        proof: Option<&PaymentProof>,
    ) -> Result<Option<[u8; 32]>> {
        let named = proof.and_then(|proof| proof.allowance_id.as_ref());
        named.map(|id| self.allowance_key(payee, id)).transpose()
    }

    /// Whether the highest service time verified is at or past `deadline`.
    pub(crate) fn reached(&self, deadline: Option<u64>) -> bool {
        deadline.is_some_and(|deadline| self.service_time().is_some_and(|t| deadline <= t))
    }

    /// Whether the request in `record` may still be answered as `answer` says (Paykit spec
    /// 8.1, 8.2): not paid, rejected or cancelled, nor `stopped` by a cancellation the app
    /// keeps. A recurring request is accepted or rejected only before it is accepted, and
    /// cancelled before or after; a one-time request is accepted only by paying it. Its
    /// expiry is judged apart, on the record read again ([`Paykit::expired_answer`]).
    fn refuse_answer(
        &self,
        record: &ActivityRecord,
        body: &PaymentRequest,
        answer: Answer,
        stopped: bool,
    ) -> Result<()> {
        if record.shows_paid() {
            return Err(Refusal::AlreadyPaid.into());
        }
        if rejected(record) {
            return Err(Refusal::Rejected.into());
        }
        if cancelled(record) || stopped {
            return Err(Refusal::Cancelled.into());
        }
        match (body.is_recurring(), answer) {
            (true, Answer::Cancel) => Ok(()),
            (true, _) if record.response.is_some() => Err(Refusal::Subscribed.into()),
            (false, Answer::Accept) => Err(Refusal::Usage(
                "Paykit spec 8.1: a one-time request is accepted by paying it".into(),
            )
            .into()),
            // One response per request (Paykit spec 8.1, "Rejecting and cancelling"): after
            // an acceptance the payer may cancel, after a rejection it neither accepts nor
            // cancels, and after a cancellation it sends no response. A one-time request
            // accepted, by this app or another own app whose acceptance the record holds, is
            // cancelled, not rejected, the acceptance's payment having failed included: the
            // claim then shows no open, `unknown` or paid attempt, so the cancellation goes.
            (false, Answer::Reject) if accepted(record) => Err(Refusal::AlreadyAccepted.into()),
            _ => Ok(()),
        }
    }

    /// The request record at `target` as the Dispatch holds it now, read again (Dispatch wire
    /// 7.4.9): only a write the read shows current is evidence, never a copy the app keeps
    /// from before. A value is held only when it reads and is bound to the key it was read
    /// at, whose natural key the request derives, so it holds that same request (Paykit wire
    /// 5.3). The Dispatch holding none (`404`), or a delete, is [`Fresh::Missing`]; a newer
    /// write the app refused, or one no newer than what it holds, is [`Fresh::Unreadable`]:
    /// the copy kept then shows nothing of the request now.
    ///
    /// # Errors
    ///
    /// A read that fails: [`Refusal::DispatchUnavailable`] for a Dispatch that couldn't be read
    /// now, or whose answer says nothing of the record now, the Dispatch's refusal for one it
    /// refused; never taken as the record unchanged.
    pub(crate) async fn fresh_request(&mut self, target: &ActivityTarget) -> Result<Fresh> {
        let read = self.app.read_record_fresh(&target.record_target()).await?;
        self.request_shown(target, read).await
    }

    /// What `read`, a fresh read of the request record at `target`, shows of it
    /// ([`Paykit::fresh_request`]).
    pub(crate) async fn request_shown(
        &self,
        target: &ActivityTarget,
        read: RecordRead,
    ) -> Result<Fresh> {
        let record = match read {
            read if crate::history::shows_none(&read) => return Ok(Fresh::Missing),
            RecordRead::Fresh(record) => record,
            RecordRead::Kept { reason, .. } => return fresh_kept(&reason),
            // A read a later client names: nothing shows the Dispatch's write held now.
            _ => return Ok(Fresh::Unreadable),
        };
        Ok(match record.content {
            RecordContent::Value(_) => match self.held_activity(target).await? {
                Some(record) => Fresh::Held(Box::new(record)),
                None => Fresh::Unreadable,
            },
            _ => Fresh::Unreadable,
        })
    }

    /// The request record at `target` as the app holds it, with no read of the Dispatch, for a
    /// payment's plan. [`Fresh::Held`] only while the value held is that of the write the app
    /// last saw the Dispatch hold, so a condition on the record names the value's own write:
    /// over a write the app refused or did not take, a delete, a record it found gone, or a
    /// write taken from an upload, the value held shows nothing of the request now, and is
    /// [`Fresh::Unreadable`].
    pub(crate) async fn request_as_held(&self, target: &ActivityTarget) -> Result<Fresh> {
        let key = self.activity_key(target)?;
        let Some(held) = self.app.shared_record(&key).await? else {
            return Ok(Fresh::Missing);
        };
        let own_write = Condition::RecordVersion {
            key,
            version: held.version,
        };
        if self.app.record_condition(&key).await? != own_write {
            return Ok(Fresh::Unreadable);
        }
        Ok(self.request_in(target, &held))
    }

    /// The request record at `target` as the last read or write of it left the copy held, with
    /// no read of the Dispatch, for the judgment of a handoff ([`Paykit::judge_handoff`]). As
    /// [`Paykit::request_as_held`], but a write taken from an upload counts, which only a read
    /// shows current. Never [`Fresh::Held`] over a write the app refused or did not take, a
    /// record it found gone, or a delete.
    pub(crate) async fn request_as_read(&self, target: &ActivityTarget) -> Result<Fresh> {
        let key = self.activity_key(target)?;
        let Some(held) = self.app.shared_record(&key).await? else {
            return Ok(Fresh::Missing);
        };
        if self.record_gone(&key).await? {
            return Ok(Fresh::Unreadable);
        }
        Ok(self.request_in(target, &held))
    }

    /// The request record `held` shows, unless it stands under a write the app refused or did
    /// not take, or under a delete.
    fn request_in(
        &self,
        target: &ActivityTarget,
        held: &pubky_dispatch_client::app::SharedRecord,
    ) -> Fresh {
        let over_a_write = held.flagged || held.not_taken || held.different_write_at_held_version;
        if over_a_write || crate::history::read_deleted(held) {
            return Fresh::Unreadable;
        }
        match self.read_activity(target, Some(held)) {
            Some(record) => Fresh::Held(Box::new(record)),
            None => Fresh::Unreadable,
        }
    }

    /// The refusal of an answer to a recurring request whose proposal expiry the highest
    /// service time verified has passed (Paykit spec 8.2), decided on the request record read
    /// again, never on a copy held: another own app may have accepted, rejected or
    /// cancelled the request before its expiry, and an accepted recurring request no longer
    /// expires as a whole. [`Refusal::DeadlinePassed`] only for a record that is there,
    /// reads, is bound to this request's key, holds this request, and leaves it unanswered
    /// and past its expiry; a closed one gives what closed it. Any other record gives
    /// `otherwise`, the error the answer met, or, without one, [`Refusal::NotFound`] for none
    /// and [`PaykitError::Conflict`] for one that doesn't read as this request.
    async fn expired_answer(
        &mut self,
        target: &ActivityTarget,
        answer: Answer,
        otherwise: Option<PaykitError>,
    ) -> Result<PaykitError> {
        Ok(match self.fresh_request(target).await? {
            Fresh::Held(fresh) => {
                let Some((_, body)) = request_of(&fresh) else {
                    return Ok(otherwise.unwrap_or_else(unreadable_request));
                };
                if let Err(closed) = self.refuse_answer(&fresh, body, answer, false) {
                    closed
                } else if self.reached(expiry_deadline(&fresh, body)) {
                    Refusal::DeadlinePassed.into()
                } else {
                    otherwise.unwrap_or_else(conflict_changed)
                }
            }
            Fresh::Missing => otherwise.unwrap_or_else(|| Refusal::NotFound.into()),
            Fresh::Unreadable => otherwise.unwrap_or_else(unreadable_request),
        })
    }

    /// What this app keeps of its payments, read once for all of `reads`.
    async fn own_payments<'a>(&self, reads: &'a mut ListReads) -> Result<&'a OwnPayments> {
        let payments = match reads.payments.take() {
            Some(payments) => payments,
            None => self.read_own_payments().await?,
        };
        Ok(reads.payments.insert(payments))
    }

    /// [`Paykit::own_payments`], read now. A list decides no payment, so an entry is only
    /// looked at ([`crate::state::ListedEntry`]), finished ones for what they show paid, in
    /// doubt and of which period; one still open is read in full.
    async fn read_own_payments(&self) -> Result<OwnPayments> {
        let (journal, loose) = self.listed_and_loose_facts().await?;
        let mut paid = std::collections::HashSet::new();
        for (key, _) in self
            .local_scan::<crate::state::SettledObligation>(key::SETTLED_OBLIGATION)
            .await?
        {
            let obligation = pubky_dispatch_core::enc::unb64_array::<32>(&key);
            paid.insert(obligation.map_err(|_| PaykitError::corrupt())?);
        }
        let mut periods = std::collections::HashMap::<_, Vec<u64>>::new();
        for entry in &journal {
            if let Some((request, period)) = entry.billing_period()? {
                let starts = periods.entry((request.payee, request.request_hash));
                starts.or_default().push(period.start_secs());
            }
        }
        let mut running = Vec::new();
        let journaled = journal.iter().map(|entry| (Some(entry), entry.facts()));
        for (entry, facts) in journaled.chain(loose.iter().map(|facts| (None, facts))) {
            // What is kept beside an entry is of its obligation: another there is a corrupt
            // store, never that one's payment.
            let of_seen = facts.paid_seen.map(|seen| seen.obligation);
            let of_running = facts.running_seen.map(|seen| seen.obligation);
            let mut kept = of_seen.into_iter().chain(of_running);
            if entry.is_some_and(|e| kept.any(|obligation| obligation != *e.obligation())) {
                return Err(PaykitError::corrupt());
            }
            paid.extend(entry.filter(|e| e.shows_paid()).map(|e| *e.obligation()));
            let seen = facts.paid_seen.filter(|seen| seen.source.is_strong());
            paid.extend(seen.map(|seen| seen.obligation));
            if let Some(doubt) = facts.running_doubt() {
                let finished = entry.is_some_and(crate::state::ListedEntry::finished);
                let attempt = AttemptId::parse(&facts.attempt_id);
                let attempt = attempt.map_err(|_| PaykitError::corrupt())?;
                running.push((attempt.to_bytes(), doubt, finished));
            }
        }
        let mut open = Vec::new();
        for entry in journal.iter().filter(|entry| entry.open()) {
            open.push(self.listed_in_full(entry).await?);
        }
        Ok(OwnPayments {
            open,
            paid,
            running,
            periods,
        })
    }

    /// Whether a restore left a payment of `obligation` by this app in doubt (Paykit spec 7.2,
    /// What a restore loses): a restored journal entry still open with no proof from the
    /// method, whether or not a claim lists its attempt, or an own open attempt of `view` no
    /// journal entry holds after a restore. Read from existing state only; the obligation's
    /// holds are unchanged.
    async fn left_in_doubt_by_restore(
        &self,
        obligation: &[u8; 32],
        view: Option<&pubky_dispatch_core::claims::ClaimView>,
        reads: &mut ListReads,
    ) -> Result<bool> {
        let open: Vec<&crate::journal::JournalEntry> = self
            .own_payments(reads)
            .await?
            .open
            .iter()
            .filter(|e| &e.obligation == obligation)
            .collect();
        if open.iter().any(|e| e.left_in_doubt_by_restore()) {
            return Ok(true);
        }
        let Some(view) = view else {
            return Ok(false);
        };
        let held: Vec<[u8; 16]> = open
            .iter()
            .filter_map(|e| e.attempt().ok().map(AttemptId::to_bytes))
            .collect();
        let me = self.app_id();
        let unjournaled = view
            .attempts
            .iter()
            .any(|a| a.owner == me && a.outcome == Outcome::Open && !held.contains(&a.attempt_id));
        // After a clean restore too: its verdict covers the feed entries passed since the
        // backup, not the payments made (Dispatch spec 12.4, "The held cursor").
        Ok(unjournaled && reads.hold.restore_hold(self).await?.is_some())
    }

    async fn request_status(
        &self,
        record: &ActivityRecord,
        request: &PaymentRequest,
        payee: &[u8; 32],
        hash: &[u8; 32],
        reads: &mut ListReads,
    ) -> Result<RequestStatus> {
        if record.shows_paid() {
            return Ok(RequestStatus::Paid);
        }
        if request.is_recurring() {
            return Ok(self.recurring_status(record, request));
        }
        let obligation = self.obligation(payee, hash, 0);
        let kept = self.app.claim_evidence(&obligation).await?;
        let view = kept.and_then(counted_view);
        // A payment made counts, a cancellation it crossed included (Paykit spec 8.1).
        if view
            .as_ref()
            .is_some_and(|view| view.status == ClaimStatus::Settled)
            || self.own_payments(reads).await?.paid.contains(&obligation)
        {
            return Ok(RequestStatus::Paid);
        }
        // The record's answers come before the claim's open attempt: a claim view kept from
        // before can still show an attempt the record's rejection or cancellation followed.
        if rejected(record) {
            return Ok(RequestStatus::Rejected);
        }
        if cancelled(record) {
            return Ok(RequestStatus::Cancelled);
        }
        let request_message = request_of(record).map(|(stored, _)| stored);
        if let Some(status) = self
            .payment_status(
                &obligation,
                view,
                Some(record),
                request_message,
                None,
                reads,
            )
            .await?
        {
            return Ok(status);
        }
        // Expired once the deadline is at or before the highest service time verified (Paykit
        // spec 7.1): a one-time request's attempt deadline.
        if self.reached(expiry_deadline(record, request)) {
            return Ok(RequestStatus::Expired);
        }
        Ok(RequestStatus::Open)
    }

    /// What the claim of `obligation`, as `view` ([`counted_view`]) shows it, and what this app
    /// keeps of its own payments, of the claims before it and of a provider loss say of its
    /// payment: made, being made, or maybe made. `None` when nothing does. `request` is the
    /// payer's stored request, `period` its Billing Period, if any, and `record` the payer's
    /// record of the one paid.
    async fn payment_status(
        &self,
        obligation: &[u8; 32],
        view: Option<pubky_dispatch_core::claims::ClaimView>,
        record: Option<&ActivityRecord>,
        request: Option<&StoredMessage>,
        period: Option<PeriodRef>,
        reads: &mut ListReads,
    ) -> Result<Option<RequestStatus>> {
        // Read before the claim: what this app saw paid stays paid, whatever the claim shows or
        // while no view of it is kept, as after a restore (Paykit spec 7.1, No new attempt once
        // paid).
        if self.own_payments(reads).await?.paid.contains(obligation) {
            return Ok(Some(RequestStatus::Paid));
        }
        if let Some(view) = &view {
            match view.status {
                ClaimStatus::Settled => return Ok(Some(RequestStatus::Paid)),
                ClaimStatus::Attempting => {
                    // This app's own attempt a restore left in doubt may have paid, whichever
                    // app's attempt the claim shows open (Paykit spec 7.2).
                    if self
                        .left_in_doubt_by_restore(obligation, Some(view), reads)
                        .await?
                    {
                        return Ok(Some(RequestStatus::MayBePaid));
                    }
                    if view.owner == Some(self.app_id()) {
                        return Ok(Some(RequestStatus::BeingPaidHere));
                    }
                    // Another own app's attempt stays open once orphaned, until it is
                    // reconciled: it may be paid, not being handled (Paykit spec 7.1, 7.3).
                    return Ok(Some(if self.orphaned_attempt(view) {
                        RequestStatus::MayBePaid
                    } else {
                        RequestStatus::BeingHandledByOtherWallet
                    }));
                }
                ClaimStatus::Free => {
                    // Another own app's `failed` attempt holds as the payment would (Paykit
                    // spec 7.1, 8.3): only its maker answers for it.
                    let me = self.app_id();
                    let doubtful = view.attempts.iter().any(|a| {
                        a.outcome == Outcome::Unknown
                            || a.outcome == Outcome::Failed && a.owner != me
                    });
                    if doubtful {
                        return Ok(Some(RequestStatus::MayBePaid));
                    }
                }
            }
        }
        // What the kept claims leave in doubt, one that is gone included: a payment asks the
        // user about it (Paykit spec 7.1, 7.3; Dispatch spec 12.6). An attempt of a payment
        // this app still has under way is no doubt: a new one is refused as in progress.
        let doubt = self.app.claim_doubt(obligation).await?.unwrap_or_default();
        if doubt.doubtful() {
            let under_way = self.own_payments(reads).await?.open.iter().any(|entry| {
                &entry.obligation == obligation
                    && !entry.restored
                    && entry
                        .attempt()
                        .is_ok_and(|id| doubt.orphaned.contains(&id.to_bytes()))
            });
            return Ok(Some(if under_way {
                RequestStatus::BeingPaidHere
            } else {
                RequestStatus::MayBePaid
            }));
        }
        // A restored attempt no claim shows open, as once its claim is gone, may have been paid
        // all the same (Paykit spec 7.2, 8.4).
        if self
            .left_in_doubt_by_restore(obligation, None, reads)
            .await?
        {
            return Ok(Some(RequestStatus::MayBePaid));
        }
        // An own attempt that failed though the method had shown its payment running holds as
        // it holds the preview of a payment: one the claim shows `failed`, or a finished one the
        // claim no longer lists (Paykit spec 7.1, No automatic payment of doubtful claims).
        let running = &self.own_payments(reads).await?.running;
        if running.iter().any(|(attempt, on, finished)| {
            let listed = view.as_ref().is_some_and(|v| v.attempt(attempt).is_some());
            on == obligation && (listed || *finished)
        }) {
            return Ok(Some(RequestStatus::MayBePaid));
        }
        // An earlier claim may have been deleted by its age, and a payment settled on it
        // without a proof with it (Paykit spec 7.2, A claim deleted by age).
        if let Some((stored, Body::PaymentRequest(body))) =
            request.map(|stored| (stored, stored.body()))
        {
            let deadline = match period {
                Some(period) => body.period_payment_deadline(&period),
                None => body.attempt_deadline(None),
            };
            let deadline = deadline.ok().flatten();
            let now = self.service_time();
            if claim_deleted_by_age(record, stored, period, deadline, view.as_ref(), now) {
                return Ok(Some(RequestStatus::MayBePaid));
            }
        }
        // A loss can leave no claim at the new service while another app paid before it
        // (Paykit spec 7.3).
        let lost = self.in_doubt_after_loss(obligation, request, period);
        Ok(lost.await?.then_some(RequestStatus::MayBePaid))
    }

    /// What the payer sees of a recurring request, from its request record: rejected or
    /// cancelled; accepted, [`RequestStatus::Subscribed`] until its last Billing Period has
    /// ended on the highest service time verified, [`RequestStatus::Ended`] then; or, not
    /// accepted, expired past its proposal expiry (v0.1's `proposal_expired`), else open.
    fn recurring_status(&self, record: &ActivityRecord, request: &PaymentRequest) -> RequestStatus {
        if rejected(record) {
            return RequestStatus::Rejected;
        }
        if cancelled(record) {
            return RequestStatus::Cancelled;
        }
        if record.response.is_some() {
            let last_end = request
                .recurrence
                .as_ref()
                .and_then(|r| r.last().ok().flatten())
                .map(|last| last.ends_at);
            return if self.reached(last_end) {
                RequestStatus::Ended
            } else {
                RequestStatus::Subscribed
            };
        }
        if self.reached(expiry_deadline(record, request)) {
            return RequestStatus::Expired;
        }
        RequestStatus::Open
    }

    /// Reject a request (Paykit spec 8.1, Paykit wire 4.7): recorded first, conditioned on
    /// its claim having no open or paid attempt, then sent. Returns the rejection's `msg_id`.
    /// A recurring request is rejected before its acceptance, conditioned on its proposal
    /// not having expired, as its acceptance is ([`Paykit::accept_subscription`]), so an
    /// acceptance and a rejection can't both go out (Paykit spec 8.2).
    ///
    /// While sends to the payee are held (Paykit spec 8.1, "Blocked counterparties"): while
    /// the copy of the deny list holds it, or while that copy isn't known, which a read of the
    /// lists is tried for first, the rejection is recorded all the same, on the same
    /// conditions, so no own app pays or accepts the request, and only its message is held:
    /// nothing is queued, nothing goes to the payee, and the message is sent at the first
    /// receive after sends to the payee aren't held. One held past its replay window, 30 days
    /// from this call, is never sent, and a [`crate::NoticeKind::MessageGivenUp`] notice
    /// tells the host; the record still holds it.
    ///
    /// When the batch gets no answer, the error names it ([`PaykitError::kept_batch`]) and the
    /// call isn't made again: the client sends that batch with its next ones. Until the
    /// request record settles the rejection, also once that batch is refused, the request has
    /// [`RequestView::manual_only`] set: this app neither pays nor accepts it automatically,
    /// and the user pays it, accepts it or answers it again (Paykit spec 8.1, "An answer not
    /// recorded yet"). The same holds when the call is cut off, when the store fails and can't
    /// tell whether it kept the batch, and when a batch kept earlier has to go first and
    /// can't, so that this one never went: make that call again.
    ///
    /// Whether a payment of a one-time request is under way is read first. When the Dispatch
    /// doesn't answer that, the claim as last seen decides, and a payment started meanwhile
    /// refuses the batch later.
    ///
    /// A full limit at the Dispatch ([`ErrorCode::QuotaExceeded`]) leaves the request so too, and
    /// [`Paykit::receive`] and [`Paykit::resume_payments`] record and send the rejection once
    /// there is room, unless a payment of the request was attempted since or the identity lost
    /// its provider.
    ///
    /// After any other error nothing was recorded and the request is as it was, unless this
    /// app pays or accepted it under an Allowance: a payment not handed off yet ends
    /// `failed`, and the request is left to the user the same way. A subscription
    /// accepted so stays accepted, its Billing Periods paid only by hand, until the user
    /// cancels it.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`];
    /// [`Refusal::Rejected`], [`Refusal::Cancelled`],
    /// [`Refusal::AlreadyPaid`] or [`Refusal::PaymentInProgress`]; [`Refusal::MayBePaid`] for
    /// a one-time request whose claim shows an `unknown` attempt; [`Refusal::Subscribed`]
    /// for a recurring request already accepted; [`Refusal::DeadlinePassed`] for a recurring
    /// request whose proposal expired, decided once the record the service holds shows it
    /// still unanswered: one another own app accepted meanwhile gives
    /// [`Refusal::Subscribed`], one rejected or cancelled gives that refusal;
    /// [`Refusal::AlreadyAccepted`] for a one-time request the record shows accepted, by this
    /// app or another own app, which is cancelled instead, also once the acceptance's payment failed
    /// (Paykit spec 8.1, one response per request); [`PaykitError::Conflict`] when the record
    /// changed meanwhile, unless it now shows the request answered, which gives what answered
    /// it; the client's errors.
    pub async fn reject_request(
        &mut self,
        request: &RequestRef,
        reason: Option<String>,
    ) -> Result<String> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        // The answer's future goes on the heap, as `receive`'s does: it nests deep.
        let (msg_id, _) = on_heap(|| {
            self.answer_request(
                request,
                Answer::Reject,
                reason,
                AcceptOptions::default(),
                None,
                Initiator::User,
            )
        })
        .await?;
        Ok(msg_id)
    }

    /// The payer cancels a request (Paykit spec 8.1, 8.2; Paykit wire 4.8), recorded and sent
    /// as a rejection is, and held as a rejection is: while sends to the payee are held it is
    /// recorded, and its message goes once they aren't. A one-time request's cancellation is
    /// conditioned on its claim, and refused while a payment of it is under way; one whose
    /// batch gets no answer leaves the request as [`Paykit::reject_request`] says. Returns the
    /// cancellation's `msg_id`.
    ///
    /// A recurring request's cancellation, which ends the subscription, goes also while a
    /// Billing Period's payment is under way: every attempt is conditioned on the version of
    /// the request record its app read, so none starts after it (Paykit spec 8.2, "Ending").
    /// An attempt handed off before it goes on to its outcome, and its proof counts; until
    /// then the period's view says that it may still be paid
    /// ([`crate::PeriodView::may_be_paid`]). An attempt of this app's own that still waits
    /// before its handoff is written `failed` (Paykit spec 8.1, "Messages that cross"). When
    /// the record or a claim the cancellation is conditioned on changed meanwhile, both are
    /// read and it is tried again, 3 times in all.
    ///
    /// This app keeps the user's cancellation of a subscription from before its batch goes
    /// until it is recorded. When the batch gets no answer, the error names it
    /// ([`PaykitError::kept_batch`]) and the call isn't made again: the request shows
    /// [`RequestStatus::Cancelled`], no payment of it starts from this app, and
    /// [`Paykit::receive`] and [`Paykit::resume_payments`] finish the cancellation. The same
    /// holds when the call is cut off or the app ends before it returns, also before the
    /// batch went, since the user asked to cancel, and when the store fails and can't tell
    /// whether it kept the batch: the request's view then shows which. It holds after a full
    /// limit at the Dispatch ([`ErrorCode::QuotaExceeded`]) as well: the cancellation goes once
    /// there is room. After any other error the call changed nothing: an earlier call's
    /// cancellation still to be finished stays so.
    /// A call made while the batch of an earlier one waits sends that batch first and, if it is
    /// refused, makes the cancellation again with the earlier call's reason; it takes no
    /// message that waits. This call then answers [`Refusal::Cancelled`], or, while the batch
    /// still waits, the error that names it.
    ///
    /// # Errors
    ///
    /// As [`Paykit::reject_request`], without [`Refusal::Subscribed`],
    /// [`Refusal::DeadlinePassed`] and [`Refusal::Usage`]: a request is cancelled whether it
    /// is accepted or not, a recurring one past its proposal expiry too. A recurring request's
    /// payments never refuse it.
    pub async fn cancel_request(
        &mut self,
        request: &RequestRef,
        reason: Option<String>,
    ) -> Result<String> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        on_heap(|| self.finish_earlier_cancellation(request)).await?;
        self.refresh_own()?;
        self.records_known().await?;
        on_heap(|| self.cancel_recorded(request, reason, Initiator::User)).await
    }

    /// Before a cancellation of `request`: while the client keeps the batch of an earlier
    /// call's, the batches kept go again, and one refused is judged on the request record read
    /// again ([`Paykit::finish_cancellations`]), so no second batch is made beside it. It asks
    /// the own Dispatch only, but for the delivery of a cancellation made again to its payee.
    /// Whatever else it meets isn't the call's error, but for a wallet-wide stop
    /// ([`crate::pay::stops_resume`]): the request record decides.
    ///
    /// # Errors
    ///
    /// The error of a kept batch ([`PaykitError::kept_batch`]) while one still waits, the
    /// earlier cancellation as it was; as [`Paykit::records_known`]; a wallet-wide stop, a
    /// store failure or a corrupt store included.
    async fn finish_earlier_cancellation(&mut self, request: &RequestRef) -> Result<()> {
        let target = request.record();
        let record_key = self.activity_key(&target)?;
        if self.cancellation_batch(&record_key).await?.is_none() {
            return Ok(());
        }
        let mut met = on_heap(|| self.send_kept_batches()).await.map(|_| ());
        if self.cancellation_batch(&record_key).await?.is_none() {
            if let Err(error) = met {
                crate::pay::unless_stop(error.of_an_earlier_step())?;
            }
            // Applied, it took the user's cancellation with it.
            if !self
                .local_holds(&key::own_cancellation(&record_key))
                .await?
            {
                return Ok(());
            }
            self.refresh_own()?;
            self.records_known().await?;
            // The copy held is the one the batch was refused over. Should this read fail,
            // the next batch is refused over it too, or kept.
            if let Err(error) = on_heap(|| self.fresh_request(&target)).await {
                crate::pay::unless_stop(error)?;
            }
            met = self
                .finish_cancellations(Some(request), Initiator::User)
                .await;
        }
        let error = met.err().map(PaykitError::of_an_earlier_step);
        let Some(batch_id) = self.cancellation_batch(&record_key).await? else {
            return error.map_or(Ok(()), crate::pay::unless_stop);
        };
        let error = match error {
            Some(PaykitError::Client(error)) => error,
            _ => AppError::Refused(pubky_dispatch_client::app::Refusal::NotNow(
                "the cancellation's batch awaits its answer".into(),
            )),
        };
        Err(PaykitError::Client(AppError::Kept {
            batch_id,
            error: Box::new(error),
        }))
    }

    /// [`Paykit::cancel_request`], once the records are known and the client keeps no batch
    /// of an earlier cancellation. What an error leaves of the user's cancellation of a
    /// subscription ([`OwnCancellation`], which [`Paykit::record_answer`] writes before its
    /// batch):
    ///
    /// - the batch is kept, or the store can't tell: all of it, to be finished later;
    /// - the request is cancelled or rejected already: nothing;
    /// - refused for a full limit: all of it too, to be finished once there is room (Paykit
    ///   spec 8.2, "Ending");
    /// - any other, after which nothing of the call can apply: what the call found, so none
    ///   of its own, and an earlier call's still to be finished.
    async fn cancel_recorded(
        &mut self,
        request: &RequestRef,
        reason: Option<String>,
        by: Initiator,
    ) -> Result<String> {
        let target = request.record();
        let record_key = self.activity_key(&target)?;
        let own = key::own_cancellation(&record_key);
        let found = self.local_holds(&own).await?;
        let mut tries = 0;
        let error = loop {
            tries += 1;
            // The answer's future goes on the heap, as `receive`'s does: it nests deep.
            let answered = on_heap(|| {
                self.answer_request(
                    request,
                    Answer::Cancel,
                    reason.clone(),
                    AcceptOptions::default(),
                    None,
                    by,
                )
            })
            .await;
            let error = match answered {
                Ok((msg_id, _)) => {
                    // The cancellation is recorded: whatever this meets isn't the call's
                    // error, and a resume writes what it leaves.
                    let _ = on_heap(|| self.end_attempts_before_handoff(request)).await;
                    return Ok(msg_id);
                }
                Err(error) => error,
            };
            if matches!(
                error,
                PaykitError::Refused(Refusal::Cancelled | Refusal::Rejected)
            ) {
                // The request has ended: nothing is left to finish.
                let mut tx = Tx::default();
                tx.delete(&own)
                    .delete(&key::cancellation_batch(&record_key));
                self.local_commit(tx).await?;
                return Err(error);
            }
            // Read last: the marker of a batch refused for good goes here, and the next try's
            // batch needs its key free.
            if may_still_apply(&error) || self.cancellation_batch(&record_key).await?.is_some() {
                return Err(error);
            }
            // The record, read again by then, or a dropped period's claim changed meanwhile:
            // a subscription is cancelled whatever they hold now (Paykit spec 8.2, "Ending").
            let again = matches!(error, PaykitError::Conflict(_))
                && tries < WRITE_TRIES
                && self.held_as_recurring(&target).await?;
            if !again {
                break error;
            }
        };
        // An earlier batch that meets a full limit is dropped and this one sent (Dispatch spec
        // 6.4, "Full limits"), so a cancellation never sent isn't lost to one.
        let full = !never_sent(&error) && error.code() == Some(ErrorCode::QuotaExceeded);
        if !found && !full && self.local_holds(&own).await? {
            self.local_delete(&own).await?;
        }
        Err(error)
    }

    /// Whether the request record the app holds at `target` shows a recurring request.
    async fn held_as_recurring(&self, target: &ActivityTarget) -> Result<bool> {
        let held = self.held_activity(target).await?;
        Ok(held
            .as_ref()
            .and_then(request_of)
            .is_some_and(|(_, body)| body.is_recurring()))
    }

    /// The user accepts the subscription `request`, a recurring request (Paykit spec 8.2,
    /// Paykit wire 4.6): the acceptance is recorded in the request record, in a batch
    /// conditioned on the version of the record read and, when the request has a proposal
    /// expiry, on `server_time_in(null, proposal_expires_at + 1 ms)`, its own millisecond
    /// the last at which it is recorded; it is sent once that batch is applied. A rejection
    /// is recorded the same way, so the two can't both go out. Accepting pays nothing: each
    /// Billing Period is paid on its own. A subscription whose last Billing Period has ended
    /// is accepted too, as in v0.1, and shows [`RequestStatus::Ended`].
    ///
    /// It takes paying's guards (Paykit spec 7.2, 8.1): a request held after a restore is
    /// accepted only once the user has seen the payee may have cancelled it, and a blocked
    /// payee's only once the user confirms it ([`Paykit::accept_subscription_with`]). The
    /// deny list is judged as for a payment the user starts: as read at most 10 minutes
    /// before, else read first, and a read that fails is the call's error, so nothing is
    /// recorded or sent on a copy of the lists not known, a confirmation in hand included.
    ///
    /// # Errors
    ///
    /// [`Refusal::DispatchUnavailable`], or the client's error, when the deny list has to be
    /// read and can't be; [`Refusal::NotFound`]; [`Refusal::Usage`] for a one-time request,
    /// which is accepted by paying it; [`Refusal::Subscribed`] when it is accepted already,
    /// here or by another own app, also when the record changed meanwhile to show that
    /// acceptance; [`Refusal::HeldAfterRestore`]; [`Refusal::Blocked`]; otherwise as
    /// [`Paykit::reject_request`]. An acceptance is never recorded and held as a rejection
    /// is while sends to the payee are held: it takes paying's gate above. A failure that leaves the acceptance's batch kept (the
    /// network, `429`, `503`) is no error: it is reported sent, [`MessageDelivery::Kept`], so
    /// the host doesn't accept again.
    pub async fn accept_subscription(&mut self, request: &RequestRef) -> Result<SentMessage> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.accept_subscription_with(request, AcceptOptions::default())
            .await
    }

    /// [`Paykit::accept_subscription`], with what the user confirmed: that the payee may
    /// have cancelled a request held after a restore, or the subscription of a blocked
    /// payee, as the refusal showed it.
    ///
    /// # Errors
    ///
    /// As [`Paykit::accept_subscription`].
    pub async fn accept_subscription_with(
        &mut self,
        request: &RequestRef,
        options: AcceptOptions,
    ) -> Result<SentMessage> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.accept_subscription_as(request, options, None, Initiator::User)
            .await
    }

    /// Accept a recurring request under this wallet's approved Allowance (Paykit spec
    /// 8.2, 8.3). The signed acceptance and the selected Allowance are recorded together.
    /// Each Billing Period still requires its own eligible payment and available budget.
    ///
    /// # Errors
    ///
    /// As [`Paykit::accept_subscription`]. A missing grant, a held request or terms that
    /// do not cover the request refuse automatic acceptance. So does one that is paid only by
    /// hand, as one whose record was deleted ([`Refusal::ManualOnly`]; Paykit spec 6.1), and one
    /// that may be an old one sent again after a restore or a `missed` item
    /// ([`Refusal::NotAutomatic`]; Paykit spec 7.2): the user may accept it by hand. While a
    /// message from the payee waits to be judged, which may be their cancellation or
    /// `allowance_end`, [`crate::NotNowReason::ReadAgain`], with nothing written: receive, then
    /// call again (Paykit spec 8.1, "Messages not judged yet"; 8.2). The user may accept
    /// meanwhile.
    pub async fn accept_subscription_under_allowance(
        &mut self,
        request: &RequestRef,
        allowance: &[u8; 32],
    ) -> Result<SentMessage> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let (options, by) = (AcceptOptions::default(), Initiator::Automatic);
        self.accept_subscription_as(request, options, Some(allowance), by)
            .await
    }

    async fn accept_subscription_as(
        &mut self,
        request: &RequestRef,
        options: AcceptOptions,
        allowance: Option<&[u8; 32]>,
        by: Initiator,
    ) -> Result<SentMessage> {
        self.refresh_own()?;
        on_heap(|| self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        // The answer's future goes on the heap, as `receive`'s does: it nests deep.
        let (msg_id, delivery) =
            on_heap(|| self.answer_request(request, Answer::Accept, None, options, allowance, by))
                .await?;
        // An acceptance is never held: it is recorded and queued, or refused.
        let delivery = delivery.ok_or_else(PaykitError::corrupt)?;
        Ok(SentMessage { msg_id, delivery })
    }

    /// Answer `request` ([`Paykit::record_answer`]). A rejection, or a one-time request's
    /// cancellation, refused for what an automatic write of this app's own left on the request
    /// is kept, before its batch was built too ([`Paykit::automatic_write_went_first`]). `by`
    /// started the call that answers now, whoever decided the answer.
    async fn answer_request(
        &mut self,
        request: &RequestRef,
        answer: Answer,
        reason: Option<String>,
        options: AcceptOptions,
        allowance: Option<&[u8; 32]>,
        by: Initiator,
    ) -> Result<(String, Option<MessageDelivery>)> {
        let answered =
            on_heap(|| self.record_answer(request, answer, reason, options, allowance, by, None))
                .await
                .map_err(conflict);
        if let Err(PaykitError::Refused(
            Refusal::Subscribed
            | Refusal::AlreadyAccepted
            | Refusal::PaymentInProgress
            | Refusal::MayBePaid { .. },
        )) = &answered
        {
            let recurring = self.held_as_recurring(&request.record()).await?;
            if answer.is_kept(recurring)
                && self.automatic_write_went_first(request, recurring).await?
            {
                self.keep_unrecorded_answer(request).await?;
            }
        }
        answered
    }

    /// The claim at `obligation` as a rejection or cancellation is judged by it: read now, or
    /// as last seen while the Dispatch doesn't answer, so that the stop is saved then too. Its
    /// batch is conditioned on the step seen, so a payment started meanwhile refuses it (Paykit
    /// spec 8.1). A view a provider loss made worthless decides nothing: the read's failure is
    /// the error.
    async fn claim_for_a_stop(
        &mut self,
        obligation: &[u8; 32],
    ) -> Result<Option<pubky_dispatch_core::claims::ClaimView>> {
        match self.read_claim(obligation).await {
            Ok(read) => Ok(read.map(|read| read.view)),
            Err(error) if crate::hold::unanswered(&error) => {
                match self.app.claim_evidence(obligation).await? {
                    Some(seen) if seen.view_lost => Err(error),
                    seen => Ok(seen.map(|seen| seen.view)),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Read the request record at `target` from the Dispatch: whether it is there now and
    /// reads. An earlier copy the app keeps, as nothing read now replaced it, isn't it now.
    async fn read_anew(&mut self, target: &ActivityTarget) -> bool {
        let read = self.app.read_record_fresh(&target.record_target()).await;
        matches!(read, Ok(RecordRead::Fresh(_)))
            && matches!(self.request_as_read(target).await, Ok(Fresh::Held(_)))
    }

    /// Record the answer in the request record and queue its message, in one batch: the ID of
    /// the message, with its delivery unless it is held. What the user's call answers is sent at
    /// once, and what the wallet answers `by` itself takes its turn. `again` is what an earlier
    /// call of the user's left, for the later write of its answer. A `409 conflict` is given as
    /// the client gives it, once the record was read again.
    // Each is a value of its own that the callers set.
    #[allow(clippy::too_many_arguments)]
    async fn record_answer(
        &mut self,
        request: &RequestRef,
        answer: Answer,
        reason: Option<String>,
        options: AcceptOptions,
        allowance: Option<&[u8; 32]>,
        by: Initiator,
        again: Option<&WrittenAnswer>,
    ) -> Result<(String, Option<MessageDelivery>)> {
        self.require_pay()?;
        // An answer goes to no counterparty whose sends are held (Paykit spec 8.1, "Blocked
        // counterparties"). A rejection or a payer's cancellation is still a stop: it is
        // recorded as when they aren't, and only its message waits ([`Paykit::record_held`]);
        // a copy of the deny list past its refresh interval or not known is read first. An acceptance takes paying's gate
        // instead (Paykit spec 8.1, 8.2): the deny list as judged for a payment the user
        // starts, read first when the copy is older than 10 minutes or not known, a read that
        // fails being the call's error, so it never goes on a copy not known; to a blocked
        // payee it goes only on the user's confirmation, below. It is never held.
        let (blocked, held) = if allowance.is_some() {
            self.refuse_while_payer_pass_owed().await?;
            self.app
                .may_attempt(true)
                .map_err(crate::pay::may_not_attempt)?;
            (self.denied(&request.payee).await?, false)
        } else if answer == Answer::Accept {
            (self.denied_for_user(&request.payee).await?, false)
        } else {
            // Judged on a fresh copy, as its delivery is: one past its refresh interval is
            // read first, so a block another own app wrote holds the answer in its record,
            // not the outbox, and so does a copy the read leaves stale or not known.
            self.refresh_lists_when_due().await?;
            (false, self.delivery_held(&request.payee).await?)
        };
        // After a provider loss only a read shows the request's record divergent, and an
        // acceptance by hand would write over that: it is read first, and judged as read. One
        // under an Allowance reads it below, in every case.
        if answer == Answer::Accept && allowance.is_none() && self.lost_a_provider() {
            self.read_before_write(&ActivityTarget::payer(natural_key::request_record(
                &request.payee,
                &request.request_hash,
            )))
            .await?;
        }
        let (target, mut record) = on_heap(|| self.payer_request(request)).await?;
        let (_, body) = request_of(&record).ok_or(Refusal::NotFound)?;
        let recurring = body.is_recurring();
        let label = body.label.clone();
        let acceptance_end = body.acceptance_end();
        // The user's own cancellation, not recorded yet, doesn't refuse its next try.
        let stopped = match answer {
            Answer::Cancel => self.kept_stop_message(&target).await?.is_some(),
            Answer::Accept | Answer::Reject => self.kept_stop(&target).await?,
        };
        self.refuse_answer(&record, body, answer, stopped)?;
        // An acceptance takes paying's guards: held after a restore, it waits for the user
        // to see the payee may have cancelled it, which ends the hold (Paykit spec 7.2); a
        // blocked payee's waits for the user's confirmation (Paykit spec 8.1).
        let mut end_hold = None;
        if answer == Answer::Accept {
            let record_key = self.activity_key(&target)?;
            // An acceptance by hand of a request whose record is paused as divergent, or whose
            // kept messages wait, waits for the user's confirmation: the payee may have
            // cancelled it (Paykit spec 6). Refused naming the record, nothing recorded.
            Box::pin(self.refuse_while_paused(&[record_key])).await?;
            end_hold = self
                .pass_hold(
                    &record_key,
                    &record,
                    options.possibly_cancelled_confirmed.as_ref(),
                )
                .await?;
            refuse_blocked_acceptance(blocked, request, body, options.blocked_confirmed.as_ref())?;
        }
        let expiry = expiry_deadline(&record, body);
        // Past its proposal expiry, a recurring request can't be accepted or rejected: the
        // batch's time condition would refuse it on every try. The copy held may be stale, so
        // the record the Dispatch holds decides. Its cancellation carries no time condition.
        let timed = recurring && answer != Answer::Cancel;
        if timed && self.reached(expiry) {
            return Err(self.expired_answer(&target, answer, None).await?);
        }
        let funding = if let Some(key) = allowance {
            let fresh = on_heap(|| self.current_period_activity(&target, None)).await?;
            let request_key = self.activity_key(&target)?;
            let held = self.app.shared_record(&request_key).await?;
            // Deleted, it may have been moved, with a cancellation in it: no later read ends
            // that, and the user may accept it by hand (Paykit spec 6.1, "A copy over a delete").
            if held.as_ref().is_some_and(crate::history::is_over_a_delete) {
                return Err(Refusal::ManualOnly.into());
            }
            // A copy older than the fresh one: the request stays bound to its signed hash, and
            // the call made again starts from the fresh copy, so it waits (Paykit spec 8.1).
            if !matches!(fresh, Some(ref current) if current.to_json()? == record.to_json()?) {
                return Err(Refusal::NotNow(crate::NotNowReason::ReadAgain(
                    "the subscription changed since it was read: answer the current one",
                ))
                .into());
            }
            // A held write not authenticated, or one nothing dates, lasts until a write the
            // app takes replaces it: automatic acceptance only, so the user may accept by hand.
            if !held.is_some_and(|r| r.authenticated && !r.doubtful) {
                return Err(
                    Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic).into(),
                );
            }
            if self.pause_at(&request_key).await?.blocks_automatic() {
                return Err(crate::pay::AutomaticHold::Paused.refusal().into());
            }
            if self.user_stopped(&target, Some(&record)).await? {
                return Err(
                    Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic).into(),
                );
            }
            // An acceptance under an Allowance waits as a payment under it does (Paykit spec
            // 8.2). Only a receive changes the answer, and none runs before the batch.
            if let Some(refusal) = self.unjudged_message(&request.payee).await? {
                return Err(refusal.into());
            }
            let conditions = self.app.record_condition(&request_key).await?;
            let reservation = on_heap(|| self.allowance_reservation(key, &request.payee)).await?;
            Box::pin(reservation.subscription(self, request, &record)).await?;
            // One that may be an old one sent again after a restore or a `missed` item is
            // accepted only by hand (Paykit spec 7.2, "What a restore loses"). Judged once
            // nothing else stops it, so the refusal names what does.
            if self.left_to_the_user(&record).await? {
                return Err(crate::hold::may_be_sent_again().into());
            }
            Some((reservation, conditions))
        } else {
            None
        };
        let obligation = self.obligation(&request.payee, &request.request_hash, 0);
        if !recurring {
            if let Some(view) = self.claim_for_a_stop(&obligation).await? {
                refuse_on_claim(&view)?;
            }
        }
        // What the later write of a rejection or a one-time request's cancellation takes.
        let mut written = answer.is_kept(recurring).then(|| WrittenAnswer {
            cancels: answer == Answer::Cancel,
            reason: reason.clone(),
            claim_step: again.and_then(|earlier| earlier.claim_step),
            recovery_from: self.last_loss(),
            msg_id: String::new(),
            refused_full: again.is_some(),
        });
        // The user's cancellation of a subscription, kept from before its batch.
        let cancels = (recurring && answer == Answer::Cancel).then(|| OwnCancellation {
            payee: request.payee,
            request_hash: request.request_hash,
            reason: reason.clone(),
        });
        let (kind, role, body) = match answer {
            Answer::Accept => (
                Kind::PaymentRequestAcceptance,
                Role::Response,
                PaymentRequestAcceptance { label }.to_body()?,
            ),
            Answer::Reject => (
                Kind::PaymentRequestRejection,
                Role::Response,
                RequestReply { reason, label }.to_body()?,
            ),
            Answer::Cancel => (
                Kind::PaymentRequestCancellation,
                Role::Cancellation,
                RequestReply { reason, label }.to_body()?,
            ),
        };
        let signed = self.sign(request.payee, kind, vec![request.request_hash], body)?;
        let msg_id = signed.msg_id().to_owned();
        let mut tx = Tx::default();
        if let Some(end) = end_hold {
            // The hold ends with the acceptance, and stays when it isn't recorded.
            tx.put(&end.confirmation(), &true)?;
        }
        if answer == Answer::Accept && blocked {
            // The user confirmed accepting this blocked payee's subscription: its original
            // delivery may go while sends to the payee are held, written with the response
            // and its queued message (Paykit spec 8.1, 8.2).
            tx.put(
                &key::send_exemption(signed.msg_id()),
                &crate::send_holds::SendExemption::confirmed_while_blocked(
                    signed.msg_id(),
                    request.payee,
                    request.request_hash,
                ),
            )?;
        }
        if !held {
            // A held answer queued keeps what ends its outbox copy past its 30 days, in the
            // commit that queues it (Paykit spec 8.1).
            let kind = if answer == Answer::Accept {
                crate::send_holds::HeldKind::SubscriptionAcceptance
            } else {
                crate::send_holds::HeldKind::Stop
            };
            tx.put(
                &key::queued_stop(signed.msg_id()),
                &crate::send_holds::QueuedStop::signed(
                    &signed,
                    kind,
                    Some(request.request_hash),
                    Some(&target),
                )?,
            )?;
        }
        if answer == Answer::Cancel {
            tx.put(
                &key::side(signed.msg_id()),
                &KeptSide {
                    msg_id: signed.msg_id().to_owned(),
                    side: SideTag::Payer,
                    label: None,
                },
            )?;
        }
        // Recorded in the request record in the batch that queues it, on the version of the
        // record read. A one-time request's reply is also conditioned on the claim at the
        // step read: an attempt meanwhile fails the batch, and the reply goes nowhere (Paykit
        // spec 8.1). A recurring request has no claim before it is accepted; its acceptance
        // and rejection are conditioned on the proposal not having expired, when it has an
        // expiry, so the two can't both go out (Paykit spec 8.2). Its payer's cancellation
        // drops every listed Billing Period whose claim has no open or `unknown` attempt, each
        // conditioned on that claim, and leaves the others listed: none refuses it (Paykit
        // spec 8.2, "Ending"; Paykit wire 5.3).
        let mut finished = Vec::new();
        let mut id_kept_at = None;
        let conditions = if let Some(own) = cancels {
            // Kept before the batch goes, and gone in the commit that applies it, so nothing
            // that cuts this call off loses it ([`Paykit::finish_cancellations`]).
            let record_key = self.activity_key(&target)?;
            let at = key::own_cancellation(&record_key);
            tx.delete(&at);
            id_kept_at = Some(key::cancellation_batch(&record_key));
            let (periods, claims) = self.finished_periods(&record, request, true).await?;
            finished = periods;
            self.local_put(&at, &own).await?;
            claims
        } else if recurring {
            acceptance_end
                .map(|end| Condition::ServerTimeIn {
                    start: None,
                    end: Some(end),
                })
                .into_iter()
                .collect()
        } else {
            let step = match again {
                Some(earlier) => earlier.claim_step.ok_or_else(PaykitError::corrupt)?,
                None => self.claim_step(&obligation).await?,
            };
            if let Some(written) = &mut written {
                written.claim_step = Some(step);
            }
            vec![Condition::ClaimStep {
                claim_key: obligation,
                step,
            }]
        };
        // A rejection, or a one-time request's cancellation, is kept before its batch goes too,
        // and gone in the commit that applies it ([`AnswerNotRecorded`]). It takes the place of
        // an earlier one, which `kept` holds for a batch that comes to nothing.
        let mut kept = None;
        if let Some(mut written) = written {
            let at = key::answer_not_recorded(&self.activity_key(&target)?);
            tx.delete(&at);
            id_kept_at = Some(key::end_batch(&msg_id));
            written.msg_id.clone_from(&msg_id);
            let own = AnswerNotRecorded {
                payee: request.payee,
                request_hash: request.request_hash,
                written: Some(written),
            };
            let earlier = self.earlier_answer(&at).await?;
            let mut taken = Tx::default();
            taken.put(&at, &own)?;
            if let Some(written) = earlier.as_ref().and_then(|e| e.answer.written.as_ref()) {
                taken.delete(&key::end_batch(&written.msg_id));
            }
            self.local_commit(taken).await?;
            kept = again.is_none().then_some((at, own, earlier));
        }
        let written = if let Some((funding, original)) = funding {
            record.allowance_id = Some(funding.id.clone());
            let stored = self.own_copy(&signed)?;
            if !activity::place(&mut record, role, stored) {
                return Err(Refusal::Subscribed.into());
            }
            let mut conditions = conditions;
            conditions.extend([original, funding.grant()]);
            if let Some(active) = funding.active_window() {
                conditions.push(active);
            }
            let write = self
                .app
                .record_op(
                    &target.record_target(),
                    Some(&record.to_json()?),
                    conditions,
                )
                .await?;
            self.queue_activity_write(signed, &target, Some(write), tx.into_writes(), None, false)
                .await
        } else {
            let with = WrittenWith {
                conditions,
                finished,
                local: tx.into_writes(),
                id_kept_at,
                may_wait: true,
            };
            if held {
                on_heap(|| self.record_held(signed, &target, role, with, request.request_hash))
                    .await
            } else {
                on_heap(|| self.send_with_record(signed, &target, role, with)).await
            }
        };
        match written {
            Ok(_) => {}
            // An acceptance kept to go at the next write or read is sent, as far as the
            // caller goes, so the host doesn't accept again.
            Err(error) if answer == Answer::Accept && error.kept_batch().is_some() => {
                let batch_id = error.kept_batch().ok_or_else(PaykitError::corrupt)?;
                return Ok((msg_id, Some(MessageDelivery::Kept { batch_id })));
            }
            Err(error) => {
                if let Some((at, own, earlier)) = kept {
                    self.keep_failed_answer(&error, &at, own, earlier, recurring)
                        .await?;
                }
                if never_sent(&error) {
                    return Err(error);
                }
                if let PaykitError::Client(client) = &error {
                    if let Some(view) = claim_conflict(client.unkept()) {
                        if !recurring {
                            refuse_on_claim(&view)?;
                        }
                    }
                }
                // The proposal expired at the service: the answer's verified time says so.
                // Only on `409 conflict`: any other failure is the error. The record the
                // service holds decides, read again, and a record that isn't there or doesn't
                // read as this request leaves the conflict as the answer.
                if timed && error.code() == Some(ErrorCode::Conflict) && self.reached(expiry) {
                    let error = conflict(error);
                    return Err(self.expired_answer(&target, answer, Some(error)).await?);
                }
                // The record changed meanwhile, read again on the conflict: one that now
                // shows the request answered, here or by another own app, gives what
                // answered it, such as [`Refusal::Subscribed`].
                if error.code() == Some(ErrorCode::Conflict) {
                    if let Some(fresh) = self.held_activity(&target).await? {
                        if let Some((_, body)) = request_of(&fresh) {
                            self.refuse_answer(&fresh, body, answer, false)?;
                        }
                    }
                }
                return Err(error);
            }
        }
        // A held answer is recorded and not queued: nothing is delivered now.
        if held {
            return Ok((msg_id, None));
        }
        // The answer is recorded and queued: whatever keeps it from being sent now, it goes
        // later, so no failure from here on is the call's error. A rejection's or cancellation's
        // delivery is judged on a fresh copy of the deny list, which the time spent recording
        // it may have aged (Paykit spec 8.1, "Messages already queued"); without one it waits.
        let fresh = answer == Answer::Accept || self.refresh_lists_when_due().await.is_ok();
        let delivery = if fresh {
            self.delivered(&msg_id, by).await
        } else {
            QUEUED
        };
        Ok((msg_id, Some(delivery)))
    }
}

/// Whether the batch of the call that failed with `error` can still apply: the client keeps
/// it, or the store can't tell.
fn may_still_apply(error: &PaykitError) -> bool {
    error.kept_batch().is_some()
        || matches!(
            error,
            PaykitError::Client(AppError::Store(StoreError::Unknown))
        )
}

/// Whether the batch of the call that failed with `error` was never sent, behind one kept
/// earlier: the error is that one's, and says nothing of this one.
fn never_sent(error: &PaykitError) -> bool {
    matches!(error, PaykitError::Client(AppError::Ahead { .. }))
}

/// Whether an answer whose kept batch came to `status` is written again, `so_far` being what
/// held before: the last refusal decides. A full limit's does (Dispatch spec 6.4); one the
/// Dispatch gives whatever is read again ends the tries. A record or a claim that changed
/// meanwhile ends none, since the next write is conditioned on the claim again, and starts
/// none either. A batch that ended with no answer known says nothing.
fn goes_again(so_far: bool, status: Option<&KeptBatchStatus>) -> bool {
    let Some(KeptBatchStatus::Dropped {
        reason: KeptBatchDrop::Refused { code },
        ..
    }) = status
    else {
        return so_far;
    };
    match ErrorCode::parse(code) {
        Some(ErrorCode::QuotaExceeded) => true,
        Some(code) => so_far && code.retry() != Retry::No,
        None => false,
    }
}

/// Whether the later write of the user's answer that failed with `error` can't pass at the
/// next run either (Paykit spec 8.1, "An answer not recorded yet"): the request or its claim
/// refused it, such as for an attempt made since the user answered, or the Dispatch refused it
/// whatever is read again. A record that changed meanwhile was read again, and a full limit, a
/// batch kept, one never sent and a failure to reach the service end nothing. Neither does a
/// request record that doesn't read: nothing was written, and another own app may write it
/// again.
fn answer_refused_otherwise(error: &PaykitError) -> bool {
    match error {
        error if never_sent(error) => false,
        PaykitError::Refused(
            Refusal::NotNow(_)
            | Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(_)),
        ) => false,
        PaykitError::Refused(_) => true,
        PaykitError::Client(client) => {
            claim_conflict(client.unkept()).is_some()
                || !may_still_apply(error)
                    && error.code().is_some_and(|code| code.retry() == Retry::No)
        }
        _ => false,
    }
}

/// What a payer answers a request with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// An acceptance, of a recurring request (Paykit spec 8.2).
    Accept,
    /// A rejection.
    Reject,
    /// A payer's cancellation.
    Cancel,
}

impl Answer {
    /// Whether it is kept as an [`AnswerNotRecorded`] of a request, `recurring` or one-time:
    /// a subscription's cancellation is an [`OwnCancellation`] instead.
    fn is_kept(self, recurring: bool) -> bool {
        match self {
            Self::Accept => false,
            Self::Reject => true,
            Self::Cancel => !recurring,
        }
    }
}

/// What the payee's other records say of a settlement ([`Paykit::other_credit`]).
enum OtherCredit {
    /// No other record credits it.
    None,
    /// Another record credits it.
    Credited,
    /// Whether one does can't be told now.
    CantTell,
}

/// The request record the Dispatch holds, read again ([`Paykit::fresh_request`]), or as the
/// app holds it ([`Paykit::request_as_held`], [`Paykit::request_as_read`]).
pub(crate) enum Fresh {
    /// It is there, reads, is bound to its key and holds the request.
    Held(Box<ActivityRecord>),
    /// There is none, or it was deleted.
    Missing,
    /// It doesn't read, isn't bound to its key, or holds another request; or the Dispatch's
    /// write was refused, or is no newer than the one held, so nothing read now shows it.
    Unreadable,
}

impl Fresh {
    /// The record, when it is there and reads.
    pub(crate) fn held(self) -> Option<ActivityRecord> {
        match self {
            Self::Held(record) => Some(*record),
            Self::Missing | Self::Unreadable => None,
        }
    }
}

/// What a read that kept the earlier copy says of the request record now
/// ([`Paykit::fresh_request`]).
fn fresh_kept(reason: &KeptReason) -> Result<Fresh> {
    match read_failure(reason) {
        Some(error) => Err(error),
        None if *reason == KeptReason::NotFound => Ok(Fresh::Missing),
        // Refused, no newer than the write held, or a reason a later client names.
        None => Ok(Fresh::Unreadable),
    }
}

/// The error of a read that showed nothing of the record, as the Dispatch couldn't be read
/// for now, gave an answer to read again later, or refused the read. `None` for every other
/// reason, also an answer overtaken by the write held, which says nothing of the record now
/// either.
pub(crate) fn read_failure(reason: &KeptReason) -> Option<PaykitError> {
    match reason {
        KeptReason::Unreachable(why) => Some(Refusal::DispatchUnavailable(why.clone()).into()),
        KeptReason::Inconclusive => Some(
            Refusal::DispatchUnavailable("its answer says nothing of the record now".into()).into(),
        ),
        KeptReason::DispatchRefused { code } => Some(PaykitError::Client(AppError::Dispatch(
            ClientError::Dispatch {
                status: code.status(),
                code: *code,
                message: "the Dispatch refused the record's read".into(),
                current: serde_json::Value::Null,
                known_version: None,
                retry_after: None,
                head_present: false,
            },
        ))),
        _ => None,
    }
}

/// The refusal of an occurrence its settlement's mark names as credited while its record
/// shows no receipt: another own app may still bring that back, as after a provider loss.
fn credited_without_its_receipt() -> PaykitError {
    Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(
        "the payment is credited to this record, which shows no receipt",
    ))
    .into()
}

/// The refusal of a payee record whose write at the Dispatch the app didn't take.
fn payee_activity_not_accepted() -> PaykitError {
    Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(
        "the current payee activity was not accepted",
    ))
    .into()
}

/// The payee record of an occurrence that its settlement's mark names, as `read` shows it now.
/// The occurrence is credited, so a read that doesn't show the record is never answered as a
/// payment that credits nothing: one that says nothing of the record now is made again later,
/// one of a value sealed under a key the app doesn't hold yet waits for the key, and a record
/// the Dispatch no longer holds shows no receipt.
fn credited_record(read: RecordRead) -> Result<pubky_dispatch_client::app::SharedRecord> {
    let reason = match read {
        RecordRead::Fresh(record) if crate::hold::awaits_key(&record.content) => {
            return Err(crate::hold::value_awaits_key())
        }
        RecordRead::Fresh(record) => return Ok(record),
        RecordRead::Kept { reason, .. } => reason,
        // A read a later client names.
        _ => KeptReason::Inconclusive,
    };
    Err(match reason {
        KeptReason::NotFound => credited_without_its_receipt(),
        KeptReason::Refused | KeptReason::Older(_) => payee_activity_not_accepted(),
        // Not reached, or overtaken by the write held.
        _ => says_nothing_now(&reason),
    })
}

/// The error of a read that says nothing of the record now: [`read_failure`]'s, and for any
/// other reason, such as an answer overtaken by the write held, to read it again.
pub(crate) fn says_nothing_now(reason: &KeptReason) -> PaykitError {
    read_failure(reason).unwrap_or_else(|| {
        Refusal::DispatchUnavailable("its answer says nothing of the record now".into()).into()
    })
}

/// The error of a read that says nothing of the record now ([`says_nothing_now`]): it failed,
/// its answer was overtaken by the write the app holds (Dispatch spec 10.3), or its reason is
/// one a later client names. `None` where the Dispatch shows a write the app doesn't take, or
/// no record.
pub(crate) fn unread(reason: &KeptReason) -> Option<PaykitError> {
    match reason {
        KeptReason::Refused | KeptReason::Older(_) | KeptReason::NotFound => None,
        _ => Some(says_nothing_now(reason)),
    }
}

/// [`unread`] for the whole of `read`: `None` also where it shows the record now.
pub(crate) fn unread_record(read: &RecordRead) -> Option<PaykitError> {
    match read {
        RecordRead::Fresh(_) => None,
        RecordRead::Kept { reason, .. } => unread(reason),
        // A read a later client names.
        _ => Some(says_nothing_now(&KeptReason::Inconclusive)),
    }
}

/// The refusal of a request record that doesn't read as the request it should hold.
pub(crate) fn unreadable_request() -> PaykitError {
    PaykitError::Conflict(
        "the request record the Dispatch holds doesn't read as this request".into(),
    )
}

fn conflict_changed() -> PaykitError {
    PaykitError::Conflict("the record changed meanwhile".into())
}

/// The first service time at which `request` counts as expired: a one-time request's attempt
/// deadline (Paykit spec 7.1), or, for a recurring request not yet accepted, the millisecond
/// after its proposal expiry, which is inclusive (Paykit spec 8.2). `None` when it never
/// expires as a whole: no deadline, or a recurring request accepted, whose periods have
/// deadlines of their own.
pub(crate) fn expiry_deadline(record: &ActivityRecord, request: &PaymentRequest) -> Option<u64> {
    if request.is_recurring() {
        return record
            .response
            .is_none()
            .then_some(request.proposal_expires_at?)
            .map(|expires_at| expires_at.saturating_add(1));
    }
    request.attempt_deadline(None).ok().flatten()
}

/// Refuse accepting the subscription `request`, whose signed body is `body`, of a payee the
/// deny list holds, `blocked`, unless the user `confirmed` that acceptance (Paykit spec 8.1,
/// 8.2).
pub(crate) fn refuse_blocked_acceptance(
    blocked: bool,
    request: &RequestRef,
    body: &PaymentRequest,
    confirmed: Option<&BlockedPayment>,
) -> Result<()> {
    let shown = BlockedPayment {
        payee: request.payee,
        request: Some(*request),
        period: None,
        amount: body.amount.clone(),
    };
    crate::pay::refuse_blocked(blocked, shown, confirmed)
}

/// A rejection or cancellation is refused while the claim has an open or paid attempt
/// (Paykit spec 8.1).
fn refuse_on_claim(view: &pubky_dispatch_core::claims::ClaimView) -> Result<()> {
    match view.status {
        ClaimStatus::Settled => Err(Refusal::AlreadyPaid.into()),
        ClaimStatus::Attempting => Err(Refusal::PaymentInProgress.into()),
        ClaimStatus::Free => {
            if view.attempts.iter().any(|a| a.outcome == Outcome::Unknown) {
                Err(Refusal::MayBePaid {
                    reason: "an attempt's outcome is unknown".into(),
                    doubt: None,
                }
                .into())
            } else {
                Ok(())
            }
        }
    }
}

/// The payee's view of `record`, held at `record_key`. `request` is the request record a
/// period record names, which holds the request a period record doesn't (Paykit wire 5.3).
fn payee_view(
    record_key: [u8; 32],
    record: &ActivityRecord,
    request: Option<&ActivityRecord>,
    credited: bool,
) -> PayeeActivity {
    let request = request_of(record).or_else(|| request.and_then(request_of));
    let proof = match record.proof.as_ref().map(StoredMessage::body) {
        Some(Body::PaymentProof(proof)) => Some(proof),
        _ => None,
    };
    let rejected = matches!(
        record.response.as_ref().map(StoredMessage::body),
        Some(Body::PaymentRequestRejection(_))
    );
    let receipt = displayed_receipt(record, request.map(|(_, body)| body));
    let status = if credited || receipt.is_some() {
        PayeeStatus::Receipted
    } else if record.proof.is_some() {
        PayeeStatus::ProofReceived
    } else if record.cancellation.is_some() {
        PayeeStatus::Cancelled
    } else if rejected {
        PayeeStatus::Rejected
    } else if record.response.is_some() {
        PayeeStatus::Accepted
    } else {
        PayeeStatus::Requested
    };
    let stop = match status {
        PayeeStatus::Cancelled => record.cancellation.as_ref(),
        PayeeStatus::Rejected => record.response.as_ref(),
        _ => None,
    };
    PayeeActivity {
        record: record_key,
        payer: record.counterparty,
        request_hash: request
            .map(|(stored, _)| stored.hash())
            .or(record.request_hash),
        payment_reference: request.map(|(_, r)| r.payment_reference.clone()),
        destination: request.map(|(_, r)| r.destination.clone()),
        amount: request
            .map(|(_, r)| r.amount.clone())
            .or_else(|| proof.and_then(|p| p.amount.clone())),
        label: request.and_then(|(_, r)| r.label.as_ref().map(|l| l.as_str().to_owned())),
        attempt_id: proof.map(|p| p.attempt_id),
        status,
        divergent: false,
        recurring: request.is_some_and(|(_, r)| r.is_recurring()),
        recurrence: request.and_then(|(_, r)| r.recurrence),
        per_period_endpoints: request.is_some_and(|(_, r)| r.per_period_endpoints),
        created_at_ms: request.map(|(stored, _)| stored.message().created_at_ms),
        acceptance_created_at_ms: acceptance(record).map(|a| a.message().created_at_ms),
        stop_reason: stop_reason(record, stop),
        stopped_by: stopped_by(record, stop),
        proposal_expires_at_ms: request.and_then(|(_, r)| r.proposal_expires_at),
        payment_deadline: request.and_then(|(_, r)| r.payment_deadline),
        accepted_endpoint_identifiers: request
            .and_then(|(_, r)| r.accepted_payment_endpoint_identifiers.clone()),
        conversion: request.and_then(|(_, r)| r.conversion.clone()),
        metadata: request.and_then(|(_, r)| r.metadata.clone()),
        periods: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_core::claims::ClaimView;
    use serde_json::json;

    use super::*;

    /// Bob's payee request record of his request to alice, and a payee period record of it,
    /// as another own app wrote them: the period record holds no request.
    fn payee_period_records() -> (ActivityRecord, ActivityRecord) {
        use crate::testkit::{object, Party};
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let request = bob.message(
            &alice,
            "paykit.payment_request",
            vec![],
            object(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "invoice-7",
                "proposal_expires_at": null
            })),
        );
        let mut request_record =
            ActivityRecord::new(paykit_lib::records::ActivitySide::Payee, alice.id());
        request_record.request = Some(request.clone());
        let mut period_record =
            ActivityRecord::new(paykit_lib::records::ActivitySide::Payee, alice.id());
        period_record.request_hash = Some(request.hash());
        period_record.billing_period = Some(paykit_lib::periods::PeriodRef {
            starts_at: 1_000,
            ends_at: 2_000,
        });
        (request_record, period_record)
    }

    #[test]
    fn test_payee_view_of_a_period_shows_its_request() {
        let (request_record, period_record) = payee_period_records();
        let hash = period_record.request_hash.unwrap();
        let view = payee_view([9; 32], &period_record, Some(&request_record), false);
        assert_eq!(view.request_hash, Some(hash));
        assert_eq!(
            view.amount,
            request_of(&request_record).map(|(_, r)| r.amount.clone())
        );
    }

    fn queued(since: Option<u64>, reason: Option<UndeliverableReason>) -> Delivery {
        Delivery::Queued {
            tries: 2,
            last_error: Some("403".into()),
            undeliverable_since_ms: since,
            undeliverable_reason: reason,
        }
    }

    #[test]
    fn test_message_delivery_names_the_wait_for_admission() {
        assert_eq!(
            MessageDelivery::of(queued(Some(7), Some(UndeliverableReason::NotAdmitted))),
            MessageDelivery::WaitingForAdmission {
                since_ms: 7,
                tries: 2
            }
        );
    }

    #[test]
    fn test_message_delivery_keeps_a_certificate_not_current_apart() {
        assert_eq!(
            MessageDelivery::of(queued(Some(7), Some(UndeliverableReason::NotCurrent))),
            MessageDelivery::CertificateNotCurrent {
                since_ms: 7,
                tries: 2
            }
        );
        assert_eq!(
            MessageDelivery::of(queued(None, None)),
            MessageDelivery::Queued {
                tries: 2,
                last_error: Some("403".into())
            }
        );
    }

    #[test]
    fn test_message_delivery_refused_without_a_wait_to_name_stays_queued() {
        // The last failure's text names the code and its status (Dispatch wire 7.6).
        for reason in [
            UndeliverableReason::UnknownCode,
            UndeliverableReason::NotHosted,
        ] {
            assert_eq!(
                MessageDelivery::of(queued(Some(7), Some(reason))),
                MessageDelivery::Queued {
                    tries: 2,
                    last_error: Some("403".into())
                }
            );
        }
    }

    #[test]
    fn test_delivery_code_names_each_failure_it_knows() {
        for (text, code) in [
            ("the batch carrying it was dropped", "batch_dropped"),
            ("not sealed", "not_sealed"),
            ("timed out", "timeout"),
            ("429 rate_limited: outside text", "rate_limited"),
            ("403 not_admitted", "not_admitted"),
            ("rate_limited", "rate_limited"),
            ("rate_limited: outside text", "rate_limited"),
            (
                "the batch carrying it was refused: 413 too_large: outside text",
                "too_large",
            ),
            // The service's own words name no code.
            (
                "429 rate_limited: 404 not_found before the body was read (status 404)",
                "rate_limited",
            ),
            (
                "404 not_found before the body was read (status 404)",
                "not_found",
            ),
            (
                "429 rate_limited before the body was read (status 429): outside text",
                "rate_limited",
            ),
        ] {
            assert_eq!(delivery_code(text), code, "{text}");
        }
    }

    #[test]
    fn test_delivery_code_of_any_other_text_is_unknown() {
        for text in [
            "",
            "outside text",
            "outside: rate_limited",
            "outside text: 429 rate_limited",
            // A status that isn't the code's, and a code the Dispatch doesn't define.
            "500 rate_limited",
            "x rate_limited",
            "429 a_later_code: outside text",
            "429 rate_limited outside text",
            // The two statuses disagree, or aren't the code's, or the name is bare.
            "500 rate_limited before the body was read (status 429)",
            "429 rate_limited before the body was read (status 500)",
            "500 rate_limited before the body was read (status 500)",
            "rate_limited before the body was read (status 429)",
        ] {
            assert_eq!(delivery_code(text), "unknown", "{text}");
        }
    }

    /// The texts the client writes from its own errors, as the outbox keeps them: a rewording
    /// of one fails here rather than turning its code into `unknown`. The two sentences of a
    /// dropped or refused kept batch are the client's own words, as above.
    #[test]
    fn test_delivery_code_reads_what_the_client_writes() {
        let answer = |code: ErrorCode| ClientError::Dispatch {
            status: code.status(),
            code,
            message: "outside text".into(),
            current: Value::Null,
            known_version: None,
            retry_after: None,
            head_present: false,
        };
        for code in ErrorCode::ALL {
            let unread = ClientError::BodyUnread {
                status: code.status(),
                code,
                retry_after: None,
            };
            for text in [
                answer(code).to_string(),
                unread.to_string(),
                format!("the batch carrying it was refused: {code}"),
            ] {
                assert_eq!(delivery_code(&text), code.as_str(), "{text}");
            }
        }
        let timeout = pubky_dispatch_client::error::TransportError::Timeout;
        assert_eq!(delivery_code(&timeout.to_string()), "timeout");
        // A code the client doesn't know (Dispatch wire 7.6).
        let later = ClientError::UnknownCode {
            status: 403,
            code: "a_later_code".into(),
            retry_after: None,
        };
        assert_eq!(delivery_code(&later.to_string()), "unknown");
    }

    fn view(state: &str, outcome: &str) -> ClaimView {
        let attempt = json!({ "attempt_id": "1OjeFqsP4dPATeMe9xu5-Q", "duplicate": false,
            "opened_at": "2026-01-01T00:00:00.000Z", "orphan_after": 86400, "orphaned": false,
            "outcome": outcome, "owner": "4ppx81nsrtmpoke6yjfueg957h", "possibly_duplicate": false });
        let owner = if state == "ATTEMPTING" {
            json!("4ppx81nsrtmpoke6yjfueg957h")
        } else {
            json!(null)
        };
        let attempt_id = if state == "ATTEMPTING" {
            json!("1OjeFqsP4dPATeMe9xu5-Q")
        } else {
            json!(null)
        };
        ClaimView::from_value(&json!({
            "attempt_id": attempt_id, "attempts": [attempt],
            "claim_key": "QZGfAHpm0NnUuyVE9zAHkr-1o0_2ofsJwVJJ2KQ8NCU",
            "deadline": null, "divergent": false, "next_possibly_duplicate": false,
            "owner": owner, "state": state, "step": 1, "tombstone": false
        }))
        .unwrap()
    }

    #[test]
    fn test_requests_answer_allowed_on_a_free_claim() {
        assert!(refuse_on_claim(&view("FREE", "failed")).is_ok());
    }

    #[test]
    fn test_requests_answer_refused_on_an_open_paid_or_unknown_attempt() {
        let refusal = |v: ClaimView| refuse_on_claim(&v).unwrap_err().refusal().cloned();
        assert_eq!(
            refusal(view("ATTEMPTING", "open")),
            Some(Refusal::PaymentInProgress)
        );
        assert_eq!(refusal(view("SETTLED", "done")), Some(Refusal::AlreadyPaid));
        assert!(matches!(
            refusal(view("FREE", "unknown")),
            Some(Refusal::MayBePaid { .. })
        ));
    }
}

#[cfg(test)]
mod stop_tests {
    use paykit_lib::bodies::RequestReply;
    use paykit_lib::{
        Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    };
    use pubky_dispatch_client::clock::Clock;

    use super::*;
    use crate::testkit::Dispatches;

    /// A cancellation kept as the stop of a request record that reads, as the receive step
    /// keeps it before the later write judges it: the request's view counts it only when its
    /// sender may cancel that request (Paykit spec 3.4).
    #[tokio::test]
    async fn test_requests_view_counts_no_stop_from_another_label() {
        let w = Dispatches::new();
        let alice = w.alice.identity().public();
        let bob = w.bob.identity().public();
        let mut wallet = w
            .join(
                &w.alice,
                "wallet",
                crate::AppScopes::new().pay().build().unwrap(),
            )
            .await;
        wallet.app_mut().invite(&bob).await.unwrap();
        let mut shop1 = w.labelled("shop1", "shop1").await;
        let shop2 = w.labelled("shop2", "shop2").await;
        let mut endpoints = std::collections::BTreeMap::new();
        endpoints.insert(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
        );
        let amount = PaymentAmount {
            value: Decimal::new("1").unwrap(),
            asset: Asset::new("btc").unwrap(),
        };
        // shop2's cancellation of shop1's request, then shop1's own.
        for stops in [false, true] {
            let draft = RequestDraft::new(
                amount.clone(),
                PaymentReference::new("order-1").unwrap(),
                RequestDestination::Endpoints(endpoints.clone()),
            );
            let request = shop1
                .send_request(alice, draft)
                .await
                .unwrap()
                .request
                .unwrap();
            wallet.receive(None).await.unwrap();
            let view = wallet.request(&request).await.unwrap();
            assert_eq!(view.status, RequestStatus::Open);
            let body = RequestReply {
                reason: None,
                label: None,
            }
            .to_body()
            .unwrap();
            let canceller = if stops { &shop1 } else { &shop2 };
            let signed = canceller
                .sign(
                    alice,
                    Kind::PaymentRequestCancellation,
                    vec![request.request_hash],
                    body,
                )
                .unwrap();
            // As alice's inbox took it: the stored copy of the received message.
            let message = pubky_dispatch_core::message::Message::parse(
                signed.plaintext().json(),
                paykit_lib::kinds::OPAQUE_MEMBERS,
            )
            .unwrap();
            let stop = StoredMessage::from_received(
                bob,
                canceller.app.cert().clone(),
                signed.plaintext().clone(),
                message,
                Some(w.clock.now_ms()),
            )
            .unwrap();
            let mut tx = Tx::default();
            tx.put(
                &key::kept_cancellation(&view.record, &stop.cert().hash(), 1),
                &KeptMessage::taken_at(
                    &stop,
                    FeedPosition {
                        generation: 1,
                        seq: 1,
                    },
                ),
            )
            .unwrap();
            wallet.local_commit(tx).await.unwrap();
            let status = wallet.request(&request).await.unwrap().status;
            let expected = if stops {
                RequestStatus::Cancelled
            } else {
                RequestStatus::Open
            };
            assert_eq!(status, expected);
        }
    }
}

#[cfg(test)]
mod stop_order_tests {
    use paykit_lib::bodies::RequestReply;
    use paykit_lib::{
        Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
    };
    use pubky_dispatch_client::clock::Clock;

    use super::*;
    use crate::testkit::Dispatches;

    /// `canceller`'s cancellation of bob's request `request` to alice, as alice's inbox took it
    /// at `accepted_at`.
    fn stop_from(
        canceller: &Paykit,
        alice: [u8; 32],
        bob: [u8; 32],
        request: [u8; 32],
        accepted_at: u64,
    ) -> StoredMessage {
        let body = RequestReply {
            reason: None,
            label: None,
        }
        .to_body()
        .unwrap();
        let signed = canceller
            .sign(alice, Kind::PaymentRequestCancellation, vec![request], body)
            .unwrap();
        let message = pubky_dispatch_core::message::Message::parse(
            signed.plaintext().json(),
            paykit_lib::kinds::OPAQUE_MEMBERS,
        )
        .unwrap();
        StoredMessage::from_received(
            bob,
            canceller.app.cert().clone(),
            signed.plaintext().clone(),
            message,
            Some(accepted_at),
        )
        .unwrap()
    }

    /// Every message Paykit sends is signed by `sign`: each kind activity records store is
    /// signed at exactly 16384 bytes of JSON and refused one byte over, or too large for any
    /// envelope, a payment proof and every other kind are signed past it (Paykit wire 4.1).
    #[tokio::test]
    async fn test_requests_sign_refuses_each_recorded_kind_over_its_size() {
        let w = Dispatches::new();
        let scopes = crate::AppScopes::new().request().build().unwrap();
        let shop = w.join(&w.bob, "shop", scopes).await;
        let alice = w.alice.identity().public();
        let bounded = [
            Kind::PaymentRequest,
            Kind::PaymentRequestAcceptance,
            Kind::PaymentRequestRejection,
            Kind::PaymentRequestCancellation,
            Kind::PaymentPeriodDetails,
            Kind::PaymentReceipt,
        ];
        let limit = paykit_lib::kinds::MAX_RECORDED_KIND_LEN;
        for kind in Kind::ALL {
            let sign = |padding: usize| {
                let body = serde_json::json!({ "padding": "x".repeat(padding) });
                shop.sign(alice, kind, Vec::new(), crate::testkit::object(body))
            };
            let len = |padding| sign(padding).unwrap().plaintext().json().len();
            let fill = limit - len(0);
            assert_eq!(len(fill), limit, "{kind:?}");
            if !bounded.contains(&kind) {
                assert_eq!(len(fill + 1), limit + 1, "{kind:?}");
                continue;
            }
            for padding in [fill + 1, 100_000] {
                let refused = sign(padding).map(|_| ()).unwrap_err();
                assert!(
                    matches!(
                        refused.refusal(),
                        Some(Refusal::MessageTooLarge { kind: named, rule })
                            if named == kind.as_str() && rule.contains("Paykit wire 4.1")
                    ),
                    "{kind:?}: {refused:?}"
                );
            }
        }
    }

    /// Two valid stops of one request, from two of the payee's apps, accepted in the same
    /// millisecond: the one the inbox took first, by its intake `seq`, is placed, whichever
    /// app's key sorts first (Paykit spec 8.1: kept messages in inbox acceptance order).
    /// Alice's wallet with a one-time request it received.
    async fn asked(w: &Dispatches) -> (Paykit, RequestRef) {
        let scopes = crate::AppScopes::new().pay().build().unwrap();
        let mut wallet = w.join(&w.alice, "wallet", scopes).await;
        let bob = w.bob.identity().public();
        wallet.app_mut().invite(&bob).await.unwrap();
        let scopes = crate::AppScopes::new().request().build().unwrap();
        let mut shop = w.join(&w.bob, "shop", scopes).await;
        let mut endpoints = std::collections::BTreeMap::new();
        endpoints.insert(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
        );
        let amount = PaymentAmount {
            value: Decimal::new("1").unwrap(),
            asset: Asset::new("btc").unwrap(),
        };
        let draft = RequestDraft::new(
            amount,
            PaymentReference::new("order-1").unwrap(),
            RequestDestination::Endpoints(endpoints),
        );
        let alice = w.alice.identity().public();
        let sent = shop.send_request(alice, draft).await.unwrap();
        wallet.receive(None).await.unwrap();
        (wallet, sent.request.unwrap())
    }

    #[tokio::test]
    async fn test_requests_answer_not_recorded_settled_only_by_a_current_copy() {
        // The record shows the request rejected, but the copy may lack records, and settles
        // nothing until a listing (Paykit spec 8.1, "Records not listed yet"). Nor does the
        // copy of a record the Dispatch no longer holds.
        let w = Dispatches::new();
        let (mut wallet, request) = asked(&w).await;
        wallet.reject_request(&request, None).await.unwrap();
        let at = wallet.keep_unrecorded_answer(&request).await.unwrap();
        let at = at.expect("none was kept");
        let mut tx = Tx::default();
        tx.put(key::MISSED_UNLISTED, &true).unwrap();
        wallet.local_commit(tx).await.unwrap();
        wallet.place_kept_cancellations().await.unwrap();
        assert!(wallet.local_holds(&at).await.unwrap());
        wallet.local_delete(key::MISSED_UNLISTED).await.unwrap();
        wallet.place_kept_cancellations().await.unwrap();
        assert!(!wallet.local_holds(&at).await.unwrap());
        wallet.keep_unrecorded_answer(&request).await.unwrap();
        let record = wallet.activity_key(&request.record()).unwrap();
        w.alice.dispatch().drop_record(&record).unwrap();
        wallet.fresh_request(&request.record()).await.unwrap();
        assert!(wallet.record_gone(&record).await.unwrap());
        wallet.place_kept_cancellations().await.unwrap();
        assert!(wallet.local_holds(&at).await.unwrap());
    }

    #[tokio::test]
    async fn test_requests_answer_over_a_damaged_kept_one_fails() {
        let w = Dispatches::new();
        let (mut wallet, request) = asked(&w).await;
        let record = wallet.activity_key(&request.record()).unwrap();
        let mut tx = Tx::default();
        tx.put(&key::answer_not_recorded(&record), &true).unwrap();
        wallet.local_commit(tx).await.unwrap();
        for answered in [
            wallet.reject_request(&request, None).await,
            wallet.cancel_request(&request, None).await,
        ] {
            assert!(
                matches!(
                    answered,
                    Err(PaykitError::Client(AppError::Store(StoreError::Corrupt)))
                ),
                "{answered:?}"
            );
        }
        let held = wallet.held_activity(&request.record()).await.unwrap();
        assert!(held.unwrap().response.is_none());
    }

    #[tokio::test]
    async fn test_requests_stops_in_one_millisecond_placed_in_intake_order() {
        let w = Dispatches::new();
        let alice = w.alice.identity().public();
        let bob = w.bob.identity().public();
        let mut wallet = w
            .join(
                &w.alice,
                "wallet",
                crate::AppScopes::new().pay().build().unwrap(),
            )
            .await;
        wallet.app_mut().invite(&bob).await.unwrap();
        let mut shop1 = w.labelled("shop1", "shop1").await;
        let shop = w
            .join(
                &w.bob,
                "shop",
                crate::AppScopes::new().request().build().unwrap(),
            )
            .await;
        let mut endpoints = std::collections::BTreeMap::new();
        endpoints.insert(
            PaymentEndpointIdentifier::new("btc-lightning-bolt11").unwrap(),
            PaymentEndpointPayload::new("lnbc1invoice").unwrap(),
        );
        let draft = RequestDraft::new(
            PaymentAmount {
                value: Decimal::new("1").unwrap(),
                asset: Asset::new("btc").unwrap(),
            },
            PaymentReference::new("order-1").unwrap(),
            RequestDestination::Endpoints(endpoints),
        );
        let request = shop1
            .send_request(alice, draft)
            .await
            .unwrap()
            .request
            .unwrap();
        wallet.receive(None).await.unwrap();
        let record = wallet.request(&request).await.unwrap().record;
        let at = w.clock.now_ms();
        let stops = [
            (
                shop1.app.cert().hash(),
                stop_from(&shop1, alice, bob, request.request_hash, at),
            ),
            (
                shop.app.cert().hash(),
                stop_from(&shop, alice, bob, request.request_hash, at),
            ),
        ];
        // The app whose key sorts last gets the earlier intake: the key order alone would
        // pick the other one.
        let keys: Vec<String> = stops
            .iter()
            .map(|(cert, _)| key::kept_cancellation(&record, cert, 1))
            .collect();
        let first = usize::from(keys[0] < keys[1]);
        let mut tx = Tx::default();
        for (i, (_, stop)) in stops.iter().enumerate() {
            let seq = if i == first { 1 } else { 2 };
            tx.put(
                &keys[i],
                &KeptMessage::taken_at(stop, FeedPosition { generation: 1, seq }),
            )
            .unwrap();
        }
        wallet.local_commit(tx).await.unwrap();
        wallet.place_kept_cancellations().await.unwrap();
        let target =
            ActivityTarget::payer(natural_key::request_record(&bob, &request.request_hash));
        let held = wallet.held_activity(&target).await.unwrap().unwrap();
        let placed = held.cancellation.unwrap();
        assert_eq!(
            placed.message().msg_id,
            stops[first].1.message().msg_id,
            "the stop the inbox took first is placed"
        );
        assert_eq!(
            wallet.request(&request).await.unwrap().status,
            RequestStatus::Cancelled
        );
    }
}
