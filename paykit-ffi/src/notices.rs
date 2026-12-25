use crate::{NativeWallet, WalletError};

/// What a notice tells the user.
#[derive(uniffi::Enum)]
pub enum WalletNoticeKind {
    /// "Marked failed, was paid": the payee's receipt confirms a payment whose attempt was
    /// written `failed`, and it arrived once the claim was gone, 30 days after its deadline, so
    /// it can't be recorded on the claim (Paykit spec 7.2, "What a payment method declares").
    PaidAfterFailed,
    /// The payment is held: the app's certificate no longer holds `paykit_pay`, so the app reads
    /// and writes no claim and no payer record, and the attempt waits, open, for an app holding
    /// `paykit_pay` (Paykit spec 3.1, 7.3).
    HeldWithoutPay,
    /// A message whose effect the Dispatch refused for good, kept to write into its record later,
    /// wasn't written within `KEPT_MESSAGE_MS` of its acceptance: the SDK gave it up (Dispatch spec
    /// 8.2).
    MessageGivenUp,
    /// Ordinary placement expired, but the wallet retained a hold on this Allowance because the
    /// signed message could still establish a conflict.
    AllowancePlacementExpired,
    /// The seller accepted this payer's proposal from before provider loss. The acceptance
    /// cannot open a budget. Withdrawal requires the verified live original proposal.
    AllowanceAcceptanceBeforeLoss,
    /// The seller confirmed the end of this wallet's withdrawn pre-loss proposal.
    AllowanceWithdrawalConfirmed,
    /// An original outgoing message found after restore may have reached its recipient.
    PossiblyDelivered,
    /// A counterparty's current Private Payment List was given up with an unknown outcome.
    /// For a withdrawal the counterparty may keep paying the earlier list; otherwise it may
    /// lack the list. Only the user can authorize another version.
    ListDeliveryUnknown,
    /// Messages a blocked counterparty's inbox accepted from `Notice::lost_from_ms` to
    /// `Notice::lost_until_ms`, which the app dropped for the user's block to ask for again once
    /// the counterparty is unblocked, can no longer come back: its sender keeps them no longer,
    /// or the bound on marks dropped this one (Paykit spec 8.1, "Blocked counterparties").
    BlockedMessagesLost,
    /// The settlement bucket cannot take a new mark (Paykit wire 5.7).
    SettlementBucketFull,
    /// This settlement can only be credited with the user's confirmation.
    CreditNeedsUser,
    /// An authenticated bucket omitted or raised a lower mark the wallet retained.
    SettlementMarksChanged,
    /// One settlement was credited to different occurrences.
    SettlementCreditedTwice,
    /// The settlement a payment proof names is credited to another occurrence already, so this
    /// occurrence's record keeps the proof and gets no receipt (Paykit spec 8.1 step 4).
    /// `NoticeSubject::CreditedElsewhere` names the record and the proof. It doesn't say the
    /// proof is valid: the wallet may know the settlement is credited elsewhere before its
    /// payment method checks this proof. Raised once per record and proof.
    SettlementCreditedElsewhere,
    /// The payer sent a proof of another payment for a one-time request or a Billing Period
    /// whose record holds a proof already: a duplicate payment (Paykit spec 6, "One message
    /// per role"). `NoticeSubject::DuplicateProof` names the record, and `counterparty` is the
    /// payer. The record keeps the proof it holds, the only one it can be credited by. The
    /// wallet doesn't check the second proof: the payment method shows whether that money
    /// arrived. While the record isn't credited, the second payment may be the one that was
    /// right. Raised once per record.
    DuplicatePaymentProof,
    /// A bounded recovery family discarded a window before a request covering it was delivered.
    DroppedMessagesLost,
    /// A block floor raise the wallet owes, or the floor's rewrite, isn't written yet: until it
    /// is, an unblocked sender's one-time requests wait and it is asked nothing, while a
    /// widening's raise waits no one is asked to re-send, and while the floor needs rewriting
    /// no one-time request is paid automatically. The wallet tries again at the next receive,
    /// then after a wait of one minute doubling to ten, ended early when the floor changes or
    /// becomes readable or a new raise is owed.
    /// Shown once per load while it stands; it goes when the write is made.
    FloorRaiseWaiting,
    /// The record no longer shows this stop, and the request or Allowance is still open
    /// (Paykit spec 7.2).
    StopNotRecorded,
    /// A change of the app's public endpoints saved and not signed wasn't published after a
    /// restart or a restore (Paykit spec 4): withdraw again the endpoints it names to withdraw;
    /// ask the user before making its offers and payload changes again.
    PublicEndpointChangeNotPublished,
    /// A request of `counterparty` wasn't recorded: the wallet holds as many requests not yet
    /// accepted as the limit allows, of that sender or of all senders together, as
    /// `request_count` says (Paykit spec 8.1). Nothing of it was kept. Told once per sender,
    /// and again only after the wallet recorded a request of that sender since. For the count
    /// of all senders, `most_counted` names the senders holding the most: the user can block
    /// one that floods.
    RequestsNotRecorded,
    /// A native case that this binding does not recognize.
    Other,
}

