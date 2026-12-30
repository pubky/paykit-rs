//! Reading and writing Paykit's shared records through the client (Paykit spec 6, Paykit
//! wire 5): every record is bound before it is acted on, its key recomputed from what its
//! messages name through the client, which blinds with the identity's naming key (Dispatch
//! wire 1.5), and every write is the client's compare-and-swap.
//!
//! A message whose sending changes a record is signed first, then the record's next value
//! is built from the signed message, holding its stored copy, and the record write and the
//! message go in one batch ([`Paykit::send_with_record`]): the message is queued only if
//! the write is applied, and the write is never made without the message (Dispatch spec 8.2).
//!
//! A request, reply or proof records original delivery intent when its batch queues it.
//! For a rejection or cancellation held locally, the batch writes a held answer
//! ([`Paykit::record_held`]). Its original installation can send it after release.
//! A restored wallet reconciles the signed message's disposition through its notices
//! (Paykit spec 7.2). A receipt may also be recorded without requesting delivery.

use paykit_lib::bodies::check_size;
use paykit_lib::collections::Collection;
use paykit_lib::derive::natural_key;
use paykit_lib::kinds::{check_sender_for_request, may_send, Kind, Side};
use paykit_lib::records::{
    ActivityRecord, ActivitySide, AllowanceRecord, MessageMemo, PaymentListRecord, StoredMessage,
};
use paykit_lib::Label;
use pubky_dispatch_client::app::{
    AppError, LocalWrite, OpBatch, OutgoingMessage, ReceivedMessage, RecordTarget,
    ReplyGrantOnRelease, SharedRecord, SignedMessage,
};
use pubky_dispatch_core::enc::{serde_b64, serde_b64_vec};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::message::{Message, MessagePlaintext, VerifiedSender};
use pubky_dispatch_core::ops::{Condition, OpKind, RecordVersion};
use pubky_dispatch_core::records::AppCert;
use pubky_dispatch_core::sig::SignedDoc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::activity::{self, ActivityTarget, Role, SideTag};
use crate::error::{PaykitError, Refusal, Result};
use crate::paykit::Paykit;
use crate::state::key;

/// The pending write prepared from an inbox proposal while its signed withdrawal was already held.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingCreate {
    pub(crate) proposal_at: pubky_dispatch_client::app::FeedPosition,
    #[serde(with = "serde_b64")]
    pub(crate) operation: [u8; 32],
}

/// A verified message kept in Paykit's local state, to be stored in a record later: its
/// sender, the certificate it was received with, its signed plaintext and its acceptance
/// time. It is verified again when it is taken back ([`KeptMessage::stored`]).
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct KeptMessage {
    #[serde(with = "serde_b64")]
    sender: [u8; 32],
    cert: SignedDoc,
    #[serde(with = "serde_b64_vec")]
    plaintext: Vec<u8>,
    accepted_at: Option<u64>,
    /// The feed `seq` its entry was read at, for the members of the bounded pools, the kept
    /// replies (`pr/`, every kind) and the kept stops (`kc/` and `ae/`, counted together),
    /// for an Allowance's conflict stop (`cf/`), ordered among its record's answers, and for
    /// the messages of the stored entries (`se/`) and of the writes kept over a divergent
    /// record (`dw/`): the inbox's position for the entry, which orders it within one
    /// millisecond ([`KeptMessage::order`]). The receive step takes it from the entry it is
    /// handed, a stored entry's note from the entry the client stored, which keeps the `seq`
    /// it was read at; so every one of them is ordered by the same token, whichever store
    /// keeps it. The binding refuses a member of those families without it, and one of any
    /// other family with it (`state::Stored`): a held list (`lh/`) is ordered by nothing and
    /// carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    /// The feed generation of a pooled reply or retained cancellation, and of a proof of a
    /// payment without a request kept over a divergent record (`dw/`), which is one of the
    /// pooled replies once that record is gone. Its sequence alone cannot order entries on
    /// opposite sides of a provider loss.
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    /// The selected version of the pending proposal this answer was matched against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pending_source: Option<crate::divergent::SeenVersion>,
    /// Retained with a withdrawal only when the same batch places its earlier proposal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pending_create: Option<PendingCreate>,
    /// The signed answer a two-reference end matched before its permanent record was placed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ended_acceptance: Option<Box<KeptMessage>>,
    /// This held acceptance already reported its verified loss boundary to the host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) loss_reported: bool,
    /// This held list (`lh/`) was held under Missing history (unverified chain gap, alarm, or
    /// a held live record that disappeared without a delete), so ending reconciliation does not
    /// auto-create `{0, 0}`: it stays held until confirmed (`confirm_held_list`), superseded by
    /// a newer list on a continuous history, or merged onto a readable record (Paykit spec 6).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) missing_history: bool,
    /// This payer's reply kept to be placed later (`pr/`) already made a lost cancellation owed
    /// again, which each does once ([`crate::Paykit::count_later_reply`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cancellation_counted: bool,
}

/// The order the inbox accepted a kept message in (Paykit spec 8.1): by acceptance time,
/// then, within one millisecond, by the feed `seq` its entry was read at, the position the
/// inbox gives each entry as it accepts it, whoever sent it (Dispatch spec 8.3), never by its
/// `msg_id`, which its sender chooses, nor by the store that keeps it. A stored entry keeps
/// the `seq` it was read at when the client tries it again, so a message keeps its position
/// whichever store keeps it and however often it is taken. Pending Allowance replies and payment-request
/// cancellations retain their complete feed position to compare across generations.
pub(crate) type KeptOrder = (u64, u64);

/// The authenticated acceptance time and original position of a received message.
pub(crate) type ReceivedAt = (u64, pubky_dispatch_client::app::FeedPosition);

/// Compare inbox acceptance times, using the verified feed order to break a tie.
pub(crate) fn compare_received(
    a: ReceivedAt,
    b: ReceivedAt,
    order: impl Fn(
        pubky_dispatch_client::app::FeedPosition,
        pubky_dispatch_client::app::FeedPosition,
    ) -> Option<std::cmp::Ordering>,
) -> Option<std::cmp::Ordering> {
    match a.0.cmp(&b.0) {
        std::cmp::Ordering::Equal => order(a.1, b.1),
        distinct => Some(distinct),
    }
}

/// The first item only when every relevant comparison proves it.
pub(crate) fn first_received<T>(
    items: &[T],
    compare: impl Fn(&T, &T) -> Option<std::cmp::Ordering>,
) -> Option<usize> {
    items.first()?;
    let mut first = 0;
    for (index, item) in items.iter().enumerate().skip(1) {
        if compare(item, &items[first]) == Some(std::cmp::Ordering::Less) {
            first = index;
        }
    }
    items
        .iter()
        .all(|other| compare(&items[first], other).is_some_and(|o| !o.is_gt()))
        .then_some(first)
}

impl std::fmt::Debug for KeptMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeptMessage(..)")
    }
}

impl KeptMessage {
    /// The authenticated carrier and inbox metadata of a delivered extension.
    pub(crate) fn received(message: &ReceivedMessage) -> Self {
        Self {
            sender: message.sender,
            cert: message.cert.signed().clone(),
            plaintext: message.plaintext.encode(),
            accepted_at: Some(message.accepted_at_ms),
            seq: Some(message.seq),
            generation: Some(message.generation),
            pending_source: None,
            pending_create: None,
            ended_acceptance: None,
            loss_reported: false,
            missing_history: false,
            cancellation_counted: false,
        }
    }

    /// Verify the remote app's signed message for this recipient (Dispatch wire 5.1,
    /// Paykit wire 4.3). An extension's body has only the common message checks.
    pub(crate) fn extension_for(&self, recipient: &[u8; 32]) -> Result<Message> {
        let (accepted, _) = self.order()?;
        let cert = paykit_lib::scopes::verify_certificate(&self.cert, &self.sender)
            .map_err(|_| PaykitError::corrupt())?;
        if cert.expired_at(accepted) {
            return Err(PaykitError::corrupt());
        }
        let message = MessagePlaintext::decode(&self.plaintext)
            .and_then(|plaintext| {
                plaintext.check(
                    recipient,
                    &self.sender,
                    &VerifiedSender::from_cert(&cert),
                    paykit_lib::kinds::OPAQUE_MEMBERS,
                )
            })
            .map_err(|_| PaykitError::corrupt())?;
        if message.is_from_own_app()
            || paykit_lib::kinds::ExtensionKind::parse(&message.kind).is_err()
        {
            return Err(PaykitError::corrupt());
        }
        paykit_lib::kinds::check_sender_scopes(&message, cert.scopes())
            .map_err(|_| PaykitError::corrupt())?;
        Ok(message)
    }

