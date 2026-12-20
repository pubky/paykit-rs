//! Notices: facts about this app's payments and messages that the user must be told and that
//! no call's result carries, kept in Paykit's local state (`p/nt/`) until the host
//! acknowledges them, and carried in the app's backups (Paykit spec 7.2).
//!
//! A notice is raised once per attempt and kind, or per message given up: raising it again,
//! as a re-sent receipt or a
//! later resume would, changes nothing, and an acknowledged one stays acknowledged. A notice
//! that messages a block dropped can no longer come back is kept per window: per
//! counterparty and the window's earliest acceptance time, which its key names; it is
//! deleted at its acknowledgement. An outgoing message with an uncertain disposition is
//! identified by its recipient, ID and signed hash. Its acknowledgment survives later
//! imports into the same wallet store.

use paykit_lib::AttemptId;
use pubky_dispatch_core::enc::{b64, serde_b64, unb64_array};
use serde::{Deserialize, Serialize};

use crate::error::{PaykitError, Refusal, Result};
use crate::journal::JournalEntry;
use crate::paykit::Paykit;
use crate::state::{key, StateKey};

/// What a notice tells the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NoticeKind {
    /// "Marked failed, was paid": the payee's receipt confirms a payment whose attempt was
    /// written `failed`, and it can't be recorded on the claim as that attempt's `done`: the
    /// Dispatch holds no claim, refuses its read for good, or shows the claim SETTLED with the
    /// attempt still `failed` (Paykit spec 7.2, "What a payment method declares"). It says no
    /// more than that: not whether another attempt was paid too. An app that gets the receipt
    /// and holds the failure raises it, once per attempt. An app
    /// holds the failure when it has it from a stable source: the attempt's owner from its
    /// own journal, or any own app, the owner included, from a view of the claim, kept or
    /// read, that shows the attempt `failed`. An owner restored from a backup that predates
    /// the failure has no journal entry for it, and uses such a view as any other own app
    /// does. The record's `status` is informational and never decides it. An own app that
    /// never saw the failure, such as one that joined after the service deleted the claim,
    /// can't tell and raises nothing. Either way the app records the receipt in its
    /// activity record.
    PaidAfterFailed,
    /// The payment is held: the app's certificate no longer holds `paykit_pay`, so the app reads
    /// and writes no claim and no payer record, and the attempt waits, open, for an app
    /// holding `paykit_pay` (Paykit spec 3.1, 7.3). The payment reports only
    /// [`crate::PayOutcome::Pending`] or [`crate::PayOutcome::PaidOutcomeUnwritten`]
    /// meanwhile.
    HeldWithoutPay,
    /// A message kept to write into its record later (a stored entry, a reply kept before its
    /// record, one kept over a divergent record) wasn't written, and the SDK gave it up
    /// (Paykit spec 8.1, Dispatch spec 8.2): past [`crate::KEPT_MESSAGE_MS`] from its
    /// acceptance, its record unable to take it or the Dispatch having answered its write.
    /// Never while the client keeps a batch of its write, which may still land. Its entry stays stored, for the host
    /// ([`pubky_dispatch_client::app::App::parked_entries`]), and a request it was no longer
    /// shows as [`crate::RequestStatus::Unrecorded`]. Acknowledging the notice
    /// ([`Paykit::acknowledge_notice`]) forgets the entry first
    /// ([`pubky_dispatch_client::app::App::forget_parked`]); if that fails, the notice stays
    /// and the error is returned, so an entry is never left stored once its notice is gone.
    ///
    /// Also a rejection or payer's cancellation this app recorded while sends to the payee
    /// were held ([`Paykit::reject_request`], [`Paykit::cancel_request`]) whose replay window
    /// of 30 days from its signing passed before they weren't, or one queued and never
    /// tried that was still in the outbox past that window: this store never saw it
    /// accepted, and it never sends it. So is a payment request, period details or a
    /// subscription acceptance this app queued, never tried, still in the outbox past that
    /// window once sends to its counterparty weren't held: its activity record still holds
    /// it, so a subscription it accepted stays accepted (Paykit spec 8.1). The host may
    /// conclude only that this store never saw the message accepted, not that the
    /// counterparty never got it: after a restore, the device the backup came from may have
    /// delivered it ("Undelivered messages"). For a held answer, its request record still
    /// holds it, so no own app pays or accepts the request. `counterparty` is then the
    /// payee, and `msg_id` the answer's. The same notice tells of such an answer whose
    /// request record, read and not paused as divergent, no longer holds it nor any stop,
    /// as after a provider loss whose confirmed write lacks it: this store never sent it,
    /// the request may be paid or accepted again, and the user may answer it again.
    MessageGivenUp,
    /// Ordinary placement expired, but the wallet retained a hold on this Allowance
    /// because the signed message could still establish a conflict.
    AllowancePlacementExpired,
    /// The named acceptance matches this payer's proposal from before its declared
    /// provider loss. It cannot open a budget. Withdrawal requires a verified live original.
    AllowanceAcceptanceBeforeLoss,
    /// The seller confirmed the end of this wallet's withdrawn pre-loss proposal.
    AllowanceWithdrawalConfirmed,
    /// An original outgoing message found after restore may have reached its recipient. So
    /// may a rejection or payer's cancellation tried before it was held, whose outbox copy
    /// was ended past its 30 days (Paykit spec 8.1). Reconcile its outcome with the
    /// counterparty. Acknowledging it records that the host
    /// has seen it, without authorizing delivery or a replacement (Paykit spec 7.2).
    PossiblyDelivered,
    /// The record no longer shows this stop, and the request or Allowance is still open
    /// (Paykit spec 7.2). Show it open and let the user stop it again.
    StopNotRecorded,
    /// The client gave up a counterparty's current Private Payment List, and its delivery
    /// is unknown. `counterparty` is the recipient, `msg_id` and `message_hash` the list.
    /// Nothing more is sent on its own, but an answer to the counterparty's list request
    /// still goes. Acknowledging the notice authorizes nothing. A call that would otherwise
    /// send nothing for that counterparty reports the list as
    /// [`crate::Refusal::ListDeliveryUnknown`], whose value the user confirms another
    /// version with: [`Paykit::publish_list_to`] for a chosen counterparty and
    /// [`Paykit::withdraw_list_from`] for a withdrawn one or for an emptied list. A call
    /// that changes what the counterparty gets, such as withdrawing a nonempty list, sends
    /// the new version instead, and the notice is removed (Paykit spec 8.4, 9).
    ListDeliveryUnknown,
    /// Messages a blocked counterparty's inbox accepted from
    /// [`Notice::lost_from_ms`] to [`Notice::lost_until_ms`], which the app dropped for the
    /// user's block to ask for again once the counterparty is unblocked, can no longer come
    /// back: its sender keeps them no longer, or the bound on marks dropped this one (Paykit
    /// spec 8.1, "Blocked counterparties"). The app never kept them, so the notice holds no
    /// content: a payment among them shows only in the payment method.
    BlockedMessagesLost,
    /// The settlement bucket cannot take a new mark (Paykit wire 5.7).
    SettlementBucketFull,
    /// This settlement can only be credited with the user's confirmation.
    CreditNeedsUser,
    /// An authenticated bucket omitted or raised a lower mark the wallet retained.
    SettlementMarksChanged,
    /// One settlement was credited to different occurrences.
    SettlementCreditedTwice,
    /// The settlement a payment proof names is credited to another occurrence already, so
    /// this occurrence's record keeps the proof and gets no receipt (Paykit spec 8.1 step 4).
    /// [`SettlementSubject::CreditedElsewhere`] names the record and the proof. It says only
    /// that the settlement is credited elsewhere: the app may know that before its payment
    /// method checks this proof, so it doesn't say the proof is valid. Raised once per record
    /// and proof; an acknowledged one stays acknowledged.
    SettlementCreditedElsewhere,
    /// A payment without a request waits for the user to pick who paid it: the payment
    /// method confirms it but doesn't state who paid (Paykit spec 8.4, "Who paid").
    /// [`SettlementSubject::PickNeeded`] names the record. Show the record's proofs from
    /// [`crate::Paykit::waiting_proofs`] and let the user pick one with
    /// [`crate::Paykit::pick_payer`]. Nothing is credited until then. Raised once per record.
    PayerToPick,
    /// The user's pick of who paid a payment without a request ended: the payment method
    /// states that the sender of another kept proof of the same settlement is who paid, or a
    /// record of that settlement, under any endpoint, opened for another sender (Paykit spec
    /// 8.4, "Who paid").
    /// [`SettlementSubject::PickEnded`] names the record and the picked proof. Raised once
    /// per record and proof.
    PayerPickEnded,
    /// A bounded recovery family discarded a window before a request covering it was
    /// delivered. Recovery of those messages is no longer tracked (Paykit spec 9).
    DroppedMessagesLost,
    /// The identity's block floor was seen divergent after a provider loss and is held for
    /// good (Paykit wire 5.6, Divergent floor): no automatic one-time payment goes, every
    /// one-time request is paid only by hand, and an unblock or a widening that needs the
    /// floor raised waits ([`crate::Refusal::FloorHeld`]), unless the shared post-loss hold
    /// stands too, when it goes without the raise. Raised when the hold is first kept
    /// and again at each load while it stands; it names no attempt, message or counterparty.
    BlockFloorHeld,
    /// A block floor raise this wallet owes was tried and isn't written, with no divergence
    /// hold: the floor doesn't read, or the Dispatch refuses the write for now (Paykit wire 5.6,
    /// Raising). Until it is, an unblocked sender's one-time requests wait and it is asked
    /// nothing, and while a widening's raise waits no one is asked to re-send. It is tried again
    /// at the next receive, and from its second unwritten try in a row after a wait of one
    /// minute, doubling to ten; a change to the floor record, the floor becoming readable or a
    /// new raise owed ends the wait. Raised once per load while it stands, and again after a
    /// reopen when a receive leaves it unwritten; removed when the raise is written or the
    /// divergence hold stands, which its own notice tells. It names no attempt, message or
    /// counterparty.
    FloorRaiseWaiting,
    /// Automatic one-time payments for the identity are held for good after a provider
    /// loss, and each request can still be paid by hand (Paykit spec 8.1, Paykit wire 5.6,
    /// Shared post-loss hold). Raised once, and again after each reopen, while the hold
    /// stands; it names no attempt, message or counterparty.
    AutomaticPaymentsHeld,
    /// A change of the app's public endpoints that it saved and didn't sign wasn't published:
    /// a later run of the app or a restore held it aside, and Paykit never signs such a
    /// change, a withdrawal included (Paykit spec 4, "Changes saved and not yet signed").
    /// [`Notice::endpoints_withdrawn`], [`Notice::endpoints_offered`] and
    /// [`Notice::endpoints_changed`] name what it asked, by class. The host withdraws again the
    /// endpoints it would have withdrawn, and asks the user before making the offers and
    /// payload changes again; with no list, it shows the current endpoints. Raised at the
    /// load or restore that held the change, one notice for each change; kept until
    /// acknowledged, and through a restore; it can be told again for the same change, with
    /// the same ID.
    PublicEndpointChangeNotPublished,
    /// A request of [`Notice::counterparty`] wasn't recorded: the app holds as many requests
    /// not yet accepted as the limit allows, of that sender or of all senders together, as
    /// [`Notice::request_count`] says (Paykit spec 8.1, "Requests not yet accepted"). The
    /// request was processed with no effect: no record, no reply, nothing kept. The notice
    /// holds no content of it. Raised once per sender, and again only after this app has
    /// recorded a request of that sender since. For the count of all senders,
    /// [`Notice::most_counted`] names the senders holding the most counted requests: the
    /// user can block one that floods, which frees its share as soon as the block is
    /// written. A request stops counting once it is paid or the user accepts it, or 30 days
    /// after its inbox accepted it.
    RequestsNotRecorded,
}

