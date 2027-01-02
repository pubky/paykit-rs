//! What happened in the wallet, for the page to show or act on ([`AppEvent`]).
//!
//! The host stores what an event says, then acknowledges the events up to its ID. Every event that
//! waits for that has its ID here, also one without fields: none could otherwise be acknowledged,
//! and it would come again at each start.

use pubky_dispatch_client::app::{
    Alarm, AppEvent, CertificateRefusal, DropReason, EntryReceipt, ListsLeftOut, RecordBaseCause,
    RecoveryNotice, StoredMessageIdentity, WaitingReason,
};
use pubky_dispatch_core::http::NoticeReason;
use serde::Serialize;

use super::case_names;
use super::error::ErrorView;
use crate::input::{bytes_text, event_id_text, pubky_id_text, WholeNumber};

/// One event. A page takes a `kind` it doesn't know like `Other`: it stores the `id`, and
/// acknowledges it as usual.
#[derive(Serialize)]
pub struct EventView {
    /// The ID to acknowledge it by ([`input::event_id`](crate::input::event_id)). `null` only for
    /// an event the wallet doesn't keep, which needs no acknowledgement.
    pub id: Option<String>,
    /// What it is about: `Inbox`, `Delivery`, `Record`, `Key`, `Account` or `Recovery`, and `Other`
    /// for an event this version doesn't know.
    pub family: &'static str,
    /// What happened, by the name the event has in the Swift and Kotlin bindings, such as
    /// `Rotated`, also when it has no fields here. `Other` for an event this version doesn't know.
    pub kind: &'static str,
    /// The fields of its `kind`, beside the members above.
    #[serde(flatten)]
    pub fields: Option<EventFieldsView>,
}

impl From<AppEvent> for EventView {
    fn from(event: AppEvent) -> Self {
        let id = event.id().map(event_id_text);
        let (family, kind) = family_and_name(&event);
        Self {
            id,
            family,
            kind,
            fields: EventFieldsView::of(event),
        }
    }
}

/// The function that gives the family of an event in the Swift and Kotlin bindings and its name there,
/// and the list of every pair it gives.
macro_rules! families {
    ($($family:ident { $($name:ident),+ $(,)? })+) => {
        fn family_and_name(event: &AppEvent) -> (&'static str, &'static str) {
            match event {
                $($(AppEvent::$name { .. } => (stringify!($family), stringify!($name)),)+)+
                _ => OTHER,
            }
        }

        /// The families and names that [`family_and_name`] gives.
        #[cfg(all(test, not(target_arch = "wasm32")))]
        pub(super) const EVENTS: &[(&str, &str)] =
            &[$($((stringify!($family), stringify!($name)),)+)+ OTHER];
    };
}

/// An event this version doesn't know.
const OTHER: (&str, &str) = ("Other", "Other");

families! {
    Inbox {
        MessageReceived, MessageDropped, Duplicate, Held, ProtocolDeferred, StoreFailing,
        Parked, EffectRefused, EffectUncertain, ReleasedDuplicate, StoredEntryDropped,
        Unparked, Unopenable, Unreadable, OwedCallHeld, HeldCursorAhead, Missed,
        ContinuityUnverified,
    }
    Delivery {
        MessageAccepted, MessageUndelivered, DeliveryUnknown, UnreachableApp, ResendAfterLoss,
        KeptBatchApplied, KeptBatchSignedAgain, KeptBatchesWaiting, KeptBatchDropped,
        BatchRefused, LocalWritesRefused, PushRegistered, PushRemoved,
    }
    Record {
        RecordChanged, WriteNotTaken, RecordShownOlder, WriteFlagged, RecordUncheckable,
        SeenMarksIncomplete, RecordDivergent, PutBackWaits, PutBackRefused, ClaimChanged,
        ClaimPinDiffers, AttemptDropped, AttemptNotHeld,
    }
    Key {
        Rotated, RotationLost, KeysDeleted, AwaitingDeviceSync, AwaitingKeys, ReopeningOwed,
        KeysThrough, BundlePartSkipped, FullBundleRequested, ListingWaitsForKey,
        ReceiveKeyRolledBack, KeysDestroyed,
    }
    Account {
        Alarm, AlarmEnded, RegisteredElsewhere, IdentityUpdated, RenewalSeen, CertificateTaken,
        MemberDropped, MemberChanged, CertificateRefused, RecordPublishFailed, RecordEditsHeld,
        RecordBaseUnread, OwnRecordConflict, Removed, Left, AccountGone, AccountBack, ClockSkew,
        PeerEquivocation, DenyListChangeRefused, ListsUnverified, ListsDiffer,
    }
    Recovery {
        RecoveryRequired, RecoveryNoticeCleared, BackupRefused, RestoreLeftBehind,
        MessagesHeldAtRestore, ProviderChanged, ProviderFollowed, ProviderChangeSuperseded,
        Moved, MoveCancelled, ProviderLost, ProviderRecovered, RecoveryDenyListFull,
        EvidenceUploaded, EvidenceRefused,
    }
}