    /// Keep `stored`.
    pub(crate) fn of(stored: &StoredMessage) -> Self {
        Self {
            sender: stored.sender(),
            cert: stored.cert().signed().clone(),
            plaintext: stored.plaintext().encode(),
            accepted_at: stored.accepted_at(),
            seq: None,
            generation: None,
            pending_source: None,
            pending_create: None,
            ended_acceptance: None,
            loss_reported: false,
            missing_history: false,
            cancellation_counted: false,
        }
    }

    /// Keep a held list `stored`, recording whether it was held under Missing history.
    pub(crate) fn of_held_list(stored: &StoredMessage, missing_history: bool) -> Self {
        Self {
            missing_history,
            ..Self::of(stored)
        }
    }

    /// Keep `stored`, read from the feed at `seq` ([`KeptOrder`]).
    pub(crate) fn taken(stored: &StoredMessage, seq: u64) -> Self {
        Self {
            seq: Some(seq),
            ..Self::of(stored)
        }
    }

    pub(crate) fn taken_at(
        stored: &StoredMessage,
        at: pubky_dispatch_client::app::FeedPosition,
    ) -> Self {
        let mut held = Self::taken(stored, at.seq);
        held.generation = Some(at.generation);
        held
    }

    pub(crate) fn position(&self) -> Option<pubky_dispatch_client::app::FeedPosition> {
        Some(pubky_dispatch_client::app::FeedPosition {
            generation: self.generation?,
            seq: self.seq?,
        })
    }

    /// The verified intake time and original feed position used to compare received messages.
    pub(crate) fn received_at(&self) -> Result<ReceivedAt> {
        Ok((
            self.order()?.0,
            self.position().ok_or_else(PaykitError::corrupt)?,
        ))
    }

    /// The feed `seq` its entry was read at, for a message ordered among others
    /// ([`KeptOrder`]).
    pub(crate) fn seq(&self) -> Option<u64> {
        self.seq
    }

    /// The order its inbox accepted it in ([`KeptOrder`]): one without its acceptance time
    /// or its `seq` is a corrupt store.
    pub(crate) fn order(&self) -> Result<KeptOrder> {
        match (self.accepted_at, self.seq) {
            (Some(at), Some(seq)) => Ok((at, seq)),
            _ => Err(PaykitError::corrupt()),
        }
    }

    /// Whether the kept plaintext reads, without the recipient a full check needs.
    pub(crate) fn check_shape(&self) -> Result<()> {
        MessagePlaintext::decode(&self.plaintext)
            .map(|_| ())
            .map_err(|_| PaykitError::corrupt())
    }

    /// Bound the acceptance time kept to `bound`: whether it was later.
    pub(crate) fn bound_acceptance(&mut self, bound: u64) -> bool {
        match self.accepted_at {
            Some(at) if at > bound => {
                self.accepted_at = Some(bound);
                true
            }
            _ => false,
        }
    }

    /// The stored message again, verified for `recipient` as a record's copy is (Paykit wire
    /// 5.2). A kept message that no longer reads is a corrupt store.
    pub(crate) fn stored(&self, recipient: &[u8; 32]) -> Result<StoredMessage> {
        let message = self.verified(recipient)?;
        if self.loss_reported
            && (self.position().is_none()
                || !matches!(message.body(), paykit_lib::Body::AllowanceAcceptance(_)))
        {
            return Err(PaykitError::corrupt());
        }
        if let Some(accepted) = &self.ended_acceptance {
            if accepted.ended_acceptance.is_some()
                || accepted.pending_source.is_none()
                || self.position().is_none()
                || !matches!(message.body(), paykit_lib::Body::AllowanceEnd(_))
            {
                return Err(PaykitError::corrupt());
            }
            let q = accepted.verified(recipient)?;
            if !crate::allowances::end_names_acceptance(&message, &q) {
                return Err(PaykitError::corrupt());
            }
        }
        Ok(message)
    }

    fn verified(&self, recipient: &[u8; 32]) -> Result<StoredMessage> {
        let plaintext =
            MessagePlaintext::decode(&self.plaintext).map_err(|_| PaykitError::corrupt())?;
        let message = StoredMessage::new(
            self.sender,
            &self.cert,
            plaintext,
            self.accepted_at,
            recipient,
        )
        .map_err(|_| PaykitError::corrupt())?;
        if let Some(create) = &self.pending_create {
            if !matches!(message.body(), paykit_lib::Body::AllowanceEnd(_))
                || message.message().refs.len() != 1
                || self.position().is_none()
                || create.proposal_at.generation == 0
                || create.proposal_at.seq == 0
            {
                return Err(PaykitError::corrupt());
            }
        }
        if let Some(source) = self.pending_source {
            if source.record_version().is_none()
                || self.position().is_none()
                || self.order().is_err()
                || !matches!(
                    message.body(),
                    paykit_lib::Body::AllowanceProposal(_)
                        | paykit_lib::Body::AllowanceAcceptance(_)
                        | paykit_lib::Body::AllowanceRejection(_)
                )
            {
                return Err(PaykitError::corrupt());
            }
        }
        Ok(message)
    }
}

/// Whether the record's current content is disputed, so nothing Paykit reads there shows what
/// the record holds until a later write settles it (Dispatch spec 12.6):
/// - a recovery upload left the app's accepted contents and its next write at different
///   signed operations of the same version (`different_write_at_held_version`);
/// - or the client reports another write at the record's version, divergent (Dispatch wire
///   7.4.14, as an honest lost service's recovery leaves it), over a delete or a value the
///   app can't read. Such a record shows the user nothing to confirm, so it is held as the
///   first case is. A divergent value it can read is shown instead, and paused until the
///   user confirms it (Paykit spec 6, [`crate::divergent`]).
///
/// The checks that keep or protect a message over the record ask this: a cancellation's
/// protection, a receipt kept over a delete, a restore's reading of its history. Kept so,
/// a message is still given up with the host's notice once it is 30 days old. The checks
/// that decide on the record, a credit, an answer or a write, take its pause instead,
/// which the user's confirmation ends ([`activity_base_changed`]).
pub(crate) fn content_disputed(record: &SharedRecord) -> bool {
    record.different_write_at_held_version
        || (record.divergent
            && !matches!(
                record.content,
                pubky_dispatch_client::app::RecordContent::Value(_)
            ))
}

/// Whether nothing is decided on what `record` shows: its current write is one the app refused
/// or couldn't take, a removed app's that nothing dates, or another than the one it reads
/// ([`content_disputed`]).
pub(crate) fn undecidable(record: &SharedRecord) -> bool {
    record.flagged || record.not_taken || record.doubtful || content_disputed(record)
}

/// Whether the app holds the write at `version` in `held` and its next write builds on that
/// very write: not on one it refused or didn't take, nor on another upload at the same version
/// (Dispatch spec 8.2, 12.6).
pub(crate) fn builds_on_write_at(held: &SharedRecord, version: RecordVersion) -> bool {
    !version.is_none()
        && held.version == version
        && !held.flagged
        && !held.not_taken
        && !held.different_write_at_held_version
}

/// A recovery upload can leave the app's accepted contents and its next write at
/// different signed operations of the same version (Dispatch spec 12.6). A record seen
/// divergent is paused instead, for the user's confirmation ([`crate::divergent`]).
pub(crate) fn activity_base_changed(held: Option<&SharedRecord>) -> bool {
    held.is_some_and(|record| record.different_write_at_held_version)
}

pub(crate) fn activity_base_refusal() -> PaykitError {
    Refusal::HeldForUser(crate::HeldForUserReason::ActivityBaseChanged).into()
}

/// The contents an activity effect may use, taken from the same read as the chosen base.
fn usable_activity(held: Option<SharedRecord>) -> Result<Option<SharedRecord>> {
    if activity_base_changed(held.as_ref()) {
        return Err(activity_base_refusal());
    }
    Ok(held)
}

/// The stored messages the handle checked and the certificates it verified, with the own
/// certificate they were checked under: the memo is emptied when the handle takes another
/// ([`read_through`]).
#[derive(Debug, Default)]
pub(crate) struct Checked {
    own: Option<[u8; 32]>,
    memo: MessageMemo,
    /// How many activity values were read through it ([`Paykit::activity_reads`]).
    #[cfg(feature = "test-support")]
    reads: u64,
    /// How many messages kept over divergent records were read
    /// ([`Paykit::divergent_write_reads`]).
    #[cfg(feature = "test-support")]
    divergent_writes: u64,
}

/// Count a message kept over a divergent record that is read and verified.
#[cfg(feature = "test-support")]
pub(crate) fn count_divergent_write(checked: &std::sync::Mutex<Checked>) {
    let mut checked = checked
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    checked.divergent_writes = checked.divergent_writes.saturating_add(1);
}