impl NoticeKind {
    /// A notice about an own outgoing message that may have reached its recipient. It is
    /// kept at that message's key once acknowledged, so it is raised once.
    pub(crate) fn names_outgoing_message(self) -> bool {
        matches!(self, Self::PossiblyDelivered | Self::ListDeliveryUnknown)
    }

    /// The kind's name in a notice's key.
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::PaidAfterFailed => "paid_after_failed",
            Self::HeldWithoutPay => "held_without_pay",
            Self::MessageGivenUp => "given_up",
            Self::AllowancePlacementExpired => "allowance_placement_expired",
            Self::AllowanceAcceptanceBeforeLoss => "allowance_acceptance_before_loss",
            Self::AllowanceWithdrawalConfirmed => "allowance_withdrawal_confirmed",
            Self::StopNotRecorded => "stop_not_recorded",
            Self::PossiblyDelivered => "possibly_delivered",
            Self::ListDeliveryUnknown => "list_delivery_unknown",
            Self::BlockedMessagesLost => "blocked_lost",
            Self::SettlementBucketFull => "settlement_bucket_full",
            Self::CreditNeedsUser => "credit_needs_user",
            Self::SettlementMarksChanged => "settlement_marks_changed",
            Self::SettlementCreditedTwice => "settlement_credited_twice",
            Self::SettlementCreditedElsewhere => "settlement_credited_elsewhere",
            Self::PayerToPick => "payer_to_pick",
            Self::PayerPickEnded => "payer_pick_ended",
            Self::DroppedMessagesLost => "dropped_lost",
            Self::BlockFloorHeld => "floor_held",
            Self::FloorRaiseWaiting => "raise_waiting",
            Self::AutomaticPaymentsHeld => "loss_hold",
            Self::PublicEndpointChangeNotPublished => "endpoint_change_not_published",
            Self::RequestsNotRecorded => "not-recorded",
        }
    }

    /// The identity-wide kind a key names (`nt/<tag>`): one about the identity as a whole,
    /// at most one kept, naming no attempt, message or counterparty.
    pub(crate) fn identity_from_tag(tag: &str) -> Option<Self> {
        [
            Self::BlockFloorHeld,
            Self::FloorRaiseWaiting,
            Self::AutomaticPaymentsHeld,
        ]
        .into_iter()
        .find(|kind| kind.tag() == tag)
    }

    /// The kind a key names.
    pub(crate) fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "paid_after_failed" => Some(Self::PaidAfterFailed),
            "held_without_pay" => Some(Self::HeldWithoutPay),
            "given_up" => Some(Self::MessageGivenUp),
            "blocked_lost" => Some(Self::BlockedMessagesLost),
            "dropped_lost" => Some(Self::DroppedMessagesLost),
            _ => None,
        }
    }
}

/// What a payee's settlement warning concerns (Paykit wire 5.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SettlementSubject {
    /// The ten-bit bucket number.
    Bucket(u16),
    /// The current bucket write that lacked a retained mark.
    Changed {
        /// The bound ten-bit bucket number.
        bucket: u16,
        /// The own app that signed the current value.
        writer: [u8; 16],
        /// The physical application of the signed write.
        application: pubky_dispatch_core::shared::ApplicationRef,
    },
    /// Distinct retained occurrence marks for this opaque tag in this bucket.
    Conflicting {
        /// The bound ten-bit bucket number.
        bucket: u16,
        /// The tag carried by the bucket's marks.
        settlement: [u8; paykit_lib::derive::SETTLEMENT_TAG_LEN],
    },
    /// The complete blinded settlement tag for the payee identity.
    Tag([u8; 32]),
    /// The bound requested occurrence and signed proof when the method supplies no ID.
    RequestedProof {
        /// The payee's activity record key.
        record: [u8; 32],
        /// The signed proof's hash.
        proof: [u8; 32],
    },
    /// The occurrence whose proof names a settlement credited to another occurrence already
    /// ([`NoticeKind::SettlementCreditedElsewhere`]).
    CreditedElsewhere {
        /// The payee's activity record key of the occurrence not credited.
        record: [u8; 32],
        /// The signed proof's hash.
        proof: [u8; 32],
    },
    /// The payment without a request that waits for the user to pick who paid
    /// ([`NoticeKind::PayerToPick`]).
    PickNeeded {
        /// The payee's activity record key the picked proof opens.
        record: [u8; 32],
    },
    /// The payment without a request whose pick of who paid ended
    /// ([`NoticeKind::PayerPickEnded`]).
    PickEnded {
        /// The payee's activity record key the picked proof would have opened.
        record: [u8; 32],
        /// The picked proof's hash.
        proof: [u8; 32],
    },
}

impl SettlementSubject {
    /// The start of the path of every [`SettlementSubject::PickEnded`] of `record`, whichever
    /// proof it names.
    pub(crate) fn pick_ended_prefix(record: &[u8; 32]) -> String {
        format!("picked/{}/", b64(record))
    }

    pub(crate) fn path(self) -> String {
        match self {
            Self::Bucket(number) => format!("bucket/{number}"),
            Self::Changed {
                bucket,
                writer,
                application,
            } => format!(
                "changed/{bucket}/{}/{}/{}/{}",
                b64(&writer),
                application.generation,
                application.seq,
                b64(&application.item_hash)
            ),
            Self::Conflicting { bucket, settlement } => {
                format!("twice/{bucket}/{}", b64(&settlement))
            }
            Self::Tag(tag) => format!("tag/{}", b64(&tag)),
            Self::RequestedProof { record, proof } => {
                format!("proof/{}/{}", b64(&record), b64(&proof))
            }
            Self::CreditedElsewhere { record, proof } => {
                format!("elsewhere/{}/{}", b64(&record), b64(&proof))
            }
            Self::PickEnded { record, proof } => {
                format!("{}{}", Self::pick_ended_prefix(&record), b64(&proof))
            }
            Self::PickNeeded { record } => format!("pick/{}", b64(&record)),
        }
    }

    pub(crate) fn parse(path: &str) -> Option<Self> {
        let (family, data) = path.split_once('/')?;
        let subject = match family {
            "bucket" => {
                let number = data.parse().ok()?;
                if number >= paykit_lib::derive::SETTLEMENT_BUCKETS {
                    return None;
                }
                Self::Bucket(number)
            }
            "changed" | "twice" => {
                let (number, data) = data.split_once('/')?;
                let bucket = number.parse().ok()?;
                if bucket >= paykit_lib::derive::SETTLEMENT_BUCKETS {
                    return None;
                }
                if family == "twice" {
                    Self::Conflicting {
                        bucket,
                        settlement: unb64_array(data).ok()?,
                    }
                } else {
                    let mut parts = data.split('/');
                    let writer = unb64_array(parts.next()?).ok()?;
                    let generation = parts.next()?.parse().ok()?;
                    let seq = parts.next()?.parse().ok()?;
                    let item_hash = unb64_array(parts.next()?).ok()?;
                    if generation == 0 || seq == 0 || parts.next().is_some() {
                        return None;
                    }
                    Self::Changed {
                        bucket,
                        writer,
                        application: pubky_dispatch_core::shared::ApplicationRef {
                            generation,
                            seq,
                            item_hash,
                        },
                    }
                }
            }
            "tag" => Self::Tag(unb64_array(data).ok()?),
            "pick" => Self::PickNeeded {
                record: unb64_array(data).ok()?,
            },
            "proof" | "elsewhere" | "picked" => {
                let (record, proof) = data.split_once('/')?;
                let record = unb64_array(record).ok()?;
                let proof = unb64_array(proof).ok()?;
                match family {
                    "proof" => Self::RequestedProof { record, proof },
                    "elsewhere" => Self::CreditedElsewhere { record, proof },
                    _ => Self::PickEnded { record, proof },
                }
            }
            _ => return None,
        };
        (subject.path() == path).then_some(subject)
    }

    fn kind(self) -> NoticeKind {
        match self {
            Self::Bucket(_) => NoticeKind::SettlementBucketFull,
            Self::Changed { .. } => NoticeKind::SettlementMarksChanged,
            Self::Conflicting { .. } => NoticeKind::SettlementCreditedTwice,
            Self::Tag(_) | Self::RequestedProof { .. } => NoticeKind::CreditNeedsUser,
            Self::CreditedElsewhere { .. } => NoticeKind::SettlementCreditedElsewhere,
            Self::PickEnded { .. } => NoticeKind::PayerPickEnded,
            Self::PickNeeded { .. } => NoticeKind::PayerToPick,
        }
    }
}

/// What a [`NoticeKind::StopNotRecorded`] notice asks the user to stop again, as the call
/// that stops it takes it (Paykit spec 7.2). One counterparty can have several requests or
/// Allowances open at once, so the notice names the one its held stop was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopSubject {
    /// A request this identity was asked to pay, by its payee and request hash:
    /// [`Paykit::cancel_request`] or [`Paykit::reject_request`] stops it again.
    Request(crate::RequestRef),
    /// A request this identity sent, by the record key of its payee activity record, which
    /// its label's policy derives (Paykit spec 6): [`Paykit::cancel_sent_request`] stops it
    /// again.
    SentRequest {
        /// The record key.
        record: [u8; 32],
    },
    /// An Allowance, by the record key of its `allowances` record (Paykit spec 8.3):
    /// [`Paykit::end_allowance`] ends it again.
    Allowance {
        /// The record key.
        record: [u8; 32],
    },
}

impl StopSubject {
    pub(crate) fn path(self) -> String {
        match self {
            Self::Request(r) => format!("request/{}/{}", b64(&r.payee), b64(&r.request_hash)),
            Self::SentRequest { record } => format!("sent/{}", b64(&record)),
            Self::Allowance { record } => format!("allowance/{}", b64(&record)),
        }
    }

    pub(crate) fn parse(path: &str) -> Option<Self> {
        let (family, data) = path.split_once('/')?;
        let subject = match family {
            "request" => {
                let (payee, hash) = data.split_once('/')?;
                Self::Request(crate::RequestRef {
                    payee: unb64_array(payee).ok()?,
                    request_hash: unb64_array(hash).ok()?,
                })
            }
            "sent" => Self::SentRequest {
                record: unb64_array(data).ok()?,
            },
            "allowance" => Self::Allowance {
                record: unb64_array(data).ok()?,
            },
            _ => return None,
        };
        (subject.path() == path).then_some(subject)
    }
}