/// The fields of an event, in a case named like its `kind`. The events the host guide tells a host
/// to act on have them, and every other comes with its `kind` alone. So does one that asks for a
/// call this crate doesn't have, such as a backup or a push registration, and one that says all
/// with its name: `ListingWaitsForKey`, when the wallet's records can't be listed until the
/// identity's signer stores a key.
#[derive(Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
pub enum EventFieldsView {
    /// A message was received and is recorded.
    MessageReceived {
        /// Its entry in the inbox.
        receipt: EntryReceiptView,
        /// The entry's position in the feed.
        seq: WholeNumber,
        /// The kind of the message, such as `paykit.private_payment_list`.
        message_kind: String,
        /// The message's ID.
        msg_id: String,
        /// The sender's Pubky ID.
        sender: String,
    },
    /// A message waits for something missing, such as a record that can't be read yet. Until no
    /// read reports it, what the wallet shows isn't complete.
    ProtocolDeferred {
        /// The entry's position in the feed.
        seq: WholeNumber,
        /// The entry's local ID, once it is stored.
        stored_id: Option<WholeNumber>,
        /// The protocol the message is for.
        protocol: String,
        /// Why it waits, with no content.
        reason: String,
    },
    /// The store keeps failing for a message: repair it or free space, then receive again.
    StoreFailing {
        /// The entry's position in the feed.
        seq: WholeNumber,
        /// The entry's local ID, once it is stored.
        stored_id: Option<WholeNumber>,
        /// How many reads in a row failed.
        reads: u32,
        /// When the first of them did, in Unix milliseconds of the device.
        since_ms: WholeNumber,
        /// How the store failed.
        failure: Box<EventStoreFailureView>,
    },
    /// A message that waited in the store was dropped and never processed.
    StoredEntryDropped {
        /// The entry's local ID.
        stored_id: WholeNumber,
        /// The entry's position in the feed of `generation`.
        seq: WholeNumber,
        /// The generation it was read at.
        generation: WholeNumber,
        /// The sender's Pubky ID.
        sender: String,
        /// When the inbox accepted it, in Unix milliseconds.
        accepted_at_ms: WholeNumber,
        /// Why it was dropped.
        reason: DropReasonView,
        /// What it waited for.
        waiting: WaitingReasonView,
        /// The message.
        message: StoredMessageView,
        /// Whether the sender was checked before it was stored.
        sender_verified: bool,
        /// Its entry in the inbox.
        receipt: EntryReceiptView,
        /// The ID of this loss, which stays the same when a restore gives the event another `id`.
        notice_id: String,
    },
    /// A message was given up before it was delivered.
    MessageUndelivered {
        /// The message's ID.
        msg_id: String,
        /// Whether the recipient had it already, and only sending it again was given up.
        resend: bool,
    },
    /// A message was given up, and may have been delivered.
    DeliveryUnknown {
        /// The message's ID.
        msg_id: String,
    },
    /// Changes kept for the Dispatch couldn't be sent yet.
    KeptBatchesWaiting {
        /// How many.
        kept: WholeNumber,
        /// The Dispatch's error code, if it answered with one.
        code: Option<String>,
    },
    /// A kept change was dropped, and may have been applied.
    KeptBatchDropped {
        /// The batch's ID, as the failed call named it.
        batch_id: String,
    },
    /// The Dispatch refused a kept change.
    BatchRefused {
        /// The batch's ID, as the failed call named it.
        batch_id: String,
        /// The Dispatch's error code.
        code: String,
    },
    /// An app of the user wrote a record that breaks a rule.
    WriteFlagged {
        /// The record's key.
        key: String,
        /// The App ID of the app that wrote it.
        writer: String,
        /// The rule, with no content.
        reason: String,
    },
    /// After a restore, a record seen before can be checked as new.
    SeenMarksIncomplete {
        /// The protocol it concerns.
        protocol: String,
    },
    /// The wallet stopped on an alarm.
    Alarm {
        /// The alarm.
        value: AlarmView,
    },
    /// The alarm is over: stop showing it.
    AlarmEnded {
        /// The alarm that ended.
        alarm: AlarmView,
        /// The generation the wallet follows now.
        generation: WholeNumber,
    },
    /// Another device uses this app. The user can remove the app in their signer if it isn't
    /// theirs.
    RegisteredElsewhere {
        /// The number of the key that device registered.
        n: WholeNumber,
        /// When, in Unix milliseconds of the service, if known.
        at_ms: Option<WholeNumber>,
    },
    /// The app can't run with the certificate its signer renewed: it needs an updated approval.
    CertificateRefused {
        /// When that certificate was issued, in Unix milliseconds.
        issued_at: WholeNumber,
        /// Why it was refused.
        refusal: CertificateRefusalView,
    },
    /// Changes of the app's record are held for the protocols named. The wallet takes its own.
    RecordEditsHeld {
        /// The protocols.
        protocols: Vec<String>,
        /// Whether the message kinds the app accepts are among the changes.
        accepts_changed: bool,
    },
    /// The app's record at the Dispatch couldn't be read after a restore. The user has nothing to
    /// do.
    RecordBaseUnread {
        /// Why: `EntryUnverified`, `CertificateRefused` or `OtherCertificate`.
        cause: &'static str,
    },
    /// Some of the contacts or reply grants aren't confirmed yet. Only for a log.
    ListsUnverified {
        /// How many contacts.
        kept: WholeNumber,
        /// How many reply grants.
        replies: WholeNumber,
        /// Whether the contacts came from the upload after a provider loss.
        contributed: bool,
        /// What a restored backup left out: `Nothing`, `KeptAndReplies` or `Everything`.
        left_out: &'static str,
    },
    /// The lists at the Dispatch differ from those the app knew. Only for a log.
    ListsDiffer {
        /// How many contacts and blocks were added back.
        added: WholeNumber,
        /// How many contacts the Dispatch has that the app never saw added.
        unverified_kept_peers: WholeNumber,
        /// How many invite codes were withdrawn.
        withdrawn_codes: WholeNumber,
    },
    /// The Dispatch says that the account needs a recovery.
    RecoveryRequired {
        /// Its notice.
        notice: RecoveryNoticeView,
    },
    /// The recovery notice no longer holds.
    RecoveryNoticeCleared {
        /// The generation the notice was for.
        generation: WholeNumber,
    },
    /// A restore couldn't keep everything.
    RestoreLeftBehind {
        /// How many events it left behind.
        duty_events: WholeNumber,
        /// How many calls to a protocol.
        owed_calls: WholeNumber,
        /// How many changes of the app's record. Show the record, so the user can make them again.
        record_edits: WholeNumber,
    },
    /// A restore holds messages until the wallet decides on each. The host acts on the report's
    /// `heldMessages` instead.
    MessagesHeldAtRestore {
        /// How many.
        held: WholeNumber,
    },
}

