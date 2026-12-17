//! The limit on requests not yet accepted (Paykit spec 8.1, "Requests not yet accepted"): a
//! payer app creates a `payer_activity` request record only while it holds fewer than
//! [`PER_SENDER`] counted requests of the sender and fewer than [`IN_ALL`] of all senders
//! together. A request past either count is processed with no effect, and the host is told
//! once per sender ([`crate::NoticeKind::RequestsNotRecorded`]).
//!
//! The counts are derived from the request records the app holds, never kept as a counter of
//! their own: every readable `payer_activity` write the client takes, a listing's, another own
//! app's or this app's own, is observed ([`observe`]), and each request record that counts is
//! indexed by the window of [`WINDOW_MS`] its request's inbox acceptance falls in
//! (`oc/<window>/<record key>`). A judgement at an acceptance time reads only the windows it
//! can count, so a wallet's other records are never scanned. A restore keeps none of it: its
//! listing, which comes before any request is judged (Paykit spec 8.1, "Records not listed
//! yet"), observes every record again. The Allowances under which the user is the Allower are
//! indexed the same way (`oa/<record key>`), read only once a count is reached.
//!
//! The rule itself is [`judge`]; the receive step ([`step_admits`]) and a stored entry's later
//! write ([`Paykit::admits_stored_request`]) gather what it reads from their own context.

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::bodies::ProposerRole;
use paykit_lib::derive::natural_key;
use paykit_lib::records::{ActivityRecord, ActivitySide, AllowanceRecord, StoredMessage};
use paykit_lib::{Body, Collection};
use pubky_dispatch_client::app::{
    LocalWrite, ReceiveContext, RecordContent, RecordObservation, StoreFailure,
};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::ops::Condition;
use serde::{Deserialize, Serialize};

use crate::activity::ActivityTarget;
use crate::notices::KeptNotice;
use crate::paykit::Paykit;
use crate::protocol::{store_failure, view_failure};
use crate::receive::{keep_local, Fail};
use crate::records::KeptMessage;
use crate::state::{self, key, OwnBlockMark};

/// The counted requests of one sender identity at which a payer app records no more of its
/// requests (Paykit spec 8.1).
pub const MAX_OPEN_REQUESTS_PER_SENDER: usize = 128;

/// The counted requests of all senders together, blocked senders and the Allowees of the
/// user's Allowances in force left out, at which a payer app records no more requests of
/// any other sender (Paykit spec 8.1).
pub const MAX_OPEN_REQUESTS: usize = 512;

const PER_SENDER: usize = MAX_OPEN_REQUESTS_PER_SENDER;
const IN_ALL: usize = MAX_OPEN_REQUESTS;

/// A request record counts while its request's acceptance isn't this long or more before the
/// incoming request's (Paykit spec 8.1); also the span of one window of the index.
pub(crate) const WINDOW_MS: u64 = crate::KEPT_MESSAGE_MS;

/// The senders a notice of the count of all senders names, those holding the most.
const MOST_NAMED: usize = 8;

/// The Billing Periods of a recurring request whose claims are read for an attempt: the
/// latest up to the request's judgement.
const PERIODS_READ: i64 = 16;

/// Which count a request left out reached (Paykit spec 8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RequestCount {
    /// The sender's own: [`MAX_OPEN_REQUESTS_PER_SENDER`].
    Sender,
    /// That of all senders together: [`MAX_OPEN_REQUESTS`].
    AllSenders,
}

/// A request record that counts, as the index keeps it (`oc/<window>/<record key>`): its
/// sender and its request's acceptance at the inbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Counted {
    #[serde(with = "serde_b64")]
    pub(crate) sender: [u8; 32],
    pub(crate) accepted_at_ms: u64,
}

/// An Allowance under which the user is the Allower, as the index keeps it (`oa/<record
/// key>`): its Allowee, whether its record holds its acceptance with no end, rejection or
/// conflict, and its terms' window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AllowerOf {
    #[serde(with = "serde_b64")]
    pub(crate) allowee: [u8; 32],
    pub(crate) accepted: bool,
    pub(crate) active_from_ms: Option<u64>,
    pub(crate) expires_at_ms: Option<u64>,
}