/// A notice for the host to show, until it acknowledges it ([`Paykit::acknowledge_notice`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Notice {
    /// Its stable ID, which [`Paykit::acknowledge_notice`] takes.
    pub id: String,
    /// What it tells.
    pub kind: NoticeKind,
    /// The bucket or settlement of a payee warning, when applicable.
    pub settlement: Option<SettlementSubject>,
    /// The attempt it is about; `None` for a notice about a message.
    pub attempt_id: Option<AttemptId>,
    /// The message it is about, by its `msg_id`; `None` for a notice about an attempt.
    pub msg_id: Option<String>,
    /// The counterparty: the payee of an attempt, the message's sender, or, for an own
    /// answer given up, its payee. A possibly delivered message names its recipient. A settlement
    /// warning names the payer whose proof first raised it.
    /// A shared bucket observation identifies no payer.
    pub counterparty: Option<[u8; 32]>,
    /// The conflicting marks when one settlement names more than one occurrence.
    pub settlement_marks: Vec<paykit_lib::records::SettlementMark>,
    /// The request paid or named, `None` for none.
    pub request_hash: Option<[u8; 32]>,
    /// The signed JSON hash of a possibly delivered outgoing message.
    pub message_hash: Option<[u8; 32]>,
    /// When it was raised, in Unix milliseconds: the highest service time the app had
    /// verified then, 0 before any.
    pub raised_at_ms: u64,
    /// For [`NoticeKind::BlockedMessagesLost`] or [`NoticeKind::DroppedMessagesLost`]: the earliest acceptance time of what can no
    /// longer come back.
    pub lost_from_ms: Option<u64>,
    /// For [`NoticeKind::BlockedMessagesLost`] or [`NoticeKind::DroppedMessagesLost`]: the latest such time.
    pub lost_until_ms: Option<u64>,
    /// For [`NoticeKind::PublicEndpointChangeNotPublished`]: the public endpoints the change
    /// would have withdrawn. Empty, with the other two lists, when the change isn't known.
    pub endpoints_withdrawn: Vec<paykit_lib::PaymentEndpointIdentifier>,
    /// For [`NoticeKind::PublicEndpointChangeNotPublished`]: the public endpoints the change
    /// would have offered, not signed before.
    pub endpoints_offered: Vec<paykit_lib::PaymentEndpointIdentifier>,
    /// For [`NoticeKind::PublicEndpointChangeNotPublished`]: the public endpoints the change
    /// would have given a new payload.
    pub endpoints_changed: Vec<paykit_lib::PaymentEndpointIdentifier>,
    /// For [`NoticeKind::StopNotRecorded`]: the request or Allowance to stop again, always
    /// given for that kind and never for another.
    pub stop: Option<StopSubject>,
    /// For [`NoticeKind::RequestsNotRecorded`]: the count the request reached, always given
    /// for that kind and never for another.
    pub request_count: Option<crate::RequestCount>,
    /// For [`NoticeKind::RequestsNotRecorded`] at [`crate::RequestCount::AllSenders`]: the
    /// senders holding the most counted requests, most first, at most 8; empty otherwise.
    pub most_counted: Vec<[u8; 32]>,
}

/// A notice as kept (`p/nt/<attempt_id>/<kind>`, `p/nt/<sender>/<msg_id>` for a message
/// given up, or `p/nt/<counterparty>/lost-<from_ms>` for a window of messages a block
/// dropped that can no longer come back, `from_ms` its earliest acceptance time, zero-padded
/// to 20 digits, or `p/nt/<tag>` for an identity-wide notice): what its key names repeats in
/// it, so a restore binds the value to its key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeptNotice {
    pub(crate) kind: NoticeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settlement: Option<String>,
    pub(crate) attempt_id: Option<String>,
    pub(crate) msg_id: Option<String>,
    pub(crate) counterparty: Option<String>,
    pub(crate) request_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_hash: Option<String>,
    pub(crate) raised_at_ms: u64,
    pub(crate) acknowledged: bool,
    /// For a message given up: the entry the client keeps stored for it, which the
    /// notice's acknowledgement forgets ([`Paykit::acknowledge_notice`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stored: Option<StoredHandle>,
    /// For a message given up with no entry stored, where it came from; absent for one with
    /// its entry's handle (`stored`), as every notice the stored entries raise is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<GivenUpOrigin>,
    /// For messages a blocked counterparty sent that can no longer come back: their window
    /// of acceptance times, earliest and latest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) lost: Option<(u64, u64)>,
    /// For an endpoint change not published: the public endpoints the change asked to
    /// withdraw and offer or change, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) endpoints: Option<crate::own_record::EndpointClasses>,
    /// For an endpoint change not published: what its telling was told against and asked,
    /// from which, with `endpoints`, its key is derived ([`crate::own_record::telling_id`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) telling: Option<crate::own_record::Telling>,
    /// For a stop not recorded: what to stop again ([`StopSubject::path`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stop: Option<String>,
    /// For requests not recorded: the count reached and, for the count of all senders, the
    /// senders holding the most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unrecorded: Option<Unrecorded>,
}

/// What a notice of requests not recorded says ([`NoticeKind::RequestsNotRecorded`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Unrecorded {
    reached: crate::RequestCount,
    most: Vec<String>,
}

/// Where a message given up with no entry stored came from: no entry, so no handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GivenUpOrigin {
    /// The client dropped its entry, stored while it waited for a scope key, past the
    /// bounds of Dispatch spec 8.2: it was never processed, so a copy its sender sends again is
    /// taken as a new message.
    KeyWait,
    /// A payer's reply kept for its record, or a receipt kept for a payer record that
    /// didn't read (`pr/`), was given up.
    KeptReply,
    /// A message kept to write over a divergent record (`dw/`) was given up, its record's
    /// user not having confirmed it in time.
    Divergent,
    /// The receive step gave up an Allowance proposal or answer over a record value that
    /// doesn't read, past its window (`allowances.rs`): it was processed.
    ReceiveStep,
    /// Placement expired with a separate durable Allowance conflict hold.
    AllowanceConflict,
    /// The original proposing app cannot open a budget from this pre-loss proposal.
    AllowanceBeforeLoss,
    /// This app's own rejection or payer's cancellation, recorded while sends to the payee
    /// were held (`ha/`) or held in the outbox (`qs/`), passed its replay window unsent, or
    /// was lost with a write of its request record that holds neither it nor any stop.
    HeldAnswer,
    /// A held stop absent from its current active record (Paykit spec 7.2).
    UnrecordedStop,
    /// The same, written before the stop's withdrawal and shown once the client no longer
    /// holds the stop: a crash between leaves no notice for a stop still held.
    UnrecordedStopPending,
    /// This app's own payment request, period details or subscription acceptance, held in
    /// the outbox while sends to its counterparty were held (`qs/`), passed its replay
    /// window unsent; its activity record still holds it.
    HeldSend,
    /// A received message whose entry was held unprocessed while the record it goes into
    /// couldn't be read, past its 30 days.
    HeldUnread,
    /// A receipt whose claim read kept answering with a code a later read may pass was held
    /// past its window, and passed, processed, nothing written.
    ClaimUnread,
}

impl GivenUpOrigin {
    fn notice_kind(origin: Option<Self>) -> NoticeKind {
        match origin {
            Some(Self::UnrecordedStop | Self::UnrecordedStopPending) => NoticeKind::StopNotRecorded,
            Some(Self::AllowanceConflict) => NoticeKind::AllowancePlacementExpired,
            Some(Self::AllowanceBeforeLoss) => NoticeKind::AllowanceAcceptanceBeforeLoss,
            // A message given up with no origin of its own is told as given up.
            None
            | Some(
                Self::KeyWait
                | Self::KeptReply
                | Self::Divergent
                | Self::ReceiveStep
                | Self::HeldAnswer
                | Self::HeldSend
                | Self::HeldUnread
                | Self::ClaimUnread,
            ) => NoticeKind::MessageGivenUp,
        }
    }
}

/// What a message given up leaves behind ([`KeptNotice::given_up`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GivenUpFrom {
    /// An entry the client keeps stored, which the acknowledgement forgets.
    Stored(StoredHandle),
    /// No entry: the message came from there.
    Origin(GivenUpOrigin),
}

/// The handle of an entry the client keeps stored (Dispatch spec 8.2): its local ID, and the
/// message hash [`pubky_dispatch_client::app::App::forget_parked`] checks it by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredHandle {
    pub(crate) stored_id: u64,
    #[serde(with = "serde_b64")]
    pub(crate) hash: [u8; 32],
}

impl KeptNotice {
    /// The identity-wide notice of `kind`, raised at `at`.
    pub(crate) fn identity(kind: NoticeKind, at: u64) -> Self {
        Self {
            kind,
            settlement: None,
            counterparty: None,
            raised_at_ms: at,
            acknowledged: false,
            attempt_id: None,
            msg_id: None,
            message_hash: None,
            request_hash: None,
            stored: None,
            origin: None,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        }
    }

    /// The notice that a request of `sender` was left out at the count `reached`, raised at
    /// `at`, naming the senders `most`.
    pub(crate) fn requests_not_recorded(
        sender: [u8; 32],
        reached: crate::RequestCount,
        most: &[[u8; 32]],
        at: u64,
    ) -> Self {
        let mut notice = Self::identity(NoticeKind::RequestsNotRecorded, at);
        notice.counterparty = Some(b64(&sender));
        notice.unrecorded = Some(Unrecorded {
            reached,
            most: most.iter().map(|sender| b64(sender)).collect(),
        });
        notice
    }

    pub(crate) fn settlement(subject: SettlementSubject, payer: Option<[u8; 32]>, at: u64) -> Self {
        Self {
            kind: subject.kind(),
            settlement: Some(subject.path()),
            counterparty: payer.map(|peer| b64(&peer)),
            raised_at_ms: at,
            acknowledged: false,
            attempt_id: None,
            msg_id: None,
            message_hash: None,
            request_hash: None,
            stored: None,
            origin: None,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        }
    }

    /// A notice of `kind` about the payment `entry` journals, raised at `at`.
    pub(crate) fn of(kind: NoticeKind, entry: &JournalEntry, at: u64) -> Self {
        Self {
            kind,
            settlement: None,
            attempt_id: Some(entry.attempt_id.clone()),
            msg_id: None,
            counterparty: Some(b64(&entry.payee)),
            request_hash: entry.request_hash.clone(),
            message_hash: None,
            raised_at_ms: at,
            acknowledged: false,
            stored: None,
            origin: None,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        }
    }

    /// The notice "marked failed, was paid" of `attempt`, paid to `payee` for the request
    /// `request_hash`, if any, raised at `at`.
    pub(crate) fn late(
        attempt: AttemptId,
        payee: [u8; 32],
        request_hash: Option<&[u8; 32]>,
        at: u64,
    ) -> Self {
        Self {
            kind: NoticeKind::PaidAfterFailed,
            settlement: None,
            attempt_id: Some(attempt.to_text()),
            msg_id: None,
            counterparty: Some(b64(&payee)),
            request_hash: request_hash.map(|hash| pubky_dispatch_core::enc::b64(hash)),
            message_hash: None,
            raised_at_ms: at,
            acknowledged: false,
            stored: None,
            origin: None,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        }
    }