impl EventFieldsView {
    /// The fields of `event`, `None` for one that comes without any.
    fn of(event: AppEvent) -> Option<Self> {
        Some(match event {
            AppEvent::MessageReceived {
                receipt,
                seq,
                kind,
                msg_id,
                sender,
                ..
            } => Self::MessageReceived {
                receipt: receipt.into(),
                seq: seq.into(),
                message_kind: kind,
                msg_id,
                sender: pubky_id_text(&sender),
            },
            AppEvent::ProtocolDeferred {
                seq,
                stored_id,
                protocol,
                reason,
                ..
            } => Self::ProtocolDeferred {
                seq: seq.into(),
                stored_id: stored_id.map(Into::into),
                protocol,
                reason: reason.into(),
            },
            AppEvent::StoreFailing {
                seq,
                stored_id,
                reads,
                since_ms,
                failure,
                ..
            } => Self::StoreFailing {
                seq: seq.into(),
                stored_id: stored_id.map(Into::into),
                reads,
                since_ms: since_ms.into(),
                failure: Box::new(EventStoreFailureView {
                    error: ErrorView::without_failure(&failure.error().clone().into()),
                    of_entry: failure.is_of_entry(),
                }),
            },
            AppEvent::StoredEntryDropped {
                stored_id,
                seq,
                generation,
                sender,
                accepted_at_ms,
                reason,
                waiting,
                message,
                sender_verified,
                receipt,
                notice_id,
                ..
            } => Self::StoredEntryDropped {
                stored_id: stored_id.into(),
                seq: seq.into(),
                generation: generation.into(),
                sender: pubky_id_text(&sender),
                accepted_at_ms: accepted_at_ms.into(),
                reason: reason.into(),
                waiting: waiting.into(),
                message: message.into(),
                sender_verified,
                receipt: receipt.into(),
                notice_id: event_id_text(notice_id),
            },
            AppEvent::MessageUndelivered { msg_id, resend, .. } => {
                Self::MessageUndelivered { msg_id, resend }
            }
            AppEvent::DeliveryUnknown { msg_id, .. } => Self::DeliveryUnknown { msg_id },
            AppEvent::KeptBatchesWaiting { kept, code, .. } => Self::KeptBatchesWaiting {
                kept: kept.into(),
                code,
            },
            AppEvent::KeptBatchDropped { batch_id, .. } => Self::KeptBatchDropped {
                batch_id: bytes_text(&batch_id),
            },
            AppEvent::BatchRefused { batch_id, code, .. } => Self::BatchRefused {
                batch_id: bytes_text(&batch_id),
                code,
            },
            AppEvent::WriteFlagged {
                key,
                writer,
                reason,
                ..
            } => Self::WriteFlagged {
                key: bytes_text(&key),
                writer: bytes_text(&writer),
                reason,
            },
            AppEvent::SeenMarksIncomplete { protocol, .. } => {
                Self::SeenMarksIncomplete { protocol }
            }
            AppEvent::Alarm(alarm) => Self::Alarm {
                value: alarm.into(),
            },
            AppEvent::AlarmEnded {
                alarm, generation, ..
            } => Self::AlarmEnded {
                alarm: alarm.into(),
                generation: generation.into(),
            },
            AppEvent::RegisteredElsewhere { n, at_ms, .. } => Self::RegisteredElsewhere {
                n: n.into(),
                at_ms: at_ms.map(Into::into),
            },
            AppEvent::CertificateRefused {
                issued_at, refusal, ..
            } => Self::CertificateRefused {
                issued_at: issued_at.into(),
                refusal: refusal.into(),
            },
            AppEvent::RecordEditsHeld {
                protocols,
                accepts_changed,
                ..
            } => Self::RecordEditsHeld {
                protocols,
                accepts_changed,
            },
            AppEvent::RecordBaseUnread { cause, .. } => Self::RecordBaseUnread {
                cause: record_base_cause(cause),
            },
            AppEvent::ListsUnverified {
                kept,
                replies,
                contributed,
                left_out,
                ..
            } => Self::ListsUnverified {
                kept: kept.into(),
                replies: replies.into(),
                contributed,
                left_out: lists_left_out(left_out),
            },
            AppEvent::ListsDiffer {
                added,
                unverified_kept_peers,
                withdrawn_codes,
                ..
            } => Self::ListsDiffer {
                added: added.into(),
                unverified_kept_peers: unverified_kept_peers.into(),
                withdrawn_codes: withdrawn_codes.into(),
            },
            AppEvent::RecoveryRequired { notice, .. } => Self::RecoveryRequired {
                notice: notice.into(),
            },
            AppEvent::RecoveryNoticeCleared { generation, .. } => Self::RecoveryNoticeCleared {
                generation: generation.into(),
            },
            AppEvent::RestoreLeftBehind {
                duty_events,
                owed_calls,
                record_edits,
                ..
            } => Self::RestoreLeftBehind {
                duty_events: duty_events.into(),
                owed_calls: owed_calls.into(),
                record_edits: record_edits.into(),
            },
            AppEvent::MessagesHeldAtRestore { msg_ids, .. } => Self::MessagesHeldAtRestore {
                held: msg_ids.len().into(),
            },
            _ => return None,
        })
    }
}

