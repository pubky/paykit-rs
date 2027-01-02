//! What the wallet tells the user until they have seen it ([`Notice`]).

use paykit_lib::records::SettlementMark;
use paykit_sdk::{Notice, NoticeKind, RequestCount, SettlementSubject, StopSubject};
use serde::Serialize;

use super::peer::pubky_ids;
use super::{case_name, identifiers, RequestIdView};
use crate::input::{bytes_text, pubky_id_text, WholeNumber};

/// A notice. Which fields are set depends on its kind, as the docs of [`Notice`] say.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeView {
    /// The ID to acknowledge it by.
    pub id: String,
    /// What it tells: the name of a [`NoticeKind`], such as `PaidAfterFailed`.
    pub kind: &'static str,
    /// The settlement or the bucket it is about.
    pub settlement: Option<SettlementSubjectView>,
    /// The payment attempt it is about.
    pub attempt_id: Option<String>,
    /// The ID of the message it is about.
    pub message_id: Option<String>,
    /// The Pubky ID of the other side.
    pub counterparty: Option<String>,
    /// What one settlement was credited to, when that is more than one.
    pub settlement_marks: Vec<SettlementMarkView>,
    /// The hash of the request it is about.
    pub request_hash: Option<String>,
    /// The hash of a sent message that may have been delivered.
    pub message_hash: Option<String>,
    /// When it was raised, in Unix milliseconds of the service; 0 before any time was known.
    pub raised_at_ms: WholeNumber,
    /// The time from which messages are lost.
    pub lost_from_ms: Option<WholeNumber>,
    /// The time until which messages are lost.
    pub lost_until_ms: Option<WholeNumber>,
    /// The public endpoints to withdraw again.
    pub endpoints_withdrawn: Vec<String>,
    /// The public endpoints to offer again, if the user wants to.
    pub endpoints_offered: Vec<String>,
    /// The public endpoints to give their new payload again, if the user wants to.
    pub endpoints_changed: Vec<String>,
    /// What to stop again.
    pub stop: Option<StopSubjectView>,
    /// The limit a request reached: `Sender` for that of its sender, `AllSenders` for that of all.
    pub request_count: Option<&'static str>,
    /// The Pubky IDs of the senders with the most requests, most first.
    pub most_counted: Vec<String>,
}

impl From<Notice> for NoticeView {
    fn from(notice: Notice) -> Self {
        Self {
            id: notice.id,
            kind: case_name!(
                notice.kind,
                NoticeKind {
                    PaidAfterFailed,
                    HeldWithoutPay,
                    MessageGivenUp,
                    AllowancePlacementExpired,
                    AllowanceAcceptanceBeforeLoss,
                    AllowanceWithdrawalConfirmed,
                    PossiblyDelivered,
                    ListDeliveryUnknown,
                    BlockedMessagesLost,
                    SettlementBucketFull,
                    CreditNeedsUser,
                    SettlementMarksChanged,
                    SettlementCreditedTwice,
                    SettlementCreditedElsewhere,
                    DuplicatePaymentProof,
                    DroppedMessagesLost,
                    FloorRaiseWaiting,
                    StopNotRecorded,
                    PublicEndpointChangeNotPublished,
                    RequestsNotRecorded,
                }
            ),
            settlement: notice.settlement.map(Into::into),
            attempt_id: notice.attempt_id.map(|id| id.to_text()),
            message_id: notice.msg_id,
            counterparty: notice.counterparty.map(|peer| pubky_id_text(&peer)),
            settlement_marks: notice
                .settlement_marks
                .into_iter()
                .map(Into::into)
                .collect(),
            request_hash: notice.request_hash.map(|hash| bytes_text(&hash)),
            message_hash: notice.message_hash.map(|hash| bytes_text(&hash)),
            raised_at_ms: notice.raised_at_ms.into(),
            lost_from_ms: notice.lost_from_ms.map(Into::into),
            lost_until_ms: notice.lost_until_ms.map(Into::into),
            endpoints_withdrawn: identifiers(&notice.endpoints_withdrawn),
            endpoints_offered: identifiers(&notice.endpoints_offered),
            endpoints_changed: identifiers(&notice.endpoints_changed),
            stop: notice.stop.map(Into::into),
            request_count: notice
                .request_count
                .map(|count| case_name!(count, RequestCount { Sender, AllSenders })),
            most_counted: pubky_ids(&notice.most_counted),
        }
    }
}