    /// The notice that message `msg_id` from `sender` was given up, raised at `at`: with its
    /// entry's handle when the client keeps one stored, or else with where it came from.
    pub(crate) fn given_up(
        sender: [u8; 32],
        msg_id: &str,
        request_hash: Option<[u8; 32]>,
        at: u64,
        from: GivenUpFrom,
    ) -> Self {
        let (stored, origin) = match from {
            GivenUpFrom::Stored(handle) => (Some(handle), None),
            GivenUpFrom::Origin(origin) => (None, Some(origin)),
        };
        Self {
            kind: GivenUpOrigin::notice_kind(origin),
            settlement: None,
            attempt_id: None,
            msg_id: Some(msg_id.to_owned()),
            counterparty: Some(b64(&sender)),
            request_hash: request_hash.map(|hash| pubky_dispatch_core::enc::b64(&hash)),
            message_hash: None,
            raised_at_ms: at,
            acknowledged: false,
            stored,
            origin,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        }
    }

    /// The notice of a held stop absent from its open record (Paykit spec 7.2), written
    /// before the stop's withdrawal and shown once it is told
    /// ([`GivenUpOrigin::UnrecordedStopPending`]): `request` is the request a request's stop
    /// names, `None` for an Allowance's end.
    pub(crate) fn unrecorded_stop(
        to: [u8; 32],
        msg_id: &str,
        request: Option<[u8; 32]>,
        subject: StopSubject,
        at: u64,
    ) -> Self {
        let mut notice = Self::given_up(
            to,
            msg_id,
            request,
            at,
            GivenUpFrom::Origin(GivenUpOrigin::UnrecordedStopPending),
        );
        notice.stop = Some(subject.path());
        notice
    }

    pub(crate) fn withdrawal_confirmed(end: &paykit_lib::records::StoredMessage) -> Result<Self> {
        Ok(Self {
            kind: NoticeKind::AllowanceWithdrawalConfirmed,
            msg_id: Some(end.message().msg_id.clone()),
            counterparty: Some(b64(&end.sender())),
            raised_at_ms: end.accepted_at().ok_or_else(PaykitError::corrupt)?,
            settlement: None,
            attempt_id: None,
            request_hash: None,
            message_hash: None,
            acknowledged: false,
            stored: None,
            origin: None,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        })
    }

    pub(crate) fn list_delivery_unknown(
        to: &[u8; 32],
        msg_id: &str,
        hash: &[u8; 32],
        at: u64,
    ) -> Self {
        Self::outgoing(NoticeKind::ListDeliveryUnknown, to, msg_id, hash, at)
    }

    /// The notice that the own message `msg_id` of hash `hash` to `to`, whose delivery ended,
    /// may have reached it, raised at `at`.
    pub(crate) fn delivery_unknown(to: &[u8; 32], msg_id: &str, hash: &[u8; 32], at: u64) -> Self {
        Self::outgoing(NoticeKind::PossiblyDelivered, to, msg_id, hash, at)
    }

    fn possibly_delivered(stored: &paykit_lib::records::StoredMessage, at: u64) -> Self {
        let message = stored.message();
        Self::outgoing(
            NoticeKind::PossiblyDelivered,
            &message.to,
            &message.msg_id,
            &stored.hash(),
            at,
        )
    }

    /// A notice about an own outgoing message, kept at that message's key.
    fn outgoing(kind: NoticeKind, to: &[u8; 32], msg_id: &str, hash: &[u8; 32], at: u64) -> Self {
        Self {
            kind,
            settlement: None,
            attempt_id: None,
            msg_id: Some(msg_id.to_owned()),
            counterparty: Some(b64(to)),
            request_hash: None,
            message_hash: Some(pubky_dispatch_core::enc::b64(hash)),
            raised_at_ms: at,
            acknowledged: false,
            stored: None,
            origin: None,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        }
    }

    /// Whether the message given up stays processed, so a copy sent again has no effect while
    /// the notice is kept: every give-up but the client's drop of an entry waiting for a
    /// key, which was never processed ([`GivenUpOrigin::KeyWait`]).
    pub(crate) fn keeps_processed(&self) -> bool {
        self.origin != Some(GivenUpOrigin::KeyWait)
    }

    /// The notice read whole, at the attempt and kind its key names: one that doesn't is a
    /// corrupt store.
    pub(crate) fn check(&self, attempt: &AttemptId, kind: NoticeKind) -> Result<()> {
        if self.kind != kind
            || matches!(
                kind,
                NoticeKind::MessageGivenUp
                    | NoticeKind::AllowancePlacementExpired
                    | NoticeKind::AllowanceAcceptanceBeforeLoss
                    | NoticeKind::AllowanceWithdrawalConfirmed
                    | NoticeKind::StopNotRecorded
                    | NoticeKind::PossiblyDelivered
                    | NoticeKind::ListDeliveryUnknown
                    | NoticeKind::BlockedMessagesLost
                    | NoticeKind::DroppedMessagesLost
            )
            || self.attempt_id.as_deref() != Some(attempt.to_text().as_str())
            || self.msg_id.is_some()
            || self.stored.is_some()
            || self.origin.is_some()
            || self.lost.is_some()
        {
            return Err(PaykitError::corrupt());
        }
        self.check_hash()
    }

    /// The notice that what `counterparty`'s inbox accepted from `from` to `until`, dropped
    /// for the user's block, can no longer come back, raised at `at`.
    pub(crate) fn blocked_lost(counterparty: [u8; 32], from: u64, until: u64, at: u64) -> Self {
        Self {
            kind: NoticeKind::BlockedMessagesLost,
            settlement: None,
            attempt_id: None,
            msg_id: None,
            counterparty: Some(b64(&counterparty)),
            request_hash: None,
            message_hash: None,
            raised_at_ms: at,
            acknowledged: false,
            stored: None,
            origin: None,
            lost: Some((from, until.max(from))),
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        }
    }