case_names! {
    fn record_base_cause(RecordBaseCause) in RECORD_BASE_CAUSES {
        EntryUnverified,
        CertificateRefused,
        OtherCertificate,
        _ => "Other",
    }
}

case_names! {
    fn lists_left_out(ListsLeftOut) in LISTS_LEFT_OUT {
        Nothing,
        KeptAndReplies,
        Everything,
    }
}

case_names! {
    fn recovery_reason(NoticeReason) in RECOVERY_REASONS {
        Behind,
        Fork,
        MarkLost,
    }
}

/// An inbox entry as the Dispatch showed it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryReceiptView {
    /// The entry's ID.
    pub entry_id: String,
    /// The hash of the invite code the message used, if it used one.
    pub invite_code_hash: Option<String>,
    /// The key of the service that signed the answer.
    pub service_key: String,
    /// The time of the answer, in Unix milliseconds.
    pub read_at_ms: WholeNumber,
}

impl From<EntryReceipt> for EntryReceiptView {
    fn from(receipt: EntryReceipt) -> Self {
        Self {
            entry_id: bytes_text(&receipt.entry_id),
            invite_code_hash: receipt.invite_code_hash.map(|hash| bytes_text(&hash)),
            service_key: bytes_text(&receipt.service_key),
            read_at_ms: receipt.read_at_ms.into(),
        }
    }
}