impl AllowerOf {
    fn in_force_at(&self, at: u64) -> bool {
        self.accepted
            && self.active_from_ms.is_none_or(|from| from <= at)
            && self.expires_at_ms.is_none_or(|end| at < end)
    }
}

/// The window of the index an acceptance time falls in.
pub(crate) fn window_of(accepted_at_ms: u64) -> u64 {
    accepted_at_ms / WINDOW_MS
}

/// The windows a judgement at `at` reads: from the one holding the earliest time that still
/// counts to the one after the later of `at` and the service time the app verified, since a
/// request accepted later than the incoming one counts too.
fn windows(at: u64, service: Option<u64>) -> std::ops::RangeInclusive<u64> {
    let low = window_of(at.saturating_sub(WINDOW_MS));
    let high = window_of(at.max(service.unwrap_or(at))).saturating_add(1);
    low..=high
}

/// What a request record counts as: `Some` while it holds a request with its acceptance time,
/// no proof, and no acceptance but one under an Allowance (`allowance_id`). A rejection, a
/// cancellation, a receipt, the request's expiry and a `manual_only` mark leave it counted
/// (Paykit spec 8.1).
pub(crate) fn counted(record: &ActivityRecord) -> Option<Counted> {
    let request = record.request.as_ref()?;
    if record.request_hash.is_some() || record.proof.is_some() {
        return None;
    }
    let accepted_by_user = record.response.as_ref().is_some_and(|response| {
        matches!(response.body(), Body::PaymentRequestAcceptance(_))
            && record.allowance_id.is_none()
    });
    if accepted_by_user {
        return None;
    }
    Some(Counted {
        sender: record.counterparty,
        accepted_at_ms: request.accepted_at()?,
    })
}

/// The counted requests of a judgement at `at`, by sender, leaving out the record being
/// opened, `opening`.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    by_sender: BTreeMap<[u8; 32], usize>,
}

impl Counts {
    pub(crate) fn of(entries: &[([u8; 32], Counted)], at: u64, opening: &[u8; 32]) -> Self {
        let floor = at.saturating_sub(WINDOW_MS);
        let mut by_sender = BTreeMap::<[u8; 32], usize>::new();
        for (record, entry) in entries {
            if record != opening && entry.accepted_at_ms > floor {
                *by_sender.entry(entry.sender).or_default() += 1;
            }
        }
        Self { by_sender }
    }

    fn of_sender(&self, sender: &[u8; 32]) -> usize {
        self.by_sender.get(sender).copied().unwrap_or(0)
    }

    fn in_all(&self, left_out: &BTreeSet<[u8; 32]>) -> usize {
        self.by_sender
            .iter()
            .filter(|(sender, _)| !left_out.contains(*sender))
            .map(|(_, n)| n)
            .sum()
    }

    /// The senders counted in the count of all senders, those leaving none out.
    fn senders(&self) -> impl Iterator<Item = &[u8; 32]> {
        self.by_sender.keys()
    }

    /// The senders holding the most counted requests, at most [`MOST_NAMED`], most first.
    fn most(&self, left_out: &BTreeSet<[u8; 32]>) -> Vec<[u8; 32]> {
        let mut senders: Vec<_> = self
            .by_sender
            .iter()
            .filter(|(sender, _)| !left_out.contains(*sender))
            .collect();
        senders.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        senders
            .into_iter()
            .take(MOST_NAMED)
            .map(|(sender, _)| *sender)
            .collect()
    }
}

/// The rule (Paykit spec 8.1): the count a new request of `sender` reaches, `None` while it
/// may be recorded. `left_out` holds the senders the count of all senders leaves out: those
/// blocked and the Allowees of the user's Allowances in force; an Allowee in force is bound
/// by its own count alone.
pub(crate) fn judge(
    counts: &Counts,
    sender: &[u8; 32],
    left_out: &BTreeSet<[u8; 32]>,
    allowee: bool,
) -> Option<RequestCount> {
    if counts.of_sender(sender) >= PER_SENDER {
        Some(RequestCount::Sender)
    } else if !allowee && counts.in_all(left_out) >= IN_ALL {
        Some(RequestCount::AllSenders)
    } else {
        None
    }
}