/// `value` read as an activity record `identity` holds on `side`, every check in full but
/// those of the certificates and the signed messages, which go through `checked`
/// ([`MessageMemo`]), emptied first when `own`, the app's own certificate, isn't the one it was
/// filled under: the handle took a renewal since.
pub(crate) fn read_through(
    checked: &std::sync::Mutex<Checked>,
    own: &AppCert,
    value: &[u8],
    identity: &[u8; 32],
    side: ActivitySide,
) -> paykit_lib::Result<ActivityRecord> {
    let mut checked = checked
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let own = own.hash();
    if checked.own != Some(own) {
        checked.memo.clear();
        checked.own = Some(own);
    }
    #[cfg(feature = "test-support")]
    {
        checked.reads = checked.reads.saturating_add(1);
    }
    ActivityRecord::read_with(value, identity, side, &mut checked.memo)
}

impl Paykit {
    /// The record key of an activity target.
    pub(crate) fn activity_key(&self, target: &ActivityTarget) -> Result<[u8; 32]> {
        Ok(self.app.record_key(&target.record_target())?)
    }

    pub(crate) async fn activity_base_changed(&self, key: &[u8; 32]) -> Result<bool> {
        Ok(activity_base_changed(
            self.app.shared_record(key).await?.as_ref(),
        ))
    }

    pub(crate) async fn activity_write_base(&self, key: &[u8; 32]) -> Result<Option<SharedRecord>> {
        usable_activity(self.app.shared_record(key).await?)
    }

    /// Whether the Dispatch held no record at `key` when the app last read it: the copy the
    /// app may still hold is then of a record gone since.
    pub(crate) async fn record_gone(&self, key: &[u8; 32]) -> Result<bool> {
        let gone = Condition::RecordVersion {
            key: *key,
            version: RecordVersion::NONE,
        };
        Ok(self.app.record_condition(key).await? == gone)
    }

    /// Whether the Dispatch the app uses now has a record at `key`, not deleted, by what the app
    /// last read of it. A copy from before a provider loss doesn't say so until the new service
    /// showed the record: it may never have got it.
    pub(crate) async fn is_at_the_dispatch(&self, key: &[u8; 32]) -> Result<bool> {
        Ok(match self.app.record_condition(key).await? {
            Condition::RecordVersion { version, .. } => version != RecordVersion::NONE,
            // Over a write last seen at a service lost since, the condition names its place there;
            // over an upload, its place at the service that took it.
            Condition::RecordCurrent {
                revision, deleted, ..
            } => {
                let lost = self.app.own_identity().body().recovery_from;
                !deleted && lost.is_none_or(|lost| revision.generation > lost)
            }
            _ => false,
        })
    }

    /// The activity record the app holds at `target`, bound to its key (Paykit wire 5.3);
    /// `None` when it holds none, or one that doesn't bind.
    pub(crate) async fn held_activity(
        &self,
        target: &ActivityTarget,
    ) -> Result<Option<ActivityRecord>> {
        let key = self.activity_key(target)?;
        let held = self.app.shared_record(&key).await?;
        Ok(self.read_activity(target, held.as_ref()))
    }

    pub(crate) fn read_activity(
        &self,
        target: &ActivityTarget,
        held: Option<&SharedRecord>,
    ) -> Option<ActivityRecord> {
        self.bind_held(held?, target.side.side(), target.label().as_ref())
    }

    /// The value of `held` bound at its key as an activity record of `side` under `label`
    /// ([`bind_activity`]); `None` for no value, or one the reader doesn't act on. The list
    /// reads bind each record they show through here, once per read.
    pub(crate) fn bind_held(
        &self,
        held: &SharedRecord,
        side: ActivitySide,
        label: Option<&Label>,
    ) -> Option<ActivityRecord> {
        let bound = self.bind_value(held.content.value()?, side, label, &held.key)?;
        Some(crate::history::over_a_delete(bound, held))
    }

    /// [`Paykit::bind_held`] for a `value` that isn't a held record's, such as one in a history
    /// file, at the record key `key`.
    pub(crate) fn bind_value(
        &self,
        value: &[u8],
        side: ActivitySide,
        label: Option<&Label>,
        key: &[u8; 32],
    ) -> Option<ActivityRecord> {
        #[cfg(feature = "test-support")]
        self.activity_binds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let own = self.identity();
        let record = read_through(&self.checked, self.app.cert(), value, &own, side).ok()?;
        bind_read(record, &own, side, label, key, |t| {
            self.app.record_key(t).ok()
        })
    }

    /// Have the handle keep what it checked of the messages of `records` activity records, as
    /// many as a list is about to read ([`MessageMemo::make_room`]).
    pub(crate) fn make_room(&self, records: usize) {
        self.checked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .memo
            .make_room(records);
    }

    /// How many certificates this handle verified in full
    /// ([`paykit_lib::scopes::CertificateMemo::verifications`]). For tests that guard how often a
    /// read verifies one.
    #[cfg(feature = "test-support")]
    pub fn certificate_verifications(&self) -> u64 {
        self.checked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .memo
            .certificates()
            .verifications()
    }

    /// How many stored messages this handle checked in full, their signatures verified
    /// ([`MessageMemo::checks`]). For tests that guard how often a read checks one.
    #[cfg(feature = "test-support")]
    pub fn message_checks(&self) -> u64 {
        self.checked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .memo
            .checks()
    }

    /// How many messages kept over divergent records this handle read, each verified. For tests
    /// that guard whose a list reads.
    #[cfg(feature = "test-support")]
    pub fn divergent_write_reads(&self) -> u64 {
        self.checked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .divergent_writes
    }

    /// How many activity values this handle read and checked since it was built: the records
    /// it bound ([`Paykit::activity_binds`]) and the receipts it retained. For tests that
    /// guard how often a credit reads one.
    #[cfg(feature = "test-support")]
    pub fn activity_reads(&self) -> u64 {
        self.checked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reads
    }

    /// The activity record at `target`, read from the Dispatch when the app holds none.
    pub(crate) async fn activity(
        &mut self,
        target: &ActivityTarget,
    ) -> Result<Option<ActivityRecord>> {
        let key = self.activity_key(target)?;
        let held = self.activity_write_base(&key).await?;
        if let Some(record) = self.read_activity(target, held.as_ref()) {
            return Ok(Some(record));
        }
        let fresh = self.app.read_record(&target.record_target()).await?;
        Ok(self.read_activity(target, usable_activity(fresh)?.as_ref()))
    }

    /// The write of the record at `target` with `stored` placed in its `role` (Paykit spec 6
    /// "One message per role"), built on the version the app holds, with `conditions`; a
    /// record that doesn't read is written again with the message (Paykit wire 5.3).
    /// `None` when the record already reflects the message.
    pub(crate) async fn placed_write(
        &mut self,
        target: &ActivityTarget,
        counterparty: [u8; 32],
        role: Role,
        stored: StoredMessage,
        conditions: Vec<Condition>,
    ) -> Result<Option<(Vec<Condition>, OpKind)>> {
        self.placed_write_with(
            target,
            counterparty,
            role,
            stored,
            conditions,
            &[],
            false,
            false,
        )
        .await
    }

    /// [`Paykit::placed_write`], dropping the Billing Periods `finished` from
    /// `attempted_periods`, each of whose claims `conditions` name at the step read (Paykit
    /// wire 5.3; [`Paykit::finished_periods`]); setting `manual_only` on a record it opens
    /// when `manual_only`: a one-time request that came back after the user's block
    /// (`receive.rs`); and, when `reflect_only`, the write that reflects `stored` by its
    /// `msg_id` alone, leaving every role as it is ([`activity::reflect`]).
    #[allow(clippy::too_many_arguments)] // the write's target and message, and what it changes
    pub(crate) async fn placed_write_with(
        &mut self,
        target: &ActivityTarget,
        counterparty: [u8; 32],
        role: Role,
        stored: StoredMessage,
        conditions: Vec<Condition>,
        finished: &[u64],
        manual_only: bool,
        reflect_only: bool,
    ) -> Result<Option<(Vec<Condition>, OpKind)>> {
        let own = self.identity();
        let side = target.side.side();
        let key = self.activity_key(target)?;
        let held = self.activity_write_base(&key).await?;
        // Every own write takes the record's view first: one written over a divergent view,
        // a stop included, leaves the record paused (`divergent.rs`).
        if let Some(seen) = &held {
            Box::pin(self.pause_of(seen)).await?;
        }
        let held_record = held.as_ref().and_then(|held| {
            let record = activity::read(held.content.value(), &own, side)?;
            Some(crate::history::over_a_delete(record, held))
        });
        let opens = held_record.is_none();
        let mut record = held_record.unwrap_or_else(|| activity::opened(target, counterparty));
        let placed = if reflect_only {
            activity::reflect(&mut record, &stored)
        } else {
            activity::place(&mut record, role, stored.clone())
        };
        if activity::shows_duplicate_payment(target, &record, &stored) {
            let subject = crate::SettlementSubject::DuplicateProof { record: key };
            Box::pin(self.raise_settlement_notice(subject, counterparty)).await?;
        }
        if !placed {
            return Ok(None);
        }
        record
            .attempted_periods
            .retain(|period| !finished.contains(period));
        if manual_only && opens {
            record.manual_only = true;
        }
        let value = record.to_json()?;
        Ok(Some(
            self.app
                .record_op(&target.record_target(), Some(&value), conditions)
                .await?,
        ))
    }