/// The settlement, the bucket of settlements or the proof a notice is about.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum SettlementSubjectView {
    /// A bucket.
    Bucket {
        /// Its number.
        number: u16,
    },
    /// A write that changed a bucket.
    Changed {
        /// The bucket's number.
        bucket: u16,
        /// The App ID of the app that wrote it.
        writer: String,
        /// The generation of the write.
        generation: WholeNumber,
        /// Its position in that generation.
        sequence: WholeNumber,
        /// The hash of what was written.
        item_hash: String,
    },
    /// A settlement credited more than once.
    Conflicting {
        /// The bucket's number.
        bucket: u16,
        /// The settlement.
        settlement: String,
    },
    /// A settlement.
    Tag {
        /// Its tag.
        tag: String,
    },
    /// The proof of a payment for a request.
    RequestedProof {
        /// The key of the activity record.
        record: String,
        /// The proof's hash.
        proof: String,
    },
    /// A proof whose settlement is credited to something else already.
    CreditedElsewhere {
        /// The key of the activity record that isn't credited.
        record: String,
        /// The proof's hash.
        proof: String,
    },
    /// A second payment for one request.
    DuplicateProof {
        /// The key of the activity record.
        record: String,
    },
    /// A subject this version doesn't know.
    Other,
}

impl From<SettlementSubject> for SettlementSubjectView {
    fn from(subject: SettlementSubject) -> Self {
        match subject {
            SettlementSubject::Bucket(number) => Self::Bucket { number },
            SettlementSubject::Changed {
                bucket,
                writer,
                application,
            } => Self::Changed {
                bucket,
                writer: bytes_text(&writer),
                generation: application.generation.into(),
                sequence: application.seq.into(),
                item_hash: bytes_text(&application.item_hash),
            },
            SettlementSubject::Conflicting { bucket, settlement } => Self::Conflicting {
                bucket,
                settlement: bytes_text(&settlement),
            },
            SettlementSubject::Tag(tag) => Self::Tag {
                tag: bytes_text(&tag),
            },
            SettlementSubject::RequestedProof { record, proof } => Self::RequestedProof {
                record: bytes_text(&record),
                proof: bytes_text(&proof),
            },
            SettlementSubject::CreditedElsewhere { record, proof } => Self::CreditedElsewhere {
                record: bytes_text(&record),
                proof: bytes_text(&proof),
            },
            SettlementSubject::DuplicateProof { record } => Self::DuplicateProof {
                record: bytes_text(&record),
            },
            _ => Self::Other,
        }
    }
}

/// One credit of a settlement (Paykit wire 5.7).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettlementMarkView {
    /// The settlement.
    pub settlement: String,
    /// What it was credited to: 1 for a one-time request, 2 for a Billing Period, 3 for a payment
    /// without a request.
    pub occurrence_kind: u8,
    /// The tag of that request, period or payment.
    pub occurrence: String,
}

impl From<SettlementMark> for SettlementMarkView {
    fn from(mark: SettlementMark) -> Self {
        Self {
            settlement: bytes_text(&mark.settlement),
            occurrence_kind: mark.kind,
            occurrence: bytes_text(&mark.occurrence),
        }
    }
}

/// What the user may have to stop again.
#[derive(Serialize)]
#[serde(tag = "kind")]
pub enum StopSubjectView {
    /// A request made to the user.
    Request {
        /// The request.
        id: RequestIdView,
    },
    /// A request the user sent.
    SentRequest {
        /// The key of its activity record.
        record: String,
    },
    /// An Allowance.
    Allowance {
        /// The key of its record.
        record: String,
    },
    /// A subject this version doesn't know.
    Other,
}

impl From<StopSubject> for StopSubjectView {
    fn from(stop: StopSubject) -> Self {
        match stop {
            StopSubject::Request(request) => Self::Request { id: request.into() },
            StopSubject::SentRequest { record } => Self::SentRequest {
                record: bytes_text(&record),
            },
            StopSubject::Allowance { record } => Self::Allowance {
                record: bytes_text(&record),
            },
            _ => Self::Other,
        }
    }
}