/// What the app keeps once a request is left out and it hasn't told the host of this sender
/// since it last recorded one of its requests: the notice, and the mark that it told
/// (`on/<sender>`), which recording one of its requests clears.
fn left_out_writes(
    sender: &[u8; 32],
    reached: RequestCount,
    most: &[[u8; 32]],
    at: u64,
) -> Result<Vec<LocalWrite>, crate::PaykitError> {
    let notice = KeptNotice::requests_not_recorded(*sender, reached, most, at);
    Ok(vec![
        state::local_put(&key::requests_not_recorded(sender), &notice)?,
        state::local_put(&key::requests_told(sender), &true)?,
    ])
}

/// The index write of the request record at `record`, which the app opens, holding `stored`:
/// so a later request of the same read counts it, and the sender's notice may be told again.
fn recorded_writes(
    stored: &StoredMessage,
    record: &[u8; 32],
) -> Result<Vec<LocalWrite>, crate::PaykitError> {
    let sender = stored.sender();
    let mut writes = vec![LocalWrite::Delete {
        key: key::requests_told(&sender).into_bytes(),
    }];
    if let Some(at) = stored.accepted_at() {
        let entry = Counted {
            sender,
            accepted_at_ms: at,
        };
        writes.push(state::local_put(
            &key::open_request(window_of(at), record),
            &entry,
        )?);
    }
    Ok(writes)
}

/// The obligations whose claims show an attempt on the request `stored`: its own for a
/// one-time request, or those of its latest Billing Periods up to `until`.
fn obligations(
    stored: &StoredMessage,
    until: u64,
    obligation: impl Fn(u64) -> [u8; 32],
) -> Vec<[u8; 32]> {
    let Body::PaymentRequest(request) = stored.body() else {
        return Vec::new();
    };
    let Some(recurrence) = &request.recurrence else {
        return vec![obligation(0)];
    };
    let Ok(first) = recurrence.first() else {
        return Vec::new();
    };
    let last = match recurrence.lookup(until) {
        Ok(Some(period)) => period.index,
        _ => match recurrence.last() {
            Ok(Some(last)) if until >= last.starts_at => last.index,
            _ => first.index,
        },
    };
    let from = last.saturating_sub(PERIODS_READ - 1).max(first.index);
    (from..=last)
        .filter_map(|k| recurrence.rule().period(k).ok())
        .map(|period| obligation(period.starts_at / 1000))
        .collect()
}

fn claim_shows_attempt(condition: &Condition) -> bool {
    matches!(condition, Condition::ClaimStep { step, .. } if *step > 0)
}

/// Whether this app's own state shows the request `hash` of `payee` accepted by its user or
/// attempted: a journal entry of it or of one of its Billing Periods, a subscription
/// acceptance held in the outbox, or one the user confirmed to a blocked payee.
fn own_state_shows(
    journal: &[state::StoredEntry],
    queued: &[crate::send_holds::QueuedStop],
    exemptions: &[crate::send_holds::SendExemption],
    payee: &[u8; 32],
    hash: &[u8; 32],
) -> bool {
    journal.iter().any(|entry| entry.names_request(payee, hash))
        || queued.iter().any(|q| {
            q.held == crate::send_holds::HeldKind::SubscriptionAcceptance
                && q.to == *payee
                && q.request_hash == Some(*hash)
        })
        || exemptions.iter().any(|e| {
            matches!(
                &e.reason,
                crate::send_holds::ExemptionReason::ConfirmedWhileBlocked { payee: p, request_hash }
                    if p == payee && request_hash == hash
            )
        })
}

// ---------------------------------------------------------------------------------------
// The index