/// How the store failed for a message.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventStoreFailureView {
    /// The failure, a `Storage` error.
    pub error: ErrorView,
    /// Whether the store fails for this message every time.
    pub of_entry: bool,
}

/// A message that was dropped, without its content.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredMessageView {
    /// The App ID of the app that signed it.
    pub app_id: String,
    /// Its ID.
    pub msg_id: String,
    /// Its kind.
    pub kind: String,
    /// The hash of what was signed.
    pub hash: String,
    /// The hash of the sender's certificate.
    pub certificate_hash: String,
}

impl From<StoredMessageIdentity> for StoredMessageView {
    fn from(message: StoredMessageIdentity) -> Self {
        Self {
            app_id: bytes_text(&message.app_id),
            msg_id: message.msg_id,
            kind: message.kind,
            hash: bytes_text(&message.hash),
            certificate_hash: bytes_text(&message.certificate_hash),
        }
    }
}

/// Why a message that waited was dropped.
#[derive(Serialize)]
#[serde(tag = "kind")]
pub enum DropReasonView {
    /// It waited too long.
    Age,
    /// Too many messages of its sender waited.
    PerSender,
    /// Too many messages waited.
    Total,
    /// It broke a rule when it was tried again.
    Rules {
        /// The check it failed (Dispatch wire 5.1).
        check: u8,
    },
    /// A reason this version doesn't know.
    Other,
}

impl From<DropReason> for DropReasonView {
    fn from(reason: DropReason) -> Self {
        match reason {
            DropReason::Age => Self::Age,
            DropReason::PerSender => Self::PerSender,
            DropReason::Total => Self::Total,
            DropReason::Rules { check } => Self::Rules { check },
            _ => Self::Other,
        }
    }
}

