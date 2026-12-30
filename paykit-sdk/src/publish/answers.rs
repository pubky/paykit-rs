//! A publisher's replies to one chosen recipient (Paykit spec 8.4, "Answering a list request").

use super::offers::{ListOffer, OfferNamed};
use super::{
    counter_unavailable, FirstDelivery, IssueFor, ListRecipient, ListReservation, ListRun, Visit,
    HOUR, SCOPE,
};
use crate::error::{PaykitError, Result};
use crate::rail::ProofCheck;
use crate::receive::{keep_local, local, Fail};
use crate::records::KeptMessage;
use crate::state::{self, key, StateKey, Tx};
use crate::Paykit;
use paykit_lib::bodies::{PaymentProof, PrivatePaymentListRequest};
use paykit_lib::records::StoredMessage;
use paykit_lib::{Body, Kind, ListVersion};
use pubky_dispatch_client::app::{
    AppError, Delivery, ReceiveContext, ReceiveReport, Refusal, WontDeliver,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// A list request held, or a proof that counts as one.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Hint {
    /// The version it names.
    version: Option<ListVersion>,
    /// The hash of its message. It names the request, not a place in the feed: a feed starts
    /// again after a provider loss (Dispatch spec 12.6).
    hash: [u8; 32],
    /// The newest version went again for this request, which names none and still waits for a
    /// newer one.
    resent: bool,
}

/// The newest version known to have arrived.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Arrived {
    version: ListVersion,
    id: String,
    hash: [u8; 32],
    first: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Repeat {
    id: String,
    hash: [u8; 32],
    /// Latest accepted repeat of this exact original before its newly owed repeat.
    previous: Option<u64>,
}

/// The latest proof of a payment to one single-use endpoint of `version`, which the payment
/// method hasn't confirmed yet.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct KeptProof {
    version: ListVersion,
    endpoint: String,
    message: KeptMessage,
}