    /// Every `payment_lists` record of `payee` the app holds that binds.
    pub(crate) async fn lists_of(&self, payee: &[u8; 32]) -> Result<Vec<PaymentListRecord>> {
        Ok(self
            .lists_read_of(payee)
            .await?
            .into_iter()
            .map(|(list, _, _)| list)
            .collect())
    }

    /// As [`Paykit::lists_of`], each with the version of the write whose content it is, the
    /// write the app took, never one it refused (Dispatch spec 8.2), and whether that write
    /// is doubtful: no automatic payment relies on it (Dispatch spec 10.3 check 2, 12.2).
    pub(crate) async fn lists_read_of(
        &self,
        payee: &[u8; 32],
    ) -> Result<Vec<(PaymentListRecord, RecordVersion, bool)>> {
        let own = self.identity();
        let mut out = Vec::new();
        for record in self.app.records_of(Collection::PaymentLists.name()).await? {
            // A copy over a delete isn't used: the payer asks for a newer list (Paykit spec
            // 6.1, "A copy over a delete").
            let Some(value) = record
                .content
                .value()
                .filter(|_| !crate::history::is_over_a_delete(&record))
            else {
                continue;
            };
            let Some(list) = bind_list(value, &own, &record.key, |t| self.app.record_key(t).ok())
            else {
                continue;
            };
            if &list.payee == payee {
                out.push((list, record.version, record.doubtful));
            }
        }
        Ok(out)
    }

    /// Whether the app holds a list of `payee`'s: in its record, or held or kept over it. The
    /// choice of a list then judges it against the payee's `identity.json` (Paykit spec 8.4).
    pub(crate) async fn holds_a_list_of(&self, payee: &[u8; 32]) -> Result<bool> {
        if !self.lists_read_of(payee).await?.is_empty()
            || !self.lists_kept_over(payee).await?.is_empty()
        {
            return Ok(true);
        }
        let own = self.identity();
        let held = self
            .local_scan_readable::<KeptMessage>(key::HELD_LISTS)
            .await?;
        Ok(held
            .iter()
            .filter_map(|(_, kept)| kept.stored(&own).ok())
            .any(|stored| stored.sender() == *payee))
    }

    /// The condition on the `payment_lists` record at `key` that its current write is still
    /// the one `list` was read from, at `version` ([`Paykit::lists_read_of`]).
    ///
    /// Over a write taken from a recovery upload, the version alone never holds, and two
    /// uploads can share one: the client's `record_current` names the exact write instead
    /// (Dispatch wire 6.2, 6.3). It is taken only while the app still builds on the very write
    /// the list was read from. Over any other, one it refused included, the condition stays on
    /// that version, which the record is no longer at, so the attempt fails (Paykit spec 8.4,
    /// wire 5.4).
    ///
    /// No other condition of the client's is taken. For a record the service no longer holds
    /// it names the absent record, version `{0, 0}`, which would hold there: the attempt would
    /// pay from a list whose marks are gone, and a single-use endpoint's would create the
    /// record again. The app keeps its copy of such a record and pays nothing from it (Paykit
    /// spec 6, "Missing history" and "A record that disappears").
    pub(crate) async fn list_condition(
        &self,
        key: [u8; 32],
        list: &PaymentListRecord,
        version: RecordVersion,
    ) -> Result<Condition> {
        if self.holds_list_as_read(&key, list, version).await? {
            let current = self.app.record_condition(&key).await?;
            if matches!(current, Condition::RecordCurrent { key: at, deleted: false, .. } if at == key)
            {
                return Ok(current);
            }
        }
        Ok(Condition::RecordVersion { key, version })
    }

    /// Whether the app still holds `list` at `key` as it read it, at `version`, and builds on
    /// that very write.
    pub(crate) async fn holds_list_as_read(
        &self,
        key: &[u8; 32],
        list: &PaymentListRecord,
        version: RecordVersion,
    ) -> Result<bool> {
        let held = self.app.shared_record(key).await?;
        let read = held
            .filter(|held| builds_on_write_at(held, version))
            .and_then(|held| PaymentListRecord::read(held.content.value()?, &self.identity()).ok());
        Ok(match read {
            Some(read) => read.to_json()? == list.to_json()?,
            None => false,
        })
    }

    /// Sign `body` once as a message of `kind` to `to`, keeping nothing and sending nothing
    /// (Dispatch spec 8.2): its hash is known before anything that names it is written.
    pub(crate) fn sign(
        &self,
        to: [u8; 32],
        kind: Kind,
        refs: Vec<[u8; 32]>,
        body: Map<String, Value>,
    ) -> Result<SignedMessage> {
        let mut message = OutgoingMessage::new(to, kind.as_str(), body);
        message.refs = refs;
        self.sign_message(message)
    }

    /// Sign `message` once, as [`Paykit::sign`]. Every message Paykit sends is signed here, so
    /// one its recipient would drop for its size is refused as the caller's input, before it is
    /// written or queued (Paykit wire 4.1). A payment proof isn't refused here: it is signed
    /// once the money has moved, when the caller has nothing left to shorten. Its stored copy
    /// still has to pass the size rule.
    ///
    /// Whether the message asks for a push is set here too, by its kind (Paykit spec 5). An
    /// extension's message keeps what it has.
    ///
    /// # Errors
    ///
    /// [`Refusal::MessageTooLarge`], and the client's errors.
    pub(crate) fn sign_message(&self, mut message: OutgoingMessage) -> Result<SignedMessage> {
        let kind = Kind::from_kind(&message.kind);
        if let Some(kind) = kind {
            message.notify = kind.is_pushed();
        }
        if kind == Some(Kind::PaymentProof) {
            return Ok(self.app.sign_message(message)?);
        }
        let check = |kind: &str, len: usize| {
            check_size(kind, len).map_err(|rule| Refusal::MessageTooLarge {
                kind: kind.to_owned(),
                rule: rule.to_string(),
            })
        };
        // The body alone first: the client refuses to sign what fits in no envelope, with an
        // error that doesn't say the caller's input is too long. Other kinds have no limit of
        // their own.
        if kind.is_some_and(Kind::is_recorded_in_activity) {
            let body = serde_json::to_vec(&message.body)
                .map_err(|_| Refusal::Usage("the message body doesn't serialize".into()))?;
            check(&message.kind, body.len())?;
        }
        let signed = self.app.sign_message(message)?;
        check(signed.kind(), signed.plaintext().json().len())?;
        Ok(signed)
    }

    /// Queue `stored`, a message this app signed that a record stores, again with its signed
    /// plaintext (`App::queue_stored`). Every message queued from a record goes through here:
    /// like a new one it asks for a push by its kind (Paykit spec 5), which its signed
    /// plaintext doesn't tell. `reply_grant` says whether its delivery may write the
    /// recipient's reply grant.
    ///
    /// # Errors
    ///
    /// The client's errors.
    pub(crate) async fn queue_from_record(
        &mut self,
        stored: &StoredMessage,
        reply_grant: ReplyGrantOnRelease,
    ) -> std::result::Result<String, AppError> {
        let push = stored.body().kind().is_pushed();
        (self.app)
            .queue_stored(stored.plaintext(), reply_grant, push)
            .await
    }

    /// Sign a payee follow-up under the authenticated sale's policy (Paykit spec 3.4).
    pub(crate) fn sign_for_sale(
        &self,
        sale: &ActivityTarget,
        to: [u8; 32],
        kind: Kind,
        refs: Vec<[u8; 32]>,
        body: Map<String, Value>,
    ) -> Result<SignedMessage> {
        if !may_send(
            kind,
            Side::Payee,
            self.app.cert().scopes(),
            sale.label().as_ref(),
        ) {
            return Err(Refusal::Label("the selling scope does not cover this sale".into()).into());
        }
        self.sign(to, kind, refs, body)
    }

    /// The stored copy of a message this app signed, as its own records hold it: its
    /// acceptance time isn't known yet (Paykit wire 5.2).
    pub(crate) fn own_copy(&self, signed: &SignedMessage) -> Result<StoredMessage> {
        Ok(StoredMessage::new(
            self.identity(),
            self.app.cert().signed(),
            signed.plaintext().clone(),
            None,
            &signed.to(),
        )?)
    }