/// Which count a request left out reached (Paykit spec 8.1).
#[derive(uniffi::Enum)]
pub enum WalletRequestCount {
    /// The sender's own: 128 requests not yet accepted.
    Sender,
    /// That of all senders together: 512.
    AllSenders,
    /// A native case that this binding does not recognize.
    Other,
}

impl From<paykit_sdk::RequestCount> for WalletRequestCount {
    fn from(count: paykit_sdk::RequestCount) -> Self {
        match count {
            paykit_sdk::RequestCount::Sender => Self::Sender,
            paykit_sdk::RequestCount::AllSenders => Self::AllSenders,
            _ => Self::Other,
        }
    }
}
impl From<paykit_sdk::NoticeKind> for WalletNoticeKind {
    fn from(k: paykit_sdk::NoticeKind) -> Self {
        use paykit_sdk::NoticeKind as K;
        match k {
            K::PaidAfterFailed => Self::PaidAfterFailed,
            K::HeldWithoutPay => Self::HeldWithoutPay,
            K::MessageGivenUp => Self::MessageGivenUp,
            K::AllowancePlacementExpired => Self::AllowancePlacementExpired,
            K::AllowanceAcceptanceBeforeLoss => Self::AllowanceAcceptanceBeforeLoss,
            K::AllowanceWithdrawalConfirmed => Self::AllowanceWithdrawalConfirmed,
            K::StopNotRecorded => Self::StopNotRecorded,
            K::PossiblyDelivered => Self::PossiblyDelivered,
            K::ListDeliveryUnknown => Self::ListDeliveryUnknown,
            K::BlockedMessagesLost => Self::BlockedMessagesLost,
            K::SettlementBucketFull => Self::SettlementBucketFull,
            K::CreditNeedsUser => Self::CreditNeedsUser,
            K::SettlementMarksChanged => Self::SettlementMarksChanged,
            K::SettlementCreditedTwice => Self::SettlementCreditedTwice,
            K::SettlementCreditedElsewhere => Self::SettlementCreditedElsewhere,
            K::DuplicatePaymentProof => Self::DuplicatePaymentProof,
            K::DroppedMessagesLost => Self::DroppedMessagesLost,
            K::FloorRaiseWaiting => Self::FloorRaiseWaiting,
            K::PublicEndpointChangeNotPublished => Self::PublicEndpointChangeNotPublished,
            K::RequestsNotRecorded => Self::RequestsNotRecorded,
            _ => Self::Other,
        }
    }
}
/// The durable settlement or proof a wallet notice identifies.
#[derive(uniffi::Enum)]
pub enum NoticeSubject {
    /// A settlement bucket needs the host's attention.
    Bucket {
        /// The affected settlement bucket number.
        number: u16,
    },
    /// A particular authenticated write changed a settlement bucket.
    Changed {
        /// The settlement bucket number.
        bucket: u16,
        /// The writing app's App ID.
        writer: Vec<u8>,
        /// The provider generation that dated the change.
        generation: u64,
        /// The sequence of the authenticated change.
        sequence: u64,
        /// The hash of the authenticated item.
        item_hash: Vec<u8>,
    },
    /// More than one occurrence claims this settlement.
    Conflicting {
        /// The settlement bucket number.
        bucket: u16,
        /// The settlement ID with conflicting occurrences.
        settlement: Vec<u8>,
    },
    /// The notice identifies a settlement by its tag.
    Tag {
        /// The settlement tag.
        tag: Vec<u8>,
    },
    /// A payment proof for the named request needs attention.
    RequestedProof {
        /// The protected activity record holding the proof.
        record: Vec<u8>,
        /// The original payment proof's hash.
        proof: Vec<u8>,
    },
    /// A payment proof whose settlement is credited to another occurrence already
    /// (`WalletNoticeKind::SettlementCreditedElsewhere`).
    CreditedElsewhere {
        /// The payee activity record of the occurrence not credited.
        record: Vec<u8>,
        /// The signed payment proof's hash.
        proof: Vec<u8>,
    },
    /// The occurrence a second payment's proof came for
    /// (`WalletNoticeKind::DuplicatePaymentProof`).
    DuplicateProof {
        /// The payee activity record of the occurrence.
        record: Vec<u8>,
    },
    /// A native case that this binding does not recognize.
    Other,
}
impl From<paykit_sdk::SettlementSubject> for NoticeSubject {
    fn from(s: paykit_sdk::SettlementSubject) -> Self {
        use paykit_sdk::SettlementSubject as S;
        match s {
            S::Bucket(n) => Self::Bucket { number: n },
            S::Changed {
                bucket,
                writer,
                application,
                ..
            } => Self::Changed {
                bucket,
                writer: writer.into(),
                generation: application.generation,
                sequence: application.seq,
                item_hash: application.item_hash.into(),
            },
            S::Conflicting {
                bucket, settlement, ..
            } => Self::Conflicting {
                bucket,
                settlement: settlement.into(),
            },
            S::Tag(tag) => Self::Tag { tag: tag.into() },
            S::RequestedProof { record, proof, .. } => Self::RequestedProof {
                record: record.into(),
                proof: proof.into(),
            },
            S::CreditedElsewhere { record, proof } => Self::CreditedElsewhere {
                record: record.into(),
                proof: proof.into(),
            },
            S::DuplicateProof { record } => Self::DuplicateProof {
                record: record.into(),
            },
            _ => Self::Other,
        }
    }
}
/// What a `StopNotRecorded` notice asks the user to stop again, as the call that stops it
/// takes it (Paykit spec 7.2). One counterparty can have several requests or Allowances open
/// at once, so the notice names the one its held stop was for.
#[derive(uniffi::Enum)]
pub enum StopSubject {
    /// A request this identity was asked to pay: `cancel_request` or `reject_request` stops it
    /// again.
    Request {
        /// The request, by its payee and request hash.
        id: crate::payments::RequestId,
    },
    /// A request this identity sent: `cancel_sent_request` stops it again.
    SentRequest {
        /// The record key of its payee activity record.
        record: Vec<u8>,
    },
    /// An Allowance: `end_allowance` ends it again.
    Allowance {
        /// The record key of its `allowances` record.
        record: Vec<u8>,
    },
    /// A native case that this binding does not recognize.
    Other,
}
impl From<paykit_sdk::StopSubject> for StopSubject {
    fn from(s: paykit_sdk::StopSubject) -> Self {
        use paykit_sdk::StopSubject as S;
        match s {
            S::Request(id) => Self::Request { id: id.into() },
            S::SentRequest { record } => Self::SentRequest {
                record: record.into(),
            },
            S::Allowance { record } => Self::Allowance {
                record: record.into(),
            },
            _ => Self::Other,
        }
    }
}
/// One settlement mark of a `settlements` bucket (Paykit wire 5.7): a settlement the identity
/// has credited, and the occurrence it was credited to.
#[derive(uniffi::Record)]
pub struct SettlementMark {
    /// Bytes 2 to 13 of the settlement's tag (`derive::mark_settlement_tag`).
    pub settlement: Vec<u8>,
    /// The occurrence's kind: 1 a one-time request, 2 a Billing Period, 3 a payment without a
    /// request, any other a kind of a later version.
    pub occurrence_kind: u8,
    /// The occurrence's tag (`derive::occurrence_tag`).
    pub occurrence: Vec<u8>,
}
/// A notice for the host to show, until it acknowledges it (`Paykit::acknowledge_notice`).
#[derive(uniffi::Record)]
pub struct WalletNotice {
    /// Its stable ID, which `Paykit::acknowledge_notice` takes.
    pub id: String,
    /// What it tells.
    pub kind: WalletNoticeKind,
    /// The bucket or settlement of a payee warning, when applicable.
    pub settlement: Option<NoticeSubject>,
    /// The attempt it is about; `None` for a notice about a message.
    pub attempt_id: Option<String>,
    /// The signed message ID associated with the notice, if present.
    pub message_id: Option<String>,
    /// The counterparty: the payee of an attempt, the message's sender, or, for an own answer
    /// given up, its payee.
    pub counterparty: Option<Vec<u8>>,
    /// The conflicting marks when one settlement names more than one occurrence.
    pub settlement_marks: Vec<SettlementMark>,
    /// The request paid or named, `None` for none.
    pub request_hash: Option<Vec<u8>>,
    /// The signed JSON hash of a possibly delivered outgoing message.
    pub message_hash: Option<Vec<u8>>,
    /// When it was raised, in Unix milliseconds: the highest service time the app had verified
    /// then, 0 before any.
    pub raised_at_ms: u64,
    /// For `NoticeKind::BlockedMessagesLost` or `NoticeKind::DroppedMessagesLost`: the earliest
    /// acceptance time of what can no longer come back.
    pub lost_from_ms: Option<u64>,
    /// For `NoticeKind::BlockedMessagesLost` or `NoticeKind::DroppedMessagesLost`: the latest
    /// such time.
    pub lost_until_ms: Option<u64>,
    /// For `NoticeKind::PublicEndpointChangeNotPublished`: the endpoints to withdraw again.
    pub endpoints_withdrawn: Vec<String>,
    /// For `NoticeKind::PublicEndpointChangeNotPublished`: the endpoints to offer again, when
    /// the user asks.
    pub endpoints_offered: Vec<String>,
    /// For `NoticeKind::PublicEndpointChangeNotPublished`: the endpoints whose new payload to
    /// set again, when the user asks.
    pub endpoints_changed: Vec<String>,
    /// For `NoticeKind::StopNotRecorded`: the request or Allowance to stop again, always given
    /// for that kind and never for another.
    pub stop: Option<StopSubject>,
    /// For `RequestsNotRecorded`: the count the request reached, always given for that kind
    /// and never for another.
    pub request_count: Option<WalletRequestCount>,
    /// For `RequestsNotRecorded` at `AllSenders`: the senders holding the most counted
    /// requests, most first, at most 8; empty otherwise.
    pub most_counted: Vec<Vec<u8>>,
}
#[uniffi::export]
impl NativeWallet {
    /// List the Paykit notices awaiting individual acknowledgment.
    pub async fn notices(&self) -> Result<Vec<WalletNotice>, WalletError> {
        self.read_wallet(|app| {
            Box::pin(async move {
                Ok(app
                    .notices()
                    .await?
                    .into_iter()
                    .map(|n| WalletNotice {
                        id: n.id,
                        kind: n.kind.into(),
                        settlement: n.settlement.map(Into::into),
                        attempt_id: n.attempt_id.map(|id| id.to_text()),
                        message_id: n.msg_id,
                        counterparty: n.counterparty.map(Vec::from),
                        settlement_marks: n
                            .settlement_marks
                            .into_iter()
                            .map(|mark| SettlementMark {
                                settlement: mark.settlement.into(),
                                occurrence_kind: mark.kind,
                                occurrence: mark.occurrence.into(),
                            })
                            .collect(),
                        request_hash: n.request_hash.map(Vec::from),
                        message_hash: n.message_hash.map(Vec::from),
                        raised_at_ms: n.raised_at_ms,
                        lost_from_ms: n.lost_from_ms,
                        lost_until_ms: n.lost_until_ms,
                        endpoints_withdrawn: n
                            .endpoints_withdrawn
                            .iter()
                            .map(|id| id.as_str().to_owned())
                            .collect(),
                        endpoints_offered: n
                            .endpoints_offered
                            .iter()
                            .map(|id| id.as_str().to_owned())
                            .collect(),
                        endpoints_changed: n
                            .endpoints_changed
                            .iter()
                            .map(|id| id.as_str().to_owned())
                            .collect(),
                        stop: n.stop.map(Into::into),
                        request_count: n.request_count.map(Into::into),
                        most_counted: n.most_counted.iter().map(|s| s.to_vec()).collect(),
                    })
                    .collect())
            })
        })
        .await
    }
    /// Acknowledge the notice after handling its effects durably.
    pub async fn acknowledge_notice(&self, id: String) -> Result<(), WalletError> {
        self.read_wallet(move |app| Box::pin(async move { Ok(app.acknowledge_notice(&id).await?) }))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_notice_maps_settlement_credited_elsewhere() {
        assert!(matches!(
            WalletNoticeKind::from(paykit_sdk::NoticeKind::SettlementCreditedElsewhere),
            WalletNoticeKind::SettlementCreditedElsewhere
        ));
        assert!(matches!(
            NoticeSubject::from(paykit_sdk::SettlementSubject::CreditedElsewhere {
                record: [6; 32],
                proof: [7; 32],
            }),
            NoticeSubject::CreditedElsewhere { record, proof }
                if record == [6; 32] && proof == [7; 32]
        ));
    }

    #[test]
    fn test_notice_maps_duplicate_payment_proof() {
        assert!(matches!(
            WalletNoticeKind::from(paykit_sdk::NoticeKind::DuplicatePaymentProof),
            WalletNoticeKind::DuplicatePaymentProof
        ));
        assert!(matches!(
            NoticeSubject::from(paykit_sdk::SettlementSubject::DuplicateProof {
                record: [6; 32],
            }),
            NoticeSubject::DuplicateProof { record } if record == [6; 32]
        ));
    }

    #[test]
    fn test_notice_keeps_other_settlement_subjects_distinct() {
        assert!(matches!(
            NoticeSubject::from(paykit_sdk::SettlementSubject::RequestedProof {
                record: [6; 32],
                proof: [7; 32],
            }),
            NoticeSubject::RequestedProof { record, proof }
                if record == [6; 32] && proof == [7; 32]
        ));
        assert!(matches!(
            WalletNoticeKind::from(paykit_sdk::NoticeKind::SettlementCreditedTwice),
            WalletNoticeKind::SettlementCreditedTwice
        ));
    }
}
