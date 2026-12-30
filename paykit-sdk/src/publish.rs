//! Publishing a Private Payment List to a chosen counterparty (Paykit spec 8.4.1).
//!
//! A native batch keeps the original message's hash, recipient and generation in a
//! protocol-local key naming the batch. Its application records the sharing decision
//! and queues the signed message together. While the client keeps a batch whose outcome
//! isn't known, changes for that recipient wait and other recipients can proceed. Once it
//! no longer keeps it, the counter read again decides. An in-place restore retains
//! outstanding originals from both stores and requires a fresh sharing choice.

pub(crate) mod answers;
mod due;
pub(crate) mod history;
pub(crate) mod offers;
pub(crate) mod waiting;
mod withdrawal;

use history::PublicationHistory;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
pub(crate) use withdrawal::FirstDelivery;
use withdrawal::{Payable, Withdrawal};

use paykit_lib::bodies::{ListEndpoint, PrivatePaymentList, PRIVATE_LIST_MAX_AGE_MS};
use paykit_lib::derive::natural_key;
use paykit_lib::records::{ListPublicationRecord, UnknownMembers};
use paykit_lib::{Kind, ListVersion, PaymentEndpointIdentifier, PaymentEndpointPayload};
use pubky_dispatch_client::app::{
    AppError, Collection, Delivery, DeliveryView, Initiator, KeptBatchStatus, KeptReason,
    LocalWrite, OpBatch, OutgoingMessage, OwedMessage, ReceiveReport, RecordContent, RecordRead,
    RecordTarget, SharedRecord, SignedMessage, StoreFailure, UserConfirmed, WaitingCalls,
};
use pubky_dispatch_core::ident::Policy;
use pubky_dispatch_core::ops::{Condition, OpKind, MAX_BATCH_ENTRIES};
use pubky_dispatch_core::records::DAY_MS as DAY;

use crate::contacts::{none_goes_now, refuses_the_batch};
use crate::error::{Refusal, Result};
use crate::paykit::refuses_app;
use crate::state::{self, key, PublicationIds, PublicationKey, Tx};
use crate::Paykit;
use pubky_dispatch_core::enc::random_bytes;
use serde::{Deserialize, Serialize};

pub(crate) const COLLECTION: &str = paykit_lib::collections::Collection::PRIVATE_LIST_PUBLICATIONS;
const SCOPE: &str = "paykit_request";
const HOUR: u64 = DAY / 24;

/// The most list renewals one receive tries: lists published together fall due together,
/// and have the second half of their lifetime to be renewed in.
const RENEWALS_PER_RECEIVE: usize = 20;

/// The most lists of one turn of a call for many ([`Paykit::lists_turn`]). One batch reserves
/// their versions: each is a counter's write and a message for another counterparty, so one
/// entry of it, and the batch keeps its ID at a local key of each ([`OpBatch::keep_id_at`],
/// [`PublicationKey`]).
const LISTS_A_TURN: usize = MAX_BATCH_ENTRIES;

/// From how many counters on one listing reads them all. It takes up to two requests, so for
/// fewer a read of each isn't slower, and brings no counter that isn't needed.
const LISTED_FROM: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum IssueFor {
    Change,
    /// The same list again, in answer to the counterparty's request.
    Answer,
    RetryWithdrawal,
    /// A new version the user confirmed after the current one's delivery ended unknown,
    /// built on the current counter.
    Confirmed,
    /// The same list again, in place of a version with less than half of its lifetime left
    /// (Paykit wire 4.13, Renewal).
    Renewal,
    /// The same list or withdrawal again, in place of the app's newest version, which applied
    /// in a batch the client no longer keeps, so this app never queued its message. It goes
    /// only while that one is still the newest ([`Paykit::repeated_base`]; Paykit spec 8.4.1,
    /// "A batch the client no longer keeps").
    Unsent(ListVersion),
}

/// What the versions one call prepares have in common, so that a call for many counterparties
/// reads it once ([`Paykit::lists_turn`]). A call for one starts with nothing read.
#[derive(Default)]
struct ListRun {
    /// The endpoints of each choice this turn changes, by its counterparty, none for a
    /// withdrawal. They count in place of the stored ones: the turn stores its choices in one
    /// commit after the last ([`Paykit::store_choices`]).
    changed: BTreeMap<[u8; 32], ChosenEndpoints>,
    /// The one look of this turn at the deny list ([`Paykit::look_at_deny_list`]), or why it
    /// failed. A turn is one batch, so all its lists that need one are judged as at that moment,
    /// also if the copy gets due before the last of them.
    deny: Option<Result<()>>,
    /// The endpoints of each list stored before this turn, by its counterparty, once one was
    /// compared with them ([`Paykit::refuse_reused_endpoint`]).
    offers: Option<BTreeMap<[u8; 32], ChosenEndpoints>>,
    /// The messages still queued, once a withdrawal of the turn looked for the lists to its
    /// counterparty. They stay right for each withdrawal of the turn: it names a counterparty
    /// once, so nothing else in it queues or withdraws a list for them, and to withdraw a
    /// message that left the queue meanwhile does nothing.
    queued: Option<Vec<OwedMessage>>,
    /// The listing that decides the counters of this app in this call
    /// ([`Paykit::list_counters_for`]).
    listed: Option<Listed>,
    /// Why no further version can be prepared in this call, whomever it is for: the own
    /// `identity.json` or the Dispatch can't be read now, or the Dispatch takes no write. The
    /// first counterparty waited for it, and no other does.
    failed: Option<crate::PaykitError>,
    /// Why a batch of this call is kept without an answer, with the newest one kept, until that
    /// one is settled. The later ones are kept behind it at once ([`OpBatch::may_wait`]), and no
    /// counter is read for them.
    unanswered: Option<([u8; 16], crate::PaykitError)>,
}

/// One listing of every counter of this app, in the generation it was made in.
#[derive(Clone, Copy)]
pub(crate) struct Listed {
    generation: u64,
    /// The last service time told when it was complete.
    told: u64,
    /// When it began, by the device clock.
    at: u64,
    /// When it began, by the monotonic clock.
    since: web_time::Instant,
    /// Made by an earlier call of this handle. It decides only counters this app holds. That one
    /// isn't there says nothing of now, so a first version needs a listing of its own call or a
    /// read (Paykit spec 8.4.1 step 2).
    earlier: bool,
}

impl Listed {
    /// How long ago it began, at device time `now`: the longer of the two clocks' times. The device
    /// clock can be set back, and the monotonic one can stand still while a phone sleeps.
    fn age_ms(&self, now: u64) -> u64 {
        let monotonic = u64::try_from(self.since.elapsed().as_millis()).unwrap_or(u64::MAX);
        now.saturating_sub(self.at).max(monotonic)
    }

    /// Whether it still decides counters of `generation` at device time `now`: for ten minutes, as
    /// long as the copy of the deny list counts as fresh.
    fn serves(&self, generation: u64, now: u64) -> bool {
        self.generation == generation && self.age_ms(now) < crate::receive::LISTS_REFRESH_MS
    }

    /// The service time at device time `now`, with `told` as the last one the service told. A turn
    /// that goes by the listing can ask nothing before it signs, so that one can be as old as the
    /// listing: the time since the listing counts instead then, never both.
    fn service_time(&self, told: u64, now: u64) -> u64 {
        told.max(self.told.saturating_add(self.age_ms(now)))
    }
}

impl ListRun {
    /// Note what the `error` of a batch says of the rest of the call.
    fn note(&mut self, error: &AppError) {
        let stopped = || crate::PaykitError::from(error.clone()).of_an_earlier_step();
        if let Some(batch) = error.kept_batch() {
            self.unanswered.get_or_insert_with(|| (batch, stopped())).0 = batch;
        } else if none_goes_now(error) {
            self.failed.get_or_insert_with(stopped);
        }
    }

    /// Why the call asks the Dispatch nothing more, if so: it would wait for the same again.
    fn stopped(&self) -> Option<&crate::PaykitError> {
        let unanswered = self.unanswered.as_ref().map(|(_, error)| error);
        self.failed.as_ref().or(unanswered)
    }
}

/// The next version of a counterparty's list, signed and with everything its batch holds for it.
/// Nothing of it is stored yet ([`Paykit::sign_version`]).
struct SignedVersion {
    publication: ListPublicationRecord,
    /// The write of the counter.
    put: (Vec<Condition>, OpKind),
    message: SignedMessage,
    /// Where the client keeps the ID of the batch ([`PublicationKey`]).
    marker: Vec<u8>,
    applied: Vec<LocalWrite>,
}

/// What [`Paykit::resolve_publications`] leaves of a counterparty's earlier publications.
#[derive(Default)]
struct Unqueued {
    /// The app's newest version, when its message was never queued.
    newest: Option<ListVersion>,
    /// The publications that stay kept until a further version is reserved.
    originals: Vec<PublicationKey>,
}

/// The version a counterparty is to get next, and what it follows.
struct NextVersion {
    recipient: ListRecipient,
    /// `recipient` holds the arrival of the version before, not stored yet. It has to be stored
    /// before this version is reserved: from then on only this one is looked at.
    unstored: bool,
    /// The version whose place it takes, unless that was taken back before, as a withdrawal takes
    /// back each one still queued.
    replaced: Option<ListReservation>,
    signed: SignedVersion,
}

/// What preparing a counterparty's list came to ([`Paykit::prepare_recipient`]).
enum Prepared {
    /// There is no version to reserve.
    Visited(Visit),
    Version(Box<NextVersion>),
}

impl IssueFor {
    /// Whether the version repeats what this copy's last one offered or withdrew. It then
    /// goes only while that one is still the app's newest ([`Paykit::repeated_base`]).
    fn repeats(self) -> bool {
        matches!(self, Self::Answer | Self::RetryWithdrawal | Self::Renewal)
    }
}

/// An unchanged list whose renewal is due (Paykit wire 4.13, Renewal).
struct DueRenewal {
    expires: u64,
    generation: u64,
    recipient: [u8; 32],
}

/// What a look at a counterparty's list came to ([`Paykit::publish_recipient`]).
enum Visit {
    /// Nothing to do now, told from the store.
    Nothing,
    /// The list is unchanged and due for renewal, which a renewal does.
    RenewalDue(DueRenewal),
    /// It asked the own Dispatch.
    Asked,
}

/// Whether a call waits in `calls` that a receive lets go first.
fn call_waits(calls: Option<&WaitingCalls>) -> bool {
    calls.is_some_and(WaitingCalls::any)
}

pub(crate) fn collection() -> Collection {
    Collection::with_permanent_generations(COLLECTION, SCOPE, &[SCOPE])
}

fn target(publisher: &[u8; 16], recipient: &[u8; 32], generation: u64) -> RecordTarget {
    let policy = Policy::new(SCOPE, &[SCOPE]).permanent(Some(generation));
    RecordTarget::new(
        Collection::new(COLLECTION, policy),
        &natural_key::list_publication(publisher, recipient, generation),
    )
}

/// The refusal while the recipient's counter isn't verified: one deleted, unreadable,
/// flagged or not taken, which a later read may or may not clear, so publication to that
/// recipient is held and the host shows it (Paykit spec 8.4.1).
fn counter_unavailable() -> Refusal {
    Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
        "Paykit spec 8.4.1: the recipient's publication counter cannot be verified",
    ))
}

/// A native cache mark for identifying a foreign replacement of this app's counter.
/// It supplies neither a version nor a recipient. The qualified history is owner-local.
pub(crate) fn own_counter_mark(writer: [u8; 16], value: &[u8]) -> Option<Vec<u8>> {
    let record = ListPublicationRecord::read(value).ok()?;
    (record.publisher == writer).then(|| vec![1])
}

/// The client calls this only for a verified write by a different app. The publishing
/// app's own value can therefore never be taken from such a write, even on its first read.
pub(crate) fn foreign_publication(
    own: Option<[u8; 16]>,
    seen: Option<&[u8]>,
    value: Option<&[u8]>,
) -> Option<String> {
    let current = match ListPublicationRecord::read(value?) {
        Ok(current) => current,
        Err(error) => return Some(error.to_string()),
    };
    if own == Some(current.publisher) || seen == Some(&[1]) {
        return Some("Paykit wire 5.8: the write is not by the publisher of this counter".into());
    }
    None
}

/// The conflict at a recipient's counter whose held write another write at its version
/// replaced, or which is divergent (Paykit wire 5.8; Dispatch spec 12.6).
const PUBLICATION_CONFLICTS: &str = "Paykit spec 8.4.1: the recipient's publication counter \
    cannot be verified: another write is at its version, or the record is divergent";

const PREVIOUS_UNRESOLVED: &str =
    "Paykit spec 8.4.1: the recipient's previous publication is unresolved";

/// The refusal while the recipient's previous publication waits for its batch, which the
/// client still keeps and sends again, for a read of its counter, or for the call that
/// changed it meanwhile (Paykit spec 8.4.1).
fn unresolved() -> Refusal {
    Refusal::NotNow(crate::NotNowReason::EarlierWriteUnresolved(
        PREVIOUS_UNRESOLVED,
    ))
}

/// One endpoint of the list a host chose for a counterparty, as stored (Paykit wire 4.13).
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ChosenEndpoint {
    payload: String,
    single_use: bool,
}

impl From<&ListEndpoint> for ChosenEndpoint {
    fn from(endpoint: &ListEndpoint) -> Self {
        Self {
            payload: endpoint.payload.as_str().to_owned(),
            single_use: endpoint.single_use,
        }
    }
}

/// The endpoints a host chose for a counterparty's list, by Payment Endpoint Identifier.
type ChosenEndpoints = BTreeMap<String, ChosenEndpoint>;

fn chosen_endpoints(
    endpoints: &BTreeMap<PaymentEndpointIdentifier, ListEndpoint>,
) -> ChosenEndpoints {
    endpoints
        .iter()
        .map(|(id, endpoint)| (id.as_str().to_owned(), endpoint.into()))
        .collect()
}

/// The revision of a list is derived from its endpoints, single-use or not, so the same
/// list set again is the same revision: a change that is undone before it went out sends
/// nothing in place of a list of unknown delivery (Paykit spec 8.4).
fn list_revision(endpoints: &ChosenEndpoints) -> [u8; 16] {
    let mut parts: Vec<&[u8]> = vec![b"paykit/v1/list-revision"];
    for (id, endpoint) in endpoints {
        parts.extend([
            id.as_bytes(),
            endpoint.payload.as_bytes(),
            if endpoint.single_use { b"1" } else { b"0" },
        ]);
    }
    let digest = pubky_dispatch_core::enc::hash(&pubky_dispatch_core::enc::lp(&parts));
    let mut revision = [0; 16];
    revision.copy_from_slice(&digest[..16]);
    revision
}

/// A counterparty's current Private Payment List that the client gave up with an
/// unknown outcome (Paykit spec 8.4, 9). It may or may not have reached the
/// counterparty. Show it before asking the user whether to send another
/// ([`Paykit::send_list_again`]); it comes from [`Refusal::ListDeliveryUnknown`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnknownListDelivery {
    pub(crate) recipient: [u8; 32],
    pub(crate) version: ListVersion,
    pub(crate) msg_id: String,
    pub(crate) withdrawal: bool,
    pub(crate) payable_until_ms: Option<u64>,
}

impl UnknownListDelivery {
    /// The counterparty the list was sent to.
    pub fn recipient(&self) -> [u8; 32] {
        self.recipient
    }

    /// The list's version.
    pub fn version(&self) -> ListVersion {
        self.version
    }

    /// The list message's `msg_id`.
    pub fn msg_id(&self) -> &str {
        &self.msg_id
    }

    /// Whether the list was empty: a withdrawal. If it didn't arrive, the counterparty
    /// may keep paying the earlier list. A nonempty list that didn't arrive leaves the
    /// counterparty without it.
    pub fn withdrawal(&self) -> bool {
        self.withdrawal
    }