    /// Place `signed` in its `role` of the record at `target` and queue it, in one batch with
    /// what goes `with` it (Dispatch spec 8.2): the message goes out only if the record write
    /// is applied. Returns the `msg_id`. Nothing is sent: the caller flushes. The way an own
    /// message goes into a record: never stored without being queued, so one in a record is
    /// one to be sent (module docs).
    ///
    /// # Errors
    ///
    /// The client's errors. After `409 conflict` the record is read again first, so the
    /// caller decides again on what the Dispatch holds; nothing was queued.
    pub(crate) async fn send_with_record(
        &mut self,
        signed: SignedMessage,
        target: &ActivityTarget,
        role: Role,
        with: WrittenWith,
    ) -> Result<String> {
        let stored = self.own_copy(&signed)?;
        refuse_unless_may_send(self.app.cert().scopes(), &stored, target)?;
        let write = self
            .placed_write_with(
                target,
                signed.to(),
                role,
                stored,
                with.conditions,
                &with.finished,
                false,
                false,
            )
            .await?;
        self.queue_activity_write(
            signed,
            target,
            write,
            with.local,
            with.id_kept_at,
            with.may_wait,
        )
        .await
    }

    /// Queue the original message and the record write that makes it deliverable together, the
    /// client saving the ID of the batch it keeps at `marker`, when given ([`id_kept_at`]).
    /// With `may_wait` the batch is saved behind earlier ones at once ([`WrittenWith::may_wait`]).
    pub(crate) async fn queue_activity_write(
        &mut self,
        signed: SignedMessage,
        target: &ActivityTarget,
        write: Option<(Vec<Condition>, OpKind)>,
        local: Vec<LocalWrite>,
        marker: Option<String>,
        may_wait: bool,
    ) -> Result<String> {
        let msg_id = signed.msg_id().to_owned();
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .queue(signed.clone())
            .locals(local.clone());
        match write {
            Some(entry) => batch = batch.entry(entry),
            // The record reflects it already: the message is queued alone, in one commit with
            // the local writes, so its delivery is never judged without them, such as a
            // payee's cancellation without its kept side (Paykit spec 8.1).
            None => {
                self.app
                    .queue_signed_with(crate::protocol::BACKUP_NAME, signed, &local)
                    .await?;
                return Ok(msg_id);
            }
        }
        if let Some(marker) = marker {
            batch = id_kept_at(batch, marker);
        }
        if may_wait {
            batch = batch.may_wait();
        }
        match self.submit(batch).await {
            Ok(_) => Ok(msg_id),
            Err(error) => {
                if error.code() == Some(ErrorCode::Conflict) {
                    self.app.read_record(&target.record_target()).await?;
                }
                Err(error.into())
            }
        }
    }

    /// Place `signed`, a rejection or payer's cancellation to a payee whose sends are held,
    /// in its `role` of the record at `target` WITHOUT queuing it, in one batch with what goes
    /// `with` it and the held answer that names it ([`crate::hold::HeldAnswer`]) for
    /// `request_hash` (Paykit spec 8.1, "Blocked counterparties"). The record then stops every
    /// own app from paying or accepting the request. The wallet that wrote the held answer can
    /// deliver it once sends to the payee resume ([`Paykit::queue_own_again`]). Returns the `msg_id`.
    ///
    /// # Errors
    ///
    /// As [`Paykit::send_with_record`].
    pub(crate) async fn record_held(
        &mut self,
        signed: SignedMessage,
        target: &ActivityTarget,
        role: Role,
        with: WrittenWith,
        request_hash: [u8; 32],
    ) -> Result<String> {
        let mut local = with.local;
        let msg_id = signed.msg_id().to_owned();
        let payee = signed.to();
        local.push(crate::state::local_put(
            &crate::state::key::held_answer(&payee, &msg_id),
            &crate::hold::HeldAnswer {
                restored: false,
                payee,
                msg_id: msg_id.clone(),
                request_hash,
            },
        )?);
        let stored = self.own_copy(&signed)?;
        let write = self
            .placed_write_with(
                target,
                payee,
                role,
                stored,
                with.conditions,
                &with.finished,
                false,
                false,
            )
            .await?;
        let Some(entry) = write else {
            // The record reflects it already: the held answer alone, with the local writes.
            self.app
                .protocol_commit(crate::protocol::BACKUP_NAME, &local)
                .await?;
            return Ok(msg_id);
        };
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
            .locals(local)
            .entry(entry);
        if let Some(marker) = with.id_kept_at {
            batch = id_kept_at(batch, marker);
        }
        if with.may_wait {
            batch = batch.may_wait();
        }
        match self.submit(batch).await {
            Ok(_) => Ok(msg_id),
            Err(error) => {
                if error.code() == Some(ErrorCode::Conflict) {
                    self.app.read_record(&target.record_target()).await?;
                }
                Err(error.into())
            }
        }
    }
}

/// What goes in one batch with the write of an own message into its record
/// ([`Paykit::send_with_record`], [`Paykit::record_held`]).
#[derive(Default)]
pub(crate) struct WrittenWith {
    /// The conditions on the record write.
    pub(crate) conditions: Vec<Condition>,
    /// The Billing Periods the write drops ([`Paykit::placed_write_with`]).
    pub(crate) finished: Vec<u64>,
    /// The local writes made only if the batch is applied (Dispatch spec 8.2).
    pub(crate) local: Vec<LocalWrite>,
    /// The local key at which the client saves the batch's ID ([`id_kept_at`]), for a caller
    /// that has to find the batch again without the call's answer.
    pub(crate) id_kept_at: Option<String>,
    /// Whether the user made the write, so it is saved behind earlier batches the Dispatch
    /// hasn't answered ([`OpBatch::may_wait`]). `false` for what the wallet writes by itself:
    /// it comes again, and each try would save one more.
    pub(crate) may_wait: bool,
}

/// `batch`, with the client saving its ID at the local key `marker` in the commit that keeps
/// it, before it is sent, and removing it when the batch applies. A batch that ends any other
/// way leaves the marker, which the next batch under it needs gone.
pub(crate) fn id_kept_at(batch: OpBatch, marker: String) -> OpBatch {
    let marker = marker.into_bytes();
    batch
        .keep_id_at(marker.clone())
        .local(LocalWrite::Delete { key: marker })
}

/// Bind an activity record value held at `key` under the policy of `label` (Paykit wire
/// 5.1, 5.3, Dispatch spec 8.2): it reads as `own` holds it, its labels are its policy's, and
/// `key` is the one it names, as `record_key` derives it: by its messages, and in a payee's
/// record of a payment without a request by the settlement it names, whatever the app's
/// payment method can answer. `None`: the reader doesn't act on it.
pub(crate) fn bind_activity(
    value: &[u8],
    own: &[u8; 32],
    side: ActivitySide,
    label: Option<&Label>,
    key: &[u8; 32],
    record_key: impl Fn(&RecordTarget) -> Option<[u8; 32]>,
) -> Option<ActivityRecord> {
    let record = ActivityRecord::read(value, own, side).ok()?;
    bind_read(record, own, side, label, key, record_key)
}

/// The value and label of `record`, a `payee_activity` record the client takes, for what is
/// kept in the commit that takes it: `None` for one not taken or flagged, a delete, and a
/// value that doesn't read under its policy's label. A taken one is bound to its key (Paykit wire 5.3).
pub(crate) fn observed_payee(
    record: &SharedRecord,
    own: &[u8; 32],
) -> Option<(ActivityRecord, Option<Label>)> {
    if record.not_taken || record.flagged {
        return None;
    }
    let label = Collection::PayeeActivity.policy_label(&record.policy)?;
    let activity = ActivityRecord::read(record.content.value()?, own, ActivitySide::Payee).ok()?;
    activity.check_label(label.as_ref()).ok()?;
    Some((activity, label))
}

/// The binding of [`bind_activity`] for `record`, read already from the value held at `key`.
fn bind_read(
    record: ActivityRecord,
    own: &[u8; 32],
    side: ActivitySide,
    label: Option<&Label>,
    key: &[u8; 32],
    record_key: impl Fn(&RecordTarget) -> Option<[u8; 32]>,
) -> Option<ActivityRecord> {
    record.check_label(label).ok()?;
    let natural = record.natural_key(own).ok()?;
    let target = RecordTarget::new(
        activity::dispatch_collection(side.collection(), label),
        &natural,
    );
    (record_key(&target)? == *key).then_some(record)
}

/// The sending side of Paykit spec 3.4: an app holding `scopes` sends `stored`, its own
/// message going into the record at `target`, only if it may send it about that record's
/// request ([`paykit_lib::kinds::may_send`]). A payee record sits under its request's label's
/// policy, or the fixed one for an unlabelled request or none, so the record's label is the
/// request's. So an app holding only labelled selling scopes signs and queues no period
/// details, receipt or cancellation about another label's request or an unlabelled one.
///
/// # Errors
///
/// [`Refusal::Label`], with nothing written or queued.
pub(crate) fn refuse_unless_may_send(
    scopes: &[String],
    stored: &StoredMessage,
    target: &ActivityTarget,
) -> Result<()> {
    let side = match target.side {
        SideTag::Payer => Side::Payer,
        SideTag::Payee => Side::Payee,
    };
    check_sender_for_request(stored.message(), side, scopes, target.label().as_ref()).map_err(
        |_| {
            Refusal::Label(
                "the certificate holds neither paykit_request nor the label of the request this message is about"
                    .into(),
            )
            .into()
        },
    )
}