/// The index changes a write in `payer_activity` or `allowances` makes: a request record is
/// indexed while it counts, and an Allowance under which the user is the Allower with its
/// state. A delete removes what the value it replaced indexed. A value that doesn't read, or
/// isn't bound to its key, indexes nothing.
pub(crate) fn observe(
    observation: &RecordObservation<'_>,
    cx: &ReceiveContext<'_>,
) -> Result<Vec<LocalWrite>, StoreFailure> {
    let record = observation.record;
    let previous = observation
        .previous
        .and_then(|previous| previous.content.value());
    if record.collection == Collection::PayerActivity.name()
        && record.policy == Collection::PayerActivity.fixed_policy()
    {
        let mut writes = Vec::new();
        let now = match record.content.value() {
            Some(value) => request_entry(cx, value, &record.key)?,
            None => None,
        };
        // A replaced value indexed in another window, or a delete, leaves the old entry.
        if let Some(Some((old, _))) = previous
            .map(|v| request_entry(cx, v, &record.key))
            .transpose()?
        {
            if now.as_ref().is_none_or(|(key, _)| *key != old) {
                writes.push(LocalWrite::Delete {
                    key: old.into_bytes(),
                });
            }
        }
        if let Some((key, entry)) = now {
            writes.push(match entry {
                Some(entry) => state::local_put(&key, &entry).map_err(view_failure)?,
                None => LocalWrite::Delete {
                    key: key.into_bytes(),
                },
            });
        }
        return Ok(writes);
    }
    if record.collection == Collection::Allowances.name()
        && record.policy == Collection::Allowances.fixed_policy()
    {
        let key = key::allower_of(&record.key);
        if record.content == RecordContent::Deleted {
            return Ok(vec![LocalWrite::Delete {
                key: key.into_bytes(),
            }]);
        }
        let Some(value) = record.content.value() else {
            return Ok(Vec::new());
        };
        let Some(entry) = allower_entry(cx, value, &record.key)? else {
            return Ok(Vec::new());
        };
        return Ok(vec![state::local_put(&key, &entry).map_err(view_failure)?]);
    }
    Ok(Vec::new())
}

/// The index key of the request record `record`, holding `value`, and its entry while it
/// counts: `None` for a value that isn't a request record bound to that key, or whose
/// request has no acceptance time, which never counts.
fn request_entry(
    cx: &ReceiveContext<'_>,
    value: &[u8],
    record: &[u8; 32],
) -> Result<Option<(String, Option<Counted>)>, StoreFailure> {
    let Ok(activity) = ActivityRecord::read(value, &cx.identity(), ActivitySide::Payer) else {
        return Ok(None);
    };
    let Some(request) = activity.request.as_ref() else {
        return Ok(None);
    };
    let target = ActivityTarget::payer(natural_key::request_record(
        &activity.counterparty,
        &request.hash(),
    ));
    if cx
        .record_key(&target.record_target())
        .map_err(store_failure)?
        != *record
    {
        return Ok(None);
    }
    let Some(at) = request.accepted_at() else {
        return Ok(None);
    };
    Ok(Some((
        key::open_request(window_of(at), record),
        counted(&activity),
    )))
}

/// The index entry of the Allowance at `record`, holding `value`, when the user is its
/// Allower.
fn allower_entry(
    cx: &ReceiveContext<'_>,
    value: &[u8],
    record: &[u8; 32],
) -> Result<Option<AllowerOf>, StoreFailure> {
    let own = cx.identity();
    let Ok(allowance) = AllowanceRecord::read(value, &own) else {
        return Ok(None);
    };
    let target =
        crate::allowances::allowance_target(&allowance.counterparty, &allowance.allowance_id);
    if cx.record_key(&target).map_err(store_failure)? != *record {
        return Ok(None);
    }
    let Body::AllowanceProposal(proposal) = allowance.proposal.body() else {
        return Ok(None);
    };
    let proposed_here = allowance.proposal.sender() == own;
    let allower = matches!(
        (proposal.proposer_role, proposed_here),
        (ProposerRole::Allower, true) | (ProposerRole::Allowee, false)
    );
    if !allower {
        return Ok(None);
    }
    Ok(Some(AllowerOf {
        allowee: allowance.counterparty,
        accepted: crate::allowances::accepted_unstopped(&allowance),
        active_from_ms: proposal.terms.active_from.as_ref().map(|t| t.ms()),
        expires_at_ms: proposal.terms.expires_at.as_ref().map(|t| t.ms()),
    }))
}

// ---------------------------------------------------------------------------------------
// The receive step