    /// The notice of requests of `sender` not recorded, read whole: it names that sender, the
    /// count reached and, for the count of all senders only, at most 8 distinct senders.
    fn check_unrecorded(&self, sender: &[u8; 32]) -> Result<()> {
        let Some(unrecorded) = &self.unrecorded else {
            return Err(PaykitError::corrupt());
        };
        let mut most = std::collections::BTreeSet::new();
        for named in &unrecorded.most {
            let bytes = unb64_array::<32>(named).map_err(|_| PaykitError::corrupt())?;
            if b64(&bytes) != *named || !most.insert(bytes) {
                return Err(PaykitError::corrupt());
            }
        }
        let names_fit = match unrecorded.reached {
            crate::RequestCount::Sender => most.is_empty(),
            crate::RequestCount::AllSenders => most.len() <= 8,
        };
        let mut plain = Self::identity(NoticeKind::RequestsNotRecorded, self.raised_at_ms);
        plain.counterparty = Some(b64(sender));
        plain.unrecorded = self.unrecorded.clone();
        if !names_fit || *self != plain {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }

    /// The notice of lost messages read whole, at the counterparty and start its key names:
    /// one that doesn't is a corrupt store. It is deleted at its acknowledgement.
    pub(crate) fn check_lost(&self, counterparty: &[u8; 32], from: u64) -> Result<()> {
        self.check_lost_kind(counterparty, from, NoticeKind::BlockedMessagesLost)
    }

    pub(crate) fn dropped_lost(counterparty: [u8; 32], from: u64, until: u64, at: u64) -> Self {
        let mut notice = Self::blocked_lost(counterparty, from, until, at);
        notice.kind = NoticeKind::DroppedMessagesLost;
        notice
    }

    fn check_lost_kind(&self, counterparty: &[u8; 32], from: u64, kind: NoticeKind) -> Result<()> {
        let window_read = self
            .lost
            .is_some_and(|(start, end)| start == from && end >= start);
        if self.kind != kind
            || self.attempt_id.is_some()
            || self.msg_id.is_some()
            || self.request_hash.is_some()
            || self.counterparty.as_deref() != Some(&b64(counterparty))
            || self.stored.is_some()
            || self.origin.is_some()
            || !window_read
            || self.acknowledged
        {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }

    /// The notice of a message given up read whole, at the sender and `msg_id` its key
    /// names: one that doesn't is a corrupt store.
    pub(crate) fn check_message(&self, sender: &[u8; 32], msg_id: &str) -> Result<()> {
        // A message notice is deleted at its acknowledgement, after its entry is forgotten,
        // so a valid run keeps none acknowledged but a stop's. It holds its entry's handle exactly when it
        // names no origin: one raised for a stored entry always has it, and one with no
        // entry stored (a key wait's, a kept reply's) names where it came from instead.
        if self.kind == NoticeKind::AllowanceWithdrawalConfirmed {
            if self.msg_id.as_deref() != Some(msg_id)
                || self.counterparty.as_deref() != Some(&b64(sender))
                || self.message_hash.is_some()
                || self.acknowledged
                || self.attempt_id.is_some()
                || self.stored.is_some()
                || self.origin.is_some()
                || self.lost.is_some()
                || self.request_hash.is_some()
                || self.settlement.is_some()
            {
                return Err(PaykitError::corrupt());
            }
            return Ok(());
        }
        let expected = GivenUpOrigin::notice_kind(self.origin);
        if self.kind != expected
            || self.attempt_id.is_some()
            || self.msg_id.as_deref() != Some(msg_id)
            || self.counterparty.as_deref() != Some(&b64(sender))
            || self.stored.is_some() == self.origin.is_some()
            || self.lost.is_some()
            // A stop's notice alone stays once acknowledged (`Paykit::acknowledge_notice`).
            || (self.acknowledged && self.kind != NoticeKind::StopNotRecorded)
        {
            return Err(PaykitError::corrupt());
        }
        self.check_hash()
    }

    fn check_hash(&self) -> Result<()> {
        self.request_hash
            .as_deref()
            .map(unb64_array::<32>)
            .transpose()
            .map(|_| ())
            .map_err(|_| PaykitError::corrupt())
    }

    fn view(&self, id: String) -> Result<Notice> {
        let request_hash = self
            .request_hash
            .as_deref()
            .map(unb64_array::<32>)
            .transpose()
            .map_err(|_| PaykitError::corrupt())?;
        Ok(Notice {
            id,
            kind: self.kind,
            settlement: self
                .settlement
                .as_deref()
                .and_then(SettlementSubject::parse),
            attempt_id: self
                .attempt_id
                .as_deref()
                .map(AttemptId::parse)
                .transpose()
                .map_err(|_| PaykitError::corrupt())?,
            msg_id: self.msg_id.clone(),
            counterparty: self
                .counterparty
                .as_deref()
                .map(unb64_array)
                .transpose()
                .map_err(|_| PaykitError::corrupt())?,
            settlement_marks: Vec::new(),
            request_hash,
            message_hash: self
                .message_hash
                .as_deref()
                .map(unb64_array::<32>)
                .transpose()
                .map_err(|_| PaykitError::corrupt())?,
            raised_at_ms: self.raised_at_ms,
            lost_from_ms: self.lost.map(|(from, _)| from),
            lost_until_ms: self.lost.map(|(_, until)| until),
            endpoints_withdrawn: identifiers(self.endpoints.as_ref().map(|c| &c.withdrawn))?,
            endpoints_offered: identifiers(self.endpoints.as_ref().map(|c| &c.offered))?,
            endpoints_changed: identifiers(self.endpoints.as_ref().map(|c| &c.changed))?,
            stop: self
                .stop
                .as_deref()
                .map(|path| StopSubject::parse(path).ok_or_else(PaykitError::corrupt))
                .transpose()?,
            request_count: self.unrecorded.as_ref().map(|u| u.reached),
            most_counted: self
                .unrecorded
                .iter()
                .flat_map(|u| &u.most)
                .map(|sender| unb64_array(sender).map_err(|_| PaykitError::corrupt()))
                .collect::<Result<_>>()?,
        })
    }
}

/// The Payment Endpoint Identifiers a kept notice names, each checked again (Paykit wire 1.4).
fn identifiers(
    ids: Option<&std::collections::BTreeSet<String>>,
) -> Result<Vec<paykit_lib::PaymentEndpointIdentifier>> {
    ids.into_iter()
        .flatten()
        .map(|id| {
            paykit_lib::PaymentEndpointIdentifier::new(id).map_err(|_| PaykitError::corrupt())
        })
        .collect()
}

/// Bind `notice`, read at `key` (`nt/...`), to what the key names, as a restore checks it:
/// a value at another notice's key, or under a key that names no notice, is a corrupt store.
pub(crate) fn bind_notice(key: &str, notice: &KeptNotice) -> Result<()> {
    let family = StateKey::parse(key.as_bytes());
    let peer = notice
        .counterparty
        .as_deref()
        .map(unb64_array::<32>)
        .transpose()
        .map_err(|_| PaykitError::corrupt())?;
    let peer_allowed = match family {
        Some(StateKey::SettlementNotice(
            SettlementSubject::Changed { .. } | SettlementSubject::Conflicting { .. },
        )) => peer.is_none(),
        Some(StateKey::SettlementNotice(SettlementSubject::Bucket(_))) => true,
        Some(StateKey::IdentityNotice(_) | StateKey::EndpointChangeNotice(_)) => peer.is_none(),
        _ => peer.is_some(),
    };
    if !peer_allowed {
        return Err(PaykitError::corrupt());
    }
    // Only the notice of an endpoint change not published names endpoints, each one that
    // reads (Paykit wire 1.4), and it is kept with no lists rather than with empty ones.
    let at_change_key = matches!(family, Some(StateKey::EndpointChangeNotice(_)));
    if let Some(classes) = &notice.endpoints {
        if !at_change_key || classes.is_empty() || !classes.reads() {
            return Err(PaykitError::corrupt());
        }
    }
    if notice.telling.is_some() != at_change_key {
        return Err(PaykitError::corrupt());
    }
    // Only a notice of requests not recorded carries a count: on any other kind it is a
    // corrupt store, whatever else the notice holds (Paykit spec 8.1).
    if notice.unrecorded.is_some() && !matches!(family, Some(StateKey::RequestsNotRecorded { .. }))
    {
        return Err(PaykitError::corrupt());
    }
    match family {
        Some(StateKey::SettlementNotice(subject)) => {
            if notice.kind == subject.kind()
                && notice.settlement.as_deref() == Some(&subject.path())
                && notice.attempt_id.is_none()
                && notice.msg_id.is_none()
                && notice.message_hash.is_none()
                && notice.stored.is_none()
                && notice.origin.is_none()
                && notice.lost.is_none()
                && notice.request_hash.is_none()
                && notice.stop.is_none()
            {
                Ok(())
            } else {
                Err(PaykitError::corrupt())
            }
        }
        _ if notice.settlement.is_some() => Err(PaykitError::corrupt()),
        // A stop not recorded names what to stop again, and no other notice does: a request
        // by the request hash it names too, an Allowance by its record alone.
        Some(StateKey::UnrecordedStop { to, msg_id })
            if notice.kind == NoticeKind::StopNotRecorded =>
        {
            let request = notice
                .request_hash
                .as_deref()
                .map(unb64_array::<32>)
                .transpose()
                .map_err(|_| PaykitError::corrupt())?;
            let bound = match notice.stop.as_deref().and_then(StopSubject::parse) {
                Some(StopSubject::Request(r)) => r.payee == to && request == Some(r.request_hash),
                Some(StopSubject::SentRequest { .. }) => request.is_some(),
                Some(StopSubject::Allowance { .. }) => request.is_none(),
                None => false,
            };
            if !bound {
                return Err(PaykitError::corrupt());
            }
            notice.check_message(&to, &msg_id)
        }
        _ if notice.stop.is_some() => Err(PaykitError::corrupt()),
        Some(StateKey::RequestsNotRecorded {
            sender,
            raised_at_ms,
        }) if raised_at_ms == notice.raised_at_ms => notice.check_unrecorded(&sender),
        Some(StateKey::RequestsNotRecorded { .. }) => Err(PaykitError::corrupt()),
        _ if notice.unrecorded.is_some() => Err(PaykitError::corrupt()),
        Some(StateKey::IdentityNotice(kind)) => {
            if *notice == KeptNotice::identity(kind, notice.raised_at_ms) {
                Ok(())
            } else {
                Err(PaykitError::corrupt())
            }
        }
        // Kept acknowledged only while its change may still be held, so it isn't told again.
        Some(StateKey::EndpointChangeNotice(id)) => {
            // Its key is the ID of the telling it keeps: a value under another telling's key,
            // moved or swapped, is refused.
            let Some(telling) = &notice.telling else {
                return Err(PaykitError::corrupt());
            };
            let told = crate::own_record::telling_id(
                &telling.base,
                &telling.target,
                notice.endpoints.as_ref(),
            );
            if told != id {
                return Err(PaykitError::corrupt());
            }
            let plain = KeptNotice {
                endpoints: None,
                telling: None,
                acknowledged: false,
                ..notice.clone()
            };
            let kind = NoticeKind::PublicEndpointChangeNotPublished;
            if plain == KeptNotice::identity(kind, notice.raised_at_ms) {
                Ok(())
            } else {
                Err(PaykitError::corrupt())
            }
        }
        Some(StateKey::RestoredDelivery { to, msg_id, hash }) => {
            if !notice.kind.names_outgoing_message()
                || notice.counterparty.as_deref() != Some(&b64(&to))
                || notice.msg_id.as_ref() != Some(&msg_id)
                || notice.message_hash.as_deref() != Some(&pubky_dispatch_core::enc::b64(&hash))
                || notice.attempt_id.is_some()
                || notice.request_hash.is_some()
                || notice.stored.is_some()
                || notice.origin.is_some()
                || notice.lost.is_some()
            {
                return Err(PaykitError::corrupt());
            }
            Ok(())
        }
        _ if notice.message_hash.is_some() => Err(PaykitError::corrupt()),
        Some(StateKey::Notice { attempt, kind }) => notice.check(&attempt, kind),
        Some(StateKey::MessageNotice { sender, msg_id })
            if notice.kind != NoticeKind::StopNotRecorded =>
        {
            notice.check_message(&sender, &msg_id)
        }
        Some(StateKey::BlockedLost {
            counterparty,
            from_ms,
        }) => notice.check_lost(&counterparty, from_ms),
        Some(StateKey::DroppedLost {
            counterparty,
            from_ms,
            ..
        }) => notice.check_lost_kind(&counterparty, from_ms, NoticeKind::DroppedMessagesLost),
        _ => Err(PaykitError::corrupt()),
    }
}

/// The ID of the notice of `kind` about `attempt`: its key after the family's prefix.
pub(crate) fn notice_id(attempt: &AttemptId, kind: NoticeKind) -> String {
    format!("{}/{}", attempt.to_text(), kind.tag())
}

impl Paykit {
    pub(crate) async fn raise_settlement_notice(
        &mut self,
        subject: SettlementSubject,
        payer: [u8; 32],
    ) -> Result<()> {
        let path = subject.path();
        let key = format!("{}{path}", key::SETTLEMENT_NOTICES);
        if self.kept_notice(&key).await?.is_none() {
            let notice =
                KeptNotice::settlement(subject, Some(payer), self.service_time().unwrap_or(0));
            self.local_put(&key, &notice).await?;
        }
        Ok(())
    }

    /// An authenticated original from a restored record has no known delivery disposition.
    pub(crate) async fn note_restored_delivery(
        &mut self,
        stored: &paykit_lib::records::StoredMessage,
    ) -> Result<()> {
        if stored.sender() != self.identity() || stored.cert().app_id() != self.app_id() {
            return Err(PaykitError::corrupt());
        }
        let message = stored.message();
        // A live outbox, an accepted delivery or a terminal client result already has a
        // host-visible disposition (Dispatch spec 11). Preserve it.
        if self.app.delivery(&message.msg_id).await?.is_some() {
            return Ok(());
        }
        // So does a held send this installation gave up and told the host of: an in-place
        // restore keeps the notice it was told with, given up or possibly delivered (Paykit
        // spec 8.1, "Undelivered messages").
        if self
            .local_get::<crate::send_holds::QueuedStop>(&key::queued_stop(&message.msg_id))
            .await?
            .is_some_and(|stop| stop.told)
        {
            return Ok(());
        }
        let key = key::restored_delivery(&message.to, &message.msg_id, &stored.hash());
        if self.kept_notice(&key).await?.is_none() {
            self.local_put(
                &key,
                &KeptNotice::possibly_delivered(stored, self.service_time().unwrap_or(0)),
            )
            .await?;
        }
        Ok(())
    }

    /// The notices the host hasn't acknowledged, oldest first.
    ///
    /// # Errors
    ///
    /// A store failure, or a kept notice that doesn't read.
    pub async fn notices(&self) -> Result<Vec<Notice>> {
        let mut out = Vec::new();
        // Each read whole and bound to its key ([`bind_notice`]).
        for (id, kept) in self.local_scan::<KeptNotice>(key::NOTICES).await? {
            // A stop's notice waits for its withdrawal to be told (`show_pending_stop`).
            if !kept.acknowledged && kept.origin != Some(GivenUpOrigin::UnrecordedStopPending) {
                let mut notice = kept.view(id)?;
                if let Some(SettlementSubject::Conflicting { bucket, settlement }) =
                    notice.settlement
                {
                    let key = self
                        .app
                        .record_key(&crate::settlement_marks::target(bucket))?;
                    notice.settlement_marks = self
                        .seen_settlement_marks(bucket, &key)
                        .await?
                        .marks()
                        .iter()
                        .copied()
                        .filter(|m| m.settlement == settlement)
                        .collect();
                }
                out.push(notice);
            }
        }
        out.sort_by_key(|notice| notice.raised_at_ms);
        Ok(out)
    }

    /// Acknowledge `id` once the user has seen the notice. The wallet stops listing it.
    /// A payment notice keeps its acknowledgment while the journal holds the payment.
    /// For a possibly delivered message, the acknowledgment survives repeated imports
    /// into this store and never triggers delivery. A notice of a list whose delivery ended
    /// unknown goes once that list's outcome is settled; a backup taken before then can
    /// bring it back, unacknowledged, until the next receive.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotFound`] for an ID no notice has; a store failure.
    pub async fn acknowledge_notice(&mut self, id: &str) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let key = format!("{}{id}", key::NOTICES);
        if !matches!(
            StateKey::parse(key.as_bytes()),
            Some(
                StateKey::Notice { .. }
                    | StateKey::MessageNotice { .. }
                    | StateKey::UnrecordedStop { .. }
                    | StateKey::RestoredDelivery { .. }
                    | StateKey::BlockedLost { .. }
                    | StateKey::SettlementNotice(_)
                    | StateKey::DroppedLost { .. }
                    | StateKey::IdentityNotice(_)
                    | StateKey::EndpointChangeNotice(_)
                    | StateKey::RequestsNotRecorded { .. }
            )
        ) {
            return Err(Refusal::NotFound.into());
        }
        let Some(mut kept) = self.kept_notice(&key).await? else {
            // This notice is deleted when acknowledged and may be told again: acknowledging
            // it twice is no error.
            if matches!(
                StateKey::parse(key.as_bytes()),
                Some(StateKey::EndpointChangeNotice(_))
            ) {
                return Ok(());
            }
            return Err(Refusal::NotFound.into());
        };
        if kept.acknowledged {
            return Ok(());
        }
        // Kept acknowledged while the journal holds its payment, which could raise it again;
        // dropped with it, or now when it is gone (`Paykit::prune_journal`). A message given
        // up is never raised again: its notice goes now.
        let attempt = kept
            .attempt_id
            .as_deref()
            .map(AttemptId::parse)
            .transpose()
            .map_err(|_| PaykitError::corrupt())?;
        let held = match attempt {
            Some(attempt) => self.journal_entry(&attempt).await?.is_some(),
            None => false,
        };
        // The entry a message given up left stored is forgotten first: a failure keeps the
        // notice, for the host to acknowledge again.
        if let Some(stored) = &kept.stored {
            self.forget_stored(stored, &kept).await?;
        }
        // An identity-wide notice acknowledged stays told for this load, as one shown is.
        if let Some(StateKey::IdentityNotice(kind)) = StateKey::parse(key.as_bytes()) {
            if !self.identity_told.contains(&kind) {
                self.identity_told.push(kind);
            }
        }
        // The notice of an endpoint change whose held change may not be cleared yet stays,
        // acknowledged, until the clear: told again after it, it would be shown twice
        // (`Paykit::settle_held_endpoint_change`).
        let telling_kept = matches!(
            StateKey::parse(key.as_bytes()),
            Some(StateKey::EndpointChangeNotice(_))
        ) && self.held_change_untold;
        // A stop's notice stays, acknowledged, so a restore in place keeps that over an
        // older backup's copy (`protocol.rs`, `installation_stop_notices`).
        if !held
            && !telling_kept
            && kept.settlement.is_none()
            && !kept.kind.names_outgoing_message()
            && kept.kind != NoticeKind::StopNotRecorded
        {
            return self.local_delete(&key).await;
        }
        kept.acknowledged = true;
        self.local_put(&key, &kept).await
    }

    /// Tell the host of the identity-wide notice of `kind`, once per load: a notice already
    /// shown and not yet acknowledged is left as it is.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub(crate) async fn tell_identity_notice(&mut self, kind: NoticeKind) -> Result<()> {
        if self.identity_told.contains(&kind) {
            return Ok(());
        }
        let key = key::identity_notice(kind);
        if self.kept_notice(&key).await?.is_none() {
            let at = self.service_time().unwrap_or(0);
            self.local_put(&key, &KeptNotice::identity(kind, at))
                .await?;
        }
        self.identity_told.push(kind);
        Ok(())
    }

