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
//! can count, so a wallet's other records are never scanned. A request the user paid or
//! accepted ends the count of its sender's earlier ones too: the same observation keeps the
//! latest acceptance time of such a request, one entry per sender (`op/<sender>`), read only
//! once a count is reached. An absent entry says no such request is known, and an entry only
//! ever makes room. The index only shows that there is room: once it shows a count reached,
//! each record it names in the windows judged is read again through the record the app holds,
//! and one the app no longer holds, can't read, or that no longer counts is unindexed before
//! the count is judged again. So an entry never refuses a request after its record is gone,
//! after a provider loss included. A restore keeps none of the index, in place too, where the
//! client clears the protocol's state before writing the layer; its listing, which comes
//! before any request is judged (Paykit spec 8.1, "Records not listed yet"), observes every
//! record again. The Allowances under which the user is the Allower are indexed the same way
//! (`oa/<record key>`), and so are the payer Billing Period records, under their request's
//! record key (`pb/<request record key>/<start>`), both read only once a count is reached.
//!
//! The rule itself is [`judge`]; the receive step ([`step_admits`]) and a stored entry's later
//! write ([`Paykit::admits_stored_request`]) gather what it reads from their own context.

use std::collections::{BTreeMap, BTreeSet};

use paykit_lib::bodies::ProposerRole;
use paykit_lib::derive::natural_key;
use paykit_lib::records::{
    ActivityRecord, ActivitySide, AllowanceRecord, RecordBinding, StoredMessage,
};
use paykit_lib::{Body, Collection};
use pubky_dispatch_client::app::{
    LocalWrite, ReceiveContext, RecordContent, RecordObservation, RecordTarget, SharedRecord,
    StoreFailure,
};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::ops::Condition;
use serde::{Deserialize, Serialize};

use crate::activity::ActivityTarget;
use crate::notices::KeptNotice;
use crate::paykit::Paykit;
use crate::protocol::{step_failure, store_failure, view_failure};
use crate::receive::{keep_local, Fail};
use crate::state::{self, key, OwnBlockMark, StateKey};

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

/// The index entry of a request record: its key, its request, and whether it counts.
struct Indexed {
    key: String,
    request: Counted,
    counts: bool,
}

/// The window of the index an acceptance time falls in.
pub(crate) fn window_of(accepted_at_ms: u64) -> u64 {
    accepted_at_ms / WINDOW_MS
}

/// The most windows a judgement scans one by one; past it, it scans the whole index once.
const WINDOW_SCANS: u64 = 4;

/// The index prefixes a judgement at `at` reads: each window from the one holding the
/// earliest time that still counts to the one after the later of `at` and the service time
/// the app verified, since a request accepted later than the incoming one counts too. A
/// stored request judged long after its acceptance would span many windows: then the whole
/// index is read once, [`Counts::of`] leaving out what no longer counts.
fn scan_prefixes(at: u64, service: Option<u64>) -> Vec<String> {
    let low = window_of(at.saturating_sub(WINDOW_MS));
    let high = window_of(at.max(service.unwrap_or(at))).saturating_add(1);
    if high.saturating_sub(low) >= WINDOW_SCANS {
        return vec![key::OPEN_REQUESTS.to_owned()];
    }
    (low..=high).map(key::open_requests_in).collect()
}

/// What a request record counts as: `Some` while it holds a request with its acceptance time,
/// no proof, and no acceptance but one under an Allowance (`allowance_id`). A rejection, a
/// cancellation, a receipt, the request's expiry and a `manual_only` mark leave it counted
/// (Paykit spec 8.1).
pub(crate) fn counted(record: &ActivityRecord) -> Option<Counted> {
    let request = record.request.as_ref()?;
    if record.request_hash.is_some() || paid_or_accepted(record) {
        return None;
    }
    Some(Counted {
        sender: record.counterparty,
        accepted_at_ms: request.accepted_at()?,
    })
}

/// Whether a request record holds a proof, or an acceptance by the user: one under an
/// Allowance names it (`allowance_id`) and doesn't show the user accepted. Such a request
/// ends its own count and that of its sender's earlier requests (Paykit spec 8.1, "A sender
/// the user pays").
fn paid_or_accepted(record: &ActivityRecord) -> bool {
    record.proof.is_some()
        || (record.allowance_id.is_none()
            && record.response.as_ref().is_some_and(|response| {
                matches!(response.body(), Body::PaymentRequestAcceptance(_))
            }))
}

/// Whether `entry` still counts beside `paid`, the acceptance time of the latest request of
/// each sender the user paid or accepted: a request accepted no later than that one doesn't
/// (Paykit spec 8.1, "A sender the user pays"). Both times are the inbox's own, so neither
/// the sender nor a device clock moves them.
fn counts_beside(entry: &Counted, paid: &BTreeMap<[u8; 32], u64>) -> bool {
    paid.get(&entry.sender)
        .is_none_or(|paid| entry.accepted_at_ms > *paid)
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

/// The mark of a sender's notices of requests not recorded (`on/<sender>`): whether the host
/// was told of its requests left out and no request of it was recorded since, and when the
/// latest such notice was raised. The time outlives the notice's acknowledgement and the
/// recording that lets the host be told again, so no later notice of the sender is raised at
/// it, and each keeps its own ID (Paykit spec 8.1; the host guide's notices).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestsTold {
    pub(crate) told: bool,
    pub(crate) raised_at_ms: u64,
}

/// The time a new notice of `sender`'s requests not recorded is raised at, from the service
/// time `at`: one past the latest such notice kept or marked raised (`last`), if that isn't
/// earlier, so each notice has its own key and acknowledging one never removes a later one
/// (Paykit spec 8.1). `None` past the last time a notice can take.
fn distinct_raise(
    kept: impl IntoIterator<Item = String>,
    at: u64,
    last: Option<u64>,
) -> Option<u64> {
    kept.into_iter()
        .filter_map(|key| match StateKey::parse(key.as_bytes()) {
            Some(StateKey::RequestsNotRecorded { raised_at_ms, .. }) => Some(raised_at_ms),
            _ => None,
        })
        .chain(last)
        .filter(|kept| *kept >= at)
        .max()
        .map_or(Some(at), |latest| latest.checked_add(1))
}

/// What the app keeps once a request is left out and it hasn't told the host of this sender
/// since it last recorded one of its requests: the notice, and the mark that it told
/// (`on/<sender>`) at that time, which recording one of its requests clears.
fn left_out_writes(
    sender: &[u8; 32],
    reached: RequestCount,
    most: &[[u8; 32]],
    at: u64,
) -> Result<Vec<LocalWrite>, crate::PaykitError> {
    let notice = KeptNotice::requests_not_recorded(*sender, reached, most, at);
    Ok(vec![
        state::local_put(&key::requests_not_recorded(sender, at), &notice)?,
        state::local_put(
            &key::requests_told(sender),
            &RequestsTold {
                told: true,
                raised_at_ms: at,
            },
        )?,
    ])
}