/// What a message waited for.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum WaitingReasonView {
    /// Its sender to be looked up.
    Sender,
    /// A key.
    Key {
        /// The data epoch of the key.
        data_epoch: WholeNumber,
    },
    /// Its protocol to take it. See the host guide before acknowledging such an event.
    Admission,
}

impl From<WaitingReason> for WaitingReasonView {
    fn from(waiting: WaitingReason) -> Self {
        match waiting {
            WaitingReason::Sender => Self::Sender,
            WaitingReason::Key { data_epoch, .. } => Self::Key {
                data_epoch: data_epoch.into(),
            },
            WaitingReason::Admission => Self::Admission,
        }
    }
}

/// Why the wallet stopped (Dispatch spec 4.3, 10.1).
#[derive(Serialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum AlarmView {
    /// The service went back on what it signed.
    Rollback {
        /// The rule it broke.
        reason: String,
    },
    /// The service went back on the data of a protocol.
    ProtocolRollback {
        /// The protocol.
        protocol: String,
        /// The rule the service broke, with no content.
        reason: String,
    },
    /// The user's identity document exists twice at one version.
    Equivocation {
        /// The version.
        version: WholeNumber,
    },
    /// The user's identity document went back.
    IdentityRollback {
        /// The rule it broke.
        reason: String,
    },
    /// The service signed a time earlier than one before.
    ServiceTimeBackwards {
        /// The latest time seen, in Unix milliseconds.
        highest: WholeNumber,
        /// The earlier time.
        signed: WholeNumber,
    },
    /// An alarm this version doesn't know.
    Other,
}

impl From<Alarm> for AlarmView {
    fn from(alarm: Alarm) -> Self {
        match alarm {
            Alarm::Rollback { reason } => Self::Rollback { reason },
            Alarm::ProtocolRollback { protocol, reason } => {
                Self::ProtocolRollback { protocol, reason }
            }
            Alarm::Equivocation { version } => Self::Equivocation {
                version: version.into(),
            },
            Alarm::IdentityRollback { reason } => Self::IdentityRollback { reason },
            Alarm::ServiceTimeBackwards { highest, signed } => Self::ServiceTimeBackwards {
                highest: highest.into(),
                signed: signed.into(),
            },
            _ => Self::Other,
        }
    }
}

/// Why the app can't run with a renewed certificate.
#[derive(Serialize)]
#[serde(tag = "kind")]
pub enum CertificateRefusalView {
    /// It has a permission no protocol of the app knows.
    UnownedRoot {
        /// The permission's root.
        value: String,
    },
    /// A protocol refused it.
    Protocol {
        /// The protocol.
        protocol: String,
        /// Why, with no content.
        reason: String,
    },
    /// A reason this version doesn't know.
    Other,
}

impl From<CertificateRefusal> for CertificateRefusalView {
    fn from(refusal: CertificateRefusal) -> Self {
        match refusal {
            CertificateRefusal::UnownedRoot(value) => Self::UnownedRoot { value },
            CertificateRefusal::Protocol { protocol, reason } => {
                Self::Protocol { protocol, reason }
            }
            _ => Self::Other,
        }
    }
}

/// The Dispatch's notice that the account needs a recovery (Dispatch spec 12.6).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryNoticeView {
    /// The generation it is for.
    pub generation: WholeNumber,
    /// Why: `Behind`, `Fork` or `MarkLost`, if understood.
    pub reason: Option<&'static str>,
    /// Whether the service gave this generation up for good.
    pub permanent: bool,
    /// When this app first saw it, in Unix milliseconds of the device.
    pub first_seen_ms: WholeNumber,
    /// The time of the notice, in Unix milliseconds of the service.
    pub service_time_ms: WholeNumber,
}

impl From<RecoveryNotice> for RecoveryNoticeView {
    fn from(notice: RecoveryNotice) -> Self {
        Self {
            generation: notice.generation.into(),
            reason: notice.reason.map(recovery_reason),
            permanent: notice.permanent,
            first_seen_ms: notice.first_seen_ms.into(),
            service_time_ms: notice.service_time_ms.into(),
        }
    }
}