impl KeptProof {
    /// The message is bound as every kept message is: a proof from `recipient`, accepted, of
    /// a payment to this app from the version and endpoint it is kept for.
    fn check(&self, recipient: &[u8; 32], binder: &state::Binder<'_>) -> Result<()> {
        self.message
            .check_members(&StateKey::ListRecipient(*recipient))?;
        let message = self.message.stored(binder.identity())?;
        let Body::PaymentProof(proof) = message.body() else {
            return Err(PaykitError::corrupt());
        };
        if message.sender() != *recipient
            || message.accepted_at().is_none()
            || binder
                .app_id()
                .is_some_and(|app| proof.payment_app_id != app)
            || proof.list_version != Some(self.version)
            || proof.payment_endpoint_identifier.as_str() != self.endpoint
        {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Answers {
    /// The latest request that names no version, the latest that names the newest one, and
    /// the latest that names another, each until it is answered.
    hints: Vec<Hint>,
    /// The unconfirmed proofs that decide whether a newer version goes
    /// ([`ListReservation::awaits_payment_to`]), or may once a newer one is signed
    /// ([`Answers::may_hold`]).
    proofs: Vec<KeptProof>,
    /// The newest version a payment to a single-use endpoint of showed. A payment counts once,
    /// so no word is about this version or an older one again ([`Answers::word_after`]).
    #[serde(deserialize_with = "Option::deserialize")]
    paid_through: Option<ListVersion>,
    arrived: Option<Arrived>,
    last_repeat: Option<u64>,
    repeat: Option<Repeat>,
}

pub(super) enum Reply {
    Wait,
    Newer,
    Repeat,
}

/// What the newest version leaves to the requests held (Paykit spec 8.4, "Answering a list
/// request").
#[derive(Clone, Copy)]
struct Newest {
    version: ListVersion,
    /// It expired, or the client gave up its first delivery: it never goes again.
    spent: bool,
    /// A newer version may go now.
    replaceable: bool,
}

impl Newest {
    /// Whether only a newer version answers `hint`.
    fn needs_newer(self, hint: &Hint) -> bool {
        self.spent || hint.version.is_none_or(|named| named == self.version)
    }

    /// Whether this version sent again answers `hint`, or serves it while it waits.
    fn serves(self, hint: &Hint) -> bool {
        !self.spent
            && match hint.version {
                Some(named) => named != self.version,
                None => !self.replaceable && !hint.resent,
            }
    }
}

impl ListReservation {
    pub(super) fn version(&self) -> Result<ListVersion> {
        Ok(ListVersion::new(self.generation, self.counter)?)
    }

    /// Whether a payment to a single-use endpoint of `version` decides when a newer version
    /// than this one goes: this version, and the one the counterparty's word was about while
    /// only that word brought this one (Paykit spec 8.4, "Answering a list request").
    fn awaits_payment_to(&self, version: ListVersion) -> bool {
        !self.paid && (self.word == Some(version) || self.version().ok() == Some(version))
    }

    /// The payment method confirmed a payment to a single-use endpoint of `version`.
    fn payment_shows(&mut self, version: ListVersion) {
        if self.version().ok() == Some(version) {
            self.paid = true;
        } else {
            self.word = None;
        }
    }
}

impl Answers {
    pub(super) fn issues(&self) -> impl Iterator<Item = (ListVersion, &str, [u8; 32])> {
        self.arrived
            .iter()
            .map(|arrived| (arrived.version, arrived.id.as_str(), arrived.hash))
    }

    /// Check what is held of `recipient`: one request naming each version, one proof for each
    /// version and endpoint, and every proof a message kept from `recipient`.
    pub(super) fn check(&self, recipient: &[u8; 32], binder: &state::Binder<'_>) -> Result<()> {
        let mut named = HashSet::new();
        let mut proven = HashSet::new();
        if !self.hints.iter().all(|hint| named.insert(hint.version))
            || !self
                .proofs
                .iter()
                .all(|kept| proven.insert((kept.version, kept.endpoint.as_str())))
        {
            return Err(PaykitError::corrupt());
        }
        for kept in &self.proofs {
            kept.check(recipient, binder)?;
        }
        if let Some(arrived) = &self.arrived {
            pubky_dispatch_core::json::check_uuid_v4(&arrived.id)?;
        }
        if let Some(repeat) = &self.repeat {
            pubky_dispatch_core::json::check_uuid_v4(&repeat.id)?;
        }
        Ok(())
    }

    /// Restoring two snapshots keeps what each knows to have arrived, gone again or been paid.
    /// A restored request never chooses a recipient, and no proof counts for the withdrawal a
    /// restore owes.
    pub(super) fn retain_history(&mut self, other: Self) {
        self.clear_requests();
        self.last_repeat = self.last_repeat.max(other.last_repeat);
        self.paid_through = self.paid_through.max(other.paid_through);
        if other.arrived.as_ref().is_some_and(|incoming| {
            self.arrived
                .as_ref()
                .is_none_or(|held| incoming.version > held.version)
        }) {
            self.arrived = other.arrived;
        }
    }

    /// Whether every payment counted was to `issue`, the version signed last, or an older one.
    pub(super) fn paid_within(&self, issue: Option<&ListReservation>) -> bool {
        self.paid_through <= issue.and_then(|issue| issue.version().ok())
    }

    pub(super) fn has_requests(&self) -> bool {
        !self.hints.is_empty()
    }

    /// Whether a proof is kept that decides, or may, whether a newer version goes.
    pub(super) fn has_proofs(&self) -> bool {
        !self.proofs.is_empty()
    }

    /// Whether a repeat of the list was begun and isn't known to have ended.
    pub(super) fn owes_repeat(&self) -> bool {
        self.repeat.is_some()
    }

    /// Drop the requests held and the proofs kept for them.
    pub(super) fn clear_requests(&mut self) {
        self.hints.clear();
        self.proofs.clear();
        self.repeat = None;
    }

    /// Hold `hint`, in place of an earlier one naming the same version. `newest` is the version
    /// signed last; of the requests naming another, all answered alike, only the latest stays.
    fn note(&mut self, hint: Hint, newest: Option<ListVersion>) {
        self.hints.retain(|held| held.version != hint.version);
        self.hints.push(hint);
        let other = |hint: &Hint| hint.version.is_some() && hint.version != newest;
        let latest = self.hints.iter().rfind(|hint| other(hint)).map(|h| h.hash);
        self.hints
            .retain(|hint| !other(hint) || Some(hint.hash) == latest);
    }

    pub(super) fn first(&self, issue: &ListReservation) -> Option<u64> {
        self.arrived
            .as_ref()
            .filter(|arrived| {
                arrived.version.generation() == issue.generation
                    && arrived.version.counter() == issue.counter
                    && arrived.id == issue.id
                    && arrived.hash == issue.hash
            })
            .map(|arrived| arrived.first)
    }

    /// Whether the version before `version` arrived, or there was none in its generation.
    pub(super) fn arrived_before(&self, version: ListVersion) -> bool {
        version.counter() == 1
            || self.arrived.as_ref().is_some_and(|arrived| {
                arrived.version.generation() == version.generation()
                    && arrived.version.counter() == version.counter() - 1
            })
    }

    pub(super) fn observe(
        &mut self,
        issue: &ListReservation,
        first: u64,
        same_choice: bool,
    ) -> Result<bool> {
        let version = issue.version()?;
        if self.arrived.as_ref().is_some_and(|a| a.version >= version) {
            return Ok(false);
        }
        self.repeat = None;
        if same_choice {
            self.hints
                .retain(|hint| !issue.answers.contains(&hint.hash));
        }
        self.arrived = Some(Arrived {
            version,
            id: issue.id.clone(),
            hash: issue.hash,
            first,
        });
        // The counterparty holds this version, no earlier one instead.
        self.drop_proofs(issue);
        Ok(true)
    }

    /// What `issue`, the version signed last, leaves to the requests at the service time `now`.
    fn newest(&self, issue: &ListReservation, now: u64) -> Result<Newest> {
        let expired = now >= issue.expires;
        // Also once a message of the counterparty showed that it arrived after all.
        let given_up = issue.delivery != FirstDelivery::Open;
        Ok(Newest {
            version: issue.version()?,
            spent: expired || given_up,
            replaceable: expired || issue.paid || issue.word.is_none(),
        })
    }

    /// What the requests held are owed after `issue`, the version signed last. `newer` is false
    /// for a list whose newer version only the host's change signs: a request that needs one
    /// then waits for it, and hides no repeat owed to another.
    pub(super) fn decision(&self, issue: &ListReservation, now: u64, newer: bool) -> Result<Reply> {
        Ok(if newer && self.owes_newer(issue, now)?.is_some() {
            Reply::Newer
        } else if self.repeats(issue, now)? {
            Reply::Repeat
        } else {
            Reply::Wait
        })
    }

    /// Whether the counterparty is owed a version newer than `issue`, the version signed last,
    /// now: `Some(true)` when it named `issue` itself as used.
    pub(super) fn owes_newer(&self, issue: &ListReservation, now: u64) -> Result<Option<bool>> {
        let newest = self.newest(issue, now)?;
        Ok(self
            .hints
            .iter()
            .filter(|hint| newest.replaceable && newest.needs_newer(hint))
            .map(|hint| hint.version == Some(newest.version))
            .max())
    }

    /// Whether `issue`, the version signed last, is to go again.
    pub(super) fn repeats(&self, issue: &ListReservation, now: u64) -> Result<bool> {
        let newest = self.newest(issue, now)?;
        Ok(self.repeat.is_some() || self.hints.iter().any(|hint| newest.serves(hint)))
    }

    /// The version the counterparty's word is about, when only that word brings the next
    /// version after `issue`, signed last (Paykit spec 8.4, "Answering a list request"): the
    /// version a request names, or `issue`'s for one naming none, or naming a version whose
    /// payment counted already. `None` when the next one goes for another reason: a payment that
    /// shows, the renewal due, or the host's own choice.
    pub(super) fn word_after(
        &self,
        issue: &ListReservation,
        now: u64,
    ) -> Result<Option<ListVersion>> {
        if issue.paid || issue.aging(now) {
            return Ok(None);
        }
        if issue.word.is_some() {
            // It goes in place of a version that never arrived, which counts all the same.
            return Ok(issue.word.filter(|_| self.first(issue).is_none()));
        }
        let newest = self.newest(issue, now)?;
        Ok(self
            .hints
            .iter()
            .filter(|hint| newest.needs_newer(hint))
            // A version above the newest one is none this app signed.
            .map(|hint| {
                hint.version
                    .filter(|named| *named <= newest.version && Some(*named) > self.paid_through)
            })
            .reduce(|earlier, later| later.or(earlier))
            .map(|named| named.unwrap_or(newest.version)))
    }

    /// The requests the next version answers, by the hash of their messages.
    pub(super) fn requests(&self) -> Vec<[u8; 32]> {
        self.hints.iter().map(|hint| hint.hash).collect()
    }

    /// Whether `newest` sent again serves a request held. One naming a version is answered by
    /// it; one naming none still waits for a newer version.
    fn take_repeat_hints(&mut self, newest: Newest) -> bool {
        let mut repeating = false;
        self.hints.retain_mut(|hint| {
            if !newest.serves(hint) {
                return true;
            }
            repeating = true;
            hint.resent = true;
            hint.version.is_none()
        });
        repeating
    }

    /// Whether the counterparty may hold `version` rather than `issue`, the version signed last
    /// and not known to have arrived. A request naming it makes it the word of the next version
    /// ([`Answers::word_after`]), so a proof of a payment to it is kept until then. One whose
    /// payment counted already is no word any more.
    fn may_hold(&self, issue: &ListReservation, version: ListVersion) -> bool {
        issue.revision.is_some()
            && self.first(issue).is_none()
            && issue.version().is_ok_and(|newest| version < newest)
            && Some(version) > self.paid_through
            && self
                .arrived
                .as_ref()
                .is_none_or(|arrived| version >= arrived.version)
    }

    /// Whether a proof of a payment to `version` is kept while `issue` is the version signed
    /// last (Paykit spec 8.4, "Answering a list request").
    fn keeps_proof_of(&self, issue: &ListReservation, version: ListVersion) -> bool {
        issue.awaits_payment_to(version) || self.may_hold(issue, version)
    }

    /// Drop the proofs that no longer count while `issue` is the version signed last. Of the
    /// versions the counterparty may hold instead, only the newest one proven stays, so that
    /// the proofs kept are of three versions at most.
    fn drop_proofs(&mut self, issue: &ListReservation) {
        let held = self
            .proofs
            .iter()
            .map(|kept| kept.version)
            .filter(|version| !issue.awaits_payment_to(*version) && self.may_hold(issue, *version))
            .max();
        self.proofs
            .retain(|kept| issue.awaits_payment_to(kept.version) || Some(kept.version) == held);
    }

    /// Keep `proof`, sent as `stored`, of a payment to a single-use endpoint of `version`, in
    /// place of an earlier one for that endpoint.
    fn keep_proof(&mut self, version: ListVersion, proof: &PaymentProof, stored: &StoredMessage) {
        let endpoint = proof.payment_endpoint_identifier.as_str();
        self.proofs
            .retain(|kept| kept.version != version || kept.endpoint != endpoint);
        self.proofs.push(KeptProof {
            version,
            endpoint: endpoint.to_owned(),
            message: KeptMessage::of(stored),
        });
    }

    pub(super) fn bound_repeat(&mut self, now: u64) {
        self.last_repeat = self.last_repeat.max(Some(now));
    }

    fn prepare_repeat(
        &mut self,
        issue: &ListReservation,
        now: u64,
        previous: Option<u64>,
        last_repeat: Option<u64>,
    ) -> Result<bool> {
        if let Some(pending) = self.repeat.take() {
            if pending.id == issue.id && pending.hash == issue.hash && previous <= pending.previous
            {
                self.repeat = Some(pending);
                return Ok(true);
            }
        }
        let repeating = self.take_repeat_hints(self.newest(issue, now)?);
        let last = self.last_repeat.max(last_repeat);
        if !repeating || last.is_some_and(|at| now < at.saturating_add(HOUR)) {
            return Ok(false);
        }
        self.bound_repeat(now);
        self.repeat = Some(Repeat {
            id: issue.id.clone(),
            hash: issue.hash,
            previous,
        });
        Ok(true)
    }
}

/// A list request to this app naming the exact version of the counterparty's current list,
/// given up or still in flight, is evidence that it arrived (Paykit spec 9): it counts as that
/// list's acceptance, at the request's acceptance time. Whether `recipient` changed.
fn observe_named(
    app_id: [u8; 16],
    recipient: &mut ListRecipient,
    held: Option<&ListReservation>,
    request: &PrivatePaymentListRequest,
    stored: &StoredMessage,
) -> std::result::Result<bool, Fail> {
    // Only a request addressed to this app names this app's counter: versions of the
    // payee's other apps may coincide (Paykit wire 4.14).
    if request.app_id != Some(app_id) {
        return Ok(false);
    }
    observe_version(recipient, held, request.held_version, stored)
}

/// A payer's proof of a payment to an endpoint of this app's list names the exact version
/// it paid from, bound to this app and that payer (Paykit wire 4.10): like a list request
/// naming it, it shows that version arrived (Paykit spec 9, "Deliveries of unknown
/// outcome"), whether or not the payment is credited. One that names a single-use endpoint
/// counts as a request naming the newest version, and is kept until the payment method
/// confirms its payment ([`Paykit::ask_of_list_payments`]; Paykit spec 8.4, "Answering a list
/// request").
pub(crate) fn note_proof(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    proof: &PaymentProof,
) -> std::result::Result<(), Fail> {
    let Some(version) = proof.list_version else {
        return Ok(());
    };
    if proof.payment_app_id != cx.app_id() || !cx.cert().holds_scope(SCOPE) {
        return Ok(());
    }
    let sender = stored.sender();
    let at = key::list_recipient(&sender);
    let Some(mut recipient) = state::cx_get::<ListRecipient>(cx, &at)? else {
        return Ok(());
    };
    let held = state::cx_get::<ListReservation>(cx, &key::list_reservation(&sender))?;
    let offer = state::cx_get::<ListOffer>(cx, &key::list_offer(&sender, version))?;
    if take_proof(&mut recipient, held, offer, version, stored, proof)? {
        keep_local(cx, local(&at, &recipient)?);
    }
    Ok(())
}

/// What `proof`, of a payment to this app from `version` of its list and sent as `stored`,
/// says of the list `held` ([`note_proof`]). `offer` is what `version` offered its sender.
/// Whether `recipient` changed.
fn take_proof(
    recipient: &mut ListRecipient,
    held: Option<ListReservation>,
    offer: Option<ListOffer>,
    version: ListVersion,
    stored: &StoredMessage,
    proof: &PaymentProof,
) -> std::result::Result<bool, Fail> {
    let Some(issue) = held else {
        return Ok(false);
    };
    // Only a nonempty list can be paid from: a proof naming a withdrawal's version shows
    // nothing, since counters are sequential and a payer holding one version can name the
    // next without having it. Nor can one the counterparty never got be paid from.
    let payable = issue.revision.is_some() && issue.delivery != FirstDelivery::Undelivered;
    let newest = issue.version().ok() == Some(version);
    let changed = payable && observe_version(recipient, Some(&issue), Some(version), stored)?;
    // Paying a reusable endpoint of the list uses nothing up.
    let used = offer.is_some_and(|offer| offer.single_use(&proof.payment_endpoint_identifier));
    if !used || !recipient.answers.keeps_proof_of(&issue, version) || newest && !payable {
        return Ok(changed);
    }
    recipient.answers.keep_proof(version, proof, stored);
    recipient.answers.drop_proofs(&issue);
    if newest && issue.choice == recipient.choice && issue.revision == recipient.revision() {
        recipient.answers.note(
            Hint {
                version: Some(version),
                hash: stored.hash(),
                resent: false,
            },
            Some(version),
        );
    }
    Ok(true)
}

/// The counterparty's message `stored` names `version` of this app's list to it: when that
/// is its current list, given up or still in flight, it counts as that list's acceptance,
/// at the message's acceptance time. Whether `recipient` changed.
fn observe_version(
    recipient: &mut ListRecipient,
    held: Option<&ListReservation>,
    version: Option<ListVersion>,
    stored: &StoredMessage,
) -> std::result::Result<bool, Fail> {
    let Some(issue) = held.filter(|issue| {
        issue.delivery != super::FirstDelivery::Undelivered
            && issue.choice == recipient.choice
            && recipient.answers.first(issue).is_none()
            && version.is_some()
            && version == ListVersion::new(issue.generation, issue.counter).ok()
    }) else {
        return Ok(false);
    };
    let accepted = stored.accepted_at().ok_or_else(Fail::corrupt)?;
    recipient
        .answers
        .observe(issue, accepted, true)
        .map_err(|_| Fail::corrupt())
}

pub(crate) fn note(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    scopes: &[String],
    request: &PrivatePaymentListRequest,
) -> std::result::Result<(), Fail> {
    if !cx.cert().holds_scope(SCOPE) || request.app_id.is_some_and(|app| app != cx.app_id()) {
        return Ok(());
    }
    let sender = stored.sender();
    if sender == cx.identity() || !crate::receive::admits_new_state(cx, &sender, scopes, stored)? {
        return Ok(());
    }
    let at = key::list_recipient(&sender);
    let mut recipient = match state::cx_get::<ListRecipient>(cx, &at)? {
        Some(recipient) if recipient.chosen => recipient,
        // The restored state holds nothing of this counterparty, so the host hasn't set its
        // list since: its request causes a withdrawal, whatever the lists of others (Paykit
        // spec 8.4, "Withdrawing a list").
        None if request.held_version.is_some()
            && state::cx_get::<crate::hold::RestoreHold>(cx, key::RESTORE_HOLD)?.is_some() =>
        {
            let recipient = ListRecipient::restored(sender).map_err(|_| Fail::corrupt())?;
            keep_local(cx, local(&at, &recipient)?);
            return Ok(());
        }
        other => {
            // A withdrawn counterparty is answered nothing, but its request can still show
            // that it holds the current list whose delivery was unknown.
            if let Some(mut current) = other {
                let held = state::cx_get::<ListReservation>(cx, &key::list_reservation(&sender))?;
                if observe_named(cx.app_id(), &mut current, held.as_ref(), request, stored)? {
                    keep_local(cx, local(&at, &current)?);
                }
            }
            return Ok(());
        }
    };
    let held = state::cx_get::<ListReservation>(cx, &key::list_reservation(&sender))?;
    observe_named(cx.app_id(), &mut recipient, held.as_ref(), request, stored)?;
    let reserved = held
        .map(|issue| issue.version())
        .transpose()
        .map_err(|_| Fail::corrupt())?;
    recipient.answers.note(
        Hint {
            version: request.held_version,
            hash: stored.hash(),
            resent: false,
        },
        reserved,
    );
    keep_local(cx, local(&at, &recipient)?);
    Ok(())
}

impl Paykit {
    /// As [`note_proof`], for a proof with a request that was kept before its record, or one
    /// from an entry the client stored, that is placed now. Its sender is judged now, by the
    /// spam rule on a known copy of the lists: one behind them is read again first. While the
    /// copy can't be known, and for a sender it shows blocked or flagged, the proof gives no
    /// evidence, and the payer's own list request covers it later (Paykit spec 8.1, 8.4, 9).
    pub(crate) async fn note_kept_proof(&mut self, stored: &StoredMessage) -> Result<()> {
        let Body::PaymentProof(proof) = stored.body() else {
            return Ok(());
        };
        let Some(version) = proof.list_version else {
            return Ok(());
        };
        if proof.payment_app_id != self.app_id() || !self.holds(SCOPE) {
            return Ok(());
        }
        let sender = stored.sender();
        self.read_lists_if_behind(true).await?;
        if !matches!(
            self.lists_hold_of(&sender).await?,
            crate::receive::SenderHold::Admitted
        ) {
            return Ok(());
        }
        let at = key::list_recipient(&sender);
        let Some(mut recipient) = self.local_get::<ListRecipient>(&at).await? else {
            return Ok(());
        };
        let held = self
            .local_get::<ListReservation>(&key::list_reservation(&sender))
            .await?;
        let offer = self
            .local_get::<ListOffer>(&key::list_offer(&sender, version))
            .await?;
        if take_proof(&mut recipient, held, offer, version, stored, proof)
            .map_err(|_| PaykitError::corrupt())?
        {
            self.local_put(&at, &recipient).await?;
        }
        Ok(())
    }

    /// Ask the payment method about the proofs kept from `recipient` while a request of its
    /// is held, and keep in `issue`, the version signed last, what shows (Paykit spec 8.4,
    /// "Answering a list request"). Nothing is asked about a blocked counterparty's, whose
    /// proofs stay. No request is made to the Dispatch.
    pub(super) async fn ask_of_list_payments(
        &mut self,
        recipient: &mut ListRecipient,
        issue: &mut ListReservation,
    ) -> Result<()> {
        let kept = recipient.answers.proofs.len();
        if kept == 0 {
            return Ok(());
        }
        if self.service_time().is_some_and(|now| now >= issue.expires) {
            recipient.answers.proofs.clear();
        }
        if recipient.answers.has_requests()
            && !self.counterparty_blocked(&recipient.recipient).await?
        {
            for proof in &recipient.answers.proofs {
                if issue.awaits_payment_to(proof.version) && self.list_payment_shows(proof).await? {
                    issue.payment_shows(proof.version);
                    recipient.answers.paid_through =
                        recipient.answers.paid_through.max(Some(proof.version));
                }
            }
        }
        recipient.answers.drop_proofs(issue);
        if recipient.answers.proofs.len() == kept {
            return Ok(());
        }
        let mut tx = Tx::default();
        tx.put(&key::list_recipient(&recipient.recipient), &*recipient)?
            .put(&key::list_reservation(&recipient.recipient), &*issue)?;
        self.local_commit(tx).await
    }

    /// Whether the payment method confirms the payment of `kept`, to the payload the list it
    /// names offered its sender.
    async fn list_payment_shows(&self, kept: &KeptProof) -> Result<bool> {
        let stored = kept.message.stored(&self.identity())?;
        let Body::PaymentProof(proof) = stored.body() else {
            return Err(PaykitError::corrupt());
        };
        let OfferNamed::Payload(offered) = self.list_offer_of(&stored, proof).await? else {
            return Ok(false);
        };
        let Some(amount) = self.amount_proven(&stored, proof).await? else {
            return Ok(false);
        };
        let check = ProofCheck::of(&stored, proof, self.identity(), Some(offered), amount);
        // A method that can't check now is asked again at the next receive.
        Ok(self.confirms(&stored, check).await.unwrap_or(false))
    }

    /// Drop the requests held from `recipient`: another copy of the app replaced or withdrew
    /// its list since, so they are that copy's to answer ([`Paykit::repeated_base`]).
    pub(super) async fn leave_requests(&mut self, recipient: &mut ListRecipient) -> Result<()> {
        recipient.answers.clear_requests();
        self.local_put(&key::list_recipient(&recipient.recipient), recipient)
            .await
    }

    /// [`Paykit::see_list_acceptance`], stored at once.
    pub(super) async fn observe_list_acceptance(
        &mut self,
        recipient: &mut ListRecipient,
        issue: &ListReservation,
    ) -> Result<Option<u64>> {
        let (accepted, seen) = self.see_list_acceptance(recipient, issue).await?;
        if seen {
            self.local_put(&key::list_recipient(&recipient.recipient), recipient)
                .await?;
        }
        Ok(accepted)
    }

    /// A reservation enters the outbox on application. Only the recipient's verified
    /// inbox acceptance makes it a version sent, including after the native sent copy ages out.
    /// When it was accepted, and whether `recipient` changed with it, which the caller stores.
    pub(super) async fn see_list_acceptance(
        &self,
        recipient: &mut ListRecipient,
        issue: &ListReservation,
    ) -> Result<(Option<u64>, bool)> {
        if let Some(first) = recipient.answers.first(issue) {
            return Ok((Some(first), false));
        }
        // The client keeps the copy of a message from its first acceptance on, also while it is
        // sent again.
        let accepted = self
            .app
            .sent_message(&issue.id)
            .await?
            .filter(|sent| sent.to == recipient.recipient && sent.plaintext.hash() == issue.hash)
            .map(|sent| sent.accepted_at_ms);
        let same_choice = issue.choice == recipient.choice;
        let seen = match accepted {
            Some(first) => recipient.answers.observe(issue, first, same_choice)?,
            None => false,
        };
        Ok((accepted, seen))
    }

    /// Send `issue` again for the requests it answers, while it is still the newest version
    /// the app reserved for this recipient. Once another copy of the app reserved a newer
    /// one, the requests are left to that copy. What it reads of the Dispatch is `run`'s.
    pub(super) async fn repeat_list(
        &mut self,
        recipient: &mut ListRecipient,
        issue: &ListReservation,
        report: Option<&ReceiveReport>,
        run: &mut ListRun,
    ) -> Result<Visit> {
        self.refuse_list_while_held(&recipient.recipient, run)
            .await?;
        match self.app.delivery(&issue.id).await? {
            Some(Delivery::Accepted { .. }) => {}
            Some(_) => return Ok(Visit::Nothing),
            // The client dropped its copy of the accepted list, so nothing sends it again: no
            // repeat is owed any more, neither one begun nor one a request held asks for.
            None => {
                let now = self.service_time().ok_or_else(counter_unavailable)?;
                let newest = recipient.answers.newest(issue, now)?;
                recipient.answers.repeat = None;
                recipient.answers.take_repeat_hints(newest);
                self.local_put(&key::list_recipient(&recipient.recipient), recipient)
                    .await?;
                return Ok(Visit::Nothing);
            }
        }
        self.own_identity_confirmed(false).await??;
        let generation = self.app.own_identity().generation();
        let to = &issue.recipient;
        let base =
            self.publication_base(to, generation, Some(issue), IssueFor::Answer, report, run);
        if base.await?.is_none() {
            self.leave_requests(recipient).await?;
            return Ok(Visit::Asked);
        }
        // The reads above can have shown a later service time.
        let now = self.service_time().ok_or_else(counter_unavailable)?;
        let sent = self.app.sent_to(&recipient.recipient, 0, u64::MAX).await?;
        let last_repeat = sent
            .iter()
            .filter(|sent| sent.kind == Kind::PrivatePaymentList.as_str())
            .flat_map(|sent| sent.resent_at_ms.iter().copied())
            .max();
        let latest = sent
            .iter()
            .find(|sent| sent.msg_id == issue.id && sent.plaintext.hash() == issue.hash)
            .and_then(|sent| sent.resent_at_ms.last().copied());
        let at = key::list_recipient(&recipient.recipient);
        let due = recipient
            .answers
            .prepare_repeat(issue, now, latest, last_repeat)?;
        self.local_put(&at, recipient).await?;
        if !due {
            return Ok(Visit::Asked);
        }
        self.own_identity_confirmed(false).await??;
        if self.app.own_identity().generation() != generation || !self.holds(SCOPE) {
            return Err(counter_unavailable().into());
        }
        // The reads above can have shown a later service time, which judges the list's expiry
        // ([`super::may_send`]).
        self.note_service_time().await?;
        match self.send_again(&issue.id).await {
            Ok(_) => {}
            Err(AppError::Refused(Refusal::WontDeliver(WontDeliver::GivenUp))) => {
                recipient.answers.repeat = None;
                self.local_put(&at, recipient).await?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(Visit::Asked)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::withdrawal::{tests::issue, Payable};
    use super::super::DAY;
    use super::*;
    use crate::testkit::{object, Party, NOW};
    use serde_json::json;

    /// Hold a list request that names no version.
    pub(in crate::publish) fn ask(answers: &mut Answers) {
        answers.note(hint(None, 7), None);
    }

    /// What is held of a counterparty whose payment to the version of `counter` showed.
    pub(in crate::publish) fn paid_through(counter: Option<u64>) -> Answers {
        Answers {
            paid_through: counter.map(version),
            ..Answers::default()
        }
    }

    /// Begin a repeat of `issue`, with no request held any more.
    pub(in crate::publish) fn begin_repeat(answers: &mut Answers, issue: &ListReservation) {
        answers.repeat = Some(Repeat {
            id: issue.id.clone(),
            hash: issue.hash,
            previous: None,
        });
    }

    fn version(counter: u64) -> ListVersion {
        ListVersion::new(1, counter).unwrap()
    }

    fn hint(counter: Option<u64>, message: u8) -> Hint {
        Hint {
            version: counter.map(version),
            hash: [message; 32],
            resent: false,
        }
    }

    /// The list of version 5, valid for 30 days from [`DAY`] on, and what is held of its
    /// recipient once it arrived.
    fn arrived() -> (ListReservation, Answers) {
        let mut list = issue(Payable::Until(0));
        list.counter = 5;
        list.revision = Some([8; 16]);
        list.withdrawal = None;
        list.single_use = true;
        list.delivery = FirstDelivery::Open;
        list.expires = 31 * DAY;
        let mut answers = Answers::default();
        assert!(answers.observe(&list, DAY, true).unwrap());
        (list, answers)
    }

    fn versions(answers: &Answers) -> Vec<Option<ListVersion>> {
        answers.hints.iter().map(|hint| hint.version).collect()
    }

    #[test]
    fn test_list_answers_hold_one_request_of_each_sort() {
        let mut answers = Answers::default();
        for (named, message) in [
            (None, 1),
            (Some(5), 2),
            (Some(3), 3),
            (Some(4), 4),
            (None, 5),
        ] {
            answers.note(hint(named, message), Some(version(5)));
        }
        assert_eq!(
            versions(&answers),
            [Some(version(5)), Some(version(4)), None]
        );
        // Once version 6 is the newest, version 5 is one of the others.
        answers.note(hint(Some(6), 6), Some(version(6)));
        assert_eq!(
            versions(&answers),
            [Some(version(4)), None, Some(version(6))]
        );
    }

    #[test]
    fn test_list_answers_give_one_version_on_the_counterpartys_word() {
        let (mut list, mut answers) = arrived();
        for named in [Some(5), None] {
            answers.clear_requests();
            answers.note(hint(named, 1), Some(version(5)));
            list.word = None;
            let owed = Some(named.is_some());
            assert_eq!(answers.owes_newer(&list, 2 * DAY).unwrap(), owed);
            assert_eq!(
                answers.word_after(&list, 2 * DAY).unwrap(),
                Some(version(5))
            );
            // One whose renewal is due doesn't go on its word.
            assert_eq!(answers.word_after(&list, 17 * DAY).unwrap(), None);
            // This one went on its word already.
            list.word = Some(version(4));
            assert_eq!(answers.owes_newer(&list, 2 * DAY).unwrap(), None);
            // Unless it expired, which brings the next one as a renewal does.
            assert_eq!(answers.owes_newer(&list, 31 * DAY - 1).unwrap(), None);
            assert_eq!(answers.owes_newer(&list, 31 * DAY).unwrap(), owed);
            assert_eq!(answers.word_after(&list, 31 * DAY).unwrap(), None);
            // Or a payment to either version shows.
            list.payment_shows(version(4));
            assert_eq!(answers.owes_newer(&list, 2 * DAY).unwrap(), owed);
            assert_eq!(
                answers.word_after(&list, 2 * DAY).unwrap(),
                Some(version(5))
            );
            list.word = Some(version(4));
            list.payment_shows(version(5));
            assert_eq!(answers.owes_newer(&list, 2 * DAY).unwrap(), owed);
            assert_eq!(answers.word_after(&list, 2 * DAY).unwrap(), None);
            list.paid = false;
        }
    }

    #[test]
    fn test_list_answers_send_the_newest_again_to_a_request_naming_an_older_one() {
        let (mut list, mut answers) = arrived();
        answers.note(hint(Some(4), 1), Some(version(5)));
        assert_eq!(answers.owes_newer(&list, 2 * DAY).unwrap(), None);
        assert!(answers.repeats(&list, 2 * DAY).unwrap());
        assert!(answers.prepare_repeat(&list, 2 * DAY, None, None).unwrap());
        assert!(answers.hints.is_empty());
        // One that expired or was given up never goes again.
        answers.clear_requests();
        answers.note(hint(Some(4), 2), Some(version(5)));
        assert!(!answers.repeats(&list, 31 * DAY).unwrap());
        assert_eq!(answers.owes_newer(&list, 31 * DAY).unwrap(), Some(false));
        list.delivery = FirstDelivery::Unknown;
        assert!(!answers.repeats(&list, 2 * DAY).unwrap());
        answers.arrived = None;
        assert!(!answers.repeats(&list, 2 * DAY).unwrap());
        assert_eq!(answers.owes_newer(&list, 2 * DAY).unwrap(), Some(false));
        assert_eq!(
            answers.word_after(&list, 2 * DAY).unwrap(),
            Some(version(4))
        );
        // A version above the newest one is none this app signed: it counts as naming none.
        answers.clear_requests();
        answers.note(hint(Some(9), 3), Some(version(5)));
        assert_eq!(
            answers.word_after(&list, 2 * DAY).unwrap(),
            Some(version(5))
        );
    }

    #[test]
    fn test_list_answers_send_the_newest_again_once_to_a_held_request_naming_none() {
        let (mut list, mut answers) = arrived();
        answers.note(hint(None, 1), Some(version(5)));
        // The newer version it may get serves it.
        assert!(!answers.repeats(&list, 2 * DAY).unwrap());
        list.word = Some(version(4));
        assert!(answers.prepare_repeat(&list, 2 * DAY, None, None).unwrap());
        answers.repeat = None;
        // It still waits for a newer version, and the same one doesn't go again for it.
        assert_eq!(versions(&answers), [None]);
        assert!(!answers.repeats(&list, 3 * DAY).unwrap());
        list.payment_shows(version(4));
        assert_eq!(answers.owes_newer(&list, 3 * DAY).unwrap(), Some(false));
        // At most once an hour, whatever asks for it.
        list.word = Some(version(4));
        answers.note(hint(None, 2), Some(version(5)));
        assert!(!answers
            .prepare_repeat(&list, 2 * DAY + HOUR - 1, None, None)
            .unwrap());
        answers.note(hint(None, 3), Some(version(5)));
        assert!(answers
            .prepare_repeat(&list, 2 * DAY + HOUR, None, None)
            .unwrap());
    }

    #[test]
    fn test_list_answers_count_a_version_that_never_arrived() {
        // Version 5 went on the counterparty's word about version 4 and was given up. What
        // replaces it goes on that word still, whoever sets it.
        let (mut list, mut answers) = arrived();
        list.word = Some(version(4));
        list.delivery = FirstDelivery::Undelivered;
        // It arrived after all: the next one is the host's own.
        assert_eq!(answers.word_after(&list, 2 * DAY).unwrap(), None);
        answers.arrived = None;
        assert_eq!(
            answers.word_after(&list, 2 * DAY).unwrap(),
            Some(version(4))
        );
        answers.note(hint(Some(4), 1), Some(version(5)));
        assert_eq!(answers.owes_newer(&list, 2 * DAY).unwrap(), None);
        list.payment_shows(version(4));
        assert_eq!(answers.owes_newer(&list, 2 * DAY).unwrap(), Some(false));
    }

    #[test]
    fn test_list_answers_count_a_payment_once() {
        // Version 5 was given up, and the payment to version 4 brought it.
        let (mut list, mut answers) = arrived();
        list.delivery = FirstDelivery::Undelivered;
        answers.arrived = None;
        answers.paid_through = Some(version(4));
        for named in [Some(3), Some(4), Some(5), None] {
            answers.clear_requests();
            answers.note(hint(named, 1), Some(version(5)));
            assert!(answers.owes_newer(&list, 2 * DAY).unwrap().is_some());
            assert_eq!(
                answers.word_after(&list, 2 * DAY).unwrap(),
                Some(version(5)),
                "{named:?}"
            );
        }
        // A payment to a version after the one paid last still counts.
        answers.paid_through = Some(version(3));
        answers.clear_requests();
        answers.note(hint(Some(4), 1), Some(version(5)));
        assert_eq!(
            answers.word_after(&list, 2 * DAY).unwrap(),
            Some(version(4))
        );
    }

    #[test]
    fn test_list_answers_keep_a_proof_of_the_list_the_counterparty_may_hold() {
        // Version 5 went for another reason than the counterparty's word.
        let (mut list, mut answers) = arrived();
        let keeps = |answers: &Answers, list: &ListReservation| -> Vec<u64> {
            (1..=6)
                .filter(|counter| answers.keeps_proof_of(list, version(*counter)))
                .collect()
        };
        assert_eq!(keeps(&answers, &list), [5]);
        // It isn't known to have arrived, and neither is any other.
        let mut earlier = answers.arrived.take().unwrap();
        assert_eq!(keeps(&answers, &list), [1, 2, 3, 4, 5]);
        // Version 3 is the last known to have arrived.
        earlier.version = version(3);
        answers.arrived = Some(earlier);
        assert_eq!(keeps(&answers, &list), [3, 4, 5]);
        answers.paid_through = Some(version(3));
        assert_eq!(keeps(&answers, &list), [4, 5]);
        // Only a payment to the newest version, or to the word's, decides now.
        assert!(!list.awaits_payment_to(version(4)));
        // A withdrawal waits on nothing.
        list.revision = None;
        assert!(!answers.may_hold(&list, version(4)));
    }

    #[test]
    fn test_list_answers_keep_proofs_of_three_versions_at_most() {
        let shop = Party::new("bob", "shop", &["paykit_request", "paykit_contacts"]);
        let buyer = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let body = object(json!({
            "attempt_id": "mAFdg5_0tVNjmrgiTUZW4g",
            "payment_app_id": pubky_dispatch_core::enc::app_id(&shop.keys.signing_public()),
            "payment_endpoint_identifier": "btc-lightning-bolt12",
            "list_version": {"generation": 1, "counter": 1},
            "amount": {"asset": "btc", "value": "0.1"},
            "proof": {"rail": "fake", "tx": "t1"},
        }));
        let stored = buyer.message(&shop, "paykit.payment_proof", vec![], body);
        let Body::PaymentProof(proof) = stored.body() else {
            panic!("not a proof");
        };
        let (mut list, mut answers) = arrived();
        answers.arrived = None;
        list.word = Some(version(2));
        for counter in [1, 2, 4, 3, 5] {
            answers.keep_proof(version(counter), proof, &stored);
            answers.drop_proofs(&list);
        }
        let kept = |answers: &Answers| -> Vec<u64> {
            let versions = answers.proofs.iter().map(|kept| kept.version.counter());
            versions.collect()
        };
        assert_eq!(kept(&answers), [2, 4, 5]);
        // Once the newest arrived, the counterparty holds that one.
        assert!(answers.observe(&list, DAY, true).unwrap());
        assert_eq!(kept(&answers), [2, 5]);
    }

    #[test]
    fn test_list_answers_keep_the_newest_version_paid() {
        for (held, other) in [(Some(4), Some(2)), (Some(2), Some(4)), (None, Some(4))] {
            let mut answers = paid_through(held);
            answers.retain_history(paid_through(other));
            assert_eq!(answers.paid_through, Some(version(4)));
            answers.clear_requests();
            assert_eq!(answers.paid_through, Some(version(4)));
        }
        let mut stored = serde_json::to_value(paid_through(None)).unwrap();
        assert!(serde_json::from_value::<Answers>(stored.clone()).is_ok());
        stored.as_object_mut().unwrap().remove("paid_through");
        assert!(serde_json::from_value::<Answers>(stored).is_err());
    }

    #[test]
    fn test_list_answers_bind_each_kept_proof_as_a_kept_message() {
        let shop = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let buyer = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let other = Party::new("carol", "wallet", &["paykit_pay", "paykit_contacts"]);
        let body = |app: &Party, counter: u64, endpoint: &str| {
            object(json!({
                "attempt_id": "mAFdg5_0tVNjmrgiTUZW4g",
                "payment_app_id": pubky_dispatch_core::enc::app_id(&app.keys.signing_public()),
                "payment_endpoint_identifier": endpoint,
                "list_version": {"generation": 1, "counter": counter},
                "amount": {"asset": "btc", "value": "0.1"},
                "proof": {"rail": "fake", "tx": "t1"},
            }))
        };
        let sent = |from: &Party, app: &Party, counter: u64, endpoint: &str| {
            let body = body(app, counter, endpoint);
            from.message(&shop, "paykit.payment_proof", vec![], body)
        };
        let lightning = "btc-lightning-bolt12";
        let good = sent(&buyer, &shop, 5, lightning);
        let Body::PaymentProof(proof) = good.body() else {
            panic!("not a proof");
        };
        let row = |counter: u64, stored: &StoredMessage| {
            let mut row = ListRecipient::restored(buyer.id()).unwrap();
            row.answers.keep_proof(version(counter), proof, stored);
            row
        };
        let keys = state::TestKeyDerivation {
            identity: shop.id(),
            naming: pubky_dispatch_core::ident::NamingKey::from_bytes([7; 32]),
        };
        let binder = state::Binder::with_keys(shop.id(), &shop.cert, &keys);
        let at = key::list_recipient(&buyer.id());
        let reads =
            |bytes: &[u8]| state::restored::<ListRecipient>(at.as_bytes(), bytes, &binder).is_ok();

        // Another version at one endpoint, and another endpoint of one version, count apart.
        let mut held = row(5, &good);
        for (counter, endpoint) in [(4, lightning), (5, "btc-bitcoin-p2wpkh")] {
            let stored = sent(&buyer, &shop, counter, endpoint);
            let Body::PaymentProof(proof) = stored.body() else {
                panic!("not a proof");
            };
            held.answers.keep_proof(version(counter), proof, &stored);
        }
        held.answers.hints = vec![hint(Some(5), 1), hint(Some(4), 2), hint(None, 3)];
        let held = state::encode(&held).unwrap();
        assert!(reads(&held));

        let mut tampered: serde_json::Value = serde_json::from_slice(&held).unwrap();
        let plaintext = &mut tampered["d"]["answers"]["proofs"][0]["message"]["plaintext"];
        let mut bytes = pubky_dispatch_core::enc::unb64(plaintext.as_str().unwrap()).unwrap();
        // The first byte of the signature, after the sender's App ID.
        bytes[16] ^= 1;
        *plaintext = json!(pubky_dispatch_core::enc::b64(&bytes));
        assert!(!reads(&serde_json::to_vec(&tampered).unwrap()));

        let ask = PrivatePaymentListRequest {
            app_id: Some(shop.app_id()),
            held_version: None,
        };
        let kind = Kind::PrivatePaymentListRequest.as_str();
        let another_kind = buyer.message(&shop, kind, vec![], ask.to_body().unwrap());
        let body = body(&shop, 5, lightning);
        let unaccepted = buyer.message_accepted(&shop, "paykit.payment_proof", body, NOW, None);
        let of_message = |message: KeptMessage| {
            let mut changed = row(5, &good);
            changed.answers.proofs[0].message = message;
            changed
        };
        let mut endpoint = row(5, &good);
        endpoint.answers.proofs[0].endpoint = "btc-bitcoin-p2wpkh".into();
        let mut doubled = row(5, &good);
        doubled
            .answers
            .proofs
            .push(doubled.answers.proofs[0].clone());
        let mut twice_named = row(5, &good);
        twice_named.answers.hints = vec![hint(Some(5), 1), hint(Some(5), 2)];
        let accepted: Vec<_> = [
            ("another kind", of_message(KeptMessage::of(&another_kind))),
            (
                "another counterparty",
                row(5, &sent(&other, &shop, 5, lightning)),
            ),
            ("another app", row(5, &sent(&buyer, &other, 5, lightning))),
            ("another version", row(4, &good)),
            ("another endpoint", endpoint),
            ("no acceptance time", row(5, &unaccepted)),
            ("a feed seq", of_message(KeptMessage::taken(&good, 1))),
            (
                "missing history",
                of_message(KeptMessage::of_held_list(&good, true)),
            ),
            ("a doubled proof", doubled),
            ("a doubled request", twice_named),
        ]
        .into_iter()
        .filter(|(_, row)| reads(&state::encode(row).unwrap()))
        .map(|(case, _)| case)
        .collect();
        assert!(accepted.is_empty(), "{accepted:?}");
    }
}