/// The write to the mark `told` of a sender one of whose requests is recorded, at the
/// highest service time `service`: the host may be told again, so the mark no longer says it
/// was told, and its time stays while a later notice could still be raised at it; once the
/// service time is past it, no notice can be, and the mark goes.
fn told_cleared(
    sender: &[u8; 32],
    told: Option<RequestsTold>,
    service: Option<u64>,
) -> Result<Option<LocalWrite>, crate::PaykitError> {
    let Some(told) = told else {
        return Ok(None);
    };
    if service.is_some_and(|now| now > told.raised_at_ms) {
        return Ok(Some(LocalWrite::Delete {
            key: key::requests_told(sender).into_bytes(),
        }));
    }
    if !told.told {
        return Ok(None);
    }
    Ok(Some(state::local_put(
        &key::requests_told(sender),
        &RequestsTold {
            told: false,
            raised_at_ms: told.raised_at_ms,
        },
    )?))
}

/// The index write of the request record at `record`, which the app opens, holding `stored`,
/// and the write to its sender's mark `told` ([`told_cleared`]): so a later request of the
/// same read counts it, and the sender's notice may be told again.
fn recorded_writes(
    stored: &StoredMessage,
    record: &[u8; 32],
    told: Option<RequestsTold>,
    service: Option<u64>,
) -> Result<Vec<LocalWrite>, crate::PaykitError> {
    let sender = stored.sender();
    let mut writes: Vec<LocalWrite> = told_cleared(&sender, told, service)?.into_iter().collect();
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
/// one-time request; for a recurring one, those of its first [`PERIODS_READ`] Billing
/// Periods, of the latest [`PERIODS_READ`] up to `until`, and of the [`PERIODS_READ`] after
/// it, which may be attempted early (Paykit spec 8.2), and those of the periods starting at
/// `attempted` (seconds), the starts the request record this app saw lists as attempted and
/// those of its held payer Billing Period records ([`attempted_starts`]), as a payer's
/// reconciliation reads them (Paykit spec 7.3). The client lists no claims, so a claim of a
/// period none of these names isn't read: such a request is then judged on its other
/// evidence.
fn obligations(
    stored: &StoredMessage,
    until: u64,
    attempted: &[u64],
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
    let mut indexes = BTreeSet::new();
    indexes.extend(first.index..first.index.saturating_add(PERIODS_READ));
    indexes.extend(
        last.saturating_sub(PERIODS_READ - 1).max(first.index)..=last.saturating_add(PERIODS_READ),
    );
    let end = recurrence.last().ok().flatten().map(|period| period.index);
    let mut starts: BTreeSet<u64> = indexes
        .into_iter()
        .filter(|k| end.is_none_or(|end| *k <= end))
        .filter_map(|k| recurrence.rule().period(k).ok())
        .map(|period| period.starts_at / 1000)
        .collect();
    starts.extend(attempted.iter().copied());
    starts.into_iter().map(obligation).collect()
}

/// The period starts the request record this app last saw, `seen`, lists as attempted
/// (`attempted_periods`, seconds), when it is the payer's record of a request from `sender`.
fn seen_attempted(seen: Option<&[u8]>, own: &[u8; 32], sender: &[u8; 32]) -> Vec<u64> {
    seen.and_then(|seen| ActivityRecord::read(seen, own, ActivitySide::Payer).ok())
        .filter(|record| record.counterparty == *sender)
        .map(|record| record.attempted_periods)
        .unwrap_or_default()
}

/// What this app keeps of one obligation's claim, read by [`step_evidence`] in a receive
/// step and by [`Paykit::obligation_evidence`] outside one.
struct ObligationEvidence {
    /// The client's claim view.
    condition: Condition,
    /// The durable SETTLED mark (`so/`) is kept.
    settled: bool,
    /// An attempt the obligation's record of payments seen (`ps/`) names holds a verified
    /// signed `done` of it (`jf/`), read through
    /// [`state::ObligationPaidSeen::named_sighting`].
    signed_done: bool,
}

/// Whether this app's evidence of an obligation shows an attempt on it (Paykit spec 8.1,
/// "a claim it has read"), the one rule both admission paths ask: the claim view past its
/// first step; the SETTLED mark; or a signed `done` it verified on the claim. The last two
/// outlive the view across a provider loss, the claim's expiry and a restore (Paykit spec
/// 7.2). A payment only the method's history or a payer proof shows is no claim read, and
/// counts here for nothing. The journal is checked per request ([`journal_shows`]).
fn evidence_shows_attempt(evidence: &ObligationEvidence) -> bool {
    evidence.settled
        || evidence.signed_done
        || matches!(evidence.condition, Condition::ClaimStep { step, .. } if step > 0)
}

/// [`ObligationEvidence`] of `obligation`, read in the receive step.
fn step_evidence(
    cx: &mut ReceiveContext<'_>,
    obligation: &[u8; 32],
) -> Result<ObligationEvidence, Fail> {
    let named =
        state::cx_get::<state::ObligationPaidSeen>(cx, &key::obligation_paid_seen(obligation))?;
    let mut signed_done = false;
    for attempt in named
        .map_or(Ok(Vec::new()), |named| named.attempt_ids())
        .map_err(|_| Fail::corrupt())?
    {
        let kept = state::cx_get::<state::StoredFacts>(cx, &key::attempt_facts(&attempt))?;
        let source = state::ObligationPaidSeen::named_sighting(
            obligation,
            kept.as_ref().map(state::StoredFacts::facts),
        )
        .map_err(|_| Fail::corrupt())?;
        signed_done |= source == crate::journal::PaidSource::SignedDone;
    }
    Ok(ObligationEvidence {
        condition: cx.claim_condition(obligation)?,
        settled: state::cx_get::<state::SettledObligation>(
            cx,
            &key::settled_obligation(obligation),
        )?
        .is_some(),
        signed_done,
    })
}

/// Whether the user's confirmation to a blocked payee shows the request `hash` of `payee`
/// accepted ([`crate::send_holds::ExemptionReason::ConfirmedWhileBlocked`]).
fn confirmed_while_blocked(
    exemptions: &[crate::send_holds::SendExemption],
    payee: &[u8; 32],
    hash: &[u8; 32],
) -> bool {
    exemptions.iter().any(|e| {
        matches!(
            &e.reason,
            crate::send_holds::ExemptionReason::ConfirmedWhileBlocked { payee: p, request_hash }
                if p == payee && request_hash == hash
        )
    })
}

/// Whether the journal shows an attempt on the request `hash` of `payee`, or on one of its
/// Billing Periods. The journal is keyed by attempt, with no lookup by request, so this is
/// the last check made.
fn journal_shows(journal: &[state::ListedEntry], payee: &[u8; 32], hash: &[u8; 32]) -> bool {
    journal.iter().any(|entry| entry.names_request(payee, hash))
}

/// Whether the mark of what the app has seen in the request record, the record as it last
/// read it, holds the user's acceptance of the request from `sender`: an acceptance with no
/// `allowance_id`. An executor's acceptance under an Allowance doesn't show the user
/// accepted it.
fn seen_accepted(seen: Option<&[u8]>, own: &[u8; 32], sender: &[u8; 32]) -> bool {
    seen.and_then(|seen| ActivityRecord::read(seen, own, ActivitySide::Payer).ok())
        .is_some_and(|record| {
            record.counterparty == *sender
                && record.allowance_id.is_none()
                && record.response.as_ref().is_some_and(|response| {
                    matches!(response.body(), Body::PaymentRequestAcceptance(_))
                })
        })
}

/// How a record key is derived for a target, by the context at hand.
type KeyOf<'a> =
    dyn Fn(&RecordTarget) -> Result<[u8; 32], pubky_dispatch_client::app::AppError> + 'a;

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
        let own = cx.identity();
        let key_of = |target: &RecordTarget| cx.record_key(target);
        let now = match record.content.value() {
            Some(value) => request_entry(&own, &key_of, value, &record.key)?,
            None => None,
        };
        // A replaced value indexed in another window leaves the old entry.
        if let Some(Some(old)) = previous
            .map(|v| request_entry(&own, &key_of, v, &record.key))
            .transpose()?
        {
            if now.as_ref().is_none_or(|now| now.key != old.key) {
                writes.push(LocalWrite::Delete {
                    key: old.key.into_bytes(),
                });
            }
        }
        if let Some(Indexed {
            key,
            request,
            counts,
        }) = now
        {
            if counts {
                writes.push(state::local_put(&key, &request).map_err(view_failure)?);
            } else {
                writes.push(LocalWrite::Delete {
                    key: key.into_bytes(),
                });
                // Records are observed in any order, a listing's by key, so the entry only
                // goes up.
                let paid = key::paid_sender(&request.sender);
                let kept = state::cx_get::<u64>(cx, &paid).map_err(step_failure)?;
                if kept.is_none_or(|kept| kept < request.accepted_at_ms) {
                    writes.push(
                        state::local_put(&paid, &request.accepted_at_ms).map_err(view_failure)?,
                    );
                }
            }
        }
        // A payer Billing Period record is indexed under its request's record key, so the
        // limit reads the periods it shows attempted after the request record stops listing
        // them (Paykit spec 8.2), or holds no request record at all.
        let period = match record.content.value() {
            Some(value) => period_entry(&own, &key_of, value, &record.key)?,
            None => None,
        };
        if let Some(old) = previous
            .map(|v| period_entry(&own, &key_of, v, &record.key))
            .transpose()?
            .flatten()
        {
            if period.as_ref() != Some(&old) {
                writes.push(LocalWrite::Delete {
                    key: old.into_bytes(),
                });
            }
        }
        if let Some(key) = period {
            writes.push(state::local_put(&key, &true).map_err(view_failure)?);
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
        let key_of = |target: &RecordTarget| cx.record_key(target);
        let Some(entry) = allower_entry(&cx.identity(), &key_of, value, &record.key)? else {
            return Ok(Vec::new());
        };
        return Ok(vec![state::local_put(&key, &entry).map_err(view_failure)?]);
    }
    Ok(Vec::new())
}