/// Bind a `payment_lists` value held at `key` (Paykit wire 5.4): `key` is the one derived
/// from its `payee` and `app_id`.
pub(crate) fn bind_list(
    value: &[u8],
    own: &[u8; 32],
    key: &[u8; 32],
    record_key: impl Fn(&RecordTarget) -> Option<[u8; 32]>,
) -> Option<PaymentListRecord> {
    let record = PaymentListRecord::read(value, own).ok()?;
    (record_key(&list_target(&record.payee, &record.app_id))? == *key).then_some(record)
}

/// The record a value of `collection` belongs at, by its own signed contents, under the policy
/// of `label` (Paykit wire 5.3, 5.4; Dispatch spec 8.2): its collection with that policy, and
/// the natural key the value names. A write of the value is bound to the key this target
/// derives, recomputed with the reader's own naming key.
///
/// `None` when it can't be told here, and the ordinary rules judge the value: a collection
/// without this binding, or a value that doesn't read. `Some(Err)` for a value that belongs at
/// no key under this policy: an activity record whose messages name another label, or a
/// payment without a request lacking what its key is made of.
pub(crate) fn value_target(
    collection: Collection,
    label: Option<&Label>,
    own: &[u8; 32],
    value: &[u8],
) -> Option<std::result::Result<RecordTarget, &'static str>> {
    let (natural, collection) = match collection {
        Collection::PayerActivity => (
            activity_natural_key(ActivitySide::Payer, label, own, value)?,
            activity::dispatch_collection(collection, label),
        ),
        Collection::PayeeActivity => (
            activity_natural_key(ActivitySide::Payee, label, own, value)?,
            activity::dispatch_collection(collection, label),
        ),
        Collection::PaymentLists => {
            let record = PaymentListRecord::read(value, own).ok()?;
            (
                Ok(natural_key::payment_list(&record.payee, &record.app_id)),
                activity::family(collection),
            )
        }
        Collection::Allowances => {
            let record = AllowanceRecord::read(value, own).ok()?;
            (
                Ok(natural_key::allowance(
                    &record.counterparty,
                    &record.allowance_id,
                )),
                activity::family(collection),
            )
        }
        // One record per identity: a floor at any other key is refused (Paykit spec 6,
        // Paykit wire 5.6).
        // Bound whatever the value: one that doesn't read at another key is refused by its
        // binding too.
        Collection::BlockFloor => return Some(Ok(crate::floor::floor_target(own))),
        // One history record per side and label, bound the same way (Paykit wire 5.11).
        Collection::PayerHistory | Collection::PayeeHistory => {
            return Some(Ok(crate::history::history_target(own, collection, label)));
        }
        _ => return None,
    };
    Some(natural.map(|natural| RecordTarget::new(collection, &natural)))
}

/// The natural key an activity record value names, for [`value_target`].
fn activity_natural_key(
    side: ActivitySide,
    label: Option<&Label>,
    own: &[u8; 32],
    value: &[u8],
) -> Option<std::result::Result<Vec<u8>, &'static str>> {
    let record = ActivityRecord::read(value, own, side).ok()?;
    if record.check_label(label).is_err() {
        return Some(Err(
            "Paykit wire 5.3: a message names another label than the record's policy",
        ));
    }
    Some(record.natural_key(own).map_err(|_| {
        "Paykit wire 5.3: a payment without a request lacks what its record's key is made of"
    }))
}

/// The client's target of the `payment_lists` record of a payee app.
pub(crate) fn list_target(payee: &[u8; 32], app_id: &[u8; 16]) -> RecordTarget {
    RecordTarget::new(
        activity::dispatch_collection(Collection::PaymentLists, None),
        &natural_key::payment_list(payee, app_id),
    )
}

/// A `409 conflict`: the caller reads again and decides again.
pub(crate) fn conflict(error: PaykitError) -> PaykitError {
    if error.code() == Some(ErrorCode::Conflict) {
        PaykitError::Conflict("the record changed meanwhile".into())
    } else {
        error
    }
}

#[cfg(test)]
mod list_condition_tests {
    use super::*;
    use pubky_dispatch_client::app::RecordContent;

    #[test]
    fn test_list_condition_names_only_the_write_the_list_was_read_from() {
        let version = RecordVersion::new(1, 2);
        let held = SharedRecord {
            deleted: false,
            key: [4; 32],
            collection: Collection::PaymentLists.name().into(),
            policy: Collection::PaymentLists.fixed_policy(),
            version,
            authenticated: true,
            writer: [5; 16],
            written_at_ms: Some(10),
            content: RecordContent::Value(b"{}".to_vec()),
            doubtful: false,
            flagged: false,
            not_taken: false,
            may_be_deleted: false,
            deleted_as_held: false,
            different_write_at_held_version: false,
            divergent: false,
        };
        assert!(builds_on_write_at(&held, version));
        assert!(!builds_on_write_at(&held, RecordVersion::new(1, 3)));
        for follow in [
            |r: &mut SharedRecord| r.flagged = true,
            |r: &mut SharedRecord| r.not_taken = true,
            |r: &mut SharedRecord| r.different_write_at_held_version = true,
        ] {
            let mut other = held.clone();
            follow(&mut other);
            assert!(!builds_on_write_at(&other, version), "{other:?}");
        }
        let absent = SharedRecord {
            version: RecordVersion::NONE,
            ..held
        };
        assert!(!builds_on_write_at(&absent, RecordVersion::NONE));
    }
}

#[cfg(test)]
mod extension_tests {
    use super::*;
    use crate::testkit::{object, Party, NOW};
    use pubky_dispatch_core::message::Sender;
    use serde_json::json;

    /// The stored value of `plaintext` from `sender`'s app, as a record holds it.
    fn stored_value(
        sender: &Party,
        plaintext: &pubky_dispatch_core::message::MessagePlaintext,
    ) -> serde_json::Value {
        use pubky_dispatch_core::enc::{b64, pubky_id};
        json!({
            "sender": pubky_id(&sender.id()),
            "cert": { "body": sender.cert.signed().body, "sig": sender.cert.signed().sig },
            "plaintext": {
                "sender_app": b64(&plaintext.sender_app_id()),
                "signature": b64(&plaintext.signature()),
                "json": b64(plaintext.json()),
            },
            "accepted_at": null,
        })
    }

    #[test]
    fn test_records_certificate_memo_hit_runs_every_other_check() {
        // With the sender's certificate already verified, a stored message still fails for
        // an expired `accepted_at`, a signature that doesn't verify and a kind its sender
        // may not send (Paykit wire 5.2), as it does without the memo.
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let signed = |kind: &str, body: serde_json::Value| {
            Message::new(
                kind,
                Sender::of_app(bob.id(), &bob.keys),
                alice.id(),
                NOW,
                vec![],
                object(body),
            )
            .unwrap()
            .sign(&bob.keys)
            .unwrap()
        };
        let request = json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": "invoice-7",
            "proposal_expires_at": null
        });
        let good = stored_value(&bob, &signed("paykit.payment_request", request.clone()));
        let mut memo = MessageMemo::default();
        StoredMessage::read_with(&good, &alice.id(), &mut memo).unwrap();
        assert_eq!(memo.certificates().verifications(), 1);

        let mut expired = good.clone();
        expired["accepted_at"] = json!("2100-01-01T00:00:00Z");
        let plaintext = signed("paykit.payment_request", request);
        let mut signature = plaintext.signature();
        signature[0] ^= 1;
        let mut tampered = good.clone();
        tampered["plaintext"]["signature"] = json!(pubky_dispatch_core::enc::b64(&signature));
        let not_its_kind = stored_value(&bob, &signed("paykit.payment_proof", json!({})));
        for bad in [expired, tampered, not_its_kind] {
            assert!(StoredMessage::read(&bad, &alice.id()).is_err());
            assert!(StoredMessage::read_with(&bad, &alice.id(), &mut memo).is_err());
        }
        assert_eq!(memo.certificates().verifications(), 1, "each was a hit");
    }

    #[test]
    fn test_extension_signature_covers_sender_app_kind_refs_and_body_for_the_recipient() {
        let scopes = ["paykit_contacts", "paykit_ext:paykit-cap"];
        let sender = Party::new("shop", "desk", &scopes);
        let other_app = Party::new("shop", "phone", &scopes);
        let recipient = Party::new("buyer", "wallet", &scopes).id();
        let original = Message::new(
            "paykit-cap.offer",
            Sender::of_app(sender.id(), &sender.keys),
            recipient,
            NOW,
            vec![[1; 32]],
            object(json!({"price": "2"})),
        )
        .unwrap();
        let signed = original.sign(&sender.keys).unwrap();
        let received = ReceivedMessage {
            receipt: pubky_dispatch_client::app::EntryReceipt {
                entry_id: [1; 16],
                service_key: [2; 32],
                read_at_ms: NOW,
                invite_code_hash: None,
            },
            generation: 2,
            seq: 3,
            sender: sender.id(),
            accepted_at_ms: NOW,
            message: original.clone(),
            plaintext: signed.clone(),
            cert: sender.cert.clone(),
            standing: pubky_dispatch_core::records::Standing::Listed,
            parked: false,
            released: false,
            conflict: None,
        };
        let mut kept = KeptMessage::received(&received);
        assert_eq!(kept.position(), Some(received.position()));
        assert!(kept.pending_source.is_none() && kept.pending_create.is_none());
        assert_eq!(kept.extension_for(&recipient).unwrap(), original);
        assert!(kept.extension_for(&[9; 32]).is_err());

        for field in ["sender_app", "kind", "refs", "body"] {
            let mut different = original.clone();
            match field {
                "sender_app" => different.from = Sender::of_app(sender.id(), &other_app.keys),
                "kind" => different.kind = "paykit-cap.quote".into(),
                "refs" => different.refs = vec![[2; 32]],
                "body" => different.body = object(json!({"price": "3"})),
                _ => unreachable!(),
            }
            let keys = if field == "sender_app" {
                &other_app.keys
            } else {
                &sender.keys
            };
            let other = different.sign(keys).unwrap();
            kept.plaintext = MessagePlaintext::from_parts(
                other.sender_app_id(),
                signed.signature(),
                other.json().to_vec(),
            )
            .unwrap()
            .encode();
            assert!(kept.extension_for(&recipient).is_err(), "{field}");
        }
    }
}