/// Whether the receive step may open the request record `record` for `stored`, a request
/// the spam rule admitted (Paykit spec 8.1, "When it is judged"). Past either count it keeps
/// the notice, once, and returns `false`: the request is processed with no effect, its pair
/// kept. When it returns `true` the caller opens the record and calls [`step_recorded`].
pub(crate) fn step_admits(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    record: &[u8; 32],
) -> Result<bool, Fail> {
    let at = stored.accepted_at().ok_or_else(Fail::corrupt)?;
    let sender = stored.sender();
    let mut entries = Vec::new();
    for window in windows(at, cx.highest_service_time()) {
        for (name, entry) in state::cx_scan::<Counted>(cx, &key::open_requests_in(window))? {
            entries.push((record_of(&name)?, entry));
        }
    }
    let counts = Counts::of(&entries, at, record);
    let mut left_out = BTreeSet::new();
    if judge(&counts, &sender, &left_out, false).is_none() {
        return Ok(true);
    }
    // A count is reached, leaving no sender out: the blocked senders, the Allowees of the
    // Allowances in force, and what shows the request accepted or attempted, decide.
    for counted in counts.senders() {
        let blocked = cx.sender_disposition(counted)?.blocked
            || state::cx_get::<OwnBlockMark>(cx, &key::own_block(counted))?
                .is_some_and(|mark| mark.blocked());
        if blocked {
            left_out.insert(*counted);
        }
    }
    for (name, allower) in state::cx_scan::<AllowerOf>(cx, key::ALLOWERS)? {
        let allowance = record_of(&name)?;
        if allower.in_force_at(at)
            && state::cx_scan::<KeptMessage>(cx, &key::allowance_ends(&allowance))?.is_empty()
            && state::cx_get::<KeptMessage>(cx, &key::conflict(&allowance))?.is_none()
        {
            left_out.insert(allower.allowee);
        }
    }
    let Some(reached) = judge(&counts, &sender, &left_out, left_out.contains(&sender)) else {
        return Ok(true);
    };
    let hash = stored.hash();
    let journal: Vec<_> = state::cx_scan::<state::StoredEntry>(cx, key::JOURNAL)?
        .into_iter()
        .map(|(_, entry)| entry)
        .collect();
    let queued: Vec<_> = state::cx_scan(cx, key::QUEUED_STOPS)?
        .into_iter()
        .map(|(_, q)| q)
        .collect();
    let exemptions: Vec<_> = state::cx_scan(cx, key::SEND_EXEMPTIONS)?
        .into_iter()
        .map(|(_, e)| e)
        .collect();
    if own_state_shows(&journal, &queued, &exemptions, &sender, &hash) {
        return Ok(true);
    }
    let until = at.max(cx.highest_service_time().unwrap_or(at));
    for obligation in obligations(stored, until, |start| {
        crate::receive::obligation(cx, &sender, &hash, start)
    }) {
        if claim_shows_attempt(&cx.claim_condition(&obligation)?) {
            return Ok(true);
        }
    }
    if state::cx_get::<bool>(cx, &key::requests_told(&sender))?.is_none() {
        let most = match reached {
            RequestCount::AllSenders => counts.most(&left_out),
            RequestCount::Sender => Vec::new(),
        };
        let at = cx.highest_service_time().unwrap_or(at);
        for write in left_out_writes(&sender, reached, &most, at).map_err(|_| Fail::corrupt())? {
            keep_local(cx, write);
        }
    }
    Ok(false)
}

/// The receive step opened the request record `record` for `stored`.
pub(crate) fn step_recorded(
    cx: &mut ReceiveContext<'_>,
    stored: &StoredMessage,
    record: &[u8; 32],
) -> Result<(), Fail> {
    for write in recorded_writes(stored, record).map_err(|_| Fail::corrupt())? {
        keep_local(cx, write);
    }
    Ok(())
}

/// The record key the rest of an index key names.
fn record_of(name: &str) -> Result<[u8; 32], Fail> {
    let rest = name.rsplit('/').next().ok_or_else(Fail::corrupt)?;
    pubky_dispatch_core::enc::unb64_array(rest).map_err(|_| Fail::corrupt())
}

// ---------------------------------------------------------------------------------------
// A stored entry's later write