    /// For a withdrawal, the latest time, in Unix milliseconds, an earlier nonempty list
    /// to this counterparty can still be paid; `None` when it can't be bounded. For a
    /// nonempty list, when the list itself expires.
    pub fn payable_until_ms(&self) -> Option<u64> {
        self.payable_until_ms
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListRecipient {
    pub(crate) recipient: [u8; 32],
    chosen: bool,
    choice: [u8; 16],
    withdraw: bool,
    answers: answers::Answers,
    await_repeat_time: bool,
    /// The Payment Endpoints the host chose for this counterparty's list: nonempty exactly
    /// while it is chosen, and erased by a withdrawal (Paykit spec 8.4, "Publishing").
    endpoints: ChosenEndpoints,
}

impl ListRecipient {
    pub(crate) fn check(&self, binder: &state::Binder<'_>) -> Result<()> {
        if self.chosen == self.endpoints.is_empty() || (self.chosen && self.withdraw) {
            return Err(crate::PaykitError::corrupt());
        }
        self.endpoints()?;
        self.answers.check(&self.recipient, binder)
    }

    /// Whether this is what `call` asked for, so that its message answers the call.
    fn is_asked_by(&self, call: &ListCall) -> bool {
        match call {
            ListCall::Publish { endpoints, .. } => {
                self.chosen && self.endpoints == chosen_endpoints(endpoints)
            }
            ListCall::Withdraw { .. } => !self.chosen,
            ListCall::SendAgain { .. } => false,
        }
    }

    /// The revision of the list this counterparty is owed, derived from its endpoints on
    /// every read, so no stored value can disagree with it; `None` when it is owed none.
    fn revision(&self) -> Option<[u8; 16]> {
        (self.chosen && !self.withdraw).then(|| list_revision(&self.endpoints))
    }

    fn endpoints(&self) -> Result<BTreeMap<PaymentEndpointIdentifier, ListEndpoint>> {
        self.endpoints
            .iter()
            .map(|(id, endpoint)| {
                Ok((
                    PaymentEndpointIdentifier::parse(id)?,
                    ListEndpoint {
                        payload: PaymentEndpointPayload::parse(&endpoint.payload)?,
                        single_use: endpoint.single_use,
                    },
                ))
            })
            .collect()
    }

    /// Whether the chosen list holds a single-use endpoint. Such a set is signed in one
    /// version only: a newer version would offer the counterparty, as unused, an endpoint
    /// it may have paid (Paykit spec 8.4, "Reusable and single-use endpoints").
    fn single_use(&self) -> bool {
        self.endpoints.values().any(|endpoint| endpoint.single_use)
    }

    /// The counterparty chosen with `endpoints`, or withdrawn when they are empty.
    fn choose(
        previous: Option<Self>,
        recipient: [u8; 32],
        endpoints: ChosenEndpoints,
    ) -> Result<Self> {
        let mut next = Self::new(recipient, endpoints)?;
        if let Some(previous) = previous {
            next.answers = previous.answers;
            next.await_repeat_time = previous.await_repeat_time;
            next.answers.clear_requests();
        }
        Ok(next)
    }

    /// A version for this choice is reserved: the withdrawal it may have been is owed no more,
    /// and nor is what a restore owes. Not before: the app can stop in between, and must still
    /// know then that it was restored. Whether anything changed.
    fn settle_reserved(&mut self) -> bool {
        let withdrew = std::mem::take(&mut self.withdraw);
        std::mem::take(&mut self.await_repeat_time) || withdrew
    }

    fn restored(recipient: [u8; 32]) -> Result<Self> {
        let mut state = Self::new(recipient, BTreeMap::new())?;
        state.await_repeat_time = true;
        Ok(state)
    }

    fn new(recipient: [u8; 32], endpoints: ChosenEndpoints) -> Result<Self> {
        let chosen = !endpoints.is_empty();
        Ok(Self {
            recipient,
            chosen,
            choice: random_bytes()?,
            withdraw: !chosen,
            answers: answers::Answers::default(),
            await_repeat_time: false,
            endpoints,
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListReservation {
    /// The requests it answers once it arrives, by the hash of their messages.
    answers: Vec<[u8; 32]>,
    /// The version the counterparty's word was about, while only that word brought this one:
    /// a further one waits until a payment to a single-use endpoint of either shows (Paykit
    /// spec 8.4, "Answering a list request").
    #[serde(deserialize_with = "Option::deserialize")]
    word: Option<ListVersion>,
    /// Whether the payment method confirmed a payment to a single-use endpoint of this list.
    paid: bool,
    expires: u64,
    pub(crate) publisher: [u8; 16],
    predecessors: Payable,
    delivery: FirstDelivery,
    /// The user confirmed another version after this list's delivery ended unknown. It
    /// is kept until that version is reserved, so a receive can complete it.
    confirmed: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    withdrawal: Option<Withdrawal>,
    pub(crate) recipient: [u8; 32],
    choice: [u8; 16],
    #[serde(deserialize_with = "Option::deserialize")]
    revision: Option<[u8; 16]>,
    /// Whether the list has a single-use endpoint: it is signed once, whatever became of its
    /// delivery (Paykit spec 8.4, "Reusable and single-use endpoints"). Kept here because a
    /// restore clears the recipient's endpoints.
    single_use: bool,
    generation: u64,
    counter: u64,
    id: String,
    hash: [u8; 32],
}

impl ListReservation {
    pub(crate) fn check(&self) -> Result<()> {
        let version = ListVersion::new(self.generation, self.counter)?;
        if self.revision.is_some() && self.withdrawal.is_some()
            || self.revision.is_none() && self.single_use
            || self.confirmed && self.delivery != FirstDelivery::Unknown
            || self.withdrawal.is_some_and(|w| w.first > w.issued)
            // The word is about a version signed before this one.
            || self.word.is_some_and(|word| word >= version)
            // A withdrawal offers nothing to pay: nothing waits on it or is paid from it.
            || self.revision.is_none() && (self.word.is_some() || self.paid)
        {
            return Err(crate::PaykitError::corrupt());
        }
        pubky_dispatch_core::json::check_uuid_v4(&self.id)?;
        Ok(())
    }

    fn original(&self) -> PublicationKey {
        PublicationKey {
            recipient: self.recipient,
            generation: self.generation,
            hash: self.hash,
        }
    }

    /// Whether it signs what `recipient` is owed now: the same choice with the same endpoints.
    fn signs(&self, recipient: &ListRecipient) -> bool {
        self.choice == recipient.choice && self.revision == recipient.revision()
    }

    /// The same signed issue: its message and counter.
    fn matches_issue(&self, other: &Self) -> bool {
        self.id == other.id
            && self.hash == other.hash
            && self.generation == other.generation
            && self.counter == other.counter
    }

    fn matches(&self, record: &ListPublicationRecord) -> bool {
        self.publisher == record.publisher
            && self.recipient == record.recipient
            && self.id == record.msg_id
            && self.hash == record.message_hash
            && self.generation == record.generation
            && self.counter == record.counter
    }
}

/// A restore retains outstanding originals from both installations. A matching
/// applied write settles its signed message without restoring permission to share.
#[derive(Default)]
pub(crate) struct RestoredPublications {
    batches: BTreeMap<PublicationKey, PublicationIds>,
    applied: BTreeSet<PublicationKey>,
    issues: BTreeMap<([u8; 32], ListVersion), (String, [u8; 32])>,
    floors: BTreeMap<[u8; 32], ListReservation>,
    observed: BTreeMap<Vec<u8>, PublicationHistory>,
    recipients: BTreeSet<[u8; 32]>,
    answers: BTreeMap<[u8; 32], answers::Answers>,
    offers: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl RestoredPublications {
    /// Compare every qualified issue before coalescing either source's per-recipient floor.
    fn remember_issue(
        &mut self,
        recipient: [u8; 32],
        generation: u64,
        counter: u64,
        id: &str,
        hash: [u8; 32],
    ) -> Result<()> {
        let version = ListVersion::new(generation, counter)?;
        match self.issues.entry((recipient, version)) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((id.to_owned(), hash));
            }
            std::collections::btree_map::Entry::Occupied(entry)
                if entry.get().0 != id || entry.get().1 != hash =>
            {
                return Err(Refusal::HeldForUser(crate::HeldForUserReason::PublicationConflict(format!(
                    "Paykit wire 5.8: different signed lists at generation {generation} counter {counter} for recipient {}",
                    pubky_dispatch_core::enc::zbase32_encode(&recipient),
                ))).into());
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn pending(
        &mut self,
        key: &[u8],
        value: &[u8],
        binder: &state::Binder<'_>,
    ) -> Result<()> {
        let (original, ids) = state::publication_entry(key, value, binder.identity())?;
        self.recipients.insert(original.recipient);
        self.batches.entry(original).or_default().extend(ids);
        Ok(())
    }

    pub(crate) fn applied(
        &mut self,
        key: &[u8],
        value: &[u8],
        binder: &state::Binder<'_>,
    ) -> Result<()> {
        let mut issue = state::restored::<ListReservation>(key, value, binder)?;
        // A restore gives every counterparty a fresh choice: no confirmation carries over.
        issue.confirmed = false;
        self.remember_issue(
            issue.recipient,
            issue.generation,
            issue.counter,
            &issue.id,
            issue.hash,
        )?;
        self.recipients.insert(issue.recipient);
        self.applied.insert(issue.original());
        if let Some(held) = self.floors.get_mut(&issue.recipient) {
            let prior = (held.generation, held.counter);
            let next = (issue.generation, issue.counter);
            match next.cmp(&prior) {
                std::cmp::Ordering::Less => {
                    held.predecessors = held.predecessors.union(issue.payable_after(None));
                    return Ok(());
                }
                std::cmp::Ordering::Equal => {
                    held.predecessors = held.predecessors.union(issue.predecessors);
                    held.delivery = held.delivery.with(issue.delivery);
                    // A payment either side saw to show stays shown.
                    held.paid |= issue.paid;
                    held.word = held.word.and(issue.word);
                    if issue.withdrawal.is_none() {
                        held.withdrawal = None;
                    }
                    return Ok(());
                }
                std::cmp::Ordering::Greater => {
                    issue.predecessors = issue.predecessors.union(held.payable_after(None));
                }
            }
        }
        self.floors.insert(issue.recipient, issue);
        Ok(())
    }

    pub(crate) fn observed(
        &mut self,
        key: &[u8],
        bytes: &[u8],
        binder: &state::Binder<'_>,
    ) -> Result<()> {
        let history = state::restored::<PublicationHistory>(key, bytes, binder)?;
        for issue in history.qualified_issues() {
            self.remember_issue(
                issue.recipient,
                issue.generation,
                issue.counter,
                &issue.msg_id,
                issue.message_hash,
            )?;
        }
        self.recipients.insert(history.floor.recipient);
        if let Some(held) = self.observed.get_mut(key) {
            held.merge(history)?;
        } else {
            self.observed.insert(key.to_vec(), history);
        }
        Ok(())
    }

    /// What a version offered, from either side: only the commit that reserves a version
    /// writes it, so both hold the same.
    pub(crate) fn offered(
        &mut self,
        key: Vec<u8>,
        value: Vec<u8>,
        binder: &state::Binder<'_>,
    ) -> Result<()> {
        state::restored::<offers::ListOffer>(&key, &value, binder)?;
        self.offers.insert(key, value);
        Ok(())
    }

    pub(crate) fn writes(mut self) -> Result<Vec<LocalWrite>> {
        let paid_within =
            |(at, held): (_, &answers::Answers)| held.paid_within(self.floors.get(at));
        if !self.answers.iter().all(paid_within) {
            return Err(crate::PaykitError::corrupt());
        }
        let mut writes = Vec::new();
        for (key, value) in self.offers {
            writes.push(LocalWrite::Put { key, value });
        }
        for (original, ids) in self.batches {
            if !self.applied.contains(&original) {
                writes.push(original.write(&ids)?);
            }
        }
        for (key, history) in self.observed {
            writes.push(LocalWrite::Put {
                key,
                value: state::encode(&history)?,
            });
        }
        for (recipient, issue) in self.floors {
            writes.push(state::local_put(
                &key::list_reservation(&recipient),
                &issue,
            )?);
        }
        for recipient in self.recipients {
            let mut restored = ListRecipient::restored(recipient)?;
            restored.answers = self.answers.remove(&recipient).unwrap_or_default();
            writes.push(state::local_put(
                &key::list_recipient(&recipient),
                &restored,
            )?);
        }
        Ok(writes)
    }

    pub(crate) fn recipient(&mut self, recipient: ListRecipient) -> Result<()> {
        for (version, id, hash) in recipient.answers.issues() {
            self.remember_issue(
                recipient.recipient,
                version.generation(),
                version.counter(),
                id,
                hash,
            )?;
        }
        self.recipients.insert(recipient.recipient);
        self.answers
            .entry(recipient.recipient)
            .or_default()
            .retain_history(recipient.answers);
        Ok(())
    }
}

/// Whether a queued list goes now. `observed` is the service time its delivery operation
/// observed, if any.
pub(crate) fn may_send(
    view: &DeliveryView<'_>,
    observed: Option<u64>,
) -> std::result::Result<bool, StoreFailure> {
    fn allowed(view: &DeliveryView<'_>, observed: Option<u64>) -> Result<bool> {
        let message = view.message();
        let local = view.local();
        if !view.cert().holds_scope(SCOPE) {
            return Ok(false);
        }
        let Some(recipient) =
            crate::state::view_get::<ListRecipient>(local, &key::list_recipient(&message.to))?
        else {
            return Ok(false);
        };
        let Some(issue) =
            crate::state::view_get::<ListReservation>(local, &key::list_reservation(&message.to))?
        else {
            return Ok(false);
        };
        if issue.choice != recipient.choice
            || issue.id != message.msg_id
            || issue.hash != view.hash()
        {
            return Ok(false);
        }
        let list = PrivatePaymentList::from_body(&message.body)?;
        if list.payment_endpoints.is_empty() {
            // A withdrawal goes while sends are held, on its first delivery, its retries and
            // a restore's re-send; sent again in answer to a `resend_request`, Section 9
            // decides it, which needs a deny copy that permits the counterparty (Paykit
            // spec 8.1, "Messages already queued"; 9). It only stops payments, so its own
            // expiry never holds it back.
            if view.resend()
                && (!crate::receive::reads_lists(view.cert().scopes())
                    || crate::send_holds::deny_decision(view)?
                        != crate::send_holds::DenyDecision::Permits)
            {
                return Ok(false);
            }
            return Ok(issue.revision.is_none());
        }
        // The expiry is a service time, so the highest one known judges it, not the device
        // clock, on a re-send too. While none is known the list waits for one.
        if state::delivery_get::<u64>(view, key::SERVICE_TIME)?
            .max(observed)
            .is_none_or(|now| list.expires_at <= now)
        {
            return Ok(false);
        }
        // A nonempty list goes only with the endpoints its addressee's own record holds now:
        // its reservation and its signed body both carry that revision, so a list queued
        // before a change, or carrying another counterparty's endpoints, never goes
        // (Paykit spec 8.4, "Publishing").
        let sent = list_revision(&chosen_endpoints(&list.payment_endpoints));
        if recipient
            .revision()
            .is_none_or(|current| current != sent || issue.revision != Some(current))
        {
            return Ok(false);
        }
        // A nonempty list goes only on the deny decision every held send is judged by: a
        // copy past its refresh interval or not known doesn't authorize it (Paykit spec 8.1,
        // "Messages already queued").
        Ok(crate::send_holds::deny_decision(view)? == crate::send_holds::DenyDecision::Permits)
    }
    allowed(view, observed).map_err(crate::protocol::view_failure)
}

fn current_publication(record: &SharedRecord) -> Result<ListPublicationRecord> {
    // Another write at the version held, or a divergent record, is a conflict the user
    // resolves (Paykit wire 5.8; Dispatch spec 12.6); a write not taken waits for a read.
    if record.different_write_at_held_version || record.divergent {
        return Err(
            Refusal::HeldForUser(crate::HeldForUserReason::PublicationConflict(
                PUBLICATION_CONFLICTS.into(),
            ))
            .into(),
        );
    }
    // A write not taken lasts until a write the app takes replaces it, which no read does
    // (Dispatch spec 8.2): it is held with the rest.
    if !record.authenticated || record.flagged || record.not_taken || record.doubtful {
        return Err(counter_unavailable().into());
    }
    let bytes = record.content.value().ok_or_else(counter_unavailable)?;
    let publication = ListPublicationRecord::read(bytes)?;
    if record.writer != publication.publisher {
        return Err(
            Refusal::HeldForUser(crate::HeldForUserReason::PublicationConflict(format!(
                "Paykit wire 5.8: app {} wrote another publisher's counter",
                pubky_dispatch_core::enc::zbase32_encode(&record.writer),
            )))
            .into(),
        );
    }
    Ok(publication)
}

fn bound_publication(
    record: &SharedRecord,
    derive: impl FnOnce(
        &RecordTarget,
    ) -> std::result::Result<[u8; 32], pubky_dispatch_client::app::AppError>,
) -> Result<ListPublicationRecord> {
    let publication = current_publication(record)?;
    let expected = target(
        &publication.publisher,
        &publication.recipient,
        publication.generation,
    );
    if record.collection != COLLECTION
        || record.policy != expected.collection.policy
        || derive(&expected)? != record.key
    {
        return Err(counter_unavailable().into());
    }
    Ok(publication)
}

/// A call that shares a Private Payment List or ends the sharing, for [`Paykit::queue_list`] and
/// [`ListsCall`].
#[derive(Clone, Debug)]
pub enum ListCall {
    /// [`Paykit::publish_list_to`].
    Publish {
        /// The counterparty.
        recipient: [u8; 32],
        /// The Payment Endpoints of its list.
        endpoints: BTreeMap<PaymentEndpointIdentifier, ListEndpoint>,
    },
    /// [`Paykit::withdraw_list_from`].
    Withdraw {
        /// The counterparty.
        recipient: [u8; 32],
    },
    /// [`Paykit::send_list_again`].
    SendAgain {
        /// The list the user was shown.
        shown: UnknownListDelivery,
        /// The user confirmed another version.
        confirmed: UserConfirmed,
    },
}

impl ListCall {
    fn recipient(&self) -> [u8; 32] {
        match self {
            Self::Publish { recipient, .. } | Self::Withdraw { recipient } => *recipient,
            Self::SendAgain { shown, .. } => shown.recipient,
        }
    }
}

/// The lists of many counterparties in one call, as after an import, or their withdrawals before
/// the user leaves: those still to make, and what the turns so far say of the others
/// ([`Paykit::lists_turn`]).
pub struct ListsCall {
    left: VecDeque<ListCall>,
    /// What a refused batch left of each of the next lists: its answer, or `None` for one the
    /// batch held, whose choice is stored and which goes alone.
    refused: VecDeque<Option<ListAnswer>>,
    /// What the turn under way decided so far of each of its lists, which are the next ones.
    turn: Vec<Option<ListAnswer>>,
    run: ListRun,
}

impl ListsCall {
    /// Make each of `lists`, in this order.
    #[must_use]
    pub fn new(lists: impl IntoIterator<Item = ListCall>) -> Self {
        Self {
            left: lists.into_iter().collect(),
            refused: VecDeque::new(),
            turn: Vec::new(),
            run: ListRun::default(),
        }
    }

    /// What is decided of the lists that no turn returned the answer of, in their order: `None`
    /// for each that isn't decided. Those past the end aren't either. It is for a host that drops
    /// a turn in the middle, as when it closes the app: a list that this turn or a refused batch
    /// had decided before has its answer all the same.
    #[must_use]
    pub fn decided(&self) -> Vec<Option<ListAnswer>> {
        let known = |answers: Option<&Option<ListAnswer>>| answers.cloned().flatten();
        (0..self.refused.len().max(self.turn.len()))
            .map(|at| known(self.turn.get(at)).or_else(|| known(self.refused.get(at))))
            .collect()
    }

    /// Whether every list has its answer.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.left.is_empty()
    }
}

/// What a [`ListsCall`] came to for one of its lists.
#[derive(Clone, Debug, PartialEq)]
pub struct ListAnswer {
    /// The counterparty the call was for.
    pub recipient: [u8; 32],
    /// The `msg_id` of the message that carries what the call asked for, the list or the
    /// withdrawal: queued by this call, or by an earlier one that asked for the same.
    /// [`Paykit::message_delivery`] says where it stands, also after the next flush. `None` when
    /// nothing has to be sent, as for a withdrawal from a counterparty no list ever went to.
    /// Otherwise why the call isn't known to be made, as its own method answers. An error that
    /// names a kept batch ([`crate::PaykitError::kept_batch`]), a failure of the store and an
    /// alarm can mean that the message is queued. With any other this call queued none.
    /// [`crate::PaykitError::Conflict`] says that a later call changed what the counterparty is to
    /// have before this one was made, and the later choice stands. Calling again is safe only with
    /// the last wanted choice of each counterparty: an earlier one would replace it.
    pub answer: Result<Option<String>>,
}

/// What brings a counterparty its list, which decides whether it is tried at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublishedBy {
    /// A call of the host, which has the list sent right after.
    Host,
    /// A receive's pass over the lists, or [`Paykit::lists_turn`]. It only queues them for the
    /// next flush: a try reads the counterparty's `identity.json`, so it would wait for each
    /// one that can't be reached.
    Pass,
    /// The renewal of a list that is due, in the same pass and queued the same way.
    Renewal,
}

impl Paykit {
    /// A new sharing choice or empty withdrawal reserved after restore is already current.
    pub(crate) async fn list_has_current_choice(
        &self,
        queued: &pubky_dispatch_client::app::QueuedMessage,
    ) -> Result<bool> {
        let recipient = self
            .local_get::<ListRecipient>(&key::list_recipient(&queued.to))
            .await?;
        let issue = self
            .local_get::<ListReservation>(&key::list_reservation(&queued.to))
            .await?;
        Ok(recipient.zip(issue).is_some_and(|(recipient, issue)| {
            issue.choice == recipient.choice
                && issue.id == queued.msg_id
                && issue.hash == queued.hash
        }))
    }

    /// Restore normally commits the fresh withdrawal with the publication history.
    /// A carried delivery can also be the only evidence of its recipient (Paykit spec 7.2).
    pub(crate) async fn keep_list_withdrawal(&mut self, recipient: &[u8; 32]) -> Result<()> {
        let at = key::list_recipient(recipient);
        if self.local_get::<ListRecipient>(&at).await?.is_none() {
            self.local_put(&at, &ListRecipient::restored(*recipient)?)
                .await?;
        }
        Ok(())
    }

    async fn publication_at(&self, record: &SharedRecord) -> Result<ListPublicationRecord> {
        let current = bound_publication(record, |target| self.app.record_key(target))?;
        if current.publisher == self.app_id() {
            let history = self
                .local_get::<PublicationHistory>(&key::publication_history(&record.key))
                .await?
                .ok_or_else(counter_unavailable)?;
            history.check_current(&current)?;
            if let Some(applied) = self
                .local_get::<ListReservation>(&key::list_reservation(&current.recipient))
                .await?
                .filter(|issue| issue.generation == current.generation)
            {
                if applied.counter > current.counter
                    || (applied.counter == current.counter && !applied.matches(&current))
                {
                    return Err(counter_unavailable().into());
                }
            }
        }
        Ok(current)
    }

    fn later_recipient_key(
        &self,
        held: &SharedRecord,
        recipient: &[u8; 32],
        earlier: u64,
    ) -> Result<bool> {
        let Some(generation) = held
            .policy
            .permanent
            .as_ref()
            .and_then(|p| p.generation)
            .filter(|generation| *generation > earlier)
        else {
            return Ok(false);
        };
        Ok(self
            .app
            .record_key(&target(&self.app_id(), recipient, generation))?
            == held.key)
    }

    /// Whether anything this app holds contradicts the service holding no counter at `key`.
    async fn counter_seen(&self, key: &[u8; 32]) -> Result<bool> {
        Ok(self
            .local_get::<PublicationHistory>(&key::publication_history(key))
            .await?
            .is_some()
            || self.app.record_seen(key).await?.is_some())
    }

    /// Whether a generation after `earlier`, up to the active `generation`, holds a list for
    /// `recipient`. The active generation has a different key for this recipient. For a jump
    /// across intervening generations, only a current inventory covers all of them.
    async fn newer_list_reserved(
        &mut self,
        recipient: &[u8; 32],
        earlier: u64,
        generation: u64,
        report: Option<&ReceiveReport>,
    ) -> Result<bool> {
        let publisher = self.app_id();
        let active = target(&publisher, recipient, generation);
        let key = self.app.record_key(&active)?;
        match self.app.read_record_fresh(&active).await? {
            RecordRead::Fresh(record) => {
                self.publication_at(&record).await?;
                return Ok(true);
            }
            RecordRead::Kept {
                record: None,
                reason: KeptReason::NotFound,
            } if !self.counter_seen(&key).await? => {}
            _ => return Err(counter_unavailable().into()),
        }
        if generation - earlier == 1 {
            return Ok(false);
        }
        if self
            .local_scan::<PublicationHistory>(key::PUBLICATION_HISTORY)
            .await?
            .into_iter()
            .any(|(_, history)| {
                history.floor.publisher == publisher
                    && history.floor.recipient == *recipient
                    && history.floor.generation > earlier
            })
        {
            return Ok(true);
        }
        let report = report.ok_or_else(counter_unavailable)?;
        let inventory = self
            .app
            .current_collection(&collection(), report)
            .await?
            .ok_or_else(counter_unavailable)?;
        for record in inventory.live {
            if self.later_recipient_key(&record, recipient, earlier)? {
                self.publication_at(&record).await?;
                return Ok(true);
            }
        }
        for key in inventory.uncertain_keys {
            // The signed floors above already exclude a later issue at a known key.
            // An unknown opaque key could still belong to this recipient.
            if self
                .local_get::<PublicationHistory>(&key::publication_history(&key))
                .await?
                .is_none()
            {
                return Err(counter_unavailable().into());
            }
        }
        Ok(false)
    }

    /// Set the Private Payment List of the counterparty the host chose to `endpoints`, and
    /// share it. The counterparty is owed the list until its conditional publication
    /// applies; no other counterparty's list, counter or answers change (Paykit spec 8.4,
    /// 8.4.1). The same endpoints again send nothing new for that counterparty, so the host
    /// may call this for each counterparty at every start and after a restore; the call still
    /// does work already owed to it, such as delivering a queued list or answering a list
    /// request.
    ///
    /// Once less than half of the list's 30 days is left, a receive queues for the counterparty
    /// a newer version with the same endpoints, which the next [`Paykit::flush`] sends. It
    /// queues at most 20 such renewals in one receive, and none while sends to the counterparty
    /// are held or the list's delivery is unknown (Paykit wire 4.13, Renewal). A list with a
    /// single-use endpoint is never renewed this way.
    ///
    /// While another copy of the app (the same App ID) reserved the counterparty's newest
    /// version, this one neither renews its list nor answers its list requests, and the same
    /// endpoints again send nothing: they could put back what that copy replaced or withdrew.
    /// Changed endpoints, or a withdrawal, still go (Paykit spec 8.4.1).
    ///
    /// An endpoint marked `single_use` is offered to one counterparty, in one version of its
    /// list: the counterparty pays that version at most once, whichever endpoint it pays. So
    /// a set holding one is signed once. A list request, a restore or a delivery of unknown
    /// outcome never signs it again; the counterparty gets a newer list only when the host
    /// sets another one, whose single-use payloads are all new (Paykit spec 8.4, "Reusable
    /// and single-use endpoints"). The SDK compares a changed set with the sets it holds now;
    /// it doesn't remember a payload that an earlier change, a withdrawal or a restore
    /// removed, so the host never supplies a single-use payload twice.
    ///
    /// What a refused call leaves depends on where it is refused. The refusals made before
    /// the set is looked at (the first read after a restore, no endpoints, a missing scope)
    /// store nothing and leave an earlier set as it was. While sends to the counterparty are
    /// held (it is blocked, or the deny list's copy isn't known), a changed set for a
    /// counterparty already chosen is kept and goes at a later receive, and a first share,
    /// to a counterparty not chosen, stores nothing: the host calls again once sharing is
    /// allowed. Once the set is stored, a failure of its publication leaves it stored, and a
    /// later receive queues it. The list goes with the steps the host makes next
    /// ([`Paykit::work_due`]); a failed try leaves it queued, and [`Paykit::flush`] has it
    /// tried again.
    ///
    /// # Errors
    ///
    /// [`Refusal::ListDeliveryUnknown`] when the counterparty's current list is one the
    /// client gave up with an unknown outcome and this call leaves it current: nothing sends
    /// it again without the user's confirmation ([`Paykit::send_list_again`]; Paykit spec 9),
    /// while a changed set goes. A list with a single-use endpoint isn't reported: it is
    /// never sent again, only replaced by a changed set. [`Refusal::Usage`] for the app's own
    /// identity or no endpoints (withdraw with [`Paykit::withdraw_list_from`] instead);
    /// [`Refusal::EndpointReused`] when a changed set offers a payload twice, or one a set
    /// held offers, and either mark is single-use, naming its identifier: nothing is stored,
    /// and the set needs a new payload for each single-use endpoint;
    /// [`Refusal::ScopeMissing`] without `paykit_request`. [`Refusal::HeldForUser`] while the
    /// deny list holds the recipient; [`Refusal::NotNow`] while its copy isn't known, or
    /// while an earlier publication is unresolved. A store or client failure. The call makes
    /// a restore's first read while it is pending, then publishes only this counterparty's
    /// list (Paykit spec 8.4.1). That read first tells a change of the public endpoints
    /// saved earlier and not signed: while it can't, the call
    /// ends with the store's failure, an alarm or [`Refusal::HeldForUser`] as itself, or
    /// otherwise with [`Refusal::NotNow`] ([`crate::NotNowReason::EndpointChangeUntold`])
    /// (Paykit spec 4, "Changes saved and not yet signed").
    pub async fn publish_list_to(
        &mut self,
        recipient: [u8; 32],
        endpoints: BTreeMap<PaymentEndpointIdentifier, ListEndpoint>,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.first_read_before_writing().await?;
        self.refresh_own()?;
        let mut run = ListRun::default();
        let choice = self
            .choose_recipient(recipient, endpoints, &mut run)
            .await?;
        self.store_choices([&choice], &run).await?;
        Box::pin(self.publish_recipient(choice, None, PublishedBy::Host)).await?;
        self.refuse_unknown_list(&recipient).await
    }

    /// Make `call` without having its list sent right after: the choice is stored, and the list
    /// signed, recorded and queued. The next [`Paykit::flush`] sends it, with those of other
    /// calls. Everything else is as in `call`'s own method. For several counterparties, make one
    /// [`ListsCall`].
    ///
    /// # Errors
    ///
    /// Those of `call`'s own method.
    pub async fn queue_list(&mut self, call: ListCall) -> Result<()> {
        let mut call = ListsCall::new([call]);
        let answers = Box::pin(self.lists_turn(&mut call)).await?;
        let only = answers.into_iter().next();
        only.ok_or_else(crate::PaykitError::corrupt)?
            .answer
            .map(drop)
    }

    /// Make the next turn of `call`: at most eight of its lists, in the order given, each as
    /// [`Paykit::queue_list`] makes one. Call it again until `call` is done, and let whatever
    /// else waits for the app go first each time, as with [`Paykit::peers_turn`]. Then one
    /// [`Paykit::flush`] sends them all.
    ///
    /// One batch reserves the new versions of a turn, each on the counter that was read (Paykit
    /// spec 8.4.1), and from four counterparties on, one listing reads this app's counters in
    /// place of a read for each. So 200 lists take fewer than 30 requests. A withdrawal of a list
    /// that never left takes a read more, which shows that there is nothing to send. A counter that
    /// moved meanwhile refuses its batch, whose lists then go one by one in the next turns, on
    /// counters read again. What was decided of the turn's other lists stands.
    ///
    /// Returns the answers of the lists it decided, with the ID of the message that carries what
    /// each asked for ([`ListAnswer`]). It can decide none, as when a batch was refused. One that
    /// can't be made keeps no other from being made: not a counterparty that is blocked or whose
    /// counter can't be verified, nor one that can't be reached, since nothing is sent here. A
    /// later call for the same counterparty follows the outcome of the earlier one, as two single
    /// calls do. Calling again is safe only with the last wanted choice of each counterparty: an
    /// earlier one would replace it. A choice signed already isn't signed again, and has the same
    /// message as its answer. A call that is dropped leaves undone what its turns didn't hold.
    ///
    /// As a rule, a Dispatch that doesn't answer is waited for once in the whole call. A list
    /// whose batch got no answer has that error ([`crate::PaykitError::kept_batch`]): it stays
    /// kept and goes again by itself, and no further version for that counterparty is signed
    /// before it is decided. Those whose counter is known are kept behind it. Every other list
    /// has the reason the call stopped for as its answer: it stays owed, and a later call or
    /// receive brings it.
    ///
    /// The new lists of a turn share one look at the deny list, so one may be judged on a copy
    /// that became due during that turn. If the look failed, that is the answer of each of them,
    /// and nothing of such a list is stored: call again.
    ///
    /// What a turn changes is stored in one commit, before it asks for a counter. If that fails, it
    /// is the answer of each list it changed, and none of them is known to be stored: call again.
    ///
    /// # Errors
    ///
    /// For the turn, with nothing stored and `call` as it was: the first read's failure, and
    /// [`Refusal::AppRemoved`]. For a list, in its answer: those of its own method.
    pub async fn lists_turn(&mut self, call: &mut ListsCall) -> Result<Vec<ListAnswer>> {
        let settled: Vec<_> = call.refused.iter().map_while(Clone::clone).collect();
        if !settled.is_empty() {
            call.refused.drain(..settled.len());
            call.left.drain(..settled.len());
            return Ok(settled);
        }
        // A delivery operation for the whole turn (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.first_read_before_writing().await?;
        self.refresh_own()?;
        let alone = !call.refused.is_empty();
        let at_once = if alone { 1 } else { LISTS_A_TURN };
        let mut named = BTreeSet::new();
        let turn: Vec<_> = (call.left.iter().take(at_once))
            .take_while(|list| named.insert(list.recipient()))
            .cloned()
            .collect();
        let count = turn.len();
        // Other calls and the time since the last turn can have changed these. What stopped the
        // call stays, so no later turn waits for a Dispatch that doesn't answer.
        call.turn = vec![None; count];
        let run = &mut call.run;
        (run.deny, run.offers, run.queued) = (None, None, None);
        run.changed.clear();
        if let Some((batch, _)) = run.unanswered {
            // Only a batch known to be settled shows that the Dispatch answered since.
            let status = self.app.kept_batch(batch).await;
            if !matches!(status, Err(_) | Ok(Some(KeptBatchStatus::Kept { .. }))) {
                run.unanswered = None;
            }
        }
        Box::pin(self.queue_turn(turn, alone, run, &mut call.turn)).await;
        let refused = |one: &ListAnswer| one.answer.clone().err().filter(refuses_app);
        if let Some(error) = call.turn.iter().flatten().find_map(refused) {
            // The Dispatch no longer takes this app, for whomever a list is. The answers stay in
            // the call while this waits: the turn can be dropped here too.
            let told = self.told_if_removed(error).await;
            let answers = call.turn.iter_mut().flatten();
            for one in answers.filter(|one| refused(one).is_some()) {
                one.answer = Err(told.clone());
            }
            call.run.failed = Some(told);
        }
        let answers = std::mem::take(&mut call.turn);
        if answers.iter().any(Option::is_none) {
            call.refused = answers.into();
            return Ok(Vec::new());
        }
        call.refused.pop_front();
        call.left.drain(..count);
        Ok(answers.into_iter().flatten().collect())
    }

    /// [`Paykit::lists_turn`] for `calls`, each for another counterparty. Their answers go into
    /// `decided`, each as soon as it is known. The answer stays `None` for each whose version was
    /// in a batch that was refused for what it holds: it reserved nothing, so each of them is to go
    /// `alone`, on a counter read again ([`Paykit::resolve_publications`]), and the one that was
    /// refused then fails by itself.
    async fn queue_turn(
        &mut self,
        calls: Vec<ListCall>,
        alone: bool,
        run: &mut ListRun,
        decided: &mut [Option<ListAnswer>],
    ) {
        let told = |recipient, answer| Some(ListAnswer { recipient, answer });
        // What each counterparty is owed, and whether its call reports a list of unknown delivery.
        let mut owed = Vec::new();
        for (call, decided) in calls.into_iter().zip(decided.iter_mut()) {
            let to = call.recipient();
            let chosen = match call {
                // Its choice was checked and stored before the batch was refused. A later one that
                // another call made since stands, and its message isn't this call's answer.
                _ if alone => {
                    let choice = self.local_get(&key::list_recipient(&to)).await;
                    choice.and_then(|choice: Option<ListRecipient>| match choice {
                        Some(choice) if choice.is_asked_by(&call) => Ok(Some((choice, true))),
                        None if matches!(call, ListCall::Withdraw { .. }) => Ok(None),
                        _ => Err(crate::PaykitError::Conflict(
                            "a later call changed what this counterparty is to have".into(),
                        )),
                    })
                }
                ListCall::Publish {
                    recipient,
                    endpoints,
                } => self
                    .choose_recipient(recipient, endpoints, run)
                    .await
                    .map(|choice| Some((choice, true))),
                ListCall::Withdraw { recipient } => self.leave_recipient(recipient, run).await,
                ListCall::SendAgain { shown, .. } => {
                    // It has a batch of its own, whose refusal is its answer. So its counter is
                    // read now, as in its own method: a listed one can have moved since.
                    let counters = run.listed.take();
                    let confirmed = self.confirm_list(&shown, PublishedBy::Pass, run);
                    let confirmed = Box::pin(confirmed).await;
                    run.listed = counters;
                    confirmed.map(|()| None)
                }
            };
            match chosen {
                Ok(Some((choice, tells_unknown))) => owed.push((decided, choice, tells_unknown)),
                Ok(None) => *decided = told(to, self.list_message(&to, false).await),
                Err(error) => *decided = told(to, Err(error)),
            }
        }
        let choices = owed.iter().map(|(_, choice, _)| choice);
        if let Err(error) = self.store_choices(choices, run).await {
            // Those stored before this turn are as they were, and go on.
            owed.retain_mut(|(decided, choice, _)| {
                let lost = run.changed.contains_key(&choice.recipient);
                if lost {
                    **decided = told(choice.recipient, Err(error.clone()));
                }
                !lost
            });
        }
        let choices: Vec<_> = owed.iter().map(|(_, choice, _)| choice).collect();
        self.list_counters_for(&choices, run).await;
        let (mut places, mut versions) = (Vec::new(), Vec::new());
        for (decided, choice, tells_unknown) in owed {
            let to = choice.recipient;
            let prepared = self.prepare_recipient(choice, None, PublishedBy::Pass, run);
            match Box::pin(prepared).await {
                Ok(Prepared::Visited(_)) => {
                    *decided = told(to, self.list_message(&to, tells_unknown).await);
                }
                Ok(Prepared::Version(version)) => {
                    places.push(decided);
                    versions.push(*version);
                }
                Err(error) => *decided = told(to, Err(error)),
            }
        }
        let mut error = None;
        if !versions.is_empty() {
            error = self.reserve_versions(&versions, run).await.err();
        }
        // The refusal of a single version on a counter just read is its own.
        if !alone && (versions.len() > 1 || run.listed.is_some()) {
            if let Some(crate::PaykitError::Client(error)) = &error {
                if refuses_the_batch(error) && !none_goes_now(error) {
                    // Another copy of the app may have moved more of them.
                    self.counters_listed = None;
                    return;
                }
            }
        }
        let queued = |version: &NextVersion| {
            let issue = &version.signed.publication;
            (issue.recipient, issue.msg_id.clone())
        };
        let queued: Vec<_> = versions.iter().map(queued).collect();
        let followed = self.follow_reserved(versions, error.as_ref(), PublishedBy::Pass);
        let followed = Box::pin(followed).await;
        for ((decided, (to, msg_id)), followed) in places.into_iter().zip(queued).zip(followed) {
            *decided = told(to, followed.map(|()| Some(msg_id)));
        }
    }

    /// The message of the version that signs what `recipient` is owed now; `None` when nothing
    /// is signed for it and nothing is owed. With `tells_unknown`, a list of unknown delivery is
    /// the answer instead.
    async fn list_message(
        &mut self,
        recipient: &[u8; 32],
        tells_unknown: bool,
    ) -> Result<Option<String>> {
        if tells_unknown {
            self.refuse_unknown_list(recipient).await?;
        }
        let at = key::list_recipient(recipient);
        let Some(choice) = self.local_get::<ListRecipient>(&at).await? else {
            return Ok(None);
        };
        let issue = self
            .local_get::<ListReservation>(&key::list_reservation(recipient))
            .await?;
        Ok(issue
            .filter(|issue| issue.signs(&choice))
            .map(|issue| issue.id))
    }

    /// List this app's counters once, when at least [`LISTED_FROM`] versions of the turn need
    /// theirs. A listing that stops early, as when another of the identity's apps writes
    /// meanwhile, decides nothing: the turn's counters are read one by one then, and the next
    /// turn's listing goes on. One that fails ends the call's reads, whatever the error: a read
    /// for each counterparty would get the same answer.
    ///
    /// A complete listing serves the later calls of this handle too, for ten minutes
    /// ([`Listed::serves`]) and for the counters this app holds ([`Listed::earlier`]). It read
    /// them from the service, and the app's own writes and the feed keep them current. If one
    /// moved without the app knowing, nothing is written over it: each version is conditioned on
    /// the write it was built on, so its batch is refused and queues nothing, and its lists then
    /// go on counters read again (Paykit spec 8.4.1). More may have moved, so that also ends the
    /// use of the listing. A move, a change of the identity's key and a provider loss each begin
    /// another generation, and a restored app is loaded anew.
    ///
    /// An earlier listing doesn't tell a first version, so it serves a call only until a turn has
    /// one. The call then lists anew, however few counters the turn needs, and so it does once the
    /// listing it used has served its time. The new one serves the rest of the call, as one made at
    /// its start would have. Where that time ends within a turn, the rest of that turn's counters
    /// are read one by one ([`Paykit::publication_base`]).
    async fn list_counters_for(&mut self, owed: &[&ListRecipient], run: &mut ListRun) {
        let (generation, now) = (self.app.own_identity().generation(), self.now());
        let since = web_time::Instant::now();
        let serves = |listed: &Listed| listed.serves(generation, now);
        let used = run.listed.filter(serves);
        let own = used.is_some_and(|listed| !listed.earlier);
        if run.stopped().is_some() || own || !self.holds(SCOPE) {
            return;
        }
        let (mut needed, mut first) = (0, false);
        for choice in owed {
            let at = key::list_reservation(&choice.recipient);
            let held = self.local_get::<ListReservation>(&at).await;
            let held = held.as_ref().ok().and_then(Option::as_ref);
            if held.is_some_and(|issue| issue.signs(choice)) {
                continue;
            }
            needed += 1;
            first |= held.is_none_or(|issue| issue.generation < generation);
        }
        let ended = run.listed.is_some() && (first || used.is_none());
        let from = if ended { 1 } else { LISTED_FROM };
        if needed < from {
            return;
        }
        run.listed = self.counters_listed.filter(serves);
        if run.listed.is_some() && !first {
            return;
        }
        // The generation the counters are of (Paykit spec 8.4.1 step 1).
        match self.own_identity_confirmed(false).await {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => run.failed = Some(refusal.into()),
            Err(error) => run.failed = Some(error),
        }
        // The listing can take a renewed certificate, which signs Paykit's member: a held
        // change is told first (`Paykit::held_change_settled_before_read`).
        if run.failed.is_some()
            || Box::pin(self.held_change_settled_before_read())
                .await
                .is_err()
        {
            return;
        }
        let listed = self.app.list_collection(&collection()).await;
        let generation = self.app.own_identity().generation();
        match listed {
            Ok(page) if page.more => {}
            Ok(_) => {
                let told = self.service_time().unwrap_or_default();
                let listed = |earlier| Listed {
                    generation,
                    told,
                    at: now,
                    since,
                    earlier,
                };
                self.counters_listed = Some(listed(true));
                run.listed = Some(listed(false));
            }
            // As a counter that can't be read now (`Paykit::read_counter`).
            Err(AppError::Transport(_)) => run.failed = Some(counter_unavailable().into()),
            Err(error) => run.failed = Some(error.into()),
        }
    }

    /// The counter at `key` as the listing left it, by the checks of a read of its own:
    /// the publisher's write, bound to its key, and no older than one this app holds
    /// ([`Paykit::publication_at`]); or none, for the `first` version of a generation, when a
    /// listing of this call covered the key without showing it (Dispatch spec 10.3.1, "Absence")
    /// and nothing this app holds contradicts that. `None` when it isn't decided: the counter is
    /// read then.
    /// The write that follows is conditioned on this version, so a counter that changed since
    /// refuses it (Paykit spec 8.4.1).
    async fn listed_base(
        &self,
        key: &[u8; 32],
        first: bool,
    ) -> Result<Option<(u64, UnknownMembers)>> {
        Ok(match self.app.shared_record(key).await? {
            Some(held) => match self.publication_at(&held).await {
                Ok(current) => Some((current.counter, current.unknown)),
                Err(_) => None,
            },
            None if first && !self.counter_seen(key).await? => Some((0, UnknownMembers::default())),
            None => None,
        })
    }

    /// Store that `recipient` is to have a list of `endpoints`, and return the choice, for the
    /// publication that follows. The call's reads are `run`'s.
    async fn choose_recipient(
        &mut self,
        recipient: [u8; 32],
        endpoints: BTreeMap<PaymentEndpointIdentifier, ListEndpoint>,
        run: &mut ListRun,
    ) -> Result<ListRecipient> {
        if recipient == self.identity() {
            return Err(Refusal::Usage(
                "Paykit spec 8.4: a publishing app chooses a counterparty".into(),
            )
            .into());
        }
        if endpoints.is_empty() {
            return Err(Refusal::Usage(
                "Paykit spec 8.4: an empty list withdraws it: call withdraw_list_from".into(),
            )
            .into());
        }
        if !self.holds(SCOPE) {
            return Err(Refusal::ScopeMissing(SCOPE.into()).into());
        }
        let offered = chosen_endpoints(&endpoints);
        let at = key::list_recipient(&recipient);
        let prior = self.local_get::<ListRecipient>(&at).await?;
        let unchanged = prior
            .as_ref()
            .is_some_and(|prior| prior.chosen && prior.endpoints == offered);
        if !unchanged {
            self.refuse_reused_endpoint(&offered, run).await?;
        }
        let choice = match prior {
            Some(prior) if unchanged => prior,
            // A change owed to a counterparty already chosen is kept whatever holds it now
            // (Paykit spec 8.4, "Blocked counterparties").
            Some(mut prior) if prior.chosen => {
                prior.endpoints = offered;
                run.changed.insert(recipient, prior.endpoints.clone());
                prior
            }
            prior => {
                self.refuse_list_while_held(&recipient, run).await?;
                let chosen = ListRecipient::choose(prior, recipient, offered)?;
                run.changed.insert(recipient, chosen.endpoints.clone());
                chosen
            }
        };
        Ok(choice)
    }

    /// [`Paykit::refuse_while_sends_held`] for a list, on the one look of its turn at the deny
    /// list (Paykit spec 8.4, "Blocked counterparties").
    async fn refuse_list_while_held(
        &mut self,
        recipient: &[u8; 32],
        run: &mut ListRun,
    ) -> Result<()> {
        let look = match run.deny.take() {
            Some(look) => look,
            None => self.look_at_deny_list(run).await,
        };
        run.deny.insert(look).clone()?;
        self.require_sends_allowed(recipient).await
    }

    /// Read the deny list again if it is due, unless the call lost the Dispatch: then only a copy
    /// that isn't due can be judged.
    async fn look_at_deny_list(&mut self, run: &mut ListRun) -> Result<()> {
        if let Some(error) = run.stopped() {
            let fresh = self.deny_copy_is_fresh().await?;
            return if fresh { Ok(()) } else { Err(error.clone()) };
        }
        let mut failed = None;
        let read = self.read_lists_when_due(&mut failed).await;
        // Noted before a store failure can end the look: the Dispatch isn't waited for again.
        if let Some(error) = &failed {
            run.note(error);
        }
        read?;
        failed.map_or(Ok(()), |_| Err(self.deny_copy_unknown()))
    }

    /// Store those of `choices` that `run` changed, in one commit: all of them, or none.
    async fn store_choices<'a>(
        &mut self,
        choices: impl IntoIterator<Item = &'a ListRecipient>,
        run: &ListRun,
    ) -> Result<()> {
        let mut tx = Tx::default();
        for choice in choices {
            if run.changed.contains_key(&choice.recipient) {
                tx.put(&key::list_recipient(&choice.recipient), choice)?;
            }
        }
        self.local_commit(tx).await
    }

    /// Refuse a changed set that offers a payload twice, or shares one with a set this app
    /// holds, for this counterparty or another, when either mark is single-use: two payers,
    /// or one payer twice, would be offered the same payload, and its payment could be
    /// credited to the wrong one (Paykit spec 8.4, "Reusable and single-use endpoints").
    async fn refuse_reused_endpoint(
        &self,
        endpoints: &ChosenEndpoints,
        run: &mut ListRun,
    ) -> Result<()> {
        let stored = match &mut run.offers {
            Some(held) => held,
            unread => unread.insert(
                self.local_scan::<ListRecipient>(key::LIST_RECIPIENTS)
                    .await?
                    .into_iter()
                    .map(|(_, held)| (held.recipient, held.endpoints))
                    .collect(),
            ),
        };
        let changed = &run.changed;
        let kept = stored.iter().filter(|(to, _)| !changed.contains_key(*to));
        let held = kept.map(|(_, held)| held).chain(changed.values());
        for (id, endpoint) in endpoints {
            let others = endpoints
                .iter()
                .filter(|(other, _)| *other != id)
                .map(|(_, other)| other);
            let reused = others
                .chain(held.clone().flat_map(BTreeMap::values))
                .any(|other| {
                    other.payload == endpoint.payload && (endpoint.single_use || other.single_use)
                });
            if reused {
                return Err(Refusal::EndpointReused {
                    identifier: PaymentEndpointIdentifier::parse(id)?,
                }
                .into());
            }
        }
        Ok(())
    }

    /// Stop sharing with this counterparty. A fresh, empty list supersedes what it may hold.
    /// Lists still queued are taken back, and nothing is sent when the app can tell that none has
    /// ever left it (Paykit spec 8.4, "Withdrawing a list").
    /// If the client confirms first non-delivery, later receives can reserve a replacement
    /// after an hour, then hourly for the first day and daily while an earlier offer may be paid.
    /// Choosing the counterparty again ends this withdrawal.
    ///
    /// # Errors
    ///
    /// [`Refusal::ListDeliveryUnknown`] when the counterparty's current list is already
    /// an empty one whose delivery the client gave up with an unknown outcome, and the
    /// counterparty hasn't accepted it since. The counterparty stays withdrawn, and
    /// nothing is sent: pass the refusal's value to
    /// [`Paykit::send_list_again`] only once the user confirms another withdrawal
    /// (Paykit spec 8.4, 9). [`Refusal::NotNow`] while an earlier publication is
    /// unresolved, or while a confirmed list can't be published yet. [`Refusal::HeldForUser`]
    /// while the counterparty's counter can't be verified (Paykit spec 8.4.1);
    /// [`Refusal::ScopeMissing`] without `paykit_request`. A store or client failure.
    pub async fn withdraw_list_from(&mut self, recipient: [u8; 32]) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.first_read_before_writing().await?;
        self.refresh_own()?;
        let mut run = ListRun::default();
        let Some((choice, again)) = self.leave_recipient(recipient, &mut run).await? else {
            return Ok(());
        };
        self.store_choices([&choice], &run).await?;
        Box::pin(self.publish_recipient(choice, None, PublishedBy::Host)).await?;
        if again {
            self.refuse_unknown_list(&recipient).await?;
        }
        Ok(())
    }

    /// Store that `recipient` is to have no list any longer, and return the choice, for the
    /// publication that follows, and whether it had none before the call either: that one then
    /// reports a withdrawal of unknown delivery. `None` for a counterparty that never had one.
    async fn leave_recipient(
        &mut self,
        recipient: [u8; 32],
        run: &mut ListRun,
    ) -> Result<Option<(ListRecipient, bool)>> {
        let at = key::list_recipient(&recipient);
        let Some(mut prior) = self.local_get::<ListRecipient>(&at).await? else {
            return Ok(None);
        };
        if !prior.chosen {
            return Ok(Some((prior, true)));
        }
        // The current list's delivery and acceptance settle under the choice it was sent
        // for. The choice erases the endpoints and owes the withdrawal.
        self.unknown_issue(&mut prior).await?;
        let left = ListRecipient::choose(Some(prior), recipient, BTreeMap::new())?;
        run.changed.insert(recipient, BTreeMap::new());
        Ok(Some((left, false)))
    }

    /// Report the counterparty's current list whose delivery is unknown, after a call
    /// that would otherwise answer without sending anything (Paykit spec 9).
    async fn refuse_unknown_list(&mut self, recipient: &[u8; 32]) -> Result<()> {
        let at = key::list_recipient(recipient);
        let Some(mut current) = self.local_get::<ListRecipient>(&at).await? else {
            return Ok(());
        };
        // A kept confirmation needs no check here: the publication before this tries it,
        // and either reserves its version or fails the call.
        match self.unknown_issue(&mut current).await? {
            Some((_, shown)) => Err(Refusal::ListDeliveryUnknown(Box::new(shown)).into()),
            None => Ok(()),
        }
    }

    /// Send the counterparty a newly signed version of its list after the user confirmed
    /// `shown`, from [`Refusal::ListDeliveryUnknown`]. The earlier list may already have
    /// reached the counterparty; the new one supersedes it. It is what the counterparty's
    /// current choice calls for: its list if it is chosen, otherwise an empty one. The
    /// confirmation is kept with the shown list, and the version is built on the counter
    /// as read when it is reserved, whatever another installation or a move did to it
    /// since (Paykit spec 8.4, 8.4.1, 9).
    ///
    /// Returns once nothing of unknown outcome is left for the counterparty: the new
    /// version is queued, or the shown list was accepted, superseded or can no longer be
    /// paid since.
    ///
    /// # Errors
    ///
    /// [`Refusal::ListDeliveryUnknown`] with the current list when `shown` is no longer
    /// it; nothing is sent. [`Refusal::NotNow`] while the publication can't be made now,
    /// such as an unresolved earlier publication or held sends for a nonempty list: the
    /// confirmation is kept, and a later call or receive sends the list once it can.
    /// [`Refusal::NotFound`] for a
    /// counterparty never chosen. [`Refusal::ScopeMissing`] without `paykit_request`. A
    /// store or client failure.
    pub async fn send_list_again(
        &mut self,
        shown: &UnknownListDelivery,
        _confirmed: UserConfirmed,
    ) -> Result<()> {
        self.confirm_list(shown, PublishedBy::Host, &mut ListRun::default())
            .await
    }

    async fn confirm_list(
        &mut self,
        shown: &UnknownListDelivery,
        by: PublishedBy,
        run: &mut ListRun,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.first_read_before_writing().await?;
        self.refresh_own()?;
        if !self.holds(SCOPE) {
            return Err(Refusal::ScopeMissing(SCOPE.into()).into());
        }
        let at = key::list_recipient(&shown.recipient);
        let Some(mut recipient) = self.local_get::<ListRecipient>(&at).await? else {
            return Err(Refusal::NotFound.into());
        };
        match self.unknown_issue(&mut recipient).await? {
            Some((mut prior, current)) if current == *shown => {
                prior.confirmed = true;
                self.local_put(&key::list_reservation(&shown.recipient), &prior)
                    .await?;
            }
            Some((_, current)) => {
                return Err(Refusal::ListDeliveryUnknown(Box::new(current)).into())
            }
            // Accepted, superseded or no longer payable: the publication follows the
            // current choice as at any call, and a kept confirmation completes.
            None => {}
        }
        // The confirmation is kept by now: an unresolved earlier publication answers "not
        // now", and a later call or receive sends the confirmed version.
        Box::pin(self.publish_in(recipient, None, by, run)).await?;
        self.refuse_unknown_list(&shown.recipient).await
    }

    /// The counterparties whose list the user confirmed sending again
    /// ([`Paykit::send_list_again`]) and which hasn't been sent yet: a later call or receive
    /// sends it once it can. One leaves the list once its newer version is reserved, the
    /// earlier list is known to have arrived, or the counterparty's choice, the list's
    /// endpoints or its withdrawal changed, so another list goes instead; a confirmation is
    /// kept, and still sent, after the earlier list expired.
    ///
    /// # Errors
    ///
    /// A store failure.
    pub async fn lists_waiting_to_send_again(&self) -> Result<Vec<[u8; 32]>> {
        let mut waiting = Vec::new();
        for (_, issue) in self
            .local_scan::<ListReservation>(key::LIST_RESERVATIONS)
            .await?
        {
            if !issue.confirmed {
                continue;
            }
            let Some(recipient) = self
                .local_get::<ListRecipient>(&key::list_recipient(&issue.recipient))
                .await?
            else {
                continue;
            };
            // What the next publication sends it, as `publish_recipient` decides: the
            // confirmed version only for the same list, not yet known to have arrived. No
            // confirmation is kept for one with a single-use endpoint (`unknown_issue`).
            if issue.choice == recipient.choice
                && issue.revision == recipient.revision()
                && recipient.answers.first(&issue).is_none()
            {
                waiting.push(issue.recipient);
            }
        }
        Ok(waiting)
    }

    /// A receive's pass over the lists: note which of those on their way arrived
    /// ([`Paykit::note_arrivals`]), bring each other counterparty whose list is due
    /// ([`due::ListDue`]) what it is owed, then renew those due for it. A list with nothing
    /// due costs no store call of its own.
    ///
    /// A call that waits in `calls` goes before the next counterparty, once a visit asked the
    /// own Dispatch and one renewal due among those visited was tried: the others stay due, as
    /// the store shows them, and the next pass goes on after the last one visited. So lists that
    /// can't be brought now keep no renewal from its turn, however many calls keep coming.
    /// Returns whether it left some so.
    pub(crate) async fn tend_private_lists(
        &mut self,
        report: Option<&ReceiveReport>,
        calls: Option<&WaitingCalls>,
    ) -> Result<bool> {
        if !self.holds(SCOPE) {
            return Ok(false);
        }
        if self
            .local_get::<bool>(key::LIST_DISCOVERY)
            .await?
            .unwrap_or(false)
        {
            // The listing can take a renewed certificate, which signs Paykit's member: a held
            // change is told first (`Paykit::held_change_settled_before_read`).
            Box::pin(self.held_change_settled_before_read()).await?;
            let page = self.app.list_collection(&collection()).await?;
            let mut undiscovered = page.more;
            for held in self.app.records_of(COLLECTION).await? {
                let Ok(prior) = self.publication_at(&held).await else {
                    // A later key or a readable successor can still identify its recipient.
                    undiscovered |= held.content != RecordContent::Deleted;
                    continue;
                };
                if prior.publisher != self.app_id() {
                    continue;
                }
                self.keep_list_withdrawal(&prior.recipient).await?;
            }
            if !undiscovered {
                self.local_delete(key::LIST_DISCOVERY).await?;
            }
        }
        let reads_on = report.is_some_and(|report| report.more && !report.stopped);
        let mut due = self.due_lists(reads_on).await?;
        let mut left = self.note_arrivals(due.on_their_way, calls).await?;
        due.visits.sort_unstable_by_key(|due| {
            let visited = Some(due.recipient) <= self.last_list_visited;
            (visited, due.recipient)
        });
        let mut renewals = Vec::new();
        let mut asked = false;
        for recipient in due.visits {
            if asked && call_waits(calls) {
                left = true;
                break;
            }
            self.last_list_visited = Some(recipient.recipient);
            match Box::pin(self.publish_recipient(recipient, report, PublishedBy::Pass)).await {
                Ok(Visit::Nothing) => {}
                Ok(Visit::RenewalDue(renewal)) => renewals.push(renewal),
                Err(error) if crate::hold::local_failure(&error) => return Err(error),
                // One that failed may have asked too.
                Ok(Visit::Asked) | Err(_) => asked = true,
            }
        }
        left |= self.renew_lists(renewals, report, calls).await?;
        self.prune_list_offers().await?;
        self.prune_list_notices().await?;
        Ok(left)
    }

    /// Note which of the lists `on_their_way` arrived since the last look, [`LISTS_A_TURN`] of
    /// them in one commit: so many are far below what the store takes in one, however large each
    /// list is. A stop before a commit loses nothing: the client keeps the acceptance, and the
    /// next receive looks again.
    ///
    /// A call that waits in `calls` goes before the next one, once one was looked for, and the next
    /// receive goes on after that one. Returns whether it left some so.
    async fn note_arrivals(
        &mut self,
        mut on_their_way: Vec<(ListRecipient, ListReservation)>,
        calls: Option<&WaitingCalls>,
    ) -> Result<bool> {
        on_their_way.sort_unstable_by_key(|(recipient, _)| {
            let looked_for = Some(recipient.recipient) <= self.last_list_looked_for;
            (looked_for, recipient.recipient)
        });
        let (mut arrived, mut noted) = (Tx::default(), 0);
        let mut left = false;
        for (at, (mut recipient, issue)) in on_their_way.into_iter().enumerate() {
            left = at > 0 && call_waits(calls);
            if left {
                break;
            }
            self.last_list_looked_for = Some(recipient.recipient);
            let (_, seen) = self.see_list_acceptance(&mut recipient, &issue).await?;
            // The app can have stopped before it stored that this version was reserved.
            if recipient.settle_reserved() || seen {
                arrived.put(&key::list_recipient(&recipient.recipient), &recipient)?;
                noted += 1;
                if noted % LISTS_A_TURN == 0 {
                    self.local_commit(std::mem::take(&mut arrived)).await?;
                }
            }
        }
        self.local_commit(arrived).await?;
        Ok(left)
    }

    /// Renew the lists `due` names, each with its expiry and generation, the earliest first
    /// and at most [`RENEWALS_PER_RECEIVE`]; the others stay due for a later receive. A
    /// renewal that fails counts, so a failing service gets no more tries than that, and goes
    /// behind the others at the next receive, so it never keeps them from their turn. A
    /// counterparty that sends are held for takes no place: its renewal is owed until they
    /// aren't (Paykit spec 8.4, "Blocked counterparties"). Neither does one that another copy
    /// of the app sent a list or withdrawal in a later generation.
    ///
    /// A call that waits in `calls` goes before the next renewal, once one was tried. Returns
    /// whether it left some so.
    async fn renew_lists(
        &mut self,
        mut due: Vec<DueRenewal>,
        report: Option<&ReceiveReport>,
        calls: Option<&WaitingCalls>,
    ) -> Result<bool> {
        if due.is_empty() {
            return Ok(false);
        }
        let newest = self.newest_list_generations().await?;
        due.retain(|due| {
            newest
                .get(&due.recipient)
                .is_none_or(|newest| *newest <= due.generation)
        });
        due.sort_unstable_by_key(|due| {
            let failed = self.failed_renewals.get(&due.recipient).copied();
            (failed, due.expires, due.recipient)
        });
        // One read of the lists for all of them, when it is due.
        self.refresh_lists_when_due().await?;
        let mut tried = 0;
        for DueRenewal { recipient: to, .. } in due {
            if tried == RENEWALS_PER_RECEIVE {
                break;
            }
            if tried > 0 && call_waits(calls) {
                return Ok(true);
            }
            if let Err(error) = self.require_sends_allowed(&to).await {
                if crate::hold::local_failure(&error) {
                    return Err(error);
                }
                continue;
            }
            let Some(recipient) = self
                .local_get::<ListRecipient>(&key::list_recipient(&to))
                .await?
            else {
                continue;
            };
            tried += 1;
            match Box::pin(self.publish_recipient(recipient, report, PublishedBy::Renewal)).await {
                Ok(_) => {
                    self.failed_renewals.remove(&to);
                }
                Err(error) if crate::hold::local_failure(&error) => return Err(error),
                Err(_) => {
                    let last = self.failed_renewals.values().max().copied().unwrap_or(0);
                    self.failed_renewals.insert(to, last.saturating_add(1));
                }
            }
        }
        Ok(false)
    }

    /// The latest generation in which this app or another copy of it published each
    /// recipient's list, as far as the store shows.
    async fn newest_list_generations(&self) -> Result<BTreeMap<[u8; 32], u64>> {
        let publisher = self.app_id();
        let mut newest = BTreeMap::<[u8; 32], u64>::new();
        for (_, history) in self
            .local_scan::<PublicationHistory>(key::PUBLICATION_HISTORY)
            .await?
        {
            if history.floor.publisher == publisher {
                let newest = newest.entry(history.floor.recipient).or_default();
                *newest = history.floor.generation.max(*newest);
            }
        }
        Ok(newest)
    }

    /// Whether the store shows that `issue` isn't this app's to renew: its counter is used up
    /// for this generation, or the counter held is no longer `issue`'s, since another copy of
    /// the app published, or can't be read or trusted (Paykit spec 8.4.1). A receive reads the
    /// write that changes this, so no request is made to look for it.
    async fn renewal_ruled_out(&self, issue: &ListReservation) -> Result<bool> {
        if issue.counter >= pubky_dispatch_core::json::MAX_INT
            && issue.generation == self.app.own_identity().generation()
        {
            return Ok(true);
        }
        let target = target(&self.app_id(), &issue.recipient, issue.generation);
        let key = self.app.record_key(&target)?;
        Ok(self.app.shared_record(&key).await?.is_some_and(|held| {
            bound_publication(&held, |target| self.app.record_key(target))
                .map_or(true, |current| !issue.matches(&current))
        }))
    }

    /// Bring `recipient` the list or withdrawal it is owed. An unchanged list whose renewal
    /// is due is renewed only at a renewal; otherwise the renewal due is returned, so that a
    /// receive can bound its renewals.
    async fn publish_recipient(
        &mut self,
        recipient: ListRecipient,
        report: Option<&ReceiveReport>,
        by: PublishedBy,
    ) -> Result<Visit> {
        self.publish_in(recipient, report, by, &mut ListRun::default())
            .await
    }

    /// [`Paykit::publish_recipient`] as a part of the call whose reads are `run`'s.
    async fn publish_in(
        &mut self,
        recipient: ListRecipient,
        report: Option<&ReceiveReport>,
        by: PublishedBy,
        run: &mut ListRun,
    ) -> Result<Visit> {
        let prepared = Box::pin(self.prepare_recipient(recipient, report, by, run)).await?;
        let version = match prepared {
            Prepared::Visited(visit) => return Ok(visit),
            Prepared::Version(version) => version,
        };
        let versions = vec![*version];
        let error = self.reserve_versions(&versions, run).await.err();
        let followed = Box::pin(self.follow_reserved(versions, error.as_ref(), by)).await;
        followed.into_iter().collect::<Result<()>>()?;
        Ok(Visit::Asked)
    }

    /// Decide what `recipient` is owed, as [`Paykit::publish_recipient`] says, up to the version
    /// to reserve for it, with nothing of that one stored. The call's reads are `run`'s.
    async fn prepare_recipient(
        &mut self,
        mut recipient: ListRecipient,
        report: Option<&ReceiveReport>,
        by: PublishedBy,
        run: &mut ListRun,
    ) -> Result<Prepared> {
        let renew = by == PublishedBy::Renewal;
        let revision = recipient.revision();
        let at = key::list_reservation(&recipient.recipient);
        // While the client keeps the original batch, only its outcome or its atomic applied
        // write settles it. An equal readable counter can outlive an undecided batch.
        let unqueued = self.resolve_publications(&recipient.recipient, run).await?;
        let mut prior = self.local_get::<ListReservation>(&at).await?;
        if let Some(prior) = prior.as_mut() {
            Box::pin(self.ask_of_list_payments(&mut recipient, prior)).await?;
        }
        let same_list = prior.as_ref().is_some_and(|prior| prior.signs(&recipient));
        // Whether `recipient` holds an arrival that isn't stored yet ([`NextVersion`]).
        let mut unstored = false;
        // What isn't signed yet goes whatever version is the newest.
        let unsent = unqueued.newest.filter(|_| same_list);
        let mut reason = unsent.map_or(IssueFor::Change, IssueFor::Unsent);
        if let Some(prior) = prior.as_ref().filter(|_| unsent.is_none()) {
            // A raw receive can settle the conditional publication before Paykit resumes. One
            // whose delivery ended isn't tried: what is owed in its place is decided below.
            // Nor is one known to have arrived, unless it is being sent again.
            if same_list
                && prior.delivery == FirstDelivery::Open
                && (recipient.answers.first(prior).is_none() || recipient.answers.owes_repeat())
                && by == PublishedBy::Host
                && !self.try_open_list(&prior.id).await?
            {
                return Ok(Prepared::Visited(Visit::Asked));
            }
            let (accepted, seen) = self.see_list_acceptance(&mut recipient, prior).await?;
            if seen && same_list {
                self.local_put(&key::list_recipient(&recipient.recipient), &recipient)
                    .await?;
            }
            // The one of an earlier list is stored right before the version that follows it.
            unstored = seen && !same_list;
            if same_list && prior.confirmed && accepted.is_none() {
                // The user confirmed another version after this one's delivery ended
                // unknown (Paykit spec 8.4, 9). It is built on the counter as read now,
                // whatever another installation or a move did to it since.
                reason = IssueFor::Confirmed;
            } else if same_list {
                if prior.confirmed {
                    let mut settled = self.local_get::<ListReservation>(&at).await?;
                    if let Some(held) = settled.as_mut().filter(|held| held.matches_issue(prior)) {
                        held.confirmed = false;
                        self.local_put(&at, held).await?;
                    }
                }
                if recipient.settle_reserved() {
                    self.local_put(&key::list_recipient(&recipient.recipient), &recipient)
                        .await?;
                }
                if revision.is_none() {
                    if accepted.is_some()
                        || !self
                            .service_time()
                            .is_some_and(|now| prior.withdrawal_due(now))
                    {
                        return Ok(Prepared::Visited(Visit::Nothing));
                    }
                    reason = IssueFor::RetryWithdrawal;
                } else {
                    let Some(now) = self.service_time() else {
                        return Ok(Prepared::Visited(Visit::Nothing));
                    };
                    // No request gets a newer version of a set with a single-use endpoint, so
                    // only one that the signed version answers is looked at (Paykit spec 8.4,
                    // "Reusable and single-use endpoints").
                    let newer = !recipient.single_use();
                    let requests = if newer {
                        recipient.answers.has_requests()
                    } else {
                        recipient.answers.repeats(prior, now)?
                    };
                    // A version the client gave up never blocks an answer: the newest can't
                    // go again, and the answer reconciles it (Paykit spec 8.4, 9).
                    let given_up = prior.delivery != FirstDelivery::Open;
                    let unanswered = accepted.is_none() && (!requests || !given_up);
                    // A set with a single-use endpoint isn't renewed, and takes no place
                    // among a receive's renewals: the host sets its next one.
                    let renewal_due = newer
                        && prior.renewal_due(accepted, now)
                        && !self.renewal_ruled_out(prior).await?;
                    let reply = if unanswered {
                        answers::Reply::Wait
                    } else {
                        recipient.answers.decision(prior, now, newer)?
                    };
                    match reply {
                        answers::Reply::Newer => reason = IssueFor::Answer,
                        // The renewed list answers a request that the list held would answer
                        // sent again, so a renewal due goes first.
                        _ if renewal_due => {
                            if !renew {
                                return Ok(Prepared::Visited(Visit::RenewalDue(DueRenewal {
                                    expires: prior.expires,
                                    generation: prior.generation,
                                    recipient: prior.recipient,
                                })));
                            }
                            reason = IssueFor::Renewal;
                        }
                        answers::Reply::Wait => return Ok(Prepared::Visited(Visit::Nothing)),
                        answers::Reply::Repeat => {
                            let repeated = self.repeat_list(&mut recipient, prior, report, run);
                            return Ok(Prepared::Visited(repeated.await?));
                        }
                    }
                }
            }
        }
        if !recipient.chosen
            && !recipient.withdraw
            && !matches!(
                reason,
                IssueFor::RetryWithdrawal | IssueFor::Confirmed | IssueFor::Unsent(_)
            )
        {
            return Ok(Prepared::Visited(Visit::Nothing));
        }
        // A single-use endpoint is offered in one signed version. The counterparty may have
        // paid it, so nothing but another set from the host signs a newer version: no list
        // request, renewal or confirmation (Paykit spec 8.4, "Reusable and single-use
        // endpoints").
        if same_list && revision.is_some() && recipient.single_use() {
            return Ok(Prepared::Visited(Visit::Nothing));
        }
        // The endpoints and the addressee come from this one record (Paykit spec 8.4).
        let endpoints = match revision {
            Some(_) => recipient.endpoints()?,
            None => BTreeMap::new(),
        };
        // After a restore the empty version always goes, and what the backup carried is decided
        // with the other messages it did (Paykit spec 7.2).
        let takes_back = recipient.withdraw && !recipient.await_repeat_time;
        if let Some(issue) = prior.as_mut() {
            if takes_back {
                self.take_back_lists(issue, None, run).await?;
            }
            if issue.delivery == FirstDelivery::Open
                && recipient.answers.first(issue).is_none()
                && self.take_delivery_duty(&issue.id).await?.is_some()
            {
                if let Some(taken) = self.local_get::<ListReservation>(&at).await? {
                    issue.delivery = taken.delivery;
                }
                // The client gave it up meanwhile: another version waits for the user.
                if reason == IssueFor::Renewal && issue.delivery == FirstDelivery::Unknown {
                    return Ok(Prepared::Visited(Visit::Nothing));
                }
            }
        }
        let signed = Box::pin(self.sign_version(
            &mut recipient,
            &endpoints,
            reason,
            prior.as_ref(),
            &unqueued,
            report,
            run,
        ))
        .await?;
        let Some(signed) = signed else {
            // The app reserved a newer version than the original, which decides nothing more.
            if unsent.is_some() {
                for original in &unqueued.originals {
                    self.local_delete(&original.key()).await?;
                }
                return Box::pin(self.prepare_recipient(recipient, report, by, run)).await;
            }
            // The counterparty can hold no version, so it is as one never chosen.
            if recipient.withdraw {
                self.local_delete(&key::list_recipient(&recipient.recipient))
                    .await?;
                return Ok(Prepared::Visited(Visit::Asked));
            }
            // Another copy of the app reserved a newer version since.
            if reason == IssueFor::Answer {
                self.leave_requests(&mut recipient).await?;
                return Ok(Prepared::Visited(Visit::Asked));
            }
            if let Some(prior) = prior.filter(|_| reason == IssueFor::RetryWithdrawal) {
                self.retire_obsolete_withdrawal(&prior).await?;
            }
            return Err(counter_unavailable().into());
        };
        Ok(Prepared::Version(Box::new(NextVersion {
            recipient,
            unstored,
            replaced: prior.filter(|_| !takes_back),
            signed,
        })))
    }

    /// Reserve `versions`, each for another counterparty, in one batch that also queues their
    /// messages: the Dispatch applies it for all of them or for none (Paykit spec 8.4.1). Once a
    /// batch of the call is kept without an answer, it is kept behind that one at once, unsent.
    /// It isn't made when the call lost the Dispatch in another way since `versions` were prepared.
    async fn reserve_versions(
        &mut self,
        versions: &[NextVersion],
        run: &mut ListRun,
    ) -> Result<()> {
        self.own_identity_confirmed(false).await??;
        if !self.holds(SCOPE) {
            return Err(Refusal::ScopeMissing(SCOPE.into()).into());
        }
        let mut arrived = Tx::default();
        for NextVersion { recipient, .. } in versions.iter().filter(|next| next.unstored) {
            arrived.put(&key::list_recipient(&recipient.recipient), recipient)?;
        }
        self.local_commit(arrived).await?;
        let generation = self.app.own_identity().generation();
        let mut batch = OpBatch::for_protocol(crate::protocol::BACKUP_NAME);
        for NextVersion {
            signed: version, ..
        } in versions
        {
            if version.publication.generation != generation {
                return Err(counter_unavailable().into());
            }
            batch = batch
                .entry(version.put.clone())
                .queue(version.message.clone())
                .keep_id_at(version.marker.clone())
                .locals(version.applied.iter().cloned());
        }
        if let Some(error) = run.stopped() {
            if run.unanswered.is_none() {
                return Err(error.clone());
            }
            batch = batch.may_wait();
        }
        let reserved = self.submit(batch).await;
        if let Err(error) = &reserved {
            run.note(error);
        }
        Ok(reserved.map(drop)?)
    }

    /// What follows once `versions` are reserved in one batch and their messages queued: what came
    /// of each, in their order. With the `error` of the batch it is that error, unless the version
    /// is this app's newest all the same: the client can settle an imported original from a
    /// signed conflict answer.
    async fn follow_reserved(
        &mut self,
        mut versions: Vec<NextVersion>,
        error: Option<&crate::PaykitError>,
        by: PublishedBy,
    ) -> Vec<Result<()>> {
        let mut followed = Vec::with_capacity(versions.len());
        let (mut settled, mut settles) = (Tx::default(), Vec::new());
        for (at, version) in versions.iter_mut().enumerate() {
            let mut reserved = self.is_reserved(&version.signed.publication, error).await;
            if reserved.is_ok() && version.recipient.settle_reserved() {
                let recipient = &version.recipient;
                let put = settled.put(&key::list_recipient(&recipient.recipient), recipient);
                reserved = put.map(drop);
                settles.push(at);
            }
            followed.push(reserved);
        }
        if let Err(error) = self.local_commit(settled).await {
            for at in settles {
                followed[at] = Err(error.clone());
            }
        }
        // The list is recorded and queued: what fails from here on is no failure of the host's
        // call. A replaced version that stays queued is never sent, the next flush makes the
        // try, and the next look at the list sees its acceptance.
        for (version, reserved) in versions.iter_mut().zip(&followed) {
            if reserved.is_err() {
                continue;
            }
            let issue = &version.signed.publication;
            if let Some(prior) = version.replaced.as_ref() {
                let _ = self.take_back_replaced(prior, issue).await;
            }
            if by == PublishedBy::Host {
                let _ = self.try_new_list(&mut version.recipient, issue).await;
            }
        }
        followed
    }

    /// Fails with the `error` of its batch, if any, unless `issue` is reserved all the same.
    async fn is_reserved(
        &self,
        issue: &ListPublicationRecord,
        error: Option<&crate::PaykitError>,
    ) -> Result<()> {
        let Some(error) = error else {
            return Ok(());
        };
        let at = key::list_reservation(&issue.recipient);
        let newest = self.local_get::<ListReservation>(&at).await?;
        if newest.is_some_and(|newest| newest.matches(issue)) {
            Ok(())
        } else {
            Err(error.clone())
        }
    }

    /// Try now to deliver `msg_id`, an earlier list or withdrawal whose delivery isn't known
    /// to have ended, and return whether the try could be made. One that couldn't is no
    /// failure of the call only while the client shows the message still queued, so that the
    /// next flush tries it: otherwise nothing would send it, and the call says so.
    async fn try_open_list(&mut self, msg_id: &str) -> Result<bool> {
        let Err(error) = self.send_message(msg_id, Initiator::Automatic).await else {
            return Ok(true);
        };
        let queued = matches!(
            self.app.delivery(msg_id).await,
            Ok(Some(Delivery::Queued { .. }))
        );
        if queued {
            Ok(false)
        } else {
            Err(error.into())
        }
    }

    /// Try now to deliver `issue`, just recorded and queued, and note its acceptance.
    async fn try_new_list(
        &mut self,
        recipient: &mut ListRecipient,
        issue: &ListPublicationRecord,
    ) -> Result<()> {
        self.send_message(&issue.msg_id, Initiator::Automatic)
            .await?;
        let at = key::list_reservation(&recipient.recipient);
        if let Some(applied) = self
            .local_get::<ListReservation>(&at)
            .await?
            .filter(|applied| applied.matches(issue))
        {
            self.observe_list_acceptance(recipient, &applied).await?;
        }
        Ok(())
    }

    /// Settle the recipient's earlier publications, or refuse while the client still keeps
    /// the batch of one, whatever became of the others. One whose batch it no longer keeps,
    /// with its application unknown, is judged by its counter
    /// ([`Paykit::version_at_counter`]): its version is returned while the counter names it,
    /// and the original is kept until a newer version applies.
    async fn resolve_publications(
        &mut self,
        recipient: &[u8; 32],
        run: &mut ListRun,
    ) -> Result<Unqueued> {
        let mut waits = false;
        let mut undecided = Vec::new();
        for (original, ids) in self.publication_batches(recipient).await? {
            let (mut kept, mut applied) = (false, false);
            for id in ids {
                match self.app.kept_batch(id).await? {
                    Some(KeptBatchStatus::Kept { .. }) => kept = true,
                    Some(KeptBatchStatus::Applied { .. }) => applied = true,
                    _ => {}
                }
            }
            if kept {
                waits = true;
            } else if applied {
                self.local_delete(&original.key()).await?;
            } else {
                undecided.push(original);
            }
        }
        if waits {
            return Err(unresolved().into());
        }
        let mut unqueued = Unqueued::default();
        for original in undecided {
            let version = self.version_at_counter(&original, run).await?;
            if version.is_some() {
                unqueued.newest = version;
                unqueued.originals.push(original);
            } else {
                self.local_delete(&original.key()).await?;
            }
        }
        Ok(unqueued)
    }

    /// The version of `original` while the counter of its generation, read now, names it;
    /// `None` once it names another message or the service holds none. A counter of the
    /// current generation that can't be verified withholds publication. For one of an earlier
    /// generation it is `None` too, whatever is wrong with it, since every list of the current
    /// one is above the original; only a read that failed, of the service or of this app's
    /// store, is an error there (Paykit spec 8.4.1, "A batch the client no longer keeps"). That
    /// lets no renewal or answer go: [`Paykit::repeated_base`] judges those.
    ///
    /// # Errors
    ///
    /// [`Refusal::ScopeMissing`] without `paykit_request`, which the read needs.
    /// [`Refusal::HeldForUser`] for a counter that can't be verified, and for a read the
    /// Dispatch refuses for good. [`Refusal::NotNow`] while a later read can tell.
    async fn version_at_counter(
        &mut self,
        original: &PublicationKey,
        run: &mut ListRun,
    ) -> Result<Option<ListVersion>> {
        self.own_identity_confirmed(false).await??;
        if !self.holds(SCOPE) {
            return Err(Refusal::ScopeMissing(SCOPE.into()).into());
        }
        let earlier = original.generation < self.app.own_identity().generation();
        let target = target(&self.app_id(), &original.recipient, original.generation);
        let key = self.app.record_key(&target)?;
        let current = match self.read_counter(&target, run).await? {
            RecordRead::Fresh(held) => self.publication_at(&held).await.map(Some),
            RecordRead::Kept {
                record: None,
                reason: KeptReason::NotFound,
            } if !self.counter_seen(&key).await? => Ok(None),
            RecordRead::Kept {
                reason: KeptReason::NotFound | KeptReason::Refused | KeptReason::Older(_),
                ..
            } => Err(counter_unavailable().into()),
            // It says nothing of the counter, of whichever generation, and nor will the same
            // read again.
            RecordRead::Kept {
                reason: KeptReason::DispatchRefused { .. },
                ..
            } => return Err(counter_unavailable().into()),
            // It says nothing of the counter now: a later read can.
            _ => return Err(unresolved().into()),
        };
        match current {
            Ok(current) => current
                .filter(|current| current.message_hash == original.hash)
                .map(|current| Ok(ListVersion::new(current.generation, current.counter)?))
                .transpose(),
            Err(error) if earlier && !matches!(error, crate::PaykitError::Client(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Read the counter at `target` from the Dispatch, unless a request of the call got no answer
    /// before: this one would wait for the same. One that finds no Dispatch ends the call's reads.
    async fn read_counter(
        &mut self,
        target: &RecordTarget,
        run: &mut ListRun,
    ) -> Result<RecordRead> {
        if let Some(error) = run.stopped() {
            return Err(error.clone());
        }
        let read = self.app.read_record_fresh(target).await?;
        if let RecordRead::Kept {
            reason: KeptReason::Unreachable(_),
            ..
        } = read
        {
            run.failed = Some(counter_unavailable().into());
        }
        Ok(read)
    }

    /// Current counter and unknown members for a new list, with the conditions its batch
    /// carries. One that repeats an earlier version additionally names the exact application
    /// of the app's newest, and has no base (`None`) once the app reserved a newer one
    /// ([`Paykit::repeated_base`]). While a listing serves `run`, a counter is read again only if
    /// that one doesn't decide it ([`Paykit::listed_base`]). The listing that decided it is
    /// returned too, and `None` for a counter read now.
    async fn publication_base(
        &mut self,
        recipient: &[u8; 32],
        generation: u64,
        previous: Option<&ListReservation>,
        reason: IssueFor,
        report: Option<&ReceiveReport>,
        run: &mut ListRun,
    ) -> Result<Option<(u64, UnknownMembers, Vec<Condition>, Option<Listed>)>> {
        // A version that repeats what an earlier one offered or withdrew is built on exactly
        // the app's newest: whatever another copy of the app reserved since stays the newest.
        let newest = match reason {
            IssueFor::Unsent(version) => Some(version),
            _ if reason.repeats() => Some(previous.ok_or_else(counter_unavailable)?.version()?),
            _ => None,
        };
        if let Some(newest) = newest {
            if let Some(error) = run.stopped() {
                return Err(error.clone());
            }
            let base = self.repeated_base(recipient, newest, generation, report);
            let base = base.await;
            if let Err(crate::PaykitError::Client(AppError::Transport(_) | AppError::Dispatch(_))) =
                &base
            {
                run.failed = base.as_ref().err().cloned();
            }
            let read = |(counter, unknown, conditions)| (counter, unknown, conditions, None);
            return Ok(base?.map(read));
        }
        let target = target(&self.app_id(), recipient, generation);
        let key = self.app.record_key(&target)?;
        let first = previous.is_none_or(|issue| issue.generation < generation);
        let now = self.now();
        if let Some(listed) = run.listed.filter(|listed| listed.serves(generation, now)) {
            let first = first && !listed.earlier;
            if let Some((counter, unknown)) = self.listed_base(&key, first).await? {
                return Ok(Some((counter, unknown, Vec::new(), Some(listed))));
            }
        }
        match self.read_counter(&target, run).await? {
            RecordRead::Fresh(held) => {
                let current = self.publication_at(&held).await?;
                let (counter, unknown) = (current.counter, current.unknown);
                Ok(Some((counter, unknown, Vec::new(), None)))
            }
            RecordRead::Kept {
                record: None,
                reason: KeptReason::NotFound,
            } if first && !self.counter_seen(&key).await? => {
                Ok(Some((0, UnknownMembers::default(), Vec::new(), None)))
            }
            _ => Err(counter_unavailable().into()),
        }
    }

    /// Sign a new version of a Private Payment List for its chosen recipient, with what its batch
    /// holds: the signed message enters the outbox in the same client commit as the applied
    /// counter. `None`, with nothing signed, when it would repeat a version that is no longer the
    /// app's newest, or withdraw from a counterparty that can hold no version. `unqueued` is what
    /// [`Paykit::resolve_publications`] left.
    #[allow(clippy::too_many_arguments)] // What the caller decided, and the reads of its call.
    async fn sign_version(
        &mut self,
        choice: &mut ListRecipient,
        endpoints: &BTreeMap<PaymentEndpointIdentifier, ListEndpoint>,
        reason: IssueFor,
        previous: Option<&ListReservation>,
        unqueued: &Unqueued,
        report: Option<&ReceiveReport>,
        run: &mut ListRun,
    ) -> Result<Option<SignedVersion>> {
        let recipient = choice.recipient;
        let revision = choice.revision();
        self.first_read_before_writing().await?;
        self.refresh_own()?;
        if !self.holds(SCOPE) {
            return Err(Refusal::ScopeMissing(SCOPE.into()).into());
        }
        if let Some(error) = &run.failed {
            return Err(error.clone());
        }
        if !endpoints.is_empty() {
            self.refuse_list_while_held(&recipient, run).await?;
        }
        if let Err(refusal) = self.own_identity_confirmed(false).await? {
            return Err(run.failed.insert(refusal.into()).clone());
        }
        let generation = self.app.own_identity().generation();
        let publisher = self.app_id();
        let target = target(&publisher, &recipient, generation);

        let Some((counter, unknown, conditions, listed)) = self
            .publication_base(&recipient, generation, previous, reason, report, run)
            .await?
        else {
            return Ok(None);
        };
        let now = self.service_time().ok_or_else(counter_unavailable)?;
        // When this version is made. The service may have told no time since the listing that
        // decided the counter, so the time since then counts. What waits an hour counts from here:
        // a withdrawal's next try and the first repeat after a restore (Paykit spec 8.4).
        let device = self.now();
        let made = listed.map_or(now, |listed| listed.service_time(now, device));
        let accepted = previous.and_then(|r| choice.answers.first(r));
        // The app's newest version, which `publication_base` read, by generation and counter.
        let mut sent = match (reason, previous) {
            (IssueFor::Unsent(newest), _) => (newest.generation(), newest.counter()),
            (_, Some(prior)) if reason.repeats() => (prior.generation, prior.counter),
            _ => (generation, counter),
        };
        // An original the client no longer keeps and never saw applied queued no message, so
        // the counterparty holds at most the version before it (Paykit spec 8.4.1,
        // "Single-use payloads"). A restored app can't tell: the installation its backup came
        // from may have sent it.
        let original = unqueued
            .newest
            .map(|version| (version.generation(), version.counter()));
        if original == Some(sent) && !choice.await_repeat_time {
            sent.1 = sent.1.saturating_sub(1);
        }
        let predecessors = match previous {
            Some(prior) if (prior.generation, prior.counter) == sent => {
                prior.payable_after(accepted)
            }
            None if sent == (1, 0) && !choice.await_repeat_time => Payable::NeverSent,
            _ => Payable::Unknown,
        };
        if revision.is_none() && predecessors == Payable::NeverSent && !choice.await_repeat_time {
            // Nothing is written then, so no condition refuses a listed counter that moved since:
            // it is read now, and another copy's version is withdrawn (Paykit spec 8.4.1).
            if listed.is_none() {
                return Ok(None);
            }
            let listed = run.listed.take();
            let read =
                self.sign_version(choice, endpoints, reason, previous, unqueued, report, run);
            let read = Box::pin(read).await;
            run.listed = listed;
            return read;
        }
        if choice.await_repeat_time {
            // A repeat after the backup advances no permanent counter. The time this version is
            // made supplies the upper bound on the missing hour independently of fresh issues. It
            // is kept before the version is recorded: the app can stop then and start hours later.
            choice.answers.bound_repeat(made);
            self.local_put(&key::list_recipient(&recipient), choice)
                .await?;
        }
        let version = ListVersion::new(generation, counter + 1)?;
        let list = PrivatePaymentList {
            version,
            payment_endpoints: endpoints.clone(),
            // Dated by the service's time, as its renewal is judged: a device clock behind it
            // would make each new list due for renewal at once, and one ahead of it late.
            expires_at: now.saturating_add(PRIVATE_LIST_MAX_AGE_MS),
        };
        self.own_identity_confirmed(false).await??;
        if self.app.own_identity().generation() != generation || !self.holds(SCOPE) {
            if !self.holds(SCOPE) {
                return Err(Refusal::ScopeMissing(SCOPE.into()).into());
            }
            return Err(counter_unavailable().into());
        }
        let signed = self.sign_message(OutgoingMessage::new(
            recipient,
            Kind::PrivatePaymentList.as_str(),
            list.to_body()?,
        ))?;
        let publication = ListPublicationRecord {
            publisher,
            recipient,
            generation,
            counter: counter + 1,
            msg_id: signed.msg_id().to_owned(),
            message_hash: signed.hash(),
            unknown,
        };
        let put = self
            .app
            .record_op(&target, Some(&publication.to_json()?), conditions)
            .await?;
        let at = key::list_reservation(&recipient);
        // The host's next set in place of a single-use one answers what the counterparty
        // asked, as an answer the app signs does (Paykit spec 8.4, "Answering a list request").
        // A withdrawal offers nothing to pay, so no version waits on it.
        let word = match previous {
            Some(prior)
                if revision.is_some()
                    && (matches!(reason, IssueFor::Answer | IssueFor::Unsent(_))
                        || prior.single_use) =>
            {
                choice.answers.word_after(prior, now)?
            }
            _ => None,
        };
        let reservation = ListReservation {
            answers: choice.answers.requests(),
            word,
            paid: false,
            expires: list.expires_at,
            publisher,
            predecessors,
            delivery: FirstDelivery::Open,
            confirmed: false,
            withdrawal: endpoints.is_empty().then(|| {
                let first = previous
                    .and_then(|p| p.withdrawal)
                    .filter(|_| {
                        matches!(
                            reason,
                            IssueFor::RetryWithdrawal | IssueFor::Confirmed | IssueFor::Unsent(_)
                        )
                    })
                    .map_or(made, |w| w.first);
                // The clock of the service the account moved to can be behind the last one's.
                let issued = made.max(first);
                Withdrawal { first, issued }
            }),
            recipient,
            choice: choice.choice,
            revision,
            single_use: endpoints.values().any(|endpoint| endpoint.single_use),
            generation,
            counter: publication.counter,
            id: publication.msg_id.clone(),
            hash: publication.message_hash,
        };
        let marker = reservation.original().key();
        let mut applied = Tx::default();
        applied
            .put(&at, &reservation)?
            .put(
                &key::list_offer(&recipient, version),
                &offers::ListOffer::new(
                    recipient,
                    version,
                    list.expires_at,
                    chosen_endpoints(endpoints),
                ),
            )?
            .delete(&marker);
        // It is above each original still kept, which then decides nothing more.
        for original in &unqueued.originals {
            applied.delete(&original.key());
        }
        // The new version supersedes an earlier one whose delivery was unknown: its notice
        // no longer stands for a list any call reports.
        if let Some(prior) = previous {
            let notice = key::restored_delivery(&prior.recipient, &prior.id, &prior.hash);
            if self
                .kept_notice(&notice)
                .await?
                // Also when none is kept yet: the earlier version's duty can be taken while
                // this batch is pending. A notice of another kind at that key stays.
                .is_none_or(|kept| kept.kind == crate::notices::NoticeKind::ListDeliveryUnknown)
            {
                applied.delete(&notice);
            }
        }
        if matches!(reason, IssueFor::RetryWithdrawal | IssueFor::Confirmed) {
            let current = self
                .local_get::<ListRecipient>(&key::list_recipient(&recipient))
                .await?;
            if current.is_none_or(|r| r.choice != choice.choice) {
                return Err(unresolved().into());
            }
        }
        Ok(Some(SignedVersion {
            publication,
            put,
            message: signed,
            marker: marker.into_bytes(),
            applied: applied.into_writes(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pubky_dispatch_core::ops::RecordVersion;

    fn publication() -> ListPublicationRecord {
        ListPublicationRecord {
            publisher: [1; 16],
            recipient: [2; 32],
            generation: 1,
            counter: 5,
            msg_id: "37463d05-59a1-4267-bdd5-f152b03476dc".into(),
            message_hash: [3; 32],
            unknown: UnknownMembers::default(),
        }
    }

    fn record(publication: &ListPublicationRecord, writer: [u8; 16]) -> SharedRecord {
        SharedRecord {
            deleted: false,
            key: [4; 32],
            collection: COLLECTION.into(),
            policy: target(
                &publication.publisher,
                &publication.recipient,
                publication.generation,
            )
            .collection
            .policy,
            version: RecordVersion::new(1, 2),
            authenticated: true,
            writer,
            written_at_ms: Some(10),
            content: RecordContent::Value(publication.to_json().unwrap()),
            doubtful: false,
            flagged: false,
            not_taken: false,
            may_be_deleted: false,
            deleted_as_held: false,
            different_write_at_held_version: false,
            divergent: false,
        }
    }

    /// A listing made at device time 1,000,000 and service time 5,000,000, `passed` milliseconds
    /// ago by the monotonic clock.
    fn listed(passed: u64) -> Listed {
        Listed {
            generation: 1,
            told: 5_000_000,
            at: 1_000_000,
            since: web_time::Instant::now() - std::time::Duration::from_millis(passed),
            earlier: true,
        }
    }

    #[test]
    fn test_listed_service_time_goes_on_when_the_device_clock_is_set_back() {
        // The device clock was set back 30 of the 45 seconds that passed.
        let time = listed(45_000).service_time(5_000_000, 1_015_000);
        assert!((5_045_000..5_055_000).contains(&time), "{time}");
        // It is behind the time of the listing.
        let time = listed(45_000).service_time(5_000_000, 400_000);
        assert!((5_045_000..5_055_000).contains(&time), "{time}");
        // The monotonic clock stood still for nine minutes.
        assert_eq!(listed(0).service_time(5_000_000, 1_540_000), 5_540_000);
    }

    #[test]
    fn test_listed_service_time_counts_a_time_told_since_once() {
        // Nine minutes after the listing, the service told its time just now, or a minute ago.
        assert_eq!(listed(0).service_time(5_540_000, 1_540_000), 5_540_000);
        assert_eq!(listed(0).service_time(5_480_000, 1_540_000), 5_540_000);
        // Its time went on faster than the device's.
        assert_eq!(listed(0).service_time(5_600_000, 1_540_000), 5_600_000);
    }

    #[test]
    fn test_listed_serves_for_ten_minutes_by_either_clock() {
        const TEN: u64 = crate::receive::LISTS_REFRESH_MS;
        assert!(listed(0).serves(1, 1_000_000 + TEN - 1));
        assert!(!listed(0).serves(1, 1_000_000 + TEN));
        // The device clock was set back.
        assert!(listed(TEN - 60_000).serves(1, 400_000));
        assert!(!listed(TEN).serves(1, 400_000));
        assert!(!listed(0).serves(2, 1_000_000));
    }

    #[test]
    fn test_publication_binds_the_signed_record_vectors() {
        use pubky_dispatch_core::enc::hash;
        use pubky_dispatch_core::keys::IdentityKey;
        use pubky_dispatch_core::ops::{OpKind, SignedOp};
        use pubky_dispatch_core::records::AppCert;
        use pubky_dispatch_core::sealed::RecordValue;
        use serde_json::Value;

        let vectors =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../specs/v0.2/vectors");
        let load = |name: &str| -> Value {
            serde_json::from_slice(&std::fs::read(vectors.join(name)).unwrap()).unwrap()
        };
        let keys = load("keys.json");
        let owner = keys["identities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "bob")
            .unwrap();
        let label = owner["seed_label"].as_str().unwrap();
        let identity =
            IdentityKey::from_secret(hash(format!("paykit/v1/test-vectors/{label}").as_bytes()));
        let naming = identity.naming_key();
        let docs = load("documents.json");
        let certificates = docs["certificates"]["cases"].as_array().unwrap();
        let sealed = load("sealed.json");
        let cases = &sealed["private_list_publications"];
        for case in cases["writes"].as_array().unwrap() {
            let cert = certificates
                .iter()
                .find(|row| row["app"] == case["writer"])
                .unwrap();
            let cert = AppCert::verify(
                &serde_json::from_value(cert["signed"].clone()).unwrap(),
                &identity.public(),
            )
            .unwrap();
            let op = SignedOp::verify_with_cert(
                &serde_json::from_value(case["operation"].clone()).unwrap(),
                &cert,
                &identity.public(),
            )
            .unwrap();
            let OpKind::RecordPut(put) = &op.body().kind else {
                panic!("expected record.put")
            };
            let scope_key = identity.scope_key(put.value_sealed.data_epoch, &put.policy.read_scope);
            let RecordValue::Json(plaintext) = put
                .value_sealed
                .open(&scope_key, &identity.public(), &put.key)
                .unwrap()
            else {
                panic!("expected a live counter");
            };
            let publication = ListPublicationRecord::read(&plaintext).unwrap();
            let held = SharedRecord {
                content: RecordContent::Value(plaintext),
                key: put.key,
                policy: put.policy.clone(),
                ..record(&publication, cert.app_id())
            };
            let keys = crate::state::TestKeyDerivation {
                identity: identity.public(),
                naming: naming.clone(),
            };
            let result = bound_publication(&held, |target| {
                Ok(crate::state::KeyDerivation::record_key(&keys, target).unwrap())
            });
            assert_eq!(case["accepted"], result.is_ok(), "{}", case["name"]);
        }
    }

    #[test]
    fn test_publication_only_its_publisher_supplies_the_counter_and_floor() {
        let issued = publication();
        let own = issued.publisher;
        let sibling = [9; 16];
        let issued_bytes = issued.to_json().unwrap();
        let mark = own_counter_mark(own, &issued_bytes).unwrap();
        assert!(own_counter_mark(sibling, &issued_bytes).is_none());
        for seen in [None, Some(mark.as_slice())] {
            for counter in [2, 6, 9_007_199_254_740_991] {
                let mut observed = issued.clone();
                observed.counter = counter;
                let bytes = observed.to_json().unwrap();
                assert!(foreign_publication(Some(own), seen, Some(&bytes)).is_some());
                let refused = current_publication(&record(&observed, sibling)).unwrap_err();
                assert!(refused
                    .to_string()
                    .contains(&pubky_dispatch_core::enc::zbase32_encode(&sibling)));
            }
            let mut recovered = issued.clone();
            recovered.counter += 1;
            assert_eq!(
                current_publication(&record(&recovered, own)).unwrap(),
                recovered
            );
        }
        let mut other = issued;
        other.publisher = sibling;
        let bytes = other.to_json().unwrap();
        assert!(foreign_publication(Some(own), None, Some(&bytes)).is_none());
        assert!(foreign_publication(Some(own), Some(&bytes), Some(&bytes)).is_none());
        assert!(foreign_publication(Some(own), Some(&mark), Some(&bytes)).is_some());
    }

    #[test]
    fn test_publication_counter_not_verified_is_held() {
        let issued = publication();
        let held = record(&issued, issued.publisher);
        for waiting in [
            SharedRecord {
                authenticated: false,
                ..held.clone()
            },
            SharedRecord {
                flagged: true,
                ..held.clone()
            },
            SharedRecord {
                doubtful: true,
                ..held.clone()
            },
            SharedRecord {
                content: RecordContent::Deleted,
                ..held.clone()
            },
        ] {
            let refused = current_publication(&waiting).unwrap_err();
            assert_eq!(refused.refusal(), Some(&counter_unavailable()), "{refused}");
        }
        // A write not taken lasts until a write the app takes replaces it: held too.
        let not_taken = current_publication(&SharedRecord {
            not_taken: true,
            ..held.clone()
        })
        .unwrap_err();
        assert_eq!(
            not_taken.refusal(),
            Some(&counter_unavailable()),
            "{not_taken}"
        );
        assert_eq!(current_publication(&held).unwrap(), issued);
    }

    #[test]
    fn test_publication_counter_conflict_is_held_for_the_user() {
        let issued = publication();
        let held = record(&issued, issued.publisher);
        for conflicted in [
            SharedRecord {
                different_write_at_held_version: true,
                ..held.clone()
            },
            SharedRecord {
                divergent: true,
                ..held.clone()
            },
            record(&issued, [9; 16]),
        ] {
            let refused = current_publication(&conflicted).unwrap_err();
            assert!(
                matches!(
                    refused.refusal(),
                    Some(Refusal::HeldForUser(
                        crate::HeldForUserReason::PublicationConflict(_)
                    ))
                ),
                "{refused}"
            );
        }
    }

    #[test]
    fn test_publication_discovery_and_allocation_require_a_current_trusted_write() {
        let issued = publication();
        let held = record(&issued, issued.publisher);
        for invalidate in [
            |r: &mut SharedRecord| r.authenticated = false,
            |r: &mut SharedRecord| r.flagged = true,
            |r: &mut SharedRecord| r.not_taken = true,
            |r: &mut SharedRecord| r.different_write_at_held_version = true,
            |r: &mut SharedRecord| r.divergent = true,
            |r: &mut SharedRecord| r.doubtful = true,
        ] {
            let mut uncertain = held.clone();
            invalidate(&mut uncertain);
            assert!(current_publication(&uncertain).is_err());
        }
        assert_eq!(current_publication(&held).unwrap(), issued);
    }

    fn set(id: &str, payload: &str, single_use: bool) -> ChosenEndpoints {
        let payload = payload.into();
        BTreeMap::from([(
            id.into(),
            ChosenEndpoint {
                payload,
                single_use,
            },
        )])
    }

    #[test]
    fn test_publication_revision_covers_whether_an_endpoint_is_single_use() {
        let reusable = list_revision(&set("btc-onchain", "address", false));
        assert_eq!(
            reusable,
            list_revision(&set("btc-onchain", "address", false))
        );
        assert_ne!(
            reusable,
            list_revision(&set("btc-onchain", "address", true))
        );
    }

    #[test]
    fn test_publication_recipient_endpoints_match_its_choice() {
        let binder = state::Binder::unblinded([8; 32]);
        let chosen =
            ListRecipient::new([2; 32], set("btc-lightning-bolt12", "lno1first", false)).unwrap();
        assert!(chosen.check(&binder).is_ok() && chosen.chosen && chosen.revision().is_some());
        let withdrawn = ListRecipient::choose(Some(chosen), [2; 32], BTreeMap::new()).unwrap();
        assert!(
            withdrawn.check(&binder).is_ok() && !withdrawn.chosen && withdrawn.endpoints.is_empty()
        );
        assert!(ListRecipient::restored([2; 32])
            .unwrap()
            .check(&binder)
            .is_ok());
        // A stored choice that disagrees with its endpoints, either way, is corrupt.
        let mut empty = ListRecipient::restored([2; 32]).unwrap();
        empty.chosen = true;
        assert!(empty.check(&binder).is_err());
        let mut unchosen =
            ListRecipient::new([2; 32], set("btc-lightning-bolt12", "lno1first", false)).unwrap();
        unchosen.chosen = false;
        assert!(unchosen.check(&binder).is_err());
        // A chosen counterparty is owed its list, never also a withdrawal.
        let mut both =
            ListRecipient::new([2; 32], set("btc-lightning-bolt12", "lno1first", false)).unwrap();
        both.withdraw = true;
        assert!(both.check(&binder).is_err());
        let mut malformed = ListRecipient::new([2; 32], set("bad/id", "lno1first", false)).unwrap();
        assert!(malformed.check(&binder).is_err());
        malformed.endpoints = set("btc-lightning-bolt12", "", false);
        assert!(malformed.check(&binder).is_err());
    }

    #[test]
    fn test_publication_word_is_about_an_earlier_list_and_never_on_a_withdrawal() {
        let word = |generation, counter| Some(ListVersion::new(generation, counter).unwrap());
        // Version {1, 2}, a withdrawal.
        let withdrawal = || super::withdrawal::tests::issue(Payable::Until(0));
        assert!(withdrawal().check().is_ok());
        let mut waiting = withdrawal();
        waiting.word = word(1, 1);
        assert!(waiting.check().is_err());
        let mut paid = withdrawal();
        paid.paid = true;
        assert!(paid.check().is_err());

        let list = |generation, about| {
            let mut list = withdrawal();
            (list.revision, list.withdrawal) = (Some([8; 16]), None);
            (list.generation, list.word, list.paid) = (generation, about, true);
            list.check().is_ok()
        };
        assert!(list(1, word(1, 1)));
        // An earlier generation's version, whatever its counter.
        assert!(list(2, word(1, 9)));
        assert!(!list(1, word(1, 2)));
        assert!(!list(1, word(1, 3)));
        assert!(!list(1, word(2, 1)));
    }

    #[test]
    fn test_publication_restore_keeps_a_payment_either_side_saw() {
        let binder = state::Binder::unblinded([8; 32]);
        let list = |word: Option<u64>, paid| {
            let mut list = super::withdrawal::tests::issue(Payable::Until(0));
            (list.revision, list.withdrawal) = (Some([8; 16]), None);
            list.word = word.map(|counter| ListVersion::new(1, counter).unwrap());
            list.paid = paid;
            list
        };
        let at = key::list_reservation(&list(None, false).recipient);
        let both = |sides: [&ListReservation; 2]| {
            let mut restored = RestoredPublications::default();
            for side in sides {
                let stored = state::encode(side).unwrap();
                restored.applied(at.as_bytes(), &stored, &binder).unwrap();
            }
            let floor = restored.floors.into_values().next().unwrap();
            (floor.word.is_some(), floor.paid)
        };
        let before = list(Some(1), false);
        assert_eq!(both([&before, &before]), (true, false));
        for (after, kept) in [
            (list(None, false), (false, false)),
            (list(Some(1), true), (true, true)),
        ] {
            assert_eq!(both([&before, &after]), kept);
            assert_eq!(both([&after, &before]), kept);
        }
    }

    #[test]
    fn test_publication_restore_refuses_a_payment_to_a_version_never_signed() {
        let binder = state::Binder::unblinded([8; 32]);
        // Version {1, 2}.
        let signed = super::withdrawal::tests::issue(Payable::Until(0));
        let at = key::list_reservation(&signed.recipient);
        let restores = |paid: Option<u64>, reserved: bool| {
            let mut restored = RestoredPublications::default();
            let mut recipient = ListRecipient::restored(signed.recipient).unwrap();
            recipient.answers = answers::tests::paid_through(paid);
            restored.recipient(recipient).unwrap();
            if reserved {
                let stored = state::encode(&signed).unwrap();
                restored.applied(at.as_bytes(), &stored, &binder).unwrap();
            }
            restored.writes().is_ok()
        };
        assert!(restores(None, false) && restores(None, true));
        assert!(restores(Some(1), true) && restores(Some(2), true));
        assert!(!restores(Some(3), true));
        assert!(!restores(Some(1), false));
    }

    #[test]
    fn test_publication_restore_keeps_the_greatest_applied_floor_without_renewing_consent() {
        let issued = publication();
        let at = key::list_reservation(&issued.recipient);
        let binder = state::Binder::unblinded([8; 32]);
        let issue = |counter, hash| ListReservation {
            answers: Vec::new(),
            word: None,
            paid: false,
            expires: 1000,
            publisher: issued.publisher,
            predecessors: Payable::Until(0),
            delivery: FirstDelivery::Open,
            confirmed: false,
            withdrawal: None,
            recipient: issued.recipient,
            choice: [7; 16],
            revision: Some([6; 16]),
            single_use: false,
            generation: issued.generation,
            counter,
            id: issued.msg_id.clone(),
            hash: [hash; 32],
        };
        for pair in [[(3, 4), (6, 5)], [(6, 5), (3, 4)]] {
            let mut restored = RestoredPublications::default();
            for (counter, hash) in pair {
                restored
                    .applied(
                        at.as_bytes(),
                        &state::encode(&issue(counter, hash)).unwrap(),
                        &binder,
                    )
                    .unwrap();
            }
            let mut floor = None;
            let mut choice = None;
            for write in restored.writes().unwrap() {
                if let LocalWrite::Put { key: k, value } = write {
                    if k == at.as_bytes() {
                        floor =
                            Some(state::restored::<ListReservation>(&k, &value, &binder).unwrap());
                    } else if k == key::list_recipient(&issued.recipient).as_bytes() {
                        choice =
                            Some(state::restored::<ListRecipient>(&k, &value, &binder).unwrap());
                    }
                }
            }
            let floor = floor.unwrap();
            let choice = choice.unwrap();
            assert_eq!(
                (floor.generation, floor.counter, floor.hash),
                (1, 6, [5; 32])
            );
            assert!(!choice.chosen && choice.withdraw);
            assert_ne!(choice.choice, floor.choice);
        }
        let mut restored = RestoredPublications::default();
        restored
            .applied(
                at.as_bytes(),
                &state::encode(&issue(5, 4)).unwrap(),
                &binder,
            )
            .unwrap();
        assert!(restored
            .applied(
                at.as_bytes(),
                &state::encode(&issue(5, 5)).unwrap(),
                &binder
            )
            .is_err());
    }
}