#[cfg(test)]
mod own_message_tests {
    /// Every Rust source file of the crate, by its path under `src/`, with its text.
    fn sources() -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let name = path
                        .strip_prefix(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))
                        .unwrap()
                        .display()
                        .to_string();
                    let mut text = std::fs::read_to_string(&path).unwrap();
                    // This test's own text names what it counts.
                    if let Some(at) = text.find("mod own_message_tests") {
                        text.truncate(at);
                    }
                    out.push((name, text));
                }
            }
        }
        let mut out = Vec::new();
        walk(
            std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src")),
            &mut out,
        );
        out.sort();
        out
    }

    /// The text of the function `name` in `text`: from its signature to the first line
    /// closing it at its own indentation.
    fn body<'a>(text: &'a str, name: &str) -> &'a str {
        let at = text
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("no fn {name}"));
        let start = text[..at].rfind('\n').map_or(0, |n| n + 1);
        let indent = &text[start..at]
            .chars()
            .take_while(|c| *c == ' ')
            .collect::<String>();
        let close = format!("\n{indent}}}\n");
        let end = text[at..].find(&close).map_or(text.len(), |n| at + n);
        &text[at..end]
    }

    #[test]
    fn test_records_only_the_users_own_sends_are_saved_in_a_stall() {
        // What the wallet writes by itself comes again at each pass, so saved behind a batch
        // the Dispatch doesn't answer it would fill the store. An attempt's proof is what a
        // payment waits for, so it isn't saved either. A new place that saves its write here
        // must be a call the user makes once.
        let places = |needle: &str| -> Vec<(String, usize)> {
            let count = |text: &str| {
                text.lines()
                    .filter(|line| !line.trim_start().starts_with("//"))
                    .filter(|line| line.contains(needle))
                    .count()
            };
            sources()
                .iter()
                .map(|(name, text)| (name.clone(), count(text)))
                .filter(|(_, n)| *n > 0)
                .collect()
        };
        let named = |pairs: &[(&str, usize)]| -> Vec<(String, usize)> {
            pairs.iter().map(|(n, c)| ((*n).to_owned(), *c)).collect()
        };
        // A proposal, the user's end of an Allowance, the two writes with a flag, a request,
        // and the outcome of a payment by hand, for which nothing may be kept ahead.
        // Also the batches of a call for many contacts or many lists, once an earlier batch of
        // the same call is kept. The same call again saves nothing while that one goes first and gets no
        // answer. Once the Dispatch answers, it saves its batches behind those left, as a call
        // for each contact does with a batch for each.
        assert_eq!(
            places(".may_wait()"),
            named(&[
                ("allowances.rs", 2),
                ("contacts.rs", 1),
                ("outbound.rs", 1),
                ("publish.rs", 1),
                ("records.rs", 2),
                ("requests.rs", 1)
            ])
        );
        assert_eq!(places("Origin::User)"), named(&[("allowances.rs", 1)]));
        // The cancellation of a sent request, and an answer made by hand.
        assert_eq!(places("may_wait: true"), named(&[("requests.rs", 2)]));
    }

    #[test]
    fn test_records_own_message_written_only_where_it_is_queued() {
        // Each stored copy of a message this app signed goes in the batch that queues or
        // owes it. A receipt's batch also checks the revisions its verification used,
        // and an acceptance is placed only once released. A proof in place of a removed app's is
        // owed by `rp` until the client holds it. A new place that
        // stores an own message must queue or owe it in the same batch, so that an own
        // message in a record is always one to be sent (module docs).
        let sources = sources();
        let text = |name: &str| -> &str {
            &sources
                .iter()
                .find(|(file, _)| file == name)
                .unwrap_or_else(|| panic!("no {name}"))
                .1
        };
        let count = |needle: &str| -> Vec<(String, usize)> {
            sources
                .iter()
                .map(|(name, text)| {
                    let n = text
                        .lines()
                        .filter(|line| !line.trim_start().starts_with("//"))
                        .filter(|line| line.contains(needle))
                        .count();
                    (name.clone(), n)
                })
                .filter(|(_, n)| *n > 0)
                .collect()
        };
        let named = |pairs: &[(&str, usize)]| -> Vec<(String, usize)> {
            pairs.iter().map(|(n, c)| ((*n).to_owned(), *c)).collect()
        };
        assert_eq!(
            count("self.own_copy("),
            named(&[
                ("allowances.rs", 3),
                ("allowances/original/withdrawal.rs", 1),
                ("allowances/pending.rs", 1),
                ("pay.rs", 1),
                ("periods.rs", 1),
                ("records.rs", 2),
                ("removed_proofs.rs", 1),
                ("requests.rs", 3),
            ]),
            "an own message's stored copy is made somewhere new: queue it in the same batch"
        );
        assert_eq!(
            count("self.app.sign_message("),
            named(&[("records.rs", 2)]),
            "a message is signed past the size check of `Paykit::sign_message`"
        );
        assert_eq!(
            count(".queue_stored("),
            named(&[("records.rs", 1)]),
            "a stored message is queued past the push rule of `Paykit::queue_from_record`"
        );
        // Every stored message is built in one of these: a received message kept
        // (`KeptMessage::stored`) or parked by the client (`parked_message`), an own message's
        // copy (`own_copy`), an acceptance journaled (`acceptance_message`), and the unit
        // tests' parties and copies (`as_read`, and a counterparty's in `held_write_tests`).
        // A copy built anywhere else could store an own message unqueued.
        assert_eq!(
            count("StoredMessage::new("),
            named(&[
                ("allowances.rs", 2),
                ("journal.rs", 1),
                ("records.rs", 2),
                ("stored.rs", 1),
                ("testkit.rs", 1),
            ]),
            "a stored message is built somewhere new"
        );
        assert!(body(text("records.rs"), "own_copy").contains("StoredMessage::new("));
        assert!(body(text("allowances.rs"), "as_read").contains("StoredMessage::new("));
        assert!(body(text("journal.rs"), "acceptance_message").contains("StoredMessage::new("));
        assert!(body(text("stored.rs"), "note_stored").contains("parked_message(&entry, &own)"));
        assert!(body(text("stored.rs"), "parked_message").contains("StoredMessage::new("));
        // Each requested delivery is queued with the write of the signed message.
        let send = body(text("records.rs"), "send_with_record");
        assert!(send.contains("self.own_copy(&signed)"));
        assert!(send.contains("self.queue_activity_write("));
        let queue = body(text("records.rs"), "queue_activity_write");
        assert!(queue.contains(".queue(signed.clone())"));
        // A message queued alone goes into the outbox in the commit of its local writes, such
        // as the side a cancellation is sent from, which its delivery is judged by.
        assert!(queue.contains(".queue_signed_with(crate::protocol::BACKUP_NAME, signed, &local)"));
        assert!(!queue.contains("self.app.queue_signed(signed)"));
        // The copy of period details made to see whether the record has room is stored nowhere:
        // they go as every other.
        let details = body(text("periods.rs"), "send_period_details_inner");
        assert_eq!(details.matches("&copy").count(), 1);
        assert!(details.contains("has_room_for_details(&copy)"));
        assert!(details.contains(".send_with_record("));
        // The held path queues nothing and owes the message in the same batch.
        let held = body(text("records.rs"), "record_held");
        assert!(held.contains("self.own_copy(&signed)"));
        assert!(held.contains("key::held_answer(&payee, &msg_id)"));
        assert!(held.split_whitespace().collect::<String>().contains(
            "OpBatch::for_protocol(crate::protocol::BACKUP_NAME).locals(local).entry(entry)"
        ));
        assert!(!held.contains(".queue("));
        assert!(!held.contains("queue_signed"));
        let request = body(text("requests.rs"), "send_request_inner");
        assert!(request.contains("self.own_copy(&signed)"));
        assert!(request.contains(".queue(signed)"));
        let answer = body(text("requests.rs"), "record_answer");
        assert!(answer.contains("self.own_copy(&signed)"));
        assert!(answer.contains("self.queue_activity_write("));
        let receipt = body(text("requests.rs"), "confirm_payment_with_inner");
        assert!(receipt.contains("self.own_copy(&signed)"));
        let receipt = receipt.split_whitespace().collect::<String>();
        assert!(
            receipt.contains("OpBatch::for_protocol(crate::protocol::BACKUP_NAME).entry(entry)")
        );
        assert!(receipt.contains("self.submit_settlement_credit(batch,write,"));
        assert!(!receipt.contains("queue_signed"));
        // An Allowance's proposal, answer or end, and an end crossing a withdrawal, queue
        // the message in the batch that writes the record (`allowances.rs`, whose own test
        // checks every record write goes through these).
        let allowances = text("allowances.rs");
        let propose = body(allowances, "propose_allowance_with_consent");
        assert!(propose.contains("self.own_copy(&signed)"));
        assert!(propose.contains(".queue(signed)"));
        let pending = body(text("allowances/pending.rs"), "answer_pending");
        assert!(pending.contains("self.own_copy(&reply)"));
        assert!(pending.contains("self.prepared_reply(selected, &q, &operations,"));
        assert!(body(text("allowances/pending.rs"), "prepared_reply")
            .contains("message: KeptMessage::of(reply)"));
        assert!(pending.contains("self.answer_writes(&pending, &q, delete)"));
        assert!(pending.contains("batch = batch.entry(operation)"));
        let (_, submission) = pending
            .split_once("if is_fenced { batch } else { batch.queue(reply) }")
            .unwrap();
        assert!(submission.contains("self.submit(batch)"));
        // The generated loss withdrawal is owed before submission. Its signed bytes
        // may enter the outbox only after the exact applied deletion is protected.
        assert!(pending.contains("self.prepare_loss_settlement("));
        let recovery = body(
            text("allowances/pending.rs"),
            "recover_pending_applications",
        );
        let (_, capture) = recovery.split_once("self.capture_loss_deletion(").unwrap();
        let (_, release) = capture.split_once("&[protected]").unwrap();
        assert!(release.contains("self.queue_from_record(&msg, ReplyGrantOnRelease::IfOwed)"));
        let withdrawal = body(
            text("allowances/original/withdrawal.rs"),
            "withdraw_rejected_proposal<'a>",
        );
        assert!(withdrawal.contains("self.own_copy(&signed)"));
        assert!(withdrawal.contains("state::local_put(at, &approval)"));
        assert!(
            withdrawal.contains(".queue_signed_with(crate::protocol::BACKUP_NAME, signed, &local)")
        );
        let answer = body(allowances, "record_users_end");
        assert!(answer.contains("self.own_copy(&signed)"));
        assert!(answer.contains("let mut queue = vec![signed];"));
        assert!(answer
            .contains(".submit_record_write(&target, &next, queue, locals, None, Origin::User)"));
        let crossing = body(allowances, "record_end");
        assert!(crossing.contains("self.own_copy(&own_end)"));
        assert!(crossing.contains("queue.push(own_end);"));
        assert!(
            crossing.contains(".submit_with_record(target, &next, queue, locals, owed.as_ref())")
        );
        // While sends are held the crossing end is recorded unqueued, with its owed mark
        // (`eo/`) written in the same batch by `submit_record_write`, and sent from the record
        // later (`send_owed_ends`).
        assert!(crossing.contains("owed = Some(OwedEnd {"));
        let submit = body(allowances, "submit_record_write");
        assert!(
            submit.contains("locals.push(state::local_put(&key::owed_end(&owed.record), owed)?);")
        );
        // The journal's own check reads it; only the outcome places it.
        assert_eq!(
            count(".acceptance_message("),
            named(&[("journal.rs", 1), ("pay.rs", 1)]),
            "an acceptance is placed somewhere new"
        );
        let pay = text("pay.rs");
        assert!(body(pay, "outcome_record").contains("self.own_copy(proof)"));
        let outcome = body(pay, "write_outcome");
        assert!(outcome.contains(".outcome_record(entry, &target, paid, proof.as_ref()"));
        assert!(body(pay, "place_acceptance").contains("if !entry.acceptance_released {"));
    }
}