    /// Tell the host, at a load, a restore or a receive's end, of every identity-wide hold
    /// that stands: the block floor held after it was seen divergent
    /// ([`NoticeKind::BlockFloorHeld`]) and the shared post-loss hold
    /// ([`NoticeKind::AutomaticPaymentsHeld`], `crate::loss`).
    ///
    /// # Errors
    ///
    /// A store failure, or a kept floor that doesn't read.
    pub(crate) async fn tell_identity_notices(&mut self) -> Result<()> {
        if self.floor_kept().await?.divergent {
            self.tell_identity_notice(NoticeKind::BlockFloorHeld)
                .await?;
        }
        if self.shared_loss_hold().await? {
            self.tell_identity_notice(NoticeKind::AutomaticPaymentsHeld)
                .await?;
        }
        Ok(())
    }

    /// Tell the host that a change of public endpoints saved earlier wasn't published, with
    /// the endpoints `classes` names, if known ([`NoticeKind::PublicEndpointChangeNotPublished`]).
    /// Each telling is at a key of its own, the ID of what it keeps: told again,
    /// as after a crash before its clear, it is the same notice, left as it is, acknowledged
    /// or not, and acknowledging one telling never takes another's. A value at that key that
    /// doesn't read, isn't the notice its key names, or that the store itself reports
    /// corrupt, is written over, as the held ask's own key treats one
    /// (`Paykit::settle_held_endpoint_change`): that loses only its acknowledgement, so the
    /// host may be shown the change again.
    ///
    /// # Errors
    ///
    /// A store failure, other than a corrupt value at the telling's key.
    pub(crate) async fn endpoint_change_not_published(
        &mut self,
        telling: crate::own_record::Telling,
        classes: Option<crate::own_record::EndpointClasses>,
    ) -> Result<()> {
        let classes = classes.filter(|classes| !classes.is_empty());
        let id = crate::own_record::telling_id(&telling.base, &telling.target, classes.as_ref());
        let key = key::endpoint_change_notice(&id);
        // Audit: the key is the telling ID (a hash of base, target, classes), so only this
        // telling's notice can live here. A value that doesn't read (another local version
        // included), or that the store reports corrupt, is written over, losing only its
        // acknowledgement, so the host may see the change again; kept, it fails every gated call.
        // Any other store failure is returned: a kept notice is never lost to a failed read.
        match self.kept_notice(&key).await {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(error) if error.is_corrupt_state() => {}
            Err(error) => return Err(error),
        }
        let kind = NoticeKind::PublicEndpointChangeNotPublished;
        let notice = KeptNotice {
            endpoints: classes,
            telling: Some(telling),
            ..KeptNotice::identity(kind, self.service_time().unwrap_or(0))
        };
        self.local_put(&key, &notice).await
    }

    /// The notice kept at `key`, read whole and bound to it ([`bind_notice`]).
    ///
    /// # Errors
    ///
    /// A store failure, or a value that doesn't read or isn't the notice its key names.
    pub(crate) async fn kept_notice(&self, key: &str) -> Result<Option<KeptNotice>> {
        self.local_get::<KeptNotice>(key).await
    }

    /// Forget the entry `stored` names, if the client still keeps it: by its local ID and
    /// hash, or, after a restore onto another store, which tells of its entries again, by
    /// its hash. One gone already, such as one the host forgot itself, is not looked for.
    /// The entry found is bound to `notice`: one holding another message than the sender's
    /// `msg_id` the notice names is a corrupt store, and nothing is forgotten.
    async fn forget_stored(&mut self, stored: &StoredHandle, notice: &KeptNotice) -> Result<()> {
        let entries = self.app.parked_entries().await?;
        let entry = entries
            .iter()
            .find(|e| e.stored_id == stored.stored_id && e.hash == stored.hash)
            .or_else(|| entries.iter().find(|e| e.hash == stored.hash));
        let Some(entry) = entry.cloned() else {
            return Ok(());
        };
        let message = self.app.parked_entry(entry.stored_id).await?;
        let names = message.as_ref().is_some_and(|parked| {
            notice.counterparty.as_deref() == Some(&b64(&parked.sender))
                && parked.message.as_ref().map(|m| m.msg_id.as_str()) == notice.msg_id.as_deref()
        });
        if !names {
            return Err(PaykitError::corrupt());
        }
        self.app.forget_parked(entry.stored_id, &entry.hash).await?;
        Ok(())
    }

    /// Raise the notice of `kind` about the payment `entry` journals, unless it is kept
    /// already.
    pub(crate) async fn raise_notice(
        &mut self,
        kind: NoticeKind,
        entry: &JournalEntry,
    ) -> Result<()> {
        let key = key::notice(&entry.attempt()?, kind);
        if self.kept_notice(&key).await?.is_some() {
            return Ok(());
        }
        let at = self.service_time().unwrap_or(0);
        self.local_put(&key, &KeptNotice::of(kind, entry, at)).await
    }

