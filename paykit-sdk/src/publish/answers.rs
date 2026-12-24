//! A publisher's bounded replies to one chosen recipient (Paykit spec 8.4).

use super::{
    counter_unavailable, target, ListRecipient, ListReservation, COLLECTION, DAY, HOUR, SCOPE,
};
use crate::error::{PaykitError, Result};
use crate::receive::{keep_local, local, Fail};
use crate::state::{self, key};
use crate::Paykit;
use paykit_lib::bodies::{PaymentProof, PrivatePaymentListRequest, PRIVATE_LIST_MAX_AGE_MS};
use paykit_lib::records::StoredMessage;
use paykit_lib::{Kind, ListVersion};
use pubky_dispatch_client::app::{
    AppError, Delivery, ReceiveContext, ReceiveReport, Refusal, WontDeliver,
};
use serde::{Deserialize, Serialize};

const DAILY: usize = 4;
const OTHER: usize = 16;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Hint {
    version: Option<ListVersion>,
    id: String,
    hash: [u8; 32],
    at: u64,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RequestsAnswered {
    /// The signed hash of each request the version answers. It names them, not a place in the
    /// feed: a feed starts again after a provider loss (Dispatch spec 12.6).
    requests: Vec<[u8; 32]>,
    named: Vec<ListVersion>,
    last: Option<Hint>,
    requested: bool,
}

impl RequestsAnswered {
    pub(super) fn check(&self) -> Result<()> {
        match &self.last {
            Some(last)
                if self.requests.contains(&last.hash)
                    && last.version.is_none_or(|v| self.named.contains(&v)) =>
            {
                pubky_dispatch_core::json::check_uuid_v4(&last.id)?;
            }
            None if self.requests.is_empty() && self.named.is_empty() && !self.requested => {}
            _ => return Err(PaykitError::corrupt()),
        }
        Ok(())
    }

    fn answers(&self, hint: &Hint) -> bool {
        self.requests.contains(&hint.hash)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    version: ListVersion,
    id: String,
    hash: [u8; 32],
    first: u64,
    expires: u64,
    answered: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LastAnswer {
    request: Hint,
    version: ListVersion,
    id: String,
    hash: [u8; 32],
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Repeat {
    id: String,
    hash: [u8; 32],
    /// Latest accepted repeat of this exact original before its newly owed repeat.
    previous: Option<u64>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Answers {
    hints: Vec<Hint>,
    offers: Vec<Offer>,
    other: Vec<(ListVersion, u64)>,
    daily: Vec<(ListVersion, u64)>,
    last: Option<LastAnswer>,
    last_repeat: Option<u64>,
    repeat: Option<Repeat>,
}

/// A verified permanent counter advanced beyond this installation's per-recipient
/// answer history before it published again. The missing publications could have spent the
/// hourly/daily or named-version bounds. The service read its own version was built on
/// dates that uncertainty.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MissingAnswers {
    through: ListVersion,
    seen: u64,
    possible: usize,
}

impl MissingAnswers {
    pub(super) fn check(&self, current: ListVersion) -> Result<()> {
        if !(1..=DAILY).contains(&self.possible) || self.through >= current {
            return Err(PaykitError::corrupt());
        }
        Ok(())
    }

    pub(super) fn after(
        prior: Option<&ListReservation>,
        generation: u64,
        counter: u64,
        seen: u64,
        accepted: bool,
    ) -> Result<Option<Self>> {
        let inherited = prior.and_then(|issue| issue.missing);
        let known = prior
            .filter(|r| r.generation == generation)
            .map_or(0, |r| r.counter);
        let skipped = counter.saturating_sub(known);
        let uncertain = prior.is_some_and(|r| r.answer.requested && !accepted);
        if skipped == 0 && !uncertain {
            return Ok(inherited);
        }
        let through = if skipped > 0 {
            ListVersion::new(generation, counter)?
        } else {
            let issue = prior.ok_or_else(PaykitError::corrupt)?;
            ListVersion::new(issue.generation, issue.counter)?
        };
        let outstanding = inherited
            .filter(|gap| seen < gap.seen.saturating_add(DAY))
            .map_or(0, |gap| gap.possible);
        let count = skipped.min(DAILY as u64) as usize + usize::from(uncertain);
        Ok(Some(Self {
            through,
            seen,
            possible: DAILY.min(count + outstanding),
        }))
    }

    fn holds(self, hint: &Hint, now: u64) -> bool {
        hint.version.is_some_and(|named| {
            // An offer that already existed can remain tracked until 30 days after
            // expiry. Other arbitrary named pairs are remembered for 30 days.
            let retained = if named <= self.through {
                2 * PRIVATE_LIST_MAX_AGE_MS
            } else {
                PRIVATE_LIST_MAX_AGE_MS
            };
            now < self.seen.saturating_add(retained)
        })
    }
}

pub(super) enum Reply {
    Wait,
    Newer,
    Repeat,
}

impl Answers {
    pub(super) fn issues(&self) -> impl Iterator<Item = (ListVersion, &str, [u8; 32])> {
        self.offers
            .iter()
            .map(|offer| (offer.version, offer.id.as_str(), offer.hash))
            .chain(
                self.last
                    .iter()
                    .map(|answer| (answer.version, answer.id.as_str(), answer.hash)),
            )
    }

    pub(super) fn check(&self) -> Result<()> {
        if self.daily.len() > DAILY
            || self.other.len() > OTHER
            || self
                .offers
                .windows(2)
                .any(|pair| pair[0].version >= pair[1].version)
            || self.hints.len() > self.offers.len().saturating_add(OTHER + 2)
            || self
                .hints
                .iter()
                .map(|hint| hint.version)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != self.hints.len()
        {
            return Err(PaykitError::corrupt());
        }
        for offer in &self.offers {
            pubky_dispatch_core::json::check_uuid_v4(&offer.id)?;
        }
        for hint in &self.hints {
            pubky_dispatch_core::json::check_uuid_v4(&hint.id)?;
        }
        if let Some(repeat) = &self.repeat {
            pubky_dispatch_core::json::check_uuid_v4(&repeat.id)?;
        }
        if let Some(last) = &self.last {
            pubky_dispatch_core::json::check_uuid_v4(&last.request.id)?;
            pubky_dispatch_core::json::check_uuid_v4(&last.id)?;
        }
        Ok(())
    }

    /// Restoring two snapshots preserves distinct answers even when both inbox
    /// acceptances used the same millisecond. A restored request never chooses a recipient.
    pub(super) fn retain_history(&mut self, other: Self) {
        self.hints.clear();
        for offer in other.offers {
            if let Some(known) = self.offers.iter_mut().find(|o| o.version == offer.version) {
                known.expires = known.expires.max(offer.expires);
                known.answered = known.answered.max(offer.answered);
            } else {
                self.offers.push(offer);
            }
        }
        self.offers.sort_by_key(|offer| offer.version);
        for (version, at) in other.other {
            self.remember(version, at);
        }
        for (version, at) in other.daily {
            if let Some(known) = self.daily.iter_mut().find(|(v, _)| *v == version) {
                known.1 = known.1.max(at);
            } else {
                self.daily.push((version, at));
            }
        }
        self.daily.sort_by_key(|(_, at)| *at);
        self.daily.drain(..self.daily.len().saturating_sub(DAILY));
        self.last_repeat = self.last_repeat.max(other.last_repeat);
        if other.last.as_ref().is_some_and(|incoming| {
            self.last
                .as_ref()
                .is_none_or(|held| incoming.version > held.version)
        }) {
            self.last = other.last;
        }
    }

    pub(super) fn has_requests(&self) -> bool {
        !self.hints.is_empty()
    }

    /// Whether a repeat of the list was begun and isn't known to have ended.
    pub(super) fn owes_repeat(&self) -> bool {
        self.repeat.is_some()
    }

    pub(super) fn clear_hints(&mut self) {
        self.hints.clear();
        self.repeat = None;
    }

    fn note(&mut self, hint: Hint, reserved: Option<ListVersion>) {
        self.hints
            .retain(|previous| previous.version != hint.version);
        self.hints.push(hint);
        // Keep all tracked offers, the unsettled original, a request naming none,
        // and the most recent sixteen other versions from this recipient.
        let mut others = 0;
        self.hints.reverse();
        self.hints.retain(|hint| {
            if hint.version.is_none()
                || hint.version == reserved
                || self
                    .offers
                    .iter()
                    .any(|offer| Some(offer.version) == hint.version)
            {
                return true;
            }
            others += 1;
            others <= OTHER
        });
        self.hints.reverse();
    }

    fn remember(&mut self, version: ListVersion, at: u64) {
        if let Some(offer) = self
            .offers
            .iter_mut()
            .find(|offer| offer.version == version)
        {
            offer.answered = Some(offer.answered.map_or(at, |held| held.max(at)));
        } else {
            let mut latest = at;
            self.other.retain(|(v, held)| {
                if *v == version {
                    latest = latest.max(*held);
                }
                *v != version
            });
            self.other.push((version, latest));
            self.other.sort_by_key(|(_, at)| *at);
            if self.other.len() > OTHER {
                self.other.remove(0);
            }
        }
    }

    fn prune(&mut self, now: u64) {
        self.daily.retain(|(_, at)| now < at.saturating_add(DAY));
        self.other
            .retain(|(_, at)| now < at.saturating_add(PRIVATE_LIST_MAX_AGE_MS));
        // The newest that arrived stays, however old: the version after it asks for it
        // ([`Answers::arrived_before`]).
        let newest = self.offers.last().map(|offer| offer.version);
        let expired = self
            .offers
            .extract_if(.., |offer| {
                Some(offer.version) != newest
                    && now >= offer.expires.saturating_add(PRIVATE_LIST_MAX_AGE_MS)
            })
            .filter_map(|o| Some((o.version, o.answered?)))
            .collect::<Vec<_>>();
        for (version, at) in expired {
            if now < at.saturating_add(PRIVATE_LIST_MAX_AGE_MS) {
                self.remember(version, at);
            }
        }
    }

    pub(super) fn first(&self, issue: &ListReservation) -> Option<u64> {
        self.offers
            .last()
            .filter(|offer| {
                offer.version.generation() == issue.generation
                    && offer.version.counter() == issue.counter
                    && offer.id == issue.id
                    && offer.hash == issue.hash
            })
            .map(|offer| offer.first)
    }

    /// Whether the version before `version` arrived, or there was none in its generation.
    pub(super) fn arrived_before(&self, version: ListVersion) -> bool {
        version.counter() == 1
            || self.offers.last().is_some_and(|offer| {
                offer.version.generation() == version.generation()
                    && offer.version.counter() == version.counter() - 1
            })
    }

    pub(super) fn observe(
        &mut self,
        issue: &ListReservation,
        first: u64,
        same_choice: bool,
    ) -> Result<bool> {
        let version = ListVersion::new(issue.generation, issue.counter)?;
        if self.offers.last().is_some_and(|o| o.version >= version) {
            return Ok(false);
        }
        self.prune(first);
        self.repeat = None;
        if issue.answer.requested {
            self.daily.push((version, first));
            // The host may set a list past the bound: the latest ones decide it.
            self.daily.sort_by_key(|(_, at)| *at);
            self.daily.drain(..self.daily.len().saturating_sub(DAILY));
        }
        if let Some(request) = &issue.answer.last {
            self.last = Some(LastAnswer {
                request: request.clone(),
                version,
                id: issue.id.clone(),
                hash: issue.hash,
            });
        }
        for &named in &issue.answer.named {
            self.remember(named, first);
        }
        if same_choice {
            self.hints.retain(|hint| !issue.answer.answers(hint));
        }
        let mut answered = None;
        self.other.retain(|(named, at)| {
            if *named == version {
                answered = Some(*at);
            }
            *named != version
        });
        self.offers.push(Offer {
            version,
            id: issue.id.clone(),
            hash: issue.hash,
            first,
            expires: issue.expires,
            answered,
        });
        Ok(true)
    }

    fn needs_newer(&self, hint: &Hint, newest: ListVersion) -> bool {
        let Some(version) = hint.version else {
            return true;
        };
        if self.other.iter().any(|(named, _)| *named == version) {
            return false;
        }
        self.offers
            .iter()
            .find(|offer| offer.version == version)
            .is_none_or(|offer| {
                let expires = offer
                    .expires
                    .min(offer.first.saturating_add(PRIVATE_LIST_MAX_AGE_MS));
                offer.answered.is_none() && (version == newest || hint.at >= expires)
            })
    }

    /// What the requests held are owed. `newer` is false for a list whose newer version only
    /// the host's change signs: a request that needs one then waits for it, and hides no
    /// repeat owed to another.
    pub(super) fn decision(
        &mut self,
        now: u64,
        newest: ListVersion,
        missing: Option<MissingAnswers>,
        newer: bool,
    ) -> Reply {
        self.prune(now);
        let capacity = newer && self.has_capacity(now, missing);
        let mut repeat = self.repeat.is_some();
        for hint in &self.hints {
            if !self.needs_newer(hint, newest) {
                repeat = true;
            } else if capacity && !missing.is_some_and(|gap| gap.holds(hint, now)) {
                return Reply::Newer;
            }
        }
        if repeat {
            Reply::Repeat
        } else {
            Reply::Wait
        }
    }

    /// Whether the daily bound on newer versions in answer to a recipient lets another go.
    fn has_capacity(&self, now: u64, missing: Option<MissingAnswers>) -> bool {
        let unknown = missing
            .filter(|gap| now < gap.seen.saturating_add(DAY))
            .map_or(0, |gap| gap.possible);
        self.daily.len() + unknown < DAILY
    }

    /// The requests held that `issue`, of version `newest`, answers neither as it was signed
    /// nor sent again.
    fn unanswered<'a>(
        &'a self,
        issue: &'a ListReservation,
        newest: ListVersion,
    ) -> impl Iterator<Item = &'a Hint> {
        self.hints
            .iter()
            .filter(move |hint| !issue.answer.answers(hint) && self.needs_newer(hint, newest))
    }

    /// Whether the counterparty asked for or paid from its list since `issue` was signed, and
    /// only a newer one answers it.
    pub(super) fn asked_since(&self, issue: &ListReservation) -> Result<bool> {
        let newest = ListVersion::new(issue.generation, issue.counter)?;
        Ok(self.unanswered(issue, newest).next().is_some())
    }

    /// Whether the counterparty is owed a version newer than `issue`, of version `newest`,
    /// within the bounds on answers: `Some(true)` when it named `issue` itself as used. No
    /// version that may be missing here can have answered for that one, which this copy signed
    /// after them, so only the daily bound holds it.
    pub(super) fn owes_newer(
        &mut self,
        now: u64,
        issue: &ListReservation,
        newest: ListVersion,
        missing: Option<MissingAnswers>,
    ) -> Option<bool> {
        self.prune(now);
        if !self.has_capacity(now, missing) {
            return None;
        }
        self.unanswered(issue, newest)
            .filter_map(|hint| {
                let used = hint.version == Some(newest);
                (used || !missing.is_some_and(|gap| gap.holds(hint, now))).then_some(used)
            })
            .max()
    }

    /// Whether sending `newest` again answers a request held.
    pub(super) fn repeats(&self, newest: ListVersion) -> bool {
        self.repeat.is_some()
            || self
                .hints
                .iter()
                .any(|hint| !self.needs_newer(hint, newest))
    }

    /// A repeat satisfies live older or already answered hints while an independent
    /// request for a newer issue may still be waiting for daily capacity.
    pub(super) fn take_repeat_hints(&mut self, newest: ListVersion) -> bool {
        let mut repeating = false;
        for hint in std::mem::take(&mut self.hints) {
            if self.needs_newer(&hint, newest) {
                self.hints.push(hint);
            } else {
                repeating = true;
            }
        }
        repeating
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
        let version = ListVersion::new(issue.generation, issue.counter)?;
        let repeating = self.take_repeat_hints(version);
        let last = self
            .last_repeat
            .max(last_repeat)
            .max(issue.missing.map(|gap| gap.seen));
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

    pub(super) fn answer(&self, requested: bool) -> RequestsAnswered {
        RequestsAnswered {
            requests: self.hints.iter().map(|h| h.hash).collect(),
            last: self.hints.last().cloned(),
            named: self.hints.iter().filter_map(|h| h.version).collect(),
            requested,
        }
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
/// outcome"), whether or not the payment is credited. One that names a single-use endpoint of
/// the current list is owed a newer list as a request naming that version is, under the same
/// bounds (Paykit spec 8.4, "Answering a list request"), so it is held as one.
pub(crate) fn note_proof(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    proof: &PaymentProof,
) -> std::result::Result<(), Fail> {
    if proof.list_version.is_none()
        || proof.payment_app_id != cx.app_id()
        || !cx.cert().holds_scope(SCOPE)
    {
        return Ok(());
    }
    let sender = stored.sender();
    let at = key::list_recipient(&sender);
    let Some(mut recipient) = state::cx_get::<ListRecipient>(cx, &at)? else {
        return Ok(());
    };
    let held = state::cx_get::<ListReservation>(cx, &key::list_reservation(&sender))?;
    if take_proof(&mut recipient, held, stored, proof)? {
        keep_local(cx, local(&at, &recipient)?);
    }
    Ok(())
}

/// What `proof`, of a payment to this app and sent as `stored`, says of the list `held`
/// ([`note_proof`]). Whether `recipient` changed.
fn take_proof(
    recipient: &mut ListRecipient,
    held: Option<ListReservation>,
    stored: &StoredMessage,
    proof: &PaymentProof,
) -> std::result::Result<bool, Fail> {
    let Some(version) = proof.list_version else {
        return Ok(false);
    };
    // Only a nonempty list can be paid from: a proof naming a withdrawal's version shows
    // nothing, since counters are sequential and a payer holding one version can name the
    // next without having it. Nor can one the counterparty never got be paid from.
    let held = held.filter(|issue| {
        issue.revision.is_some() && issue.delivery != super::FirstDelivery::Undelivered
    });
    let changed = observe_version(recipient, held.as_ref(), Some(version), stored)?;
    let current = held.is_some_and(|issue| {
        issue.choice == recipient.choice
            && issue.revision == recipient.revision()
            && ListVersion::new(issue.generation, issue.counter).ok() == Some(version)
    });
    // Paying a reusable endpoint of the list uses nothing up.
    let used = recipient
        .endpoints
        .get(proof.payment_endpoint_identifier.as_str())
        .is_some_and(|endpoint| endpoint.single_use);
    if !current || !used {
        return Ok(changed);
    }
    recipient.answers.note(
        Hint {
            version: Some(version),
            id: stored.message().msg_id.clone(),
            hash: stored.hash(),
            at: stored.accepted_at().ok_or_else(Fail::corrupt)?,
        },
        Some(version),
    );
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
        .map(|r| ListVersion::new(r.generation, r.counter))
        .transpose()?;
    let accepted = stored.accepted_at().ok_or_else(Fail::corrupt)?;
    recipient.answers.note(
        Hint {
            version: request.held_version,
            id: stored.message().msg_id.clone(),
            hash: stored.hash(),
            at: accepted,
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
        let paykit_lib::Body::PaymentProof(proof) = stored.body() else {
            return Ok(());
        };
        if proof.list_version.is_none()
            || proof.payment_app_id != self.app_id()
            || !self.holds(SCOPE)
        {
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
        if take_proof(&mut recipient, held, stored, proof).map_err(|_| PaykitError::corrupt())? {
            self.local_put(&at, &recipient).await?;
        }
        Ok(())
    }

    /// Drop the requests held from `recipient`: another copy of the app replaced or withdrew
    /// its list since, so they are that copy's to answer ([`Paykit::repeated_base`]).
    pub(super) async fn leave_requests(&mut self, recipient: &mut ListRecipient) -> Result<()> {
        recipient.answers.clear_hints();
        self.local_put(&key::list_recipient(&recipient.recipient), recipient)
            .await
    }

    /// A restore can cross a provider generation. A new counter starts at one, while
    /// the recipient's answer limits still cover the previous generation's sends.
    pub(super) async fn earlier_list_answers(
        &self,
        recipient: &ListRecipient,
        current: Option<MissingAnswers>,
        now: u64,
    ) -> Result<Option<MissingAnswers>> {
        let Some((generation, restored)) = recipient.restored_generation else {
            return Ok(current);
        };
        if now >= restored.saturating_add(2 * PRIVATE_LIST_MAX_AGE_MS) {
            return Ok(current);
        }
        let mut possible = 0usize;
        let mut through = None;
        if self
            .local_get::<bool>(key::LIST_DISCOVERY)
            .await?
            .unwrap_or(false)
        {
            // The still incomplete inventory can contain an earlier key for this recipient.
            possible = DAILY;
            through = Some(ListVersion::new(
                generation - 1,
                pubky_dispatch_core::json::MAX_INT,
            )?);
        } else {
            for record in self.app.records_of(COLLECTION).await? {
                let Some(past) = record
                    .policy
                    .permanent
                    .as_ref()
                    .and_then(|p| p.generation)
                    .filter(|past| *past < generation)
                else {
                    continue;
                };
                let expected = target(&self.app_id(), &recipient.recipient, past);
                if self.app.record_key(&expected)? != record.key {
                    continue;
                }
                let known = recipient
                    .answers
                    .offers
                    .iter()
                    .filter(|offer| offer.version.generation() == past)
                    .map(|offer| offer.version.counter())
                    .max()
                    .unwrap_or(0);
                let counter = match self.publication_at(&record).await {
                    Ok(issue) => issue.counter,
                    Err(error) if crate::hold::local_failure(&error) => return Err(error),
                    Err(_) => pubky_dispatch_core::json::MAX_INT,
                };
                if counter > known {
                    through = through.max(Some(ListVersion::new(past, counter)?));
                    possible = DAILY.min(possible + (counter - known).min(DAILY as u64) as usize);
                }
            }
        }
        let Some(through) = through else {
            return Ok(current);
        };
        let earlier = if now < restored.saturating_add(DAY) {
            possible
        } else {
            0
        };
        let recent = current
            .filter(|gap| now < gap.seen.saturating_add(DAY))
            .map_or(0, |gap| gap.possible);
        Ok(Some(MissingAnswers {
            through: current.map_or(through, |gap| through.max(gap.through)),
            seen: current.map_or(restored, |gap| restored.max(gap.seen)),
            possible: DAILY.min(recent + earlier),
        }))
    }

    /// A reservation enters the outbox on application. Only the recipient's verified
    /// inbox acceptance makes it a version sent, including after the native sent copy ages out.
    pub(super) async fn observe_list_acceptance(
        &mut self,
        recipient: &mut ListRecipient,
        issue: &ListReservation,
    ) -> Result<Option<u64>> {
        if let Some(first) = recipient.answers.first(issue) {
            return Ok(Some(first));
        }
        if !matches!(
            self.app.delivery(&issue.id).await?,
            Some(Delivery::Accepted { .. })
        ) {
            return Ok(None);
        }
        let accepted = self
            .app
            .sent_to(&recipient.recipient, 0, u64::MAX)
            .await?
            .into_iter()
            .find(|sent| sent.msg_id == issue.id && sent.plaintext.hash() == issue.hash)
            .and_then(|sent| sent.accepted_at_ms);
        if let Some(first) = accepted {
            if recipient
                .answers
                .observe(issue, first, issue.choice == recipient.choice)?
            {
                self.local_put(&key::list_recipient(&recipient.recipient), recipient)
                    .await?;
            }
        }
        Ok(accepted)
    }

    /// Send `issue` again for the requests it answers, while it is still the newest version
    /// the app reserved for this recipient. Once another copy of the app reserved a newer
    /// one, the requests are left to that copy.
    pub(super) async fn repeat_list(
        &mut self,
        recipient: &mut ListRecipient,
        issue: &ListReservation,
        report: Option<&ReceiveReport>,
    ) -> Result<()> {
        self.refuse_while_sends_held(&recipient.recipient).await?;
        match self.app.delivery(&issue.id).await? {
            Some(Delivery::Accepted { .. }) => {}
            Some(_) => return Ok(()),
            // The client dropped its copy of the accepted list, so nothing sends it again: no
            // repeat is owed any more, neither one begun nor one a request held asks for.
            None => {
                let version = ListVersion::new(issue.generation, issue.counter)?;
                recipient.answers.repeat = None;
                recipient.answers.take_repeat_hints(version);
                return self
                    .local_put(&key::list_recipient(&recipient.recipient), recipient)
                    .await;
            }
        }
        self.own_identity_confirmed(false).await??;
        let generation = self.app.own_identity().generation();
        if self
            .repeated_base(issue, generation, report)
            .await?
            .is_none()
        {
            return self.leave_requests(recipient).await;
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
            return Ok(());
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
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Hold a list request that names no version.
    pub(in crate::publish) fn ask(answers: &mut Answers) {
        let mut request = hint(1, 7);
        request.version = None;
        answers.note(request, None);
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

    fn hint(counter: u64, message: u8) -> Hint {
        Hint {
            version: Some(version(counter)),
            id: format!("00000000-0000-4000-8000-{message:012x}"),
            hash: [message; 32],
            at: DAY,
        }
    }

    #[test]
    fn test_list_answers_remember_tracked_versions_and_sixteen_others() {
        let mut answers = Answers::default();
        let original = hint(1, 1);
        answers.offers.push(Offer {
            version: version(1),
            id: original.id.clone(),
            hash: original.hash,
            first: 0,
            expires: DAY,
            answered: None,
        });
        for named in 1..=18 {
            answers.remember(version(named), DAY + named);
        }
        assert_eq!(answers.other.len(), 16);
        let newest = version(19);
        for (named, repeats) in [(1, true), (2, false), (3, true), (18, true), (19, false)] {
            answers.clear_hints();
            answers.note(hint(named, 20), Some(newest));
            assert_eq!(
                matches!(answers.decision(2 * DAY, newest, None, true), Reply::Repeat),
                repeats
            );
        }
        // An untracked name ages out 30 days after its answer. The earlier
        // tracked issue stays remembered for the rest of its retention.
        answers.clear_hints();
        answers.note(hint(18, 21), None);
        assert!(matches!(
            answers.decision(DAY + 18 + PRIVATE_LIST_MAX_AGE_MS, newest, None, true),
            Reply::Newer
        ));
    }

    #[test]
    fn test_list_answers_bound_the_day_by_the_latest_acceptances() {
        let mut answers = Answers::default();
        answers.note(hint(1, 1), None);
        let mut issue = crate::publish::withdrawal::tests::issue(super::super::Payable::Until(0));
        issue.answer = answers.answer(true);
        // An acceptance dated before the ones held goes first, though it came last.
        answers.daily = (1..=4).map(|n| (version(n), DAY + n)).collect();
        assert!(answers.observe(&issue, DAY, true).unwrap());
        assert_eq!(
            answers.daily,
            (1..=4).map(|n| (version(n), DAY + n)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_list_answers_keep_equal_time_charges_and_the_unobserved_counter_gap() {
        let mut answers = Answers::default();
        let mut other = Answers::default();
        answers.daily.push((version(1), DAY));
        other.daily.push((version(2), DAY));
        answers.retain_history(other);
        assert_eq!(answers.daily.len(), 2);
        let gap = MissingAnswers::after(None, 1, 2, DAY, false).unwrap();
        let mut request = hint(3, 4);
        request.version = None;
        answers.note(request, None);
        assert!(matches!(
            answers.decision(DAY - 1, version(3), gap, true),
            Reply::Wait
        ));
        assert!(matches!(
            answers.decision(2 * DAY - 1, version(3), gap, true),
            Reply::Wait
        ));
        assert!(matches!(
            answers.decision(2 * DAY, version(3), gap, true),
            Reply::Newer
        ));
        answers.clear_hints();
        answers.note(hint(2, 5), None);
        assert!(matches!(
            answers.decision(2 * DAY, version(3), gap, true),
            Reply::Wait
        ));
        assert!(matches!(
            answers.decision(DAY + 2 * PRIVATE_LIST_MAX_AGE_MS, version(3), gap, true),
            Reply::Newer
        ));
    }
}