#[cfg(test)]
mod label_tests {
    use serde_json::json;

    use super::*;
    use crate::testkit::{object, Party};

    /// Bob's payee app `app`, holding `selling` and the scopes it requires.
    fn payee(app: &str, selling: &str) -> Party {
        Party::new(
            "bob",
            app,
            &[selling, "paykit_settlements", "paykit_contacts"],
        )
    }

    #[test]
    fn test_records_send_refused_about_a_request_outside_the_labels() {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let shop1 = Label::parse("shop1").unwrap();
        let in_shop1 = ActivityTarget::payee(vec![1], Some(&shop1));
        let unlabelled = ActivityTarget::payee(vec![1], None);
        for (kind, refs, body) in [
            (
                "paykit.payment_period_details",
                vec![[7; 32]],
                json!({
                    "billing_period": {
                        "starts_at": "2026-02-28T00:00:00.000Z",
                        "ends_at": "2026-03-31T00:00:00.000Z"
                    },
                    "expires_at": "2026-03-01T00:00:00.000Z",
                    "payment_endpoints": { "btc-lightning-bolt11": "lnbc1period" }
                }),
            ),
            (
                "paykit.payment_receipt",
                vec![[3; 32], [7; 32]],
                json!({ "attempt_id": "DgCVYQKL1eyDacZvG6YhZg" }),
            ),
            (
                "paykit.payment_request_cancellation",
                vec![[7; 32]],
                json!({ "reason": null }),
            ),
        ] {
            for (app, selling, target, sends) in [
                ("shop2", "paykit_request:shop2", &in_shop1, false),
                ("shop2", "paykit_request:shop2", &unlabelled, false),
                ("shop1", "paykit_request:shop1", &unlabelled, false),
                ("shop1", "paykit_request:shop1", &in_shop1, true),
                ("shop", "paykit_request", &in_shop1, true),
                ("shop", "paykit_request", &unlabelled, true),
            ] {
                let sender = payee(app, selling);
                let stored = sender.message(&alice, kind, refs.clone(), object(body.clone()));
                let result = refuse_unless_may_send(sender.cert.scopes(), &stored, target);
                assert_eq!(result.is_ok(), sends, "{kind} from {selling}");
                if let Err(error) = result {
                    assert!(
                        matches!(error.refusal(), Some(Refusal::Label(_))),
                        "{error:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod send_tests {
    use paykit_lib::bodies::RequestReply;
    use paykit_lib::derive::natural_key;

    use super::*;
    use crate::testkit::Dispatches;

    /// A labelled app reaching the write of its own cancellation about a request of another
    /// label, or an unlabelled one, at a record target built here: refused before anything
    /// is written or queued.
    #[tokio::test]
    async fn test_records_send_with_record_refuses_a_request_outside_the_labels() {
        let w = Dispatches::new();
        let mut shop2 = w.labelled("shop2", "shop2").await;
        let alice = w.alice.identity().public();
        let bob = w.bob.identity().public();
        let shop1 = Label::parse("shop1").unwrap();
        for label in [Some(&shop1), None] {
            let target = ActivityTarget::payee(natural_key::request_record(&bob, &[7; 32]), label);
            let body = RequestReply {
                reason: None,
                label: None,
            }
            .to_body()
            .unwrap();
            let signed = shop2
                .sign(alice, Kind::PaymentRequestCancellation, vec![[7; 32]], body)
                .unwrap();
            let bob_tip = w.bob.dispatch().tip_seq();
            let alice_tip = w.alice.dispatch().tip_seq();
            let refused = shop2
                .send_with_record(signed, &target, Role::Cancellation, WrittenWith::default())
                .await
                .unwrap_err();
            assert!(
                matches!(refused.refusal(), Some(Refusal::Label(_))),
                "{label:?}: {refused:?}"
            );
            shop2.receive(None).await.unwrap();
            assert_eq!(w.bob.dispatch().tip_seq(), bob_tip, "{label:?}: written");
            assert_eq!(w.alice.dispatch().tip_seq(), alice_tip, "{label:?}: sent");
        }
    }
}