    /// Drop the notice of `kind` about `entry`'s payment, acknowledged or not, once what it
    /// says no longer holds: raised again, it is listed again.
    pub(crate) async fn drop_notice(
        &mut self,
        kind: NoticeKind,
        entry: &JournalEntry,
    ) -> Result<()> {
        let key = key::notice(&entry.attempt()?, kind);
        if self.kept_notice(&key).await?.is_some() {
            self.local_delete(&key).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::own_record::{telling_id, EndpointClasses, Telling};

    fn kept(attempt: &AttemptId) -> KeptNotice {
        KeptNotice {
            kind: NoticeKind::PaidAfterFailed,
            settlement: None,
            attempt_id: Some(attempt.to_text()),
            msg_id: None,
            counterparty: Some(b64(&[1; 32])),
            request_hash: Some(pubky_dispatch_core::enc::b64(&[2; 32])),
            message_hash: None,
            raised_at_ms: 3,
            acknowledged: false,
            stored: None,
            origin: None,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        }
    }

    #[test]
    fn test_identity_notices_bind_only_at_their_key_and_name_nothing() {
        for kind in [
            NoticeKind::BlockFloorHeld,
            NoticeKind::FloorRaiseWaiting,
            NoticeKind::AutomaticPaymentsHeld,
        ] {
            let key = key::identity_notice(kind);
            let notice = KeptNotice::identity(kind, 5);
            assert!(bind_notice(&key, &notice).is_ok(), "{kind:?}");
            // Never kept acknowledged: acknowledging removes it.
            let mut acknowledged = notice.clone();
            acknowledged.acknowledged = true;
            assert!(bind_notice(&key, &acknowledged).is_err());
            let mut named = notice.clone();
            named.counterparty = Some(b64(&[1; 32]));
            assert!(bind_notice(&key, &named).is_err());
            let mut other = notice.clone();
            other.kind = NoticeKind::MessageGivenUp;
            assert!(bind_notice(&key, &other).is_err());
            // Nor at another notice's key.
            let attempt = AttemptId::from_bytes([5; 16]);
            assert!(
                bind_notice(&key::notice(&attempt, NoticeKind::HeldWithoutPay), &notice).is_err()
            );
        }
    }

    #[test]
    fn test_requests_not_recorded_notice_binds_only_at_its_sender() {
        let sender = [1; 32];
        let key = key::requests_not_recorded(&sender, 5);
        let most = [[2; 32], [3; 32]];
        let all =
            KeptNotice::requests_not_recorded(sender, crate::RequestCount::AllSenders, &most, 5);
        assert!(bind_notice(&key, &all).is_ok());
        let own = KeptNotice::requests_not_recorded(sender, crate::RequestCount::Sender, &[], 5);
        assert!(bind_notice(&key, &own).is_ok());
        let view = own.view(String::new()).unwrap();
        assert_eq!(view.kind, NoticeKind::RequestsNotRecorded);
        assert_eq!(view.counterparty, Some(sender));
        assert_eq!(view.request_count, Some(crate::RequestCount::Sender));
        assert_eq!(all.view(String::new()).unwrap().most_counted, most.to_vec());
        // At another sender's key, naming senders for the sender's own count, more than
        // eight, one twice, kept acknowledged, or with no count: refused.
        assert!(bind_notice(&key::requests_not_recorded(&[9; 32], 5), &own).is_err());
        // Nor at another time's key.
        assert!(bind_notice(&key::requests_not_recorded(&sender, 6), &own).is_err());
        let named =
            KeptNotice::requests_not_recorded(sender, crate::RequestCount::Sender, &most, 5);
        assert!(bind_notice(&key, &named).is_err());
        let nine: Vec<[u8; 32]> = (10..19).map(|b| [b; 32]).collect();
        let many =
            KeptNotice::requests_not_recorded(sender, crate::RequestCount::AllSenders, &nine, 5);
        assert!(bind_notice(&key, &many).is_err());
        let twice = KeptNotice::requests_not_recorded(
            sender,
            crate::RequestCount::AllSenders,
            &[[2; 32], [2; 32]],
            5,
        );
        assert!(bind_notice(&key, &twice).is_err());
        let mut acknowledged = own.clone();
        acknowledged.acknowledged = true;
        assert!(bind_notice(&key, &acknowledged).is_err());
        let mut bare = own.clone();
        bare.unrecorded = None;
        assert!(bind_notice(&key, &bare).is_err());
        // Nor is its count carried by another notice.
        let mut other = KeptNotice::identity(NoticeKind::BlockFloorHeld, 5);
        other.unrecorded = own.unrecorded.clone();
        assert!(bind_notice(&key::identity_notice(NoticeKind::BlockFloorHeld), &other).is_err());
    }

    fn classes(withdrawn: &[&str], offered: &[&str], changed: &[&str]) -> EndpointClasses {
        let set = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect();
        EndpointClasses {
            withdrawn: set(withdrawn),
            offered: set(offered),
            changed: set(changed),
        }
    }

    /// The notice of a telling against `base` of a change asking `target`, with `classes`,
    /// at its own key.
    fn telling_notice(
        base: u8,
        target: u8,
        classes: Option<EndpointClasses>,
    ) -> (String, KeptNotice) {
        let telling = Telling {
            base: [base; 32],
            target: [target; 32],
        };
        let id = telling_id(&telling.base, &telling.target, classes.as_ref());
        let notice = KeptNotice {
            endpoints: classes,
            telling: Some(telling),
            ..KeptNotice::identity(NoticeKind::PublicEndpointChangeNotPublished, 5)
        };
        (key::endpoint_change_notice(&id), notice)
    }

    #[test]
    fn test_endpoint_change_notice_names_each_class_in_its_own_list() {
        let (key, notice) = telling_notice(
            1,
            2,
            Some(classes(&["old"], &["new-a", "new-b"], &["moved"])),
        );
        assert!(bind_notice(&key, &notice).is_ok());
        let view = notice.view("id".into()).unwrap();
        let names = |ids: &[paykit_lib::PaymentEndpointIdentifier]| {
            ids.iter()
                .map(|id| id.as_str().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&view.endpoints_withdrawn), ["old"]);
        assert_eq!(names(&view.endpoints_offered), ["new-a", "new-b"]);
        assert_eq!(names(&view.endpoints_changed), ["moved"]);
        // With no lists, the host is told only that a change wasn't published.
        let (key, plain) = telling_notice(1, 2, None);
        assert!(bind_notice(&key, &plain).is_ok());
        let plain = plain.view("id".into()).unwrap();
        assert!(plain.endpoints_withdrawn.is_empty());
        assert!(plain.endpoints_offered.is_empty());
        assert!(plain.endpoints_changed.is_empty());
    }

    #[test]
    fn test_endpoint_change_notice_binds_only_at_its_telling_key() {
        let (key, notice) = telling_notice(1, 2, Some(classes(&["old"], &[], &[])));
        assert!(bind_notice(&key, &notice).is_ok());
        // Not at the kind's tag alone, nor without the telling it keeps.
        let kind = NoticeKind::PublicEndpointChangeNotPublished;
        assert!(bind_notice(&key::identity_notice(kind), &notice).is_err());
        let mut untold = notice.clone();
        untold.telling = None;
        assert!(bind_notice(&key, &untold).is_err());
        // Moved under another telling's key, or with another base, target or lists under
        // its own, it is refused.
        let (other_key, other) = telling_notice(3, 2, Some(classes(&["new"], &[], &[])));
        assert!(bind_notice(&other_key, &other).is_ok());
        assert!(bind_notice(&other_key, &notice).is_err());
        assert!(bind_notice(&key, &other).is_err());
        for changed in [
            telling_notice(9, 2, Some(classes(&["old"], &[], &[]))).1,
            telling_notice(1, 9, Some(classes(&["old"], &[], &[]))).1,
            telling_notice(1, 2, Some(classes(&["other"], &[], &[]))).1,
            telling_notice(1, 2, None).1,
        ] {
            assert!(bind_notice(&key, &changed).is_err());
        }
        assert_eq!(
            StateKey::parse(key::endpoint_change_notice(&[1; 32]).as_bytes()),
            Some(StateKey::EndpointChangeNotice([1; 32]))
        );
        assert!(StateKey::parse(b"nt/endpoint_change_not_published/short").is_none());
        // Kept acknowledged while its change is held, naming no counterparty or other kind.
        let mut acknowledged = notice.clone();
        acknowledged.acknowledged = true;
        assert!(bind_notice(&key, &acknowledged).is_ok());
        assert!(bind_notice(&other_key, &acknowledged).is_err());
        let mut named = notice.clone();
        named.counterparty = Some(b64(&[1; 32]));
        assert!(bind_notice(&key, &named).is_err());
        let mut other_kind = notice.clone();
        other_kind.kind = NoticeKind::BlockFloorHeld;
        assert!(bind_notice(&key, &other_kind).is_err());
    }

    #[test]
    fn test_endpoint_change_notice_refuses_lists_elsewhere_empty_or_unreadable() {
        let (_, with_lists) = telling_notice(1, 2, Some(classes(&["old"], &[], &[])));
        // Empty lists are kept as none, and their ID is the one without lists.
        let (key, mut empty) = telling_notice(1, 2, None);
        empty.endpoints = Some(EndpointClasses::default());
        assert!(bind_notice(&key, &empty).is_err());
        let change = classes(&["old"], &[], &[]);
        // No other notice names endpoints or keeps a telling.
        let mut other = KeptNotice::identity(NoticeKind::BlockFloorHeld, 5);
        other.endpoints = Some(change.clone());
        assert!(bind_notice(&key::identity_notice(NoticeKind::BlockFloorHeld), &other).is_err());
        let mut told = KeptNotice::identity(NoticeKind::BlockFloorHeld, 5);
        told.telling = with_lists.telling.clone();
        assert!(bind_notice(&key::identity_notice(NoticeKind::BlockFloorHeld), &told).is_err());
        let attempt = AttemptId::from_bytes([5; 16]);
        let mut paid = kept(&attempt);
        assert!(bind_notice(&key::notice(&attempt, paid.kind), &paid).is_ok());
        paid.endpoints = Some(change.clone());
        assert!(bind_notice(&key::notice(&attempt, paid.kind), &paid).is_err());
        let to = [2; 32];
        let hash = [3; 32];
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let mut delivery = KeptNotice::list_delivery_unknown(&to, id, &hash, 3);
        let delivery_key = key::restored_delivery(&to, id, &hash);
        assert!(bind_notice(&delivery_key, &delivery).is_ok());
        delivery.endpoints = Some(change);
        assert!(bind_notice(&delivery_key, &delivery).is_err());
        // An identifier the wire refuses is a corrupt store at the bind, in every list.
        for bad in ["..", "private", "a/b", ""] {
            for class in 0..3 {
                let mut ids = [&[][..], &[][..], &[][..]];
                ids[class] = std::slice::from_ref(&bad);
                let (key, notice) = telling_notice(1, 2, Some(classes(ids[0], ids[1], ids[2])));
                assert!(
                    bind_notice(&key, &notice).is_err(),
                    "{bad:?} in list {class}"
                );
            }
        }
    }

    #[test]
    fn test_settlement_notices_bind_the_complete_subject() {
        let subjects = [
            SettlementSubject::Bucket(1023),
            SettlementSubject::Tag([4; 32]),
            SettlementSubject::RequestedProof {
                record: [6; 32],
                proof: [7; 32],
            },
            SettlementSubject::CreditedElsewhere {
                record: [6; 32],
                proof: [7; 32],
            },
        ];
        for subject in subjects {
            let path = subject.path();
            let key = format!("{}{path}", key::SETTLEMENT_NOTICES);
            assert_eq!(SettlementSubject::parse(&path), Some(subject));
            let mut notice = KeptNotice {
                kind: subject.kind(),
                settlement: Some(path),
                message_hash: None,
                attempt_id: None,
                msg_id: None,
                counterparty: Some(b64(&[9; 32])),
                request_hash: None,
                raised_at_ms: 84,
                acknowledged: false,
                stored: None,
                origin: None,
                lost: None,
                endpoints: None,
                telling: None,
                stop: None,
                unrecorded: None,
            };
            for acknowledged in [false, true] {
                notice.acknowledged = acknowledged;
                assert!(bind_notice(&key, &notice).is_ok());
                assert_eq!(notice.view(key.clone()).unwrap().settlement, Some(subject));
                assert!(bind_notice("nt/settlement/bucket/2", &notice).is_err());
            }
        }
        for (subject, with_peer, without_peer) in [
            (SettlementSubject::Bucket(3), true, true),
            (
                SettlementSubject::Changed {
                    bucket: 3,
                    writer: [2; 16],
                    application: pubky_dispatch_core::shared::ApplicationRef {
                        generation: 2,
                        seq: 3,
                        item_hash: [7; 32],
                    },
                },
                false,
                true,
            ),
            (
                SettlementSubject::Conflicting {
                    bucket: 3,
                    settlement: [4; paykit_lib::derive::SETTLEMENT_TAG_LEN],
                },
                false,
                true,
            ),
            (SettlementSubject::Tag([4; 32]), true, false),
            (
                SettlementSubject::RequestedProof {
                    record: [3; 32],
                    proof: [7; 32],
                },
                true,
                false,
            ),
            (
                SettlementSubject::CreditedElsewhere {
                    record: [3; 32],
                    proof: [7; 32],
                },
                true,
                false,
            ),
        ] {
            let key = format!("{}{}", key::SETTLEMENT_NOTICES, subject.path());
            for (peer, valid) in [(Some([9; 32]), with_peer), (None, without_peer)] {
                let notice = KeptNotice::settlement(subject, peer, 84);
                assert_eq!(
                    bind_notice(&key, &notice).is_ok(),
                    valid,
                    "{subject:?} {peer:?}"
                );
            }
        }
        for bad in ["bucket/1024", "bucket/00", "tag/2", "proof/1", "proof/2/3"] {
            assert!(SettlementSubject::parse(bad).is_none());
        }
        let elsewhere = SettlementSubject::CreditedElsewhere {
            record: [3; 32],
            proof: [7; 32],
        };
        let path = elsewhere.path();
        let (record, proof) = (b64(&[3; 32]), b64(&[7; 32]));
        assert_eq!(path, format!("elsewhere/{record}/{proof}"));
        for bad in [
            "elsewhere/1".to_owned(),
            "elsewhere/2/3".to_owned(),
            format!("elsewhere/{record}"),
            format!("elsewhere/{record}/{proof}/"),
            format!("elsewhere/{record}/{proof}/{proof}"),
        ] {
            assert!(SettlementSubject::parse(&bad).is_none(), "{bad}");
        }
        // The same record and proof under the requested-proof family is that notice, not
        // this one: their keys never collide.
        let requested = SettlementSubject::RequestedProof {
            record: [3; 32],
            proof: [7; 32],
        };
        assert_ne!(requested.path(), path);
        assert_ne!(requested.kind(), elsewhere.kind());
        let notice = KeptNotice::settlement(elsewhere, Some([9; 32]), 84);
        let requested_key = format!("{}{}", key::SETTLEMENT_NOTICES, requested.path());
        assert!(bind_notice(&requested_key, &notice).is_err());
    }

    #[test]
    fn test_restored_delivery_notice_binds_the_recipient_id_and_message_hash() {
        let to = [2; 32];
        let hash = [3; 32];
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let mut notice = KeptNotice {
            kind: NoticeKind::PossiblyDelivered,
            settlement: None,
            attempt_id: None,
            msg_id: Some(id.into()),
            counterparty: Some(b64(&to)),
            request_hash: None,
            message_hash: Some(pubky_dispatch_core::enc::b64(&hash)),
            raised_at_ms: 3,
            acknowledged: false,
            stored: None,
            origin: None,
            lost: None,
            endpoints: None,
            telling: None,
            stop: None,
            unrecorded: None,
        };
        let key = key::restored_delivery(&to, id, &hash);
        assert!(bind_notice(&key, &notice).is_ok());
        notice.acknowledged = true;
        assert!(bind_notice(&key, &notice).is_ok());
        for different in [
            key::restored_delivery(&[4; 32], id, &hash),
            key::restored_delivery(&to, id, &[4; 32]),
            key::restored_delivery(&to, "223e4567-e89b-42d3-a456-426614174000", &hash),
            key::message_notice(&to, id),
        ] {
            assert!(bind_notice(&different, &notice).is_err());
        }
        notice.kind = NoticeKind::MessageGivenUp;
        assert!(bind_notice(&key, &notice).is_err());
        let withdrawal = KeptNotice::list_delivery_unknown(&to, id, &hash, 3);
        assert!(bind_notice(&key, &withdrawal).is_ok());
        assert!(bind_notice(&key::restored_delivery(&to, id, &[4; 32]), &withdrawal).is_err());
        notice.kind = NoticeKind::PossiblyDelivered;
        notice.message_hash = None;
        assert!(bind_notice(&key, &notice).is_err());
    }

    #[test]
    fn test_notices_only_outgoing_message_notices_carry_a_message_hash() {
        let attempt = AttemptId::from_bytes([5; 16]);
        let paid = kept(&attempt);
        let held = KeptNotice {
            kind: NoticeKind::HeldWithoutPay,
            ..paid.clone()
        };
        let peer = [1; 32];
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let given_up = KeptNotice::given_up(
            peer,
            id,
            None,
            3,
            GivenUpFrom::Origin(GivenUpOrigin::KeyWait),
        );
        for (key, mut notice) in [
            (key::notice(&attempt, paid.kind), paid),
            (key::notice(&attempt, held.kind), held),
            (key::message_notice(&peer, id), given_up),
            (
                key::blocked_lost(&peer, 3),
                KeptNotice::blocked_lost(peer, 3, 4, 5),
            ),
        ] {
            assert!(bind_notice(&key, &notice).is_ok());
            notice.message_hash = Some(pubky_dispatch_core::enc::b64(&[7; 32]));
            assert!(bind_notice(&key, &notice).is_err());
        }
    }

    #[test]
    fn test_notices_kept_notice_bound_to_its_key() {
        let attempt = AttemptId::from_bytes([5; 16]);
        let notice = kept(&attempt);
        assert!(notice.check(&attempt, NoticeKind::PaidAfterFailed).is_ok());
        let view = notice.view(notice_id(&attempt, notice.kind)).unwrap();
        assert_eq!(view.request_hash, Some([2; 32]));
        assert_eq!(
            StateKey::parse(key::notice(&attempt, notice.kind).as_bytes()),
            Some(StateKey::Notice {
                attempt,
                kind: NoticeKind::PaidAfterFailed
            })
        );
    }

    #[test]
    fn test_notices_kept_notice_at_another_key_refused() {
        let attempt = AttemptId::from_bytes([5; 16]);
        let notice = kept(&attempt);
        assert!(notice.check(&attempt, NoticeKind::HeldWithoutPay).is_err());
        assert!(notice
            .check(&AttemptId::from_bytes([6; 16]), NoticeKind::PaidAfterFailed)
            .is_err());
        let bad = KeptNotice {
            request_hash: Some("not-a-hash".into()),
            ..notice
        };
        assert!(bad.check(&attempt, NoticeKind::PaidAfterFailed).is_err());
    }

    #[test]
    fn test_notices_unrecorded_stop_is_bound_to_outgoing_message() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let to = [1; 32];
        let notice = KeptNotice::unrecorded_stop(
            to,
            id,
            None,
            StopSubject::Allowance { record: [2; 32] },
            3,
        );
        assert!(bind_notice(&key::unrecorded_stop(&to, id), &notice).is_ok());
        assert!(bind_notice(&key::message_notice(&to, id), &notice).is_err());
    }

    #[test]
    fn test_notices_request_count_refused_on_settlement_and_stop_notices() {
        let count = KeptNotice::requests_not_recorded(
            [7; 32],
            crate::RequestCount::AllSenders,
            &[[2; 32]],
            3,
        )
        .unrecorded;
        assert!(count.is_some());
        // A settlement notice, valid alone, refused with a count.
        let subject = SettlementSubject::Tag([4; 32]);
        let at = format!("{}{}", key::SETTLEMENT_NOTICES, subject.path());
        let mut settlement = KeptNotice::settlement(subject, Some([1; 32]), 3);
        assert!(bind_notice(&at, &settlement).is_ok());
        settlement.unrecorded = count.clone();
        assert!(bind_notice(&at, &settlement).is_err());
        // So is a stop not recorded.
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let to = [1; 32];
        let at = key::unrecorded_stop(&to, id);
        let mut stop = KeptNotice::unrecorded_stop(
            to,
            id,
            None,
            StopSubject::Allowance { record: [2; 32] },
            3,
        );
        assert!(bind_notice(&at, &stop).is_ok());
        stop.unrecorded = count;
        assert!(bind_notice(&at, &stop).is_err());
    }

    #[test]
    fn test_notices_unrecorded_stop_names_what_to_stop_again() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let to = [1; 32];
        let at = key::unrecorded_stop(&to, id);
        let request = crate::RequestRef {
            payee: to,
            request_hash: [3; 32],
        };
        let sent = StopSubject::SentRequest { record: [4; 32] };
        let allowance = StopSubject::Allowance { record: [5; 32] };
        // Each subject binds with the request it names: a request's hash, an Allowance none.
        for (request_hash, subject) in [
            (Some([3; 32]), StopSubject::Request(request)),
            (Some([3; 32]), sent),
            (None, allowance),
        ] {
            let notice = KeptNotice::unrecorded_stop(to, id, request_hash, subject, 3);
            assert!(bind_notice(&at, &notice).is_ok(), "{subject:?}");
            assert_eq!(notice.view(id.into()).unwrap().stop, Some(subject));
            assert_eq!(StopSubject::parse(&subject.path()), Some(subject));
        }
        let refused = [
            // No subject at all, as an earlier build would have kept it.
            KeptNotice::given_up(
                to,
                id,
                None,
                3,
                GivenUpFrom::Origin(GivenUpOrigin::UnrecordedStop),
            ),
            // A request of another payee, or with another hash than the notice's.
            KeptNotice::unrecorded_stop(
                to,
                id,
                Some([3; 32]),
                StopSubject::Request(crate::RequestRef {
                    payee: [9; 32],
                    ..request
                }),
                3,
            ),
            KeptNotice::unrecorded_stop(to, id, Some([8; 32]), StopSubject::Request(request), 3),
            // A sent request with no request, an Allowance with one.
            KeptNotice::unrecorded_stop(to, id, None, sent, 3),
            KeptNotice::unrecorded_stop(to, id, Some([3; 32]), allowance, 3),
            // A subject that doesn't parse.
            KeptNotice {
                stop: Some("allowance/not-a-key".into()),
                ..KeptNotice::unrecorded_stop(to, id, None, allowance, 3)
            },
        ];
        for notice in refused {
            assert!(bind_notice(&at, &notice).is_err(), "{notice:?}");
        }
        // No other notice names one.
        let given_up = KeptNotice {
            stop: Some(allowance.path()),
            ..KeptNotice::given_up(to, id, None, 3, GivenUpFrom::Origin(GivenUpOrigin::KeyWait))
        };
        assert!(bind_notice(&key::message_notice(&to, id), &given_up).is_err());
        assert!(StopSubject::parse("request/AAAA").is_none());
    }

    #[test]
    fn test_notices_message_notice_bound_to_its_sender_and_message() {
        let id = "123e4567-e89b-42d3-a456-426614174000";
        let handle = StoredHandle {
            stored_id: 4,
            hash: [5; 32],
        };
        let notice =
            KeptNotice::given_up([1; 32], id, Some([2; 32]), 3, GivenUpFrom::Stored(handle));
        assert!(notice.check_message(&[1; 32], id).is_ok());
        assert!(notice.check_message(&[9; 32], id).is_err());
        assert!(notice
            .check_message(&[1; 32], "223e4567-e89b-42d3-a456-426614174000")
            .is_err());
        assert!(notice
            .check(&AttemptId::from_bytes([5; 16]), NoticeKind::MessageGivenUp)
            .is_err());
    }
}