impl Paykit {
    /// [`step_admits`], for a stored request's later write into the request record
    /// `record`, judged by the same times (Paykit spec 8.1, "When it is judged"): the local
    /// writes to commit with the record, or `Err` with those that leave it out, the notice
    /// once, to commit in its place.
    pub(crate) async fn admits_stored_request(
        &self,
        stored: &StoredMessage,
        record: &[u8; 32],
    ) -> crate::Result<std::result::Result<Vec<LocalWrite>, Vec<LocalWrite>>> {
        let at = stored
            .accepted_at()
            .ok_or_else(crate::PaykitError::corrupt)?;
        let sender = stored.sender();
        let mut entries = Vec::new();
        for window in windows(at, self.service_time()) {
            for (rest, entry) in self
                .local_scan::<Counted>(&key::open_requests_in(window))
                .await?
            {
                let record = pubky_dispatch_core::enc::unb64_array(&rest)
                    .map_err(|_| crate::PaykitError::corrupt())?;
                entries.push((record, entry));
            }
        }
        let counts = Counts::of(&entries, at, record);
        let mut left_out = BTreeSet::new();
        let recorded = recorded_writes(stored, record)?;
        if judge(&counts, &sender, &left_out, false).is_none() {
            return Ok(Ok(recorded));
        }
        let mut denied = None;
        for counted in counts.senders() {
            if self.denied_with(&mut denied, counted).await? {
                left_out.insert(*counted);
            }
        }
        for (rest, allower) in self.local_scan::<AllowerOf>(key::ALLOWERS).await? {
            let allowance = pubky_dispatch_core::enc::unb64_array(&rest)
                .map_err(|_| crate::PaykitError::corrupt())?;
            if allower.in_force_at(at)
                && !self.allowance_stopped(&allowance).await?
                && !self.conflict_kept(&allowance).await?
            {
                left_out.insert(allower.allowee);
            }
        }
        let Some(reached) = judge(&counts, &sender, &left_out, left_out.contains(&sender)) else {
            return Ok(Ok(recorded));
        };
        let hash = stored.hash();
        let journal: Vec<_> = self
            .local_scan::<state::StoredEntry>(key::JOURNAL)
            .await?
            .into_iter()
            .map(|(_, entry)| entry)
            .collect();
        let queued: Vec<_> = self
            .local_scan(key::QUEUED_STOPS)
            .await?
            .into_iter()
            .map(|(_, q)| q)
            .collect();
        let exemptions: Vec<_> = self
            .local_scan(key::SEND_EXEMPTIONS)
            .await?
            .into_iter()
            .map(|(_, e)| e)
            .collect();
        if own_state_shows(&journal, &queued, &exemptions, &sender, &hash) {
            return Ok(Ok(recorded));
        }
        let until = at.max(self.service_time().unwrap_or(at));
        let blinded_payee = self.app.blind(&sender);
        let blinded_hash = self.app.blind(&hash);
        for obligation in obligations(stored, until, |start| {
            paykit_lib::derive::request_obligation_blinded(&blinded_payee, &blinded_hash, start)
        }) {
            if claim_shows_attempt(&self.app.claim_condition(&obligation).await?) {
                return Ok(Ok(recorded));
            }
        }
        let mut writes = Vec::new();
        if self
            .local_get::<bool>(&key::requests_told(&sender))
            .await?
            .is_none()
        {
            let most = match reached {
                RequestCount::AllSenders => counts.most(&left_out),
                RequestCount::Sender => Vec::new(),
            };
            let at = self.service_time().unwrap_or(at);
            writes = left_out_writes(&sender, reached, &most, at)?;
        }
        Ok(Err(writes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{object, Party};

    const AT: u64 = 100 * WINDOW_MS;

    fn entries(sender: [u8; 32], n: usize, at: u64, first: u8) -> Vec<([u8; 32], Counted)> {
        (0..n)
            .map(|i| {
                let mut record = [first; 32];
                record[..8].copy_from_slice(&(i as u64).to_be_bytes());
                (
                    record,
                    Counted {
                        sender,
                        accepted_at_ms: at,
                    },
                )
            })
            .collect()
    }

    fn none() -> BTreeSet<[u8; 32]> {
        BTreeSet::new()
    }

    #[test]
    fn test_open_requests_sender_count_reached_at_128() {
        let held = entries([1; 32], PER_SENDER - 1, AT, 0);
        let counts = Counts::of(&held, AT, &[0xff; 32]);
        assert_eq!(judge(&counts, &[1; 32], &none(), false), None);
        let held = entries([1; 32], PER_SENDER, AT, 0);
        let counts = Counts::of(&held, AT, &[0xff; 32]);
        assert_eq!(
            judge(&counts, &[1; 32], &none(), false),
            Some(RequestCount::Sender)
        );
        // Another sender is not bound by it, and an Allowee in force is bound by it.
        assert_eq!(judge(&counts, &[2; 32], &none(), false), None);
        assert_eq!(
            judge(&counts, &[1; 32], &BTreeSet::from([[1; 32]]), true),
            Some(RequestCount::Sender)
        );
    }

    #[test]
    fn test_open_requests_total_reached_at_512_leaving_out_blocked_and_allowees() {
        let mut held = Vec::new();
        for (i, sender) in [[1; 32], [2; 32], [3; 32], [4; 32]].into_iter().enumerate() {
            held.extend(entries(sender, PER_SENDER - 1, AT, i as u8));
        }
        held.extend(entries([5; 32], 3, AT, 9));
        let counts = Counts::of(&held, AT, &[0xff; 32]);
        assert_eq!(judge(&counts, &[6; 32], &none(), false), None);
        held.extend(entries([5; 32], 1, AT, 10));
        let counts = Counts::of(&held, AT, &[0xff; 32]);
        assert_eq!(
            judge(&counts, &[6; 32], &none(), false),
            Some(RequestCount::AllSenders)
        );
        // A blocked sender is left out of the total; an Allowee in force isn't bound by it.
        assert_eq!(
            judge(&counts, &[6; 32], &BTreeSet::from([[5; 32]]), false),
            None
        );
        assert_eq!(judge(&counts, &[6; 32], &none(), true), None);
        // The notice names the senders holding the most, at most eight, left-out ones not.
        let most = counts.most(&BTreeSet::from([[1; 32]]));
        assert_eq!(most, vec![[2; 32], [3; 32], [4; 32], [5; 32]]);
        let mut many = Vec::new();
        for b in 1..=12u8 {
            many.extend(entries([b; 32], b as usize, AT, b));
        }
        let most = Counts::of(&many, AT, &[0xff; 32]).most(&none());
        assert_eq!(most.len(), MOST_NAMED);
        assert_eq!(most[0], [12; 32]);
    }

    #[test]
    fn test_open_requests_count_window_is_thirty_days_before_and_any_time_after() {
        let at = AT;
        // Exactly 30 days before: no longer counted; a millisecond later: counted.
        let held = entries([1; 32], PER_SENDER, at - WINDOW_MS, 0);
        assert_eq!(Counts::of(&held, at, &[0xff; 32]).of_sender(&[1; 32]), 0);
        let held = entries([1; 32], PER_SENDER, at - WINDOW_MS + 1, 0);
        assert_eq!(
            Counts::of(&held, at, &[0xff; 32]).of_sender(&[1; 32]),
            PER_SENDER
        );
        // Accepted after the incoming request: counted.
        let held = entries([1; 32], 2, at + 5, 0);
        assert_eq!(Counts::of(&held, at, &[0xff; 32]).of_sender(&[1; 32]), 2);
        // The record being opened never counts for itself.
        assert_eq!(Counts::of(&held, at, &held[0].0).of_sender(&[1; 32]), 1);
        // The windows read hold every time that counts, up to the service time.
        let read = windows(at, Some(at + 3 * WINDOW_MS));
        assert!(read.contains(&window_of(at - WINDOW_MS + 1)));
        assert!(read.contains(&window_of(at + 3 * WINDOW_MS)));
        assert!(!read.contains(&window_of(at - 2 * WINDOW_MS)));
    }

    fn request(party: &Party, to: &Party, accepted_at: Option<u64>) -> StoredMessage {
        party.message_accepted(
            to,
            "paykit.payment_request",
            object(serde_json::json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order-1",
                "proposal_expires_at": null,
                "payment_endpoints": { "btc-lightning-bolt11": "lnbc1" }
            })),
            crate::testkit::NOW,
            accepted_at,
        )
    }

    fn reply(alice: &Party, bob: &Party, kind: &str) -> StoredMessage {
        alice.message(
            bob,
            kind,
            vec![[1; 32]],
            object(serde_json::json!({ "label": null })),
        )
    }

    #[test]
    fn test_open_requests_counted_until_a_proof_or_the_users_acceptance() {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let mut record = ActivityRecord::new(ActivitySide::Payer, bob.id());
        record.request = Some(request(&bob, &alice, Some(AT)));
        assert_eq!(
            counted(&record),
            Some(Counted {
                sender: bob.id(),
                accepted_at_ms: AT
            })
        );
        // A rejection, a cancellation, a receipt and `manual_only` leave it counted.
        let mut rejected = record.clone();
        rejected.response = Some(reply(&alice, &bob, "paykit.payment_request_rejection"));
        rejected.cancellation = Some(request(&bob, &alice, Some(AT)));
        rejected.receipt = Some(request(&bob, &alice, Some(AT)));
        rejected.status = Some("manual_only".into());
        assert!(counted(&rejected).is_some());
        // An acceptance under an Allowance leaves it counted; the user's ends the count.
        let mut accepted = record.clone();
        accepted.response = Some(reply(&alice, &bob, "paykit.payment_request_acceptance"));
        assert_eq!(counted(&accepted), None);
        accepted.allowance_id =
            Some(paykit_lib::AllowanceId::parse("0b6e4d1c-3f2a-4b5e-9c7d-1a2b3c4d5e6f").unwrap());
        assert!(counted(&accepted).is_some());
        // A proof ends it.
        let mut paid = record.clone();
        paid.proof = Some(request(&bob, &alice, Some(AT)));
        assert_eq!(counted(&paid), None);
        // A request with no acceptance time never counts, nor does a period record.
        let mut timeless = record.clone();
        timeless.request = Some(request(&bob, &alice, None));
        assert_eq!(counted(&timeless), None);
        let mut period = record.clone();
        period.request_hash = Some([4; 32]);
        assert_eq!(counted(&period), None);
    }

    #[test]
    fn test_open_requests_allower_in_force_only_accepted_within_its_terms() {
        let mut allower = AllowerOf {
            allowee: [1; 32],
            accepted: true,
            active_from_ms: Some(10),
            expires_at_ms: Some(20),
        };
        assert!(!allower.in_force_at(9));
        assert!(allower.in_force_at(10));
        assert!(allower.in_force_at(19));
        assert!(!allower.in_force_at(20));
        allower.accepted = false;
        assert!(!allower.in_force_at(15));
    }

    #[test]
    fn test_open_requests_claim_step_shows_an_attempt_only_past_its_first() {
        let key = [1; 32];
        assert!(!claim_shows_attempt(&Condition::ClaimStep {
            claim_key: key,
            step: 0
        }));
        assert!(claim_shows_attempt(&Condition::ClaimStep {
            claim_key: key,
            step: 1
        }));
    }

    #[test]
    fn test_open_requests_own_state_shows_an_acceptance_held_or_confirmed() {
        use crate::send_holds::{ExemptionReason, HeldKind, QueuedStop, SendExemption};
        let (payee, hash) = ([1; 32], [2; 32]);
        let queued = |held, request_hash| QueuedStop {
            msg_id: "m".into(),
            held,
            to: payee,
            request_hash,
            record: None,
            hash: [3; 32],
            created_at_ms: 0,
            given_up: None,
            told: false,
        };
        assert!(!own_state_shows(&[], &[], &[], &payee, &hash));
        let accepted = [queued(HeldKind::SubscriptionAcceptance, Some(hash))];
        assert!(own_state_shows(&[], &accepted, &[], &payee, &hash));
        let other = [queued(HeldKind::SubscriptionAcceptance, Some([4; 32]))];
        assert!(!own_state_shows(&[], &other, &[], &payee, &hash));
        let confirmed = [SendExemption {
            msg_id: "m".into(),
            reason: ExemptionReason::ConfirmedWhileBlocked {
                payee,
                request_hash: hash,
            },
        }];
        assert!(own_state_shows(&[], &[], &confirmed, &payee, &hash));
        assert!(!own_state_shows(&[], &[], &confirmed, &[9; 32], &hash));
    }
}