/// The index entry of the request record `record`, holding `value`, and whether it counts:
/// `None` for a value that isn't a request record bound to that key, or whose request has no
/// acceptance time, which never counts.
fn request_entry(
    own: &[u8; 32],
    key_of: &KeyOf<'_>,
    value: &[u8],
    record: &[u8; 32],
) -> Result<Option<Indexed>, StoreFailure> {
    let Ok(activity) = ActivityRecord::read(value, own, ActivitySide::Payer) else {
        return Ok(None);
    };
    let Some(request) = activity.request.as_ref() else {
        return Ok(None);
    };
    let target = ActivityTarget::payer(natural_key::request_record(
        &activity.counterparty,
        &request.hash(),
    ));
    if key_of(&target.record_target()).map_err(store_failure)? != *record {
        return Ok(None);
    }
    let Some(at) = request.accepted_at() else {
        return Ok(None);
    };
    Ok(Some(Indexed {
        key: key::open_request(window_of(at), record),
        request: Counted {
            sender: activity.counterparty,
            accepted_at_ms: at,
        },
        counts: counted(&activity).is_some(),
    }))
}

/// The index key of the payer Billing Period record at `record`, holding `value`: under the
/// record key of its request's record, with its period's start. `None` for a value that isn't
/// a period record bound to that key.
fn period_entry(
    own: &[u8; 32],
    key_of: &KeyOf<'_>,
    value: &[u8],
    record: &[u8; 32],
) -> Result<Option<String>, StoreFailure> {
    let Ok(activity) = ActivityRecord::read(value, own, ActivitySide::Payer) else {
        return Ok(None);
    };
    let Ok(RecordBinding::Period {
        request_hash,
        billing_period,
    }) = activity.binding()
    else {
        return Ok(None);
    };
    let start = billing_period.start_secs();
    let payee = activity.counterparty;
    let own_target =
        ActivityTarget::payer(natural_key::period_record(&payee, &request_hash, start));
    if key_of(&own_target.record_target()).map_err(store_failure)? != *record {
        return Ok(None);
    }
    let request = ActivityTarget::payer(natural_key::request_record(&payee, &request_hash));
    let request_key = key_of(&request.record_target()).map_err(store_failure)?;
    Ok(Some(key::period_recorded(&request_key, start)))
}

/// The period starts (seconds) whose claims are read for a recurring request past a count,
/// besides the probes ([`obligations`]): those the request record this app saw, `seen`,
/// lists as attempted, and those of the held payer Billing Period records of the request,
/// `recorded`, the keys of the index [`observe`] keeps (`pb/<request record key>/<start>`).
/// A period record stays when its request record no longer lists it, or is gone, as after a
/// provider loss, so both are read, as a payer's reconciliation reads them (Paykit spec 7.3,
/// 8.1 "What is never left out", 8.2).
fn attempted_starts(
    seen: Option<&[u8]>,
    own: &[u8; 32],
    sender: &[u8; 32],
    recorded: impl IntoIterator<Item = String>,
) -> Vec<u64> {
    let mut starts = seen_attempted(seen, own, sender);
    starts.extend(
        recorded
            .into_iter()
            .filter_map(|key| key.rsplit('/').next().and_then(|n| n.parse::<u64>().ok())),
    );
    starts
}

/// The index entry of the Allowance at `record`, holding `value`, when the user is its
/// Allower.
fn allower_entry(
    own: &[u8; 32],
    key_of: &KeyOf<'_>,
    value: &[u8],
    record: &[u8; 32],
) -> Result<Option<AllowerOf>, StoreFailure> {
    let Ok(allowance) = AllowanceRecord::read(value, own) else {
        return Ok(None);
    };
    let target =
        crate::allowances::allowance_target(&allowance.counterparty, &allowance.allowance_id);
    if key_of(&target).map_err(store_failure)? != *record {
        return Ok(None);
    }
    let Body::AllowanceProposal(proposal) = allowance.proposal.body() else {
        return Ok(None);
    };
    let proposed_here = allowance.proposal.sender() == *own;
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
// Confirming against the records

/// The counted entry of the request record held at `record`, read again from the record
/// itself: `None` when the app no longer holds it, can't read it, it isn't bound to that key,
/// or it no longer counts. The index only shows there is room; a refusal is confirmed this
/// way, record by record.
fn held_counted(
    own: &[u8; 32],
    key_of: &KeyOf<'_>,
    held: Option<&SharedRecord>,
    record: &[u8; 32],
) -> Result<Option<Counted>, StoreFailure> {
    let Some(held) = held.filter(|held| {
        held.collection == Collection::PayerActivity.name()
            && held.policy == Collection::PayerActivity.fixed_policy()
    }) else {
        return Ok(None);
    };
    let Some(value) = held.content.value() else {
        return Ok(None);
    };
    Ok(request_entry(own, key_of, value, record)?
        .filter(|entry| entry.counts)
        .map(|entry| entry.request))
}

/// The Allowance held at `record` under which the user is the Allower, read again from the
/// record itself, as [`held_counted`] reads a request record.
fn held_allower(
    own: &[u8; 32],
    key_of: &KeyOf<'_>,
    held: Option<&SharedRecord>,
    record: &[u8; 32],
) -> Result<Option<AllowerOf>, StoreFailure> {
    let Some(held) = held.filter(|held| {
        held.collection == Collection::Allowances.name()
            && held.policy == Collection::Allowances.fixed_policy()
    }) else {
        return Ok(None);
    };
    let Some(value) = held.content.value() else {
        return Ok(None);
    };
    allower_entry(own, key_of, value, record)
}

/// The record key the rest of an index key names.
fn record_of(name: &str) -> Option<[u8; 32]> {
    let rest = name.rsplit('/').next()?;
    pubky_dispatch_core::enc::unb64_array(rest).ok()
}

/// The judgement of a request that would open its record, `None` while it may be recorded:
/// `counts` confirmed against the records, `blocked` the senders known blocked, `allowees`
/// the Allowees of the user's Allowances in force. A blocked sender is never taken as an
/// Allowee.
fn judge_confirmed(
    counts: &Counts,
    sender: &[u8; 32],
    blocked: &BTreeSet<[u8; 32]>,
    allowees: &BTreeSet<[u8; 32]>,
) -> Option<RequestCount> {
    let left_out: BTreeSet<[u8; 32]> = blocked.union(allowees).copied().collect();
    let allowee = allowees.contains(sender) && !blocked.contains(sender);
    judge(counts, sender, &left_out, allowee)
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
    let mut indexed = Vec::new();
    for prefix in scan_prefixes(at, cx.highest_service_time()) {
        for (name, entry) in state::cx_scan::<Counted>(cx, &prefix)? {
            let held = record_of(&name).ok_or_else(Fail::corrupt)?;
            indexed.push((name, held, entry));
        }
    }
    let quick: Vec<_> = indexed.iter().map(|(_, k, e)| (*k, *e)).collect();
    if judge(
        &Counts::of(&quick, at, record),
        &sender,
        &BTreeSet::new(),
        false,
    )
    .is_none()
    {
        return Ok(true);
    }
    // A count is reached by the index: each record it names is read again, and one the app
    // no longer holds, can't read or that no longer counts is unindexed. One its sender's
    // later paid request covers never counts again, and is unindexed unread.
    let own = cx.identity();
    let mut paid = BTreeMap::new();
    for counted in Counts::of(&quick, at, record).senders() {
        if let Some(latest) = state::cx_get::<u64>(cx, &key::paid_sender(counted))? {
            paid.insert(*counted, latest);
        }
    }
    let mut confirmed = Vec::new();
    let mut unindexed = Vec::new();
    for (name, held, entry) in indexed {
        if !counts_beside(&entry, &paid) {
            unindexed.push(name);
            continue;
        }
        let fresh = {
            let key_of = |target: &RecordTarget| cx.record_key(target);
            held_counted(&own, &key_of, cx.record_at(&held)?.as_ref(), &held)
                .map_err(|_| Fail::corrupt())?
        };
        match fresh {
            Some(entry) => confirmed.push((held, entry)),
            None => unindexed.push(name),
        }
    }
    for name in unindexed {
        keep_local(
            cx,
            LocalWrite::Delete {
                key: name.into_bytes(),
            },
        );
    }
    let counts = Counts::of(&confirmed, at, record);
    if judge(&counts, &sender, &BTreeSet::new(), false).is_none() {
        return Ok(true);
    }
    let blocked_of = |cx: &ReceiveContext<'_>, pubky: &[u8; 32]| -> Result<bool, Fail> {
        Ok(cx.sender_disposition(pubky)?.blocked
            || state::cx_get::<OwnBlockMark>(cx, &key::own_block(pubky))?
                .is_some_and(|mark| mark.blocked()))
    };
    let mut blocked = BTreeSet::new();
    for counted in counts.senders().chain([&sender]) {
        if blocked_of(cx, counted)? {
            blocked.insert(*counted);
        }
    }
    let mut allowees = BTreeSet::new();
    for (name, _) in state::cx_scan::<AllowerOf>(cx, key::ALLOWERS)? {
        let allowance = record_of(&name).ok_or_else(Fail::corrupt)?;
        let fresh = {
            let key_of = |target: &RecordTarget| cx.record_key(target);
            held_allower(
                &own,
                &key_of,
                cx.record_at(&allowance)?.as_ref(),
                &allowance,
            )
            .map_err(|_| Fail::corrupt())?
        };
        let Some(allower) = fresh else {
            keep_local(
                cx,
                LocalWrite::Delete {
                    key: name.into_bytes(),
                },
            );
            continue;
        };
        if allower.in_force_at(at)
            && !crate::allowances::stopped_in(cx, &allowance, &allower.allowee)?
            && !blocked_of(cx, &allower.allowee)?
        {
            allowees.insert(allower.allowee);
        }
    }
    let Some(reached) = judge_confirmed(&counts, &sender, &blocked, &allowees) else {
        return Ok(true);
    };
    // Past a count: what shows the request accepted by the user or attempted takes it,
    // cheapest first.
    let hash = stored.hash();
    let seen = cx.record_seen(record)?;
    if seen_accepted(seen.as_deref(), &own, &sender) {
        return Ok(true);
    }
    let attempted = attempted_starts(
        seen.as_deref(),
        &own,
        &sender,
        state::cx_scan::<bool>(cx, &key::periods_recorded(record))?
            .into_iter()
            .map(|(key, _)| key),
    );
    let exemptions: Vec<_> = state::cx_scan(cx, key::SEND_EXEMPTIONS)?
        .into_iter()
        .map(|(_, e)| e)
        .collect();
    if confirmed_while_blocked(&exemptions, &sender, &hash) {
        return Ok(true);
    }
    let until = at.max(cx.highest_service_time().unwrap_or(at));
    for obligation in obligations(stored, until, &attempted, |start| {
        crate::receive::obligation(cx, &sender, &hash, start)
    }) {
        if evidence_shows_attempt(&step_evidence(cx, &obligation)?) {
            return Ok(true);
        }
    }
    let journal: Vec<_> = state::cx_scan::<state::ListedEntry>(cx, key::JOURNAL)?
        .into_iter()
        .map(|(_, entry)| entry)
        .collect();
    if journal_shows(&journal, &sender, &hash) {
        return Ok(true);
    }
    let told = state::cx_get::<RequestsTold>(cx, &key::requests_told(&sender))?;
    if told.is_none_or(|told| !told.told) {
        let most = match reached {
            RequestCount::AllSenders => counts.most(&blocked.union(&allowees).copied().collect()),
            RequestCount::Sender => Vec::new(),
        };
        let kept = state::cx_scan::<crate::notices::KeptNotice>(
            cx,
            &key::requests_not_recorded_of(&sender),
        )?;
        let raised = distinct_raise(
            kept.into_iter().map(|(key, _)| key),
            cx.highest_service_time().unwrap_or(at),
            told.map(|told| told.raised_at_ms),
        )
        .ok_or_else(Fail::corrupt)?;
        for write in
            left_out_writes(&sender, reached, &most, raised).map_err(|_| Fail::corrupt())?
        {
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
    let told = state::cx_get::<RequestsTold>(cx, &key::requests_told(&stored.sender()))?;
    for write in recorded_writes(stored, record, told, cx.highest_service_time())
        .map_err(|_| Fail::corrupt())?
    {
        keep_local(cx, write);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// A stored entry's later write

/// How a stored request's later write into its request record is judged
/// ([`Paykit::admits_stored_request`]).
pub(crate) enum StoredJudgement {
    /// Recorded: the local writes to commit with the record.
    Admitted(Vec<LocalWrite>),
    /// Left out: the local writes to commit in its place, the notice once among them.
    LeftOut(Vec<LocalWrite>),
    /// Not judged now: the spam rule doesn't admit its sender, as the copy of the lists shows
    /// it blocked or flagged, or isn't known complete; or, for a one-time request, a raise of
    /// the block floor for its sender's unblock is owed. The entry stays stored, and is given
    /// up past its 30 days as any write not made: nothing else extends them (Paykit spec 8.1,
    /// "Stored entries").
    SenderHeld,
}

impl Paykit {
    /// The receive step's rule ([`crate::receive::hold_of`]) for `sender`, outside a step,
    /// on what this app keeps of the lists, where the client's own copy isn't readable: its
    /// read of them, which no restore keeps and a provider loss voids, as the client's copy
    /// then isn't known complete either; whether its copy is behind them
    /// ([`Paykit::lists_copy_behind`]); its copy of the deny list with its own marks
    /// ([`Paykit::spam_blocked`]); and its copy of the flagged senders. Admitted at an app
    /// that doesn't read the lists. A stored request and an opening by a proof are judged by
    /// it alike (Paykit spec 8.1, "When it is judged"; 8.4; Paykit wire 4.1).
    pub(crate) async fn lists_hold_of(
        &self,
        sender: &[u8; 32],
    ) -> crate::Result<crate::receive::SenderHold> {
        if !crate::receive::reads_lists(self.app.cert().scopes()) {
            return Ok(crate::receive::SenderHold::Admitted);
        }
        let read = self.lists_read_at().await?.is_some();
        let standing = crate::receive::Standing {
            lists_read: read,
            lists_complete: read && !self.lists_copy_behind().await?,
            blocked: self.spam_blocked(&mut None, sender).await?,
            flagged: self
                .local_get::<Vec<[u8; 32]>>(key::FLAGGED)
                .await?
                .map(|flagged| flagged.contains(sender)),
        };
        Ok(crate::receive::hold_of(&standing))
    }

    /// Whether this app's copy of the lists is behind them: a deny change the client told
    /// awaits a read (`lt`), or the flagged senders' copy isn't the read's the deny list's is
    /// (`lf`), as a deny list gap told since, or a read that may have left one untold, leaves
    /// it. Nothing is judged on such a copy by the spam rule: the lists are read again first
    /// ([`Paykit::read_lists_if_behind`]) (Paykit wire 4.1).
    pub(crate) async fn lists_copy_behind(&self) -> crate::Result<bool> {
        Ok(self.local_get::<u64>(key::LISTS_TOLD).await?.is_some()
            || self.local_get::<bool>(key::FLAGGED_BEHIND).await?.is_some())
    }

    /// [`step_admits`], for a stored request's later write into the request record
    /// `record`, judged by the same times (Paykit spec 8.1, "When it is judged"), once the
    /// lists are completely read and the spam rule admits its sender, as the receive step
    /// judges it: a sender the copy of the lists shows blocked or flagged, or whose standing
    /// it doesn't know, waits, its entry stored, as the step stores nothing of one.
    pub(crate) async fn admits_stored_request(
        &self,
        stored: &StoredMessage,
        record: &[u8; 32],
    ) -> crate::Result<StoredJudgement> {
        let at = stored
            .accepted_at()
            .ok_or_else(crate::PaykitError::corrupt)?;
        let sender = stored.sender();
        match self.lists_hold_of(&sender).await? {
            crate::receive::SenderHold::Unknown
            | crate::receive::SenderHold::Blocked
            | crate::receive::SenderHold::Flagged => return Ok(StoredJudgement::SenderHeld),
            crate::receive::SenderHold::Admitted => {}
        }
        // A one-time request of a sender whose unblock's floor raise this app owes waits
        // until the raise applies, as the receive step holds it ([`crate::receive`]'s check
        // before an effect); under both holds no raise is owed, and the unblock applies
        // without it (Paykit spec 8.1, "Blocked counterparties"; Paykit wire 5.6).
        if matches!(stored.body(), Body::PaymentRequest(request) if !request.is_recurring())
            && self
                .owed_raises()
                .await?
                .holds_one_time_requests_of(&sender)
        {
            return Ok(StoredJudgement::SenderHeld);
        }
        let mut indexed = Vec::new();
        for prefix in scan_prefixes(at, self.service_time()) {
            for (rest, entry) in self.local_scan::<Counted>(&prefix).await? {
                let held = record_of(&rest).ok_or_else(crate::PaykitError::corrupt)?;
                indexed.push((format!("{prefix}{rest}"), held, entry));
            }
        }
        let told = self
            .local_get::<RequestsTold>(&key::requests_told(&sender))
            .await?;
        let mut writes = recorded_writes(stored, record, told, self.service_time())?;
        let quick: Vec<_> = indexed.iter().map(|(_, k, e)| (*k, *e)).collect();
        if judge(
            &Counts::of(&quick, at, record),
            &sender,
            &BTreeSet::new(),
            false,
        )
        .is_none()
        {
            return Ok(StoredJudgement::Admitted(writes));
        }
        let own = self.identity();
        let key_of = |target: &RecordTarget| self.app.record_key(target);
        let mut paid = BTreeMap::new();
        for counted in Counts::of(&quick, at, record).senders() {
            if let Some(latest) = self.local_get::<u64>(&key::paid_sender(counted)).await? {
                paid.insert(*counted, latest);
            }
        }
        let mut confirmed = Vec::new();
        let mut unindexed = Vec::new();
        for (name, held, entry) in indexed {
            if !counts_beside(&entry, &paid) {
                unindexed.push(LocalWrite::Delete {
                    key: name.into_bytes(),
                });
                continue;
            }
            let record_held = self.app.shared_record(&held).await?;
            match held_counted(&own, &key_of, record_held.as_ref(), &held).map_err(store_error)? {
                Some(entry) => confirmed.push((held, entry)),
                None => unindexed.push(LocalWrite::Delete {
                    key: name.into_bytes(),
                }),
            }
        }
        let counts = Counts::of(&confirmed, at, record);
        if judge(&counts, &sender, &BTreeSet::new(), false).is_none() {
            writes.extend(unindexed);
            return Ok(StoredJudgement::Admitted(writes));
        }
        let mut denied = None;
        let mut blocked = BTreeSet::new();
        for counted in counts.senders() {
            if self.spam_blocked(&mut denied, counted).await? {
                blocked.insert(*counted);
            }
        }
        let mut allowees = BTreeSet::new();
        for (rest, _) in self.local_scan::<AllowerOf>(key::ALLOWERS).await? {
            let allowance = record_of(&rest).ok_or_else(crate::PaykitError::corrupt)?;
            let held = self.app.shared_record(&allowance).await?;
            let Some(allower) =
                held_allower(&own, &key_of, held.as_ref(), &allowance).map_err(store_error)?
            else {
                unindexed.push(LocalWrite::Delete {
                    key: key::allower_of(&allowance).into_bytes(),
                });
                continue;
            };
            if allower.in_force_at(at)
                && !self.stopped_here(&allowance, &allower.allowee).await?
                && !self.spam_blocked(&mut denied, &allower.allowee).await?
            {
                allowees.insert(allower.allowee);
            }
        }
        let Some(reached) = judge_confirmed(&counts, &sender, &blocked, &allowees) else {
            writes.extend(unindexed);
            return Ok(StoredJudgement::Admitted(writes));
        };
        let hash = stored.hash();
        let seen = self.app.record_seen(record).await?;
        let attempted = attempted_starts(
            seen.as_deref(),
            &own,
            &sender,
            self.local_scan::<bool>(&key::periods_recorded(record))
                .await?
                .into_iter()
                .map(|(key, _)| key),
        );
        let exempt = seen_accepted(seen.as_deref(), &own, &sender)
            || confirmed_while_blocked(
                &self
                    .local_scan(key::SEND_EXEMPTIONS)
                    .await?
                    .into_iter()
                    .map(|(_, e)| e)
                    .collect::<Vec<_>>(),
                &sender,
                &hash,
            )
            || self
                .claims_show_attempt(stored, at, &sender, &hash, &attempted)
                .await?
            || journal_shows(
                &self
                    .local_scan::<state::ListedEntry>(key::JOURNAL)
                    .await?
                    .into_iter()
                    .map(|(_, entry)| entry)
                    .collect::<Vec<_>>(),
                &sender,
                &hash,
            );
        if exempt {
            writes.extend(unindexed);
            return Ok(StoredJudgement::Admitted(writes));
        }
        let mut left_out = unindexed;
        if told.is_none_or(|told| !told.told) {
            let most = match reached {
                RequestCount::AllSenders => {
                    counts.most(&blocked.union(&allowees).copied().collect())
                }
                RequestCount::Sender => Vec::new(),
            };
            let prefix = key::requests_not_recorded_of(&sender);
            let kept = self
                .local_scan::<crate::notices::KeptNotice>(&prefix)
                .await?;
            let raised = distinct_raise(
                kept.into_iter().map(|(rest, _)| format!("{prefix}{rest}")),
                self.service_time().unwrap_or(at),
                told.map(|told| told.raised_at_ms),
            )
            .ok_or_else(crate::PaykitError::corrupt)?;
            left_out.extend(left_out_writes(&sender, reached, &most, raised)?);
        }
        Ok(StoredJudgement::LeftOut(left_out))
    }

    /// Whether the spam rule and the count of all senders take `pubky` as blocked outside a
    /// step, with the copy of the deny list taken from `denied` ([`Paykit::denied_with`]):
    /// held by the copy, or named by a mark of this app's own block or unblock. A block it
    /// wrote counts at once; an unblock only once the copy of the lists shows it (Paykit
    /// spec 8.1, "How fresh the deny list is"). This app's copy drops an unblock's
    /// counterparty at once, for its payments and sends, and its mark stays until a read of
    /// the lists shows the unblock, so a counterparty still marked is one the lists last read
    /// still hold: blocked here, as [`crate::receive::admits_new_state`] judges it in a step.
    async fn spam_blocked(
        &self,
        denied: &mut Option<std::collections::HashSet<[u8; 32]>>,
        pubky: &[u8; 32],
    ) -> crate::Result<bool> {
        if crate::receive::reads_lists(self.app.cert().scopes())
            && self
                .local_get::<OwnBlockMark>(&key::own_block(pubky))
                .await?
                .is_some()
        {
            return Ok(true);
        }
        self.denied_with(denied, pubky).await
    }

    /// Whether this app's evidence of a claim shows an attempt on the request `stored` of
    /// `sender`, or on one of the Billing Periods [`obligations`] names, those starting at
    /// `attempted` among them ([`evidence_shows_attempt`]).
    async fn claims_show_attempt(
        &self,
        stored: &StoredMessage,
        at: u64,
        sender: &[u8; 32],
        hash: &[u8; 32],
        attempted: &[u64],
    ) -> crate::Result<bool> {
        let until = at.max(self.service_time().unwrap_or(at));
        let blinded_payee = self.app.blind(sender);
        let blinded_hash = self.app.blind(hash);
        for obligation in obligations(stored, until, attempted, |start| {
            paykit_lib::derive::request_obligation_blinded(&blinded_payee, &blinded_hash, start)
        }) {
            if evidence_shows_attempt(&self.obligation_evidence(&obligation).await?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// [`ObligationEvidence`] of `obligation`, read outside a receive step.
    async fn obligation_evidence(
        &self,
        obligation: &[u8; 32],
    ) -> crate::Result<ObligationEvidence> {
        let named = self
            .local_get::<state::ObligationPaidSeen>(&key::obligation_paid_seen(obligation))
            .await?;
        let mut signed_done = false;
        for attempt in named.map_or(Ok(Vec::new()), |named| named.attempt_ids())? {
            let kept = self
                .local_get::<state::StoredFacts>(&key::attempt_facts(&attempt))
                .await?;
            let source = state::ObligationPaidSeen::named_sighting(
                obligation,
                kept.as_ref().map(state::StoredFacts::facts),
            )?;
            signed_done |= source == crate::journal::PaidSource::SignedDone;
        }
        Ok(ObligationEvidence {
            condition: self.app.claim_condition(obligation).await?,
            settled: self
                .local_get::<state::SettledObligation>(&key::settled_obligation(obligation))
                .await?
                .is_some(),
            signed_done,
        })
    }
}

/// A record read again whose key doesn't derive: the store's state is corrupt.
fn store_error(_: StoreFailure) -> crate::PaykitError {
    crate::PaykitError::corrupt()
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
    fn test_open_requests_blocked_sender_never_exempt_as_an_allowee() {
        let mut held = Vec::new();
        for (i, sender) in [[1; 32], [2; 32], [3; 32], [4; 32]].into_iter().enumerate() {
            held.extend(entries(sender, PER_SENDER, AT, i as u8));
        }
        let counts = Counts::of(&held, AT, &[0xff; 32]);
        let allowees = BTreeSet::from([[6; 32]]);
        // An Allowee in force is bound by its own count alone.
        assert_eq!(judge_confirmed(&counts, &[6; 32], &none(), &allowees), None);
        // Blocked too, it is never taken as exempt: the total binds it.
        assert_eq!(
            judge_confirmed(&counts, &[6; 32], &BTreeSet::from([[6; 32]]), &allowees),
            Some(RequestCount::AllSenders)
        );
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
        let read = scan_prefixes(at, Some(at + WINDOW_MS));
        assert_eq!(read.len(), 4);
        assert!(read.contains(&key::open_requests_in(window_of(at - WINDOW_MS + 1))));
        assert!(read.contains(&key::open_requests_in(window_of(at + WINDOW_MS))));
        assert!(!read.contains(&key::open_requests_in(window_of(at - 2 * WINDOW_MS))));
    }

    #[test]
    fn test_open_requests_accepted_no_later_than_a_paid_one_never_counts() {
        let paid = BTreeMap::from([([1; 32], AT)]);
        let entry = |sender, accepted_at_ms| Counted {
            sender,
            accepted_at_ms,
        };
        assert!(!counts_beside(&entry([1; 32], AT - 1), &paid));
        assert!(!counts_beside(&entry([1; 32], AT), &paid));
        assert!(counts_beside(&entry([1; 32], AT + 1), &paid));
        // Another sender's requests, none of which was paid, count.
        assert!(counts_beside(&entry([2; 32], AT - 1), &paid));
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
    fn test_open_requests_named_sighting_is_strong_and_of_its_obligation() {
        use crate::journal::{AttemptFacts, PaidSeen, PaidSource};
        let obligation = [1; 32];
        let seen = |source, obligation| AttemptFacts {
            paid_seen: Some(PaidSeen {
                source,
                obligation,
                first_seen_ms: 1,
            }),
            ..AttemptFacts::default()
        };
        let read = |facts: Option<&AttemptFacts>| {
            state::ObligationPaidSeen::named_sighting(&obligation, facts)
        };
        let signed = seen(PaidSource::SignedDone, obligation);
        assert_eq!(read(Some(&signed)).unwrap(), PaidSource::SignedDone);
        // The method's history is a strong sighting, valid beside the record, but no claim
        // read: admission counts it for nothing, and the record still reads.
        let history = seen(PaidSource::PaidHistory, obligation);
        assert_eq!(read(Some(&history)).unwrap(), PaidSource::PaidHistory);
        // Missing facts, none sighted, a weak sighting or one of another obligation break
        // what the record promises: a corrupt store.
        assert!(read(None).is_err());
        assert!(read(Some(&AttemptFacts::default())).is_err());
        assert!(read(Some(&seen(
            PaidSource::PayerProof { dated: false },
            obligation
        )))
        .is_err());
        assert!(read(Some(&seen(PaidSource::ClaimShowsDone, obligation))).is_err());
        assert!(read(Some(&seen(PaidSource::SignedDone, [2; 32]))).is_err());
    }

    #[test]
    fn test_open_requests_claim_step_shows_an_attempt_only_past_its_first() {
        let key = [1; 32];
        let evidence = |step, settled, signed_done| ObligationEvidence {
            condition: Condition::ClaimStep {
                claim_key: key,
                step,
            },
            settled,
            signed_done,
        };
        assert!(!evidence_shows_attempt(&evidence(0, false, false)));
        assert!(evidence_shows_attempt(&evidence(1, false, false)));
        // The kept SETTLED mark, or a verified signed `done`, shows one whatever view the
        // client holds now.
        assert!(evidence_shows_attempt(&evidence(0, true, false)));
        assert!(evidence_shows_attempt(&evidence(0, false, true)));
    }

    #[test]
    fn test_open_requests_confirmation_to_a_blocked_payee_exempts_its_request_only() {
        use crate::send_holds::{ExemptionReason, SendExemption};
        let (payee, hash) = ([1; 32], [2; 32]);
        assert!(!confirmed_while_blocked(&[], &payee, &hash));
        let confirmed = [SendExemption {
            msg_id: "m".into(),
            reason: ExemptionReason::ConfirmedWhileBlocked {
                payee,
                request_hash: hash,
            },
        }];
        assert!(confirmed_while_blocked(&confirmed, &payee, &hash));
        assert!(!confirmed_while_blocked(&confirmed, &[9; 32], &hash));
        assert!(!confirmed_while_blocked(&confirmed, &payee, &[4; 32]));
    }

    #[test]
    fn test_open_requests_journal_entry_exempts_its_request_only() {
        let (payee, hash) = ([1; 32], [2; 32]);
        let journal = [state::ListedEntry::of(crate::journal::tests::paying(payee, hash)).unwrap()];
        assert!(journal_shows(&journal, &payee, &hash));
        // Another request of the payee, or the same hash from another sender: no exemption.
        assert!(!journal_shows(&journal, &payee, &[3; 32]));
        assert!(!journal_shows(&journal, &[9; 32], &hash));
        assert!(!journal_shows(&[], &payee, &hash));
    }

    #[test]
    fn test_open_requests_seen_mark_exempts_the_users_acceptance_only() {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let mut record = ActivityRecord::new(ActivitySide::Payer, bob.id());
        let asked = request(&bob, &alice, Some(AT));
        let hash = asked.hash();
        record.request = Some(asked);
        let seen = |record: &ActivityRecord| record.to_json().unwrap();
        assert!(!seen_accepted(Some(&seen(&record)), &alice.id(), &bob.id()));
        assert!(!seen_accepted(None, &alice.id(), &bob.id()));
        record.response = Some(alice.message(
            &bob,
            "paykit.payment_request_acceptance",
            vec![hash],
            object(serde_json::json!({ "label": null })),
        ));
        assert!(seen_accepted(Some(&seen(&record)), &alice.id(), &bob.id()));
        assert!(!seen_accepted(Some(&seen(&record)), &alice.id(), &[9; 32]));
        // An executor's acceptance under an Allowance isn't the user's.
        record.allowance_id =
            Some(paykit_lib::AllowanceId::parse("0b6e4d1c-3f2a-4b5e-9c7d-1a2b3c4d5e6f").unwrap());
        assert!(!seen_accepted(Some(&seen(&record)), &alice.id(), &bob.id()));
    }

    #[test]
    fn test_open_requests_attempted_period_outside_the_probes_is_read() {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        // Daily from 2026-01-01, judged at period 40: the probes read periods 0 to 15 and
        // 25 to 56, so period 20 is read only as the seen record lists it attempted.
        const START: u64 = 1_767_225_600;
        let daily = bob.message_accepted(
            &alice,
            "paykit.payment_request",
            object(serde_json::json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "plan-1",
                "proposal_expires_at": null,
                "payment_endpoints": { "btc-lightning-bolt11": "lnbc1" },
                "payment_deadline": { "type": "period_start", "seconds": 3600 },
                "recurrence": {
                    "anchor": "2026-01-01T00:00:00.000Z", "ends_at": null, "every": 1,
                    "starts_at": "2026-01-01T00:00:00.000Z", "unit": "day"
                }
            })),
            crate::testkit::NOW,
            Some(AT),
        );
        let until = (START + 40 * 86_400) * 1000;
        let start_of = |k: u64| START + k * 86_400;
        let as_key = |start: u64| {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&start.to_be_bytes());
            key
        };
        let probed = obligations(&daily, until, &[], as_key);
        assert!(probed.contains(&as_key(start_of(0))));
        assert!(probed.contains(&as_key(start_of(40))));
        assert!(!probed.contains(&as_key(start_of(20))));
        let with_seen = obligations(&daily, until, &[start_of(20)], as_key);
        assert!(with_seen.contains(&as_key(start_of(20))));
        assert_eq!(with_seen.len(), probed.len() + 1);
        // Only the payer's record of a request from the sender names the starts.
        let mut record = ActivityRecord::new(ActivitySide::Payer, bob.id());
        record.request = Some(daily);
        record.attempted_periods = vec![start_of(20)];
        let seen = record.to_json().unwrap();
        assert_eq!(
            seen_attempted(Some(&seen), &alice.id(), &bob.id()),
            vec![start_of(20)]
        );
        assert!(seen_attempted(Some(&seen), &alice.id(), &[9; 32]).is_empty());
        assert!(seen_attempted(None, &alice.id(), &bob.id()).is_empty());
    }

    #[test]
    fn test_open_requests_retained_period_record_outside_the_probes_is_read() {
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        const START: u64 = 1_767_225_600;
        let daily = bob.message_accepted(
            &alice,
            "paykit.payment_request",
            object(serde_json::json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "plan-1",
                "proposal_expires_at": null,
                "payment_endpoints": { "btc-lightning-bolt11": "lnbc1" },
                "payment_deadline": { "type": "period_start", "seconds": 3600 },
                "recurrence": {
                    "anchor": "2026-01-01T00:00:00.000Z", "ends_at": null, "every": 1,
                    "starts_at": "2026-01-01T00:00:00.000Z", "unit": "day"
                }
            })),
            crate::testkit::NOW,
            Some(AT),
        );
        let start_of = |k: u64| START + k * 86_400;
        // Record keys as the client derives them, one per natural key.
        let key_of = |target: &RecordTarget| {
            let mut key = [0u8; 32];
            for (i, byte) in target.natural_key.iter().enumerate() {
                key[i % 32] ^= byte.rotate_left(u32::try_from(i % 8).unwrap());
            }
            Ok(key)
        };
        let hash = daily.hash();
        let request_key = key_of(
            &ActivityTarget::payer(natural_key::request_record(&bob.id(), &hash)).record_target(),
        )
        .unwrap();
        // The payer's Billing Period record of period 20, outside the probes at period 40.
        let mut period = ActivityRecord::new(ActivitySide::Payer, bob.id());
        period.request_hash = Some(hash);
        period.billing_period = Some(paykit_lib::periods::PeriodRef {
            starts_at: start_of(20) * 1000,
            ends_at: start_of(21) * 1000,
        });
        let value = period.to_json().unwrap();
        let period_key = key_of(
            &ActivityTarget::payer(natural_key::period_record(&bob.id(), &hash, start_of(20)))
                .record_target(),
        )
        .unwrap();
        let entry = period_entry(&alice.id(), &key_of, &value, &period_key)
            .unwrap()
            .unwrap();
        assert_eq!(entry, key::period_recorded(&request_key, start_of(20)));
        // Bound to its own key only; a request record is no period record.
        assert!(period_entry(&alice.id(), &key_of, &value, &request_key)
            .unwrap()
            .is_none());
        let mut request = ActivityRecord::new(ActivitySide::Payer, bob.id());
        request.request = Some(daily.clone());
        let seen = request.to_json().unwrap();
        assert!(period_entry(&alice.id(), &key_of, &seen, &request_key)
            .unwrap()
            .is_none());
        // Both admission paths read the period's claim: with the request record not listing
        // it, and with the request record gone.
        let as_key = |start: u64| {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&start.to_be_bytes());
            key
        };
        let until = (START + 40 * 86_400) * 1000;
        for seen in [Some(seen.as_slice()), None] {
            let starts = attempted_starts(seen, &alice.id(), &bob.id(), [entry.clone()]);
            assert_eq!(starts, vec![start_of(20)]);
            assert!(obligations(&daily, until, &starts, as_key).contains(&as_key(start_of(20))));
        }
    }

    #[test]
    fn test_open_requests_notice_never_raised_at_an_earlier_notices_time() {
        let sender = [1; 32];
        let kept = |times: &[u64]| -> Vec<String> {
            times
                .iter()
                .map(|t| key::requests_not_recorded(&sender, *t))
                .collect()
        };
        assert_eq!(distinct_raise(kept(&[]), 10, None), Some(10));
        assert_eq!(distinct_raise(kept(&[10]), 10, None), Some(11));
        assert_eq!(distinct_raise(kept(&[3]), 10, None), Some(10));
        // A notice acknowledged leaves its time in the mark: the next isn't raised at it.
        assert_eq!(distinct_raise(kept(&[]), 10, Some(10)), Some(11));
        assert_eq!(distinct_raise(kept(&[11]), 10, Some(10)), Some(12));
        assert_eq!(distinct_raise(kept(&[]), 10, Some(9)), Some(10));
        // Past the last time a notice can take, none is raised.
        assert_eq!(distinct_raise(kept(&[]), u64::MAX, Some(u64::MAX)), None);
    }

    #[test]
    fn test_open_requests_recording_keeps_the_notice_time_until_service_time_passes_it() {
        let sender = [1; 32];
        let told = RequestsTold {
            told: true,
            raised_at_ms: 10,
        };
        assert_eq!(told_cleared(&sender, None, Some(10)).unwrap(), None);
        let kept = told_cleared(&sender, Some(told), Some(10)).unwrap();
        assert_eq!(
            kept,
            Some(
                state::local_put(
                    &key::requests_told(&sender),
                    &RequestsTold {
                        told: false,
                        raised_at_ms: 10
                    }
                )
                .unwrap()
            )
        );
        let cleared = RequestsTold {
            told: false,
            raised_at_ms: 10,
        };
        assert_eq!(told_cleared(&sender, Some(cleared), None).unwrap(), None);
        assert_eq!(
            told_cleared(&sender, Some(told), Some(11)).unwrap(),
            Some(LocalWrite::Delete {
                key: key::requests_told(&sender).into_bytes()
            })
        );
    }

    #[test]
    fn test_open_requests_far_service_time_scans_the_index_once() {
        // Judged at its acceptance with no later service time: three windows.
        assert_eq!(scan_prefixes(AT, None).len(), 3);
        // A stored request judged a thousand windows later reads the whole index once.
        let far = AT + 1000 * WINDOW_MS;
        assert_eq!(
            scan_prefixes(AT, Some(far)),
            vec![key::OPEN_REQUESTS.to_owned()]
        );
        assert_eq!(
            scan_prefixes(AT, Some(u64::MAX)),
            vec![key::OPEN_REQUESTS.to_owned()]
        );
        // Read whole, the index counts only what counts at the request's own time.
        let mut held = entries([1; 32], 2, AT - WINDOW_MS, 0);
        held.extend(entries([1; 32], 3, far, 5));
        assert_eq!(Counts::of(&held, AT, &[0xff; 32]).of_sender(&[1; 32]), 3);
    }
}
