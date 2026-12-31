//! The block floor (Paykit wire 5.6; Paykit spec 8.1, "Blocked counterparties").
//!
//! A message dropped because the user blocked its sender is asked for again once the sender is
//! unblocked (`marks.rs`). A request that comes back that way is routed to every current payer app
//! of the identity, not only to the app whose mark asked: a newly added app, or one that holds no
//! mark of the sender, can receive it first. So the time before which a one-time request is paid
//! only by hand is identity-shared: the `block_floor` record, one per identity, under `paykit_pay`,
//! which every app that pays holds (Paykit spec 3.1: `paykit_allowance_execute` requires
//! `paykit_pay`). Its floor only rises: a writer raises it, a reader refuses a later write of a
//! lower one, and it never expires. A request created now is dated above every floor, so nothing
//! fresh is held by it.
//!
//! A payer raises the shared floor before it removes a sender from the deny list.
//! When its list read shows another app's unblock, it records the change with the
//! shared raise. A restore that widens the blocked window applies its marks with the floor.
//!
//! - **Applied by every payer app at record creation:** a one-time request whose signed
//!   `created_at` is earlier than the floor plus the clock tolerance opens its record with
//!   `manual_only`, in the receive step and in a later write. The floor an app holds at an
//!   entry may lag a raise made after the one before that entry: a write superseded since is
//!   shown as its stub (Dispatch spec 8.3), and its value comes with the later one.
//! - **Applied before every automatic attempt:** no app pays a one-time request dated before
//!   the floor plus the tolerance automatically, whatever its record holds. Read after the
//!   app's read of the feed, the floor is at least every raise applied before an entry the
//!   app took, so this one holds whatever the order of the apps' reads. And before each
//!   automatic handoff the record is read once more from the Dispatch, after the attempt's
//!   batch and before `Paying` is journaled, at the same time as the deny list and the request
//!   record (`Paykit::read_for_handoff`): a raise the app's copy doesn't hold yet still holds
//!   the handoff. Its answer is at no earlier position than the deny list's, or it is read again
//!   (`Paykit::floor_read_since`), so an unblock is never taken without the raise written
//!   before it. A raise applied after that read is too late for that payment (Paykit spec 14,
//!   "Payment checks").
//! - **Unknown holds:** while the floor can't be read (the payer's records not listed yet, a
//!   value sealed under a key not held, or an unauthenticated delete with none seen before),
//!   every one-time request counts as dated before it.
//! - **Permanent:** the record sits under the permanent policy (Paykit wire 5.1), so no app
//!   deletes it and the service refuses a delete in every generation. A delete the app can
//!   authenticate is the client's refusal or rollback alarm (Dispatch spec 10.1, 10.3.1); one it
//!   can't is the service's word, ignored, keeping the floor seen.
//! - **Rewriting:** while the floor is below the app's loss bound
//!   ([`crate::loss::LossBoundary::bound_ms`], never lowered), whoever wrote it and the record
//!   absent included, over a divergent view and over a value that doesn't read, the floor
//!   *needs rewriting* ([`needs_rewriting`], Paykit wire 5.6, Rewriting the floor): a higher
//!   floor may hide at the lost provider, in an upload, or in that value. Until it is
//!   rewritten every one-time request counts as dated before it. An app holding `paykit_pay`
//!   writes it again by itself at its next receive (`Paykit::rewrite_floor`), or with the
//!   raise it owes, to the highest of the floor seen, the raise, the loss bound and its
//!   latest verified service time plus the tolerance; after a `409 conflict` it reads the
//!   floor again and writes only if it still needs rewriting. An app without `paykit_pay`
//!   writes nothing and waits for one that has it; an app added after the loss keeps no loss
//!   bound and rewrites nothing for it. A divergence seen is kept ([`FloorKept`]) until the
//!   app reads a strictly later write.
//! - **The highest floor seen** is kept in the same record, so an in-place restore from an
//!   earlier backup, or a later lower write, never lowers it.

use paykit_lib::derive::natural_key;
use paykit_lib::records::{BlockFloorRecord, StoredMessage};
use paykit_lib::Body;
use pubky_dispatch_client::app::{
    App, AppEvent, EventId, FeedPosition, KeptReason, OpBatch, RecordContent, RecordRead,
    RecordTarget, SharedRecord, Unopened, EVENT_ID_LEN,
};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{Condition, RecordVersion};
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
use std::sync::atomic::Ordering;

use crate::activity;
use crate::error::{Refusal, Result};
use crate::hold::{Listing, RecordSide};
use crate::loss::LossBoundary;
use crate::paykit::Paykit;
use crate::state::{key, Tx};
use paykit_lib::collections::Collection;

/// Senders whose unblock this app observed, held until the shared raise applies.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingUnblocks {
    pub(crate) to_ms: u64,
    pub(crate) senders: Vec<[u8; 32]>,
}

/// The client's target of the identity's `block_floor` record.
pub(crate) fn floor_target(own: &[u8; 32]) -> RecordTarget {
    RecordTarget::new(
        activity::dispatch_collection(Collection::BlockFloor, None),
        &natural_key::block_floor(own),
    )
}

/// The floor raises this app owes and hasn't written (Paykit wire 5.6, Raising): an unblock's
/// (`bf`), a restore's widening that isn't clean (`rh`) and a `missed` item's widening (`bw/`),
/// from the commit that writes it until a read of the lists shows it holds no blocked sender
/// or its raise applies. Every reader takes them from here: the
/// time owed applies as a floor meanwhile, the asks wait, and the raise is tried again at the
/// next receive. Only an app holding `paykit_pay` owes a raise (Paykit wire 5.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OwedRaises {
    /// The senders an unblock's raise is owed for, in increasing order: their one-time
    /// requests wait and they are asked nothing.
    senders: Vec<[u8; 32]>,
    /// Whether a widening's raise is owed: it names no sender, so no one is asked.
    widening: bool,
    /// Whether a `missed` item's widening waits for its read of the lists, which is due at once.
    unread: bool,
    /// The highest time a raise is owed to, applied as a floor meanwhile.
    to_ms: Option<u64>,
    /// Each raise owed, an unblock's for each sender and each widening's window, named
    /// apart from its time, in increasing order and once each: which raises a retry record
    /// was tried for ([`RaiseRetry`]).
    ids: Vec<RaiseId>,
}

/// One raise owed, as the retry record names it: a digest of what it is and what identifies
/// it, so two raises to the same time stay apart. The unblocks' raise (`bf`) is one, whose
/// series a read of the lists that closes a new unblock starts anew (`Paykit::record_lists`);
/// a restore's widening names which one it is (the one a backup owed, or this restore's)
/// with its start and read; a `missed` item's widening its hold's identifier and the window.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) struct RaiseId(#[serde(with = "pubky_dispatch_core::enc::serde_b64")] [u8; 16]);

impl RaiseId {
    fn of(name: &str) -> Self {
        let digest = pubky_dispatch_core::enc::hash(name.as_bytes());
        let mut id = [0; 16];
        id.copy_from_slice(&digest[..16]);
        Self(id)
    }
}

impl OwedRaises {
    /// The raises `unblocks`, `restore` and `missed` owe.
    pub(crate) fn of(
        unblocks: Option<PendingUnblocks>,
        restore: Option<&crate::hold::RestoreHold>,
        missed: impl IntoIterator<Item = crate::marks::MissedWidening>,
    ) -> Self {
        let restoring: Vec<(u64, RaiseId)> = restore
            .into_iter()
            .flat_map(|hold| {
                let earlier = hold.earlier_widening.clone().map(|owed| ("earlier", owed));
                earlier
                    .into_iter()
                    .chain(hold.widening_owed().map(|owed| ("own", owed)))
            })
            .map(|(which, owed)| {
                let name = format!("restore/{which}/{}/{}", owed.from_ms, owed.read.at_ms);
                // The read's time is the raise's.
                (owed.read.at_ms, RaiseId::of(&name))
            })
            .collect();
        // A widening whose read holds no blocked sender raises nothing; one not read yet may.
        let missed: Vec<_> = missed
            .into_iter()
            .filter(|widening| widening.deny.as_ref().is_none_or(|deny| !deny.is_empty()))
            .collect();
        let unread = missed.iter().any(|widening| widening.deny.is_none());
        let missing = missed.into_iter().flat_map(|widening| {
            let hold = pubky_dispatch_core::enc::b64(widening.id.as_bytes());
            widening.windows.into_iter().map(move |window| {
                let name = format!(
                    "missed/{hold}/{}/{}/{}",
                    window.from_ms, window.until_ms, window.floor_ms
                );
                (window.floor_ms, RaiseId::of(&name))
            })
        });
        let widenings: Vec<(u64, RaiseId)> = restoring.into_iter().chain(missing).collect();
        let (unblock_ms, senders) = match unblocks {
            Some(pending) => (Some(pending.to_ms), pending.senders),
            None => (None, Vec::new()),
        };
        let unblocking = unblock_ms.map(|to_ms| (to_ms, RaiseId::of("unblock")));
        let owed: Vec<(u64, RaiseId)> = unblocking
            .into_iter()
            .chain(widenings.iter().copied())
            .collect();
        let mut ids: Vec<RaiseId> = owed.iter().map(|(_, id)| *id).collect();
        ids.sort_unstable();
        ids.dedup();
        Self {
            widening: !widenings.is_empty(),
            unread,
            to_ms: owed.iter().map(|(to_ms, _)| *to_ms).chain(unblock_ms).max(),
            ids,
            senders,
        }
    }

    /// Whether any raise is owed.
    pub(crate) fn any(&self) -> bool {
        self.to_ms.is_some()
    }

    /// The highest time a raise is owed to, applied as a floor meanwhile.
    pub(crate) fn to_ms(&self) -> Option<u64> {
        self.to_ms
    }

    /// Each raise owed, named apart from its time, in increasing order and once each.
    pub(crate) fn ids(&self) -> &[RaiseId] {
        &self.ids
    }

    /// Whether a `missed` item's widening waits for its read of the lists.
    pub(crate) fn unread(&self) -> bool {
        self.unread
    }

    /// Whether `sender`'s one-time requests wait for an unblock's raise.
    pub(crate) fn holds_one_time_requests_of(&self, sender: &[u8; 32]) -> bool {
        self.senders.binary_search(sender).is_ok()
    }

    /// Whether an ask to `to` waits: while its unblock's raise or any widening's is owed.
    pub(crate) fn holds_asks_to(&self, to: &[u8; 32]) -> bool {
        self.widening || self.holds_one_time_requests_of(to)
    }
}

/// A floor raise this app owes, tried and left unwritten for a cause other than the divergence
/// hold (`rr`): tried again at the next receive after one such try; after a second in a row it
/// waits, one minute, doubling after each further such try, up to 10 minutes, the age the deny
/// list may have before a payment the user starts (Paykit spec 8.1, How fresh the deny list
/// is). A change to the floor record the app holds, or the floor becoming readable, ends the
/// wait and the tries in a row (Paykit wire 5.6, Raising); `floor` names the floor record the
/// app held as it held it ([`floor_state_of`]). The wait paces only raises already tried:
/// `tried` names each raise owed at the last try ([`OwedRaises::ids`]), and a raise owed
/// since, a new unblock's or a new widening's, whatever its time, is tried at the read of the
/// lists it needs, starting the tries anew. The wait is counted from
/// `tried_at_ms`, the last try's time on this device's clock, and derived from `tries`; a
/// clock that went back since ends it, as does a restart, after which the time waited can't
/// be told, so no wait outlasts its own length. The record only paces the tries: one that
/// doesn't read is taken as none.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RaiseRetry {
    tries: u32,
    tried_at_ms: u64,
    tried: Vec<RaiseId>,
    floor: RaiseId,
    ready: FloorReadiness,
}

/// What the floor needs to read for a raise, each part apart, so any one coming ends a wait
/// (Paykit wire 5.6, Raising: the floor becomes readable, its payer records listed or the
/// scope key it waits for held).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FloorReadiness {
    /// The scope keys of the current data epoch held.
    keys: bool,
    /// The payer records listed.
    listed: bool,
    /// The floor's value open and known: taken, not divergent.
    opened: bool,
    /// The loss bound known: no loss followed whose declaration time the client hasn't
    /// given yet ([`BOUND_UNKNOWN`]).
    bound_known: bool,
}

impl FloorReadiness {
    /// Whether a part that wasn't there in `before` is now.
    fn came_since(&self, before: &Self) -> bool {
        (self.keys && !before.keys)
            || (self.listed && !before.listed)
            || (self.opened && !before.opened)
            || (self.bound_known && !before.bound_known)
    }
}

/// The loss bound while the declaration time of the loss isn't known: above every floor, so
/// the floor needs rewriting and nothing is paid automatically, and no rewrite is written,
/// until it is known (Paykit wire 5.6, Rewriting the floor). The client's next receive ends
/// it: it finishes the loss's Register step, which gives the declaration time (Dispatch spec
/// 12.6).
pub(crate) const BOUND_UNKNOWN: u64 = u64::MAX;

/// The most raises a retry record names; one naming more doesn't read, so the raise is tried
/// at each read of the lists rather than paced.
const MAX_RAISES_TRIED: usize = 1024;

/// The first wait, after a second unwritten try in a row.
const FIRST_RAISE_WAIT_MS: u64 = 60_000;
/// The longest wait: the age the deny list may have before a payment the user starts.
const LAST_RAISE_WAIT_MS: u64 = crate::receive::LISTS_REFRESH_MS;

impl RaiseRetry {
    /// The wait after the `tries`th unwritten try in a row: none after the first, one minute
    /// after the second, doubling after each further one, up to the longest.
    fn wait_after(tries: u32) -> u64 {
        let Some(doublings) = tries.checked_sub(2) else {
            return 0;
        };
        1u64.checked_shl(doublings)
            .map_or(u64::MAX, |factor| {
                FIRST_RAISE_WAIT_MS.saturating_mul(factor)
            })
            .min(LAST_RAISE_WAIT_MS)
    }

    /// Whether the record reads as a writer keeps it: at least one try, for raises named once
    /// each in increasing order.
    pub(crate) fn reads(&self) -> bool {
        self.tries > 0
            && self.tried.len() <= MAX_RAISES_TRIED
            && self.tried.windows(2).all(|pair| pair[0] < pair[1])
    }

    /// Whether the wait after the last try is over at `now_ms`, `monotonic_ms` having passed
    /// on this run's monotonic clock since it: at least the wait has passed on either clock,
    /// so a clock set back can't hide time, or the time since can't be told, the clock having
    /// gone back past the try.
    fn waited(&self, now_ms: u64, monotonic_ms: u64) -> bool {
        now_ms
            .checked_sub(self.tried_at_ms)
            .is_none_or(|elapsed| elapsed.max(monotonic_ms) >= Self::wait_after(self.tries))
    }
}

/// The raises owed ([`OwedRaises`]) as the receive step reads them.
pub(crate) fn owed_raises_at(
    cx: &pubky_dispatch_client::app::ReceiveContext<'_>,
) -> std::result::Result<OwedRaises, crate::receive::Fail> {
    use crate::state::{cx_get, cx_scan};
    if !cx
        .cert()
        .scopes()
        .iter()
        .any(|s| s == paykit_lib::scopes::PAY)
    {
        return Ok(OwedRaises::default());
    }
    Ok(OwedRaises::of(
        cx_get(cx, key::BLOCK_FLOOR)?,
        cx_get::<crate::hold::RestoreHold>(cx, key::RESTORE_HOLD)?.as_ref(),
        cx_scan::<crate::marks::MissedWidening>(cx, key::BLOCKED_WIDENINGS)?
            .into_iter()
            .map(|(_, widening)| widening),
    ))
}

/// Whether an ask, rechecked as it is delivered, waits for a raise owed ([`OwedRaises`]) to
/// its recipient (Paykit wire 5.6, Raising).
pub(crate) fn delivery_raise_holds(
    delivery: &pubky_dispatch_client::app::DeliveryView<'_>,
) -> Result<bool> {
    use crate::state::{bound_view_scan, delivery_get, Binder};
    if !delivery
        .cert()
        .scopes()
        .iter()
        .any(|s| s == paykit_lib::scopes::PAY)
    {
        return Ok(false);
    }
    let binder = Binder::for_delivery(delivery);
    let owed = OwedRaises::of(
        delivery_get(delivery, key::BLOCK_FLOOR)?,
        delivery_get::<crate::hold::RestoreHold>(delivery, key::RESTORE_HOLD)?.as_ref(),
        bound_view_scan::<crate::marks::MissedWidening>(
            delivery.local(),
            key::BLOCKED_WIDENINGS,
            &binder,
        )?
        .into_iter()
        .map(|(_, widening)| widening),
    );
    Ok(owed.holds_asks_to(&delivery.message().to))
}

/// What an app knows of the shared floor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SharedFloor {
    /// The floor, `None` with no record.
    Known(Option<u64>),
    /// It can't be read (module docs, "Unknown holds"), for the reason given.
    Unknown(FloorUnknown),
    /// It needs rewriting ([`needs_rewriting`]), with the highest floor the app holds or has
    /// seen, which the rewrite carries.
    Rewrite(Option<u64>),
}

/// Why an app can't read the shared floor: what clears it differs, so what a host is told
/// does too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FloorUnknown {
    /// Not read yet, or not readable for now: the payer's records not listed, a scope key
    /// awaited, a read that failed, or a delete nothing authenticates. A later read tells it,
    /// with no one acting.
    Unread,
    /// The permanent record is deleted by an authenticated write, or absent after it was
    /// seen live with no provider loss to cover it: the rollback alarm's case (Paykit wire
    /// 5.6, Seen floor and permanence).
    Gone,
}

/// What this app keeps of the block floor in its own state (`fk`, Paykit wire 5.6, Seen floor
/// and permanence and Rewriting the floor): the highest floor it has seen and the generation
/// it saw it in, its loss bound, the newest generation it saw the record live in, and the write it held when it last saw
/// the record divergent. A backup carries them, and an in-place restore keeps the higher of
/// the backup's and the installation's ([`FloorKept::with`]). Every member is present in what
/// is stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FloorKept {
    /// The highest floor seen, in Unix milliseconds.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) seen_ms: Option<u64>,
    /// The generation the app saw that floor in, `None` where it couldn't tell: a provider
    /// loss since may have lost it, so a lower floor after it needs rewriting.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) seen_in: Option<u64>,
    /// The app's loss bound, in Unix milliseconds, once it followed a provider loss: the end
    /// of the window it keeps then plus the clock tolerance ([`LossBoundary::bound_ms`]),
    /// never lowered; the floor needs rewriting while it is below it (Paykit wire 5.6,
    /// Rewriting the floor). An app added after a loss has none for it until it follows a
    /// later one.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) loss_bound_ms: Option<u64>,
    /// The newest generation the app followed while it saw the record live: an absence in
    /// that generation, or a later one no provider loss covers, is no lawful absence (Paykit
    /// wire 5.6, Seen floor and permanence).
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) live_in: Option<u64>,
    /// The write the app held, as its generation and version, when it saw the record
    /// divergent: the floor needs rewriting until the app reads a strictly later write.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) divergent_at: Option<[u64; 2]>,
    /// The latest of the client's divergence reports for the record (`AppEvent::
    /// RecordDivergent`) this app has taken, by its event ID's stable bytes. A report
    /// carries the record's key, not the write it showed: it is of the write held when it is
    /// first taken, and the same report again, or an earlier one of the same store, marks no
    /// later write divergent.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) divergent_event: Option<[u8; EVENT_ID_LEN]>,
}

/// Whether `event`, an event ID's stable bytes, is `kept` or earlier in the same store. One of
/// another store, or that doesn't read, is never taken as taken.
fn taken(kept: Option<[u8; EVENT_ID_LEN]>, event: &[u8; EVENT_ID_LEN]) -> bool {
    let parse = |id: &[u8]| EventId::from_bytes(id).ok();
    kept.and_then(|kept| parse(&kept))
        .zip(parse(event))
        .and_then(|(kept, event)| event.cmp_same_store(&kept))
        .is_some_and(|order| order != std::cmp::Ordering::Greater)
}

/// The generation and version of `held`'s write, `[0, 0]` for none.
fn write_of(held: Option<&SharedRecord>) -> [u64; 2] {
    held.map_or([0, 0], |held| {
        [held.version.generation, held.version.version]
    })
}

impl FloorKept {
    /// Both kept: the higher floor seen with its generation, the higher loss bound, the newer
    /// generation live and the later divergent write.
    pub(crate) fn with(self, other: FloorKept) -> FloorKept {
        let (seen_ms, seen_in) = (self.seen_ms, self.seen_in).max((other.seen_ms, other.seen_in));
        FloorKept {
            seen_ms,
            seen_in,
            loss_bound_ms: self.loss_bound_ms.max(other.loss_bound_ms),
            live_in: self.live_in.max(other.live_in),
            divergent_at: self.divergent_at.max(other.divergent_at),
            divergent_event: match (self.divergent_event, other.divergent_event) {
                (Some(mine), Some(theirs)) if !taken(Some(mine), &theirs) => Some(theirs),
                (mine, theirs) => mine.or(theirs),
            },
        }
    }

    /// Whether the client's divergence report `event` is one taken already, or an earlier
    /// one of the same store.
    pub(crate) fn has_taken(&self, event: &EventId) -> bool {
        taken(self.divergent_event, &event.to_bytes())
    }

    /// What `held`, a view of the floor record the app read while it followed `generation`,
    /// adds: its floor and generation when it reads, the generation it is live in, and its
    /// divergence.
    /// `None` for a generation the caller can't tell, as for an installation's copy at a
    /// restore.
    pub(crate) fn of_view(held: &SharedRecord, generation: Option<u64>) -> FloorKept {
        let value = held.content.value();
        let seen_ms = value
            .and_then(|value| BlockFloorRecord::read(value).ok())
            .map(|record| record.floor_ms);
        FloorKept {
            seen_ms,
            seen_in: seen_ms.and(generation),
            loss_bound_ms: None,
            live_in: value.and(generation),
            divergent_at: held.divergent.then(|| write_of(Some(held))),
            divergent_event: None,
        }
    }

    /// The floor seen alone in `held`, a write the client held as seen: its floor when it
    /// reads, with the generation of a write a proof or a verified stub dates.
    pub(crate) fn seen_of(held: &SharedRecord) -> FloorKept {
        let seen_ms = held
            .content
            .value()
            .and_then(|value| BlockFloorRecord::read(value).ok())
            .map(|record| record.floor_ms);
        FloorKept {
            seen_ms,
            seen_in: seen_ms.and(held.authenticated.then_some(held.version.generation)),
            ..FloorKept::default()
        }
    }

    /// The floor seen alone in `mark`, the client's seen mark of the floor record, which
    /// carries no generation ([`crate::PaykitProtocol`]'s `record_seen`).
    pub(crate) fn of_mark(mark: Option<&[u8]>) -> FloorKept {
        FloorKept {
            seen_ms: mark
                .and_then(|mark| BlockFloorRecord::read(mark).ok())
                .map(|record| record.floor_ms),
            ..FloorKept::default()
        }
    }

    /// The divergence alone, as the client's event reports it, over `held`, the write the app
    /// holds then.
    pub(crate) fn divergent(held: Option<&SharedRecord>) -> FloorKept {
        FloorKept {
            divergent_at: Some(write_of(held)),
            ..FloorKept::default()
        }
    }

    /// What is kept once `held` is read: a divergence it doesn't show ends once its write is
    /// strictly later than the one held when the divergence was seen. A delete nothing
    /// authenticates is only the service's word, and ends nothing.
    fn after_view(mut self, held: &SharedRecord) -> FloorKept {
        let unauthenticated_delete =
            !held.authenticated && matches!(held.content, RecordContent::Deleted);
        if !held.divergent
            && !unauthenticated_delete
            && self
                .divergent_at
                .is_some_and(|at| write_of(Some(held)) > at)
        {
            self.divergent_at = None;
        }
        self
    }

    /// Whether the record is absent with no provider loss to explain it: it was seen live in
    /// a generation that `lost`, the generation the newest own `identity.json` names lost,
    /// doesn't cover (Paykit wire 5.6, Seen floor and permanence). A caller that can't tell
    /// the loss passes `None`, which takes every absence after a live floor as unlawful.
    pub(crate) fn absence_unlawful(&self, lost: Option<u64>) -> bool {
        self.live_in
            .is_some_and(|live| lost.is_none_or(|lost| lost < live))
    }

    /// Whether nothing is kept: no writer stores this ([`FloorKept::write`]).
    pub(crate) fn is_empty(&self) -> bool {
        *self == FloorKept::default()
    }

    /// The local write that keeps `self` (`fk`), the one every writer of it uses: a put, or
    /// the key's delete once nothing is kept, as when a divergence alone ends. So no stored
    /// value is one that its own check refuses.
    pub(crate) fn write(&self) -> Result<pubky_dispatch_client::app::LocalWrite> {
        if self.is_empty() {
            Ok(pubky_dispatch_client::app::LocalWrite::Delete {
                key: key::FLOOR_KEPT.as_bytes().to_vec(),
            })
        } else {
            crate::state::local_put(key::FLOOR_KEPT, self)
        }
    }

    /// `self`, with the generation of the floor seen unknown when `record_seen`, the floor of
    /// the mark of the newest value the app took, is higher than the floor kept: the kept
    /// generation is that of a lower floor.
    fn paired_with(self, record_seen: Option<u64>) -> FloorKept {
        if record_seen > self.seen_ms {
            FloorKept {
                seen_in: None,
                ..self
            }
        } else {
            self
        }
    }
}

/// The floor record as this app's client shows it, mapped once to what the service holds
/// now (Paykit wire 5.6, Seen floor and permanence and Rewriting the floor). The floor this
/// app has seen is apart: the mark of the newest value it took and what it keeps
/// ([`FloorKept`]). Every floor decision reads the record through this. The client's states:
///
/// | The client holds | `held` | `refused_lower` | The service holds |
/// |---|---|---|---|
/// | no record | `None` | no | no record |
/// | a record absent there since: a `404` the client took as current (its condition at version none), or, after a loss with the payer records listed, a write still applied at the lost generation or before (its condition names that application), which the replacement's listing left out | `None` | no | no record |
/// | a write it took | the write | no | that write |
/// | a later write it refused as a lower floor ([`crate::protocol::LOWER_FLOOR`], the newest write it flagged for the record, at the version its condition names): `flagged`, the content the higher floor it trusts | the record | yes | a lower floor than the content |
/// | a later write it refused by another rule (`flagged`), or didn't take (`not_taken`) | the record | no | a write the app can't build on |
/// | a divergent record | the record | no | a write that may be lost |
/// | a value sealed under a key it doesn't hold | the record | no | a floor not read yet |
/// | a delete, authenticated or not | the record | no | a delete |
///
/// Its inputs, and what each decides:
///
/// | Input | From | Decides |
/// |---|---|---|
/// | the held content | the client's held record | the floor the app trusts, read by [`shared_floor_of`] and [`needs_rewriting`] |
/// | gone | the condition at version none (a `404` the client took as current) | no record |
/// | the revision and its generation | the condition `RecordCurrent`, with the lost generation and the payer listing | no record, for a write at or before the lost generation once the payer records are listed |
/// | the kept reason | [`Paykit::floor_read_now`]'s answer | `NotFound`: alarm or no record as above; any other, `Refused` included, which the client also gives for an answer about another record: nothing read |
/// | the flagged write and its version | inside a read, the outcome of the client's newest regression check of the floor in that read, when it names the write the client flagged: one built on the version the app holds, judged against the mark the step reads (`Continuity::floor_verdict`); otherwise `App::flagged_writes`, the newest for the key | `refused_lower` when its reason is [`crate::protocol::LOWER_FLOOR`] at the condition's version. The client keeps no value of a refused write: with a loss bound, a refused lower write counts as below it |
/// | the loss and its bound | the newest own `identity.json`, [`FloorKept::loss_bound_ms`] | with the view, in [`needs_rewriting`]: a loss since the floor seen, or a floor below the bound, is rewritten |
#[derive(Clone, Copy, Debug)]
pub(crate) struct FloorView<'a> {
    /// The record the service holds, as the app holds it: `None` for no record there.
    pub(crate) held: Option<&'a SharedRecord>,
    /// Whether the service's current write is one the app refused as a lower floor.
    pub(crate) refused_lower: bool,
}

impl<'a> FloorView<'a> {
    /// The view of `held`, the record as the client holds it, with `condition`, the
    /// condition its next write carries (`App::record_condition`), `refused_lower_at`, the
    /// version of the newest write the client flagged for the record when its reason is a
    /// lower floor ([`Paykit::floor_refused_lower`]), `lost`, the generation the newest own
    /// `identity.json` names lost, and `listed`, whether the payer records are listed.
    pub(crate) fn of(
        held: Option<&'a SharedRecord>,
        condition: &Condition,
        refused_lower_at: Option<RecordVersion>,
        lost: Option<u64>,
        listed: bool,
    ) -> Self {
        let at = |version: RecordVersion| matches!(condition, Condition::RecordVersion { version: at, .. } if *at == version);
        // Absent at the service since the client held it: the next write creates it. A
        // write the replacement holds is applied there, at a generation after the lost one;
        // one still applied at or before it, once the payer records are listed, is a write
        // the listing left out.
        let unlisted_since_loss = listed
            && matches!(
                (condition, lost),
                (Condition::RecordCurrent { revision, .. }, Some(lost)) if revision.generation <= lost
            );
        let held = held.filter(|_| !at(RecordVersion::NONE) && !unlisted_since_loss);
        FloorView {
            held,
            refused_lower: held.is_some_and(|held| held.flagged)
                && refused_lower_at.is_some_and(at),
        }
    }

    /// The floor the content the app holds carries, when it reads.
    fn floor(&self) -> Option<u64> {
        self.held
            .and_then(|held| held.content.value())
            .and_then(|value| BlockFloorRecord::read(value).ok())
            .map(|record| record.floor_ms)
    }
}

/// A record the client holds, taken as the service's own: no absence, no lower write refused.
impl<'a> From<Option<&'a SharedRecord>> for FloorView<'a> {
    fn from(held: Option<&'a SharedRecord>) -> Self {
        FloorView {
            held,
            refused_lower: false,
        }
    }
}

/// Whether the floor record as `view` shows it needs rewriting (Paykit wire 5.6, Rewriting
/// the floor), with `kept`, what this app keeps of the floor, its loss bound `bound`, `seen`,
/// the highest floor seen, and `lost`, the generation the newest own `identity.json` names
/// lost: a floor below the loss bound, or below the floor seen with a loss since the app saw
/// that one, the record absent included, whoever wrote it; a divergence seen until a later
/// write; a value that doesn't read; and a write the app refused or didn't take, which it
/// builds on, but a lower floor with no loss since the floor seen, which stays ignored. A
/// lower write refused holds a floor the app can't read, lower than the one it trusts: with a
/// loss bound it may be below it, so it needs rewriting then.
pub(crate) fn needs_rewriting<'a>(
    view: impl Into<FloorView<'a>>,
    seen: Option<u64>,
    kept: &FloorKept,
    lost: Option<u64>,
    bound: Option<u64>,
) -> bool {
    let view = view.into();
    let (held, current) = (view.held, view.floor());
    let below = bound
        .is_some_and(|bound| view.refused_lower || current.is_none_or(|current| current < bound));
    let lower =
        view.refused_lower || seen.is_some_and(|seen| current.is_none_or(|current| current < seen));
    // Seen in a generation the loss covers, or one the app can't tell.
    let lost_since = lost.is_some_and(|lost| kept.seen_in.is_none_or(|seen_in| seen_in <= lost));
    let lowered = lower && lost_since;
    let untrusted = held.is_some_and(|held| {
        held.divergent
            // A lower floor refused stays ignored; any other write refused or not taken is
            // one the app can't build on.
            || ((held.flagged || held.not_taken) && !view.refused_lower)
            || (current.is_none() && !matches!(held.content, RecordContent::Deleted))
    });
    below || lowered || untrusted || kept.divergent_at.is_some()
}

/// The floor of the record `held`, with `seen`, the mark of the newest value the app took that
/// reads (`Protocol::record_seen`), and `kept`, what the app keeps of the floor: the highest of
/// them, needing rewriting where [`needs_rewriting`] says so. An unauthenticated delete keeps
/// the floor seen; with none seen, it can't be read, as a value sealed under a key not held
/// can't. An authenticated delete, and no record after the app saw one live in a generation
/// `lost` doesn't cover, are the rollback alarm's (Paykit wire 5.6, Seen floor and
/// permanence). `bound` is the app's loss bound ([`Paykit::loss_bound`]).
pub(crate) fn shared_floor_of<'a>(
    view: impl Into<FloorView<'a>>,
    seen: Option<&[u8]>,
    kept: FloorKept,
    lost: Option<u64>,
    bound: Option<u64>,
) -> SharedFloor {
    let view = view.into();
    let held = view.held;
    let read = |value: &[u8]| {
        BlockFloorRecord::read(value)
            .ok()
            .map(|record| record.floor_ms)
    };
    let record_seen = seen.and_then(read);
    let kept = kept.paired_with(record_seen);
    let seen = record_seen.max(kept.seen_ms);
    let current = view.floor();
    match held.map(|held| (&held.content, held.authenticated)) {
        None if kept.absence_unlawful(lost) => return SharedFloor::Unknown(FloorUnknown::Gone),
        Some((RecordContent::Deleted, true)) => return SharedFloor::Unknown(FloorUnknown::Gone),
        // Sealed under a key the app doesn't hold yet: it opens once the key comes.
        Some((RecordContent::Unreadable(Unopened::KeyNotHeld { .. }), _)) => {
            return SharedFloor::Unknown(FloorUnknown::Unread)
        }
        // Only the service's word: a later read authenticates it or shows a value.
        Some((RecordContent::Deleted, false)) if seen.is_none() => {
            return SharedFloor::Unknown(FloorUnknown::Unread)
        }
        _ => {}
    }
    let highest = current.max(seen);
    if needs_rewriting(view, seen, &kept, lost, bound) {
        SharedFloor::Rewrite(highest)
    } else {
        SharedFloor::Known(highest)
    }
}

/// The record a raise is built on, so every member the writer doesn't know is written back
/// as read (Paykit wire 5). For a readable floor use its current value, falling back to the
/// mark for malformed content.
fn write_base(held: Option<&[u8]>, seen: Option<&[u8]>, floor: Option<u64>) -> BlockFloorRecord {
    let read = |value: &[u8]| BlockFloorRecord::read(value).ok();
    held.and_then(read)
        .or_else(|| seen.and_then(read))
        .unwrap_or_else(|| BlockFloorRecord::new(floor.unwrap_or(0)))
}

/// The floor record `held` as the app holds it, for the retry record to tell a change by
/// ([`RaiseRetry`]): none, or its standing (authenticated, writer, date, refused, not taken, a
/// different write at its version, divergent) and its content, with `condition`, the exact
/// write the next write builds on as the client names it (`App::record_condition`): its
/// version, or the application a recovery installed at a version two uploads can share.
fn floor_state_of(held: Option<&SharedRecord>, condition: &Condition) -> RaiseId {
    let base = match condition {
        Condition::RecordCurrent {
            revision, deleted, ..
        } => format!(
            "current/{}/{}/{}/{deleted}",
            revision.generation,
            revision.seq,
            pubky_dispatch_core::enc::b64(&revision.item_hash)
        ),
        Condition::RecordVersion { version, .. } => {
            format!("version/{}/{}", version.generation, version.version)
        }
        other => format!("{other:?}"),
    };
    let held = held.map(|held| {
        let content = match &held.content {
            RecordContent::Value(value) => format!(
                "value/{}",
                pubky_dispatch_core::enc::b64(&pubky_dispatch_core::enc::hash(value))
            ),
            RecordContent::Deleted => "deleted".to_string(),
            RecordContent::Unreadable(unopened) => format!("unread/{unopened:?}"),
        };
        format!(
            "{}/{}/{}/{}/{:?}/{}/{}/{}/{}/{content}",
            held.version.generation,
            held.version.version,
            held.authenticated,
            pubky_dispatch_core::enc::b64(&held.writer),
            held.written_at_ms,
            held.flagged,
            held.not_taken,
            held.different_write_at_held_version,
            held.divergent,
        )
    });
    RaiseId::of(&format!("floor/{base}/{held:?}"))
}

/// What the app keeps of the floor once the client takes `observation`, a readable write of
/// the floor record, in the commit that takes it (Paykit wire 5.6, Seen floor and
/// permanence): the floor seen with its generation, and a divergence it ends, and whether
/// that changes what is kept. `None` for a record that isn't this identity's floor.
pub(crate) fn observe(
    observation: &pubky_dispatch_client::app::RecordObservation<'_>,
    cx: &pubky_dispatch_client::app::ReceiveContext<'_>,
) -> std::result::Result<Option<(FloorKept, bool)>, pubky_dispatch_client::app::StoreFailure> {
    let corrupt = || {
        pubky_dispatch_client::app::StoreFailure::of_entry(
            pubky_dispatch_client::error::StoreError::Corrupt,
        )
    };
    let held = observation.record;
    if cx.record_key(&floor_target(&cx.identity())).ok() != Some(held.key) {
        return Ok(None);
    }
    // A store failure keeps its own class, as for the receive step: one that fails for now
    // holds the client's commit to a later read; only a value that doesn't read is corrupt.
    let kept = crate::state::cx_get::<FloorKept>(cx, key::FLOOR_KEPT)
        .map_err(|fail| match fail {
            crate::receive::Fail::Store(failure) => failure,
            _ => corrupt(),
        })?
        .unwrap_or_default();
    // The generation of a write a proof or a verified stub dates; the service's word
    // alone dates none ([`Paykit::keep_floor_view`]).
    let generation = held.authenticated.then_some(held.version.generation);
    // The write the client held before this one, an unauthenticated upload it never told
    // included, and the client's seen mark, which only rises: whatever value the client
    // replaces is kept in the same commit (Paykit wire 5.6, Seen floor and permanence).
    let mark =
        cx.record_seen(&held.key)
            .map_err(|error| match crate::receive::Fail::from(error) {
                crate::receive::Fail::Store(failure) => failure,
                _ => corrupt(),
            })?;
    let mut after = kept.with(FloorKept::of_mark(mark.as_deref()));
    if let Some(previous) = observation.previous {
        after = after.with(FloorKept::seen_of(previous));
    }
    let after = after
        .with(FloorKept::of_view(held, generation))
        .after_view(held);
    Ok(Some((after, after != kept)))
}

/// Whether the floor applies to `stored`: a one-time request (module docs).
pub(crate) fn floor_applies(stored: &StoredMessage) -> bool {
    matches!(stored.body(), Body::PaymentRequest(r) if !r.is_recurring())
}

/// The floor record as the Dispatch holds it now ([`Paykit::floor_read_now`]).
pub(crate) struct FloorRead {
    /// The Dispatch's current write, `None` when it holds no record.
    record: Option<SharedRecord>,
    /// The position of the signed head the answer was verified at.
    head: Option<FeedPosition>,
}

/// The floor as a list read takes it once for all its records ([`Paykit::floor_holds_with`]).
pub(crate) struct FloorReads {
    shared: SharedFloor,
    owed: Option<u64>,
    settled: std::collections::BTreeSet<[u8; 32]>,
}

/// Whether `stored`, a one-time request, is dated before the floor (module docs): its signed
/// `created_at` is earlier than the higher of `shared` and `owed`, the raise this app owes,
/// plus the clock tolerance. An unknown floor holds every one.
pub(crate) fn dated_before(stored: &StoredMessage, shared: SharedFloor, owed: Option<u64>) -> bool {
    if !floor_applies(stored) {
        return false;
    }
    let SharedFloor::Known(floor) = shared else {
        // A floor not known, or one that needs rewriting, holds every one-time request.
        return true;
    };
    let created = stored.message().created_at_ms;
    [floor, owed]
        .into_iter()
        .flatten()
        .any(|time| created < time.saturating_add(CLOCK_TOLERANCE_MS))
}

impl Paykit {
    /// The shared floor as this app holds it now (module docs).
    pub(crate) async fn shared_floor(&self) -> Result<SharedFloor> {
        if self.side_unlisted(RecordSide::Payer).await? {
            return Ok(SharedFloor::Unknown(FloorUnknown::Unread));
        }
        let key = self.app.record_key(&floor_target(&self.identity()))?;
        let held = self.app.shared_record(&key).await?;
        self.floor_of_read(&key, held.as_ref()).await
    }

    /// The floor `held` shows, the record as the client holds it ([`FloorView`]), with the
    /// floor seen and what this app keeps of it.
    async fn floor_of_read(
        &self,
        key: &[u8; 32],
        held: Option<&SharedRecord>,
    ) -> Result<SharedFloor> {
        let kept = self.floor_kept().await?;
        let seen = self.app.record_seen(key).await?;
        let lost = self.app.own_identity().body().recovery_from;
        let bound = self.loss_bound(&kept).await?;
        let view = self.floor_view(key, held, &kept).await?;
        Ok(shared_floor_of(view, seen.as_deref(), kept, lost, bound))
    }

    /// The floor record `held`, as the client holds it at `key`, mapped to what the service
    /// holds now ([`FloorView`]), with `kept`, what this app keeps of the floor. A record held
    /// whose absence would be unlawful is never taken as absent: the client raises the
    /// rollback alarm for it instead. Otherwise the condition the client gives the next write
    /// tells an absence since, and the refused writes it keeps a lower floor refused.
    pub(crate) async fn floor_view<'a>(
        &self,
        key: &[u8; 32],
        held: Option<&'a SharedRecord>,
        kept: &FloorKept,
    ) -> Result<FloorView<'a>> {
        let Some(record) = held else {
            return Ok(FloorView::from(None));
        };
        let lost = self.app.own_identity().body().recovery_from;
        if kept.absence_unlawful(lost) && !record.flagged {
            return Ok(FloorView::from(held));
        }
        let condition = self.app.record_condition(key).await?;
        let refused = if record.flagged {
            self.floor_refused_lower(key).await?
        } else {
            None
        };
        let listed = lost.is_some() && !self.side_unlisted(RecordSide::Payer).await?;
        Ok(FloorView::of(held, &condition, refused, lost, listed))
    }

    /// The version of the newest write the client flagged for the floor record at `key`, when
    /// it refused it as a lower floor ([`crate::protocol::LOWER_FLOOR`]; Paykit wire 5.6, Seen
    /// floor and permanence). A record's refused writes are kept from the lowest version up,
    /// so the newest is the current write the client holds `flagged`.
    pub(crate) async fn floor_refused_lower(
        &self,
        key: &[u8; 32],
    ) -> Result<Option<RecordVersion>> {
        let newest = self
            .app
            .flagged_writes()
            .await?
            .into_iter()
            .filter(|flagged| flagged.key == *key)
            .max_by_key(|flagged| flagged.version);
        Ok(newest
            .filter(|flagged| flagged.reason == crate::protocol::LOWER_FLOOR)
            .map(|flagged| flagged.version))
    }

    /// Start the continuity copy of what this app has seen of the floor from what it keeps,
    /// every member from its one source: the generation from `fk`, and the version of a lower
    /// floor the client refused from the client's flagged write of the record it holds
    /// ([`Paykit::floor_refused_lower`]). The bound of the `missed` items' hold starts again
    /// with them, from `mh`. Used wherever the copy starts again: a load, a restore, and a
    /// receive that failed after commits the copy may not have followed.
    pub(crate) async fn start_floor_seen(&mut self) -> Result<()> {
        let seen_in = self.floor_kept().await?.seen_in;
        let key = self.app.record_key(&floor_target(&self.identity()))?;
        let refused_lower = match self.app.shared_record(&key).await? {
            Some(held) if held.flagged => self.floor_refused_lower(&key).await?,
            _ => None,
        };
        let missed_bound = self.missed_bound().await?;
        self.protocol.keep_floor_seen(seen_in, refused_lower);
        self.protocol.keep_missed_bound(missed_bound);
        Ok(())
    }

    /// Keep `kept` as what this app keeps of the floor (`fk`), through its one write
    /// ([`FloorKept::write`]).
    async fn keep_floor(&mut self, kept: &FloorKept) -> Result<()> {
        let mut tx = Tx::default();
        tx.extend(vec![kept.write()?]);
        self.local_commit(tx).await
    }

    /// This app's loss bound (Paykit wire 5.6, Rewriting the floor), from what it keeps and
    /// the loss its client follows now ([`crate::loss::loss_bound_of`]).
    pub(crate) async fn loss_bound(&self, kept: &FloorKept) -> Result<Option<u64>> {
        if self.app.own_identity().body().recovery_from.is_none() && kept.loss_bound_ms.is_none() {
            return Ok(None);
        }
        let window = self.local_get::<LossBoundary>(key::LOSS_BOUNDARY).await?;
        let following = self
            .app
            .recovery_info()
            .await?
            .map(|info| LossBoundary::of(&info.loss).over(window.as_ref()));
        Ok(crate::loss::loss_bound_of(
            kept,
            window.as_ref(),
            following.as_ref(),
        ))
    }

    /// What this app keeps of the floor ([`FloorKept`]).
    pub(crate) async fn floor_kept(&self) -> Result<FloorKept> {
        Ok(self
            .local_get::<FloorKept>(key::FLOOR_KEPT)
            .await?
            .unwrap_or_default())
    }

    /// Keep what `held`, a view of the floor record this app read, adds to what it keeps:
    /// a higher floor, or the divergence it shows, durably, before the view is acted on, and
    /// end a divergence kept once it shows a strictly later write (module docs). Writes nothing
    /// when it changes nothing. An authenticated copy shows the record live in its write's own
    /// generation; an unauthenticated one, such as a recovery upload, shows a generation only
    /// when `answered_now`, a read the current service answered now, and then the generation
    /// the app follows (Paykit wire 5.6, Seen floor and permanence). So a floor seen only
    /// through a listing or the feed as an upload raises no absence alarm after a fresh-device
    /// restore, while its highest floor seen still holds.
    pub(crate) async fn keep_floor_view(
        &mut self,
        held: &SharedRecord,
        answered_now: bool,
    ) -> Result<()> {
        if held.key != self.app.record_key(&floor_target(&self.identity()))? {
            return Ok(());
        }
        let generation = if held.authenticated {
            Some(held.version.generation)
        } else {
            answered_now.then(|| self.app.service_cursor().generation)
        };
        let kept = self.floor_kept().await?;
        // The client's seen mark of the floor only rises, in the client's own commit, so a
        // floor it took without telling Paykit, as from a recovery upload, is kept from it
        // whenever a keep runs ([`crate::PaykitProtocol`]'s `record_seen`).
        let mark = self.app.record_seen(&held.key).await?;
        let mut after = kept
            .with(FloorKept::of_mark(mark.as_deref()))
            .with(FloorKept::of_view(held, generation))
            .after_view(held);
        // A divergent view is the write the client's pending reports of the record are of:
        // taken with it, they mark no later write.
        if held.divergent {
            if let Some(event) = self.pending_floor_report(&held.key).await? {
                if !after.has_taken(&event) {
                    after.divergent_event = Some(event.to_bytes());
                }
            }
        }
        if after != kept {
            self.keep_floor(&after).await?;
        }
        // For the receive step, which can't read the client's refused writes, and the
        // regression check: kept in the continuity copy, their one owner.
        let refused_lower = if held.flagged {
            self.floor_refused_lower(&held.key).await?
        } else {
            None
        };
        self.protocol.keep_floor_seen(after.seen_in, refused_lower);
        let lost = self.app.own_identity().body().recovery_from;
        // Never false where the full check (`floor_of_read`) is true: every case after a loss,
        // where the client's loss adds to the bound kept, is read again, and a write the app
        // refused counts here whatever its reason.
        self.floor_rewrite_due = lost.is_some()
            || needs_rewriting(Some(held), after.seen_ms, &after, lost, after.loss_bound_ms);
        Ok(())
    }

    /// Keep the divergence the client reported for the floor record, over the write held now,
    /// durably, before the report is taken (Paykit wire 5.6, Rewriting the floor).
    ///
    /// The report is of the write held when it is first taken, here or with the divergent
    /// view it came with ([`Paykit::keep_floor_view`]): `event`, taken already or earlier
    /// than one taken, marks nothing, so a write that followed it, the app's own included,
    /// is never marked for it (Paykit wire 5.6, Rewriting the floor: a strictly later write
    /// ends the mark).
    pub(crate) async fn keep_floor_divergent(&mut self, event: &EventId) -> Result<()> {
        let kept = self.floor_kept().await?;
        if kept.has_taken(event) {
            return Ok(());
        }
        self.floor_rewrite_due = true;
        let key = self.app.record_key(&floor_target(&self.identity()))?;
        let held = self.app.shared_record(&key).await?;
        let after = FloorKept {
            divergent_event: Some(event.to_bytes()),
            ..kept.with(FloorKept::divergent(held.as_ref()))
        };
        if after != kept {
            self.keep_floor(&after).await?;
        }
        Ok(())
    }

    /// The latest of the client's pending divergence reports for the floor record at `key`.
    async fn pending_floor_report(&mut self, key: &[u8; 32]) -> Result<Option<EventId>> {
        let mut latest: Option<EventId> = None;
        for pending in self.app.pending_duty_events().await? {
            if let AppEvent::RecordDivergent { id, key: at, .. } = pending.event {
                let later = latest.is_none_or(|kept| {
                    id.cmp_same_store(&kept) == Some(std::cmp::Ordering::Greater)
                });
                if at == *key && later {
                    latest = Some(id);
                }
            }
        }
        Ok(latest)
    }

    /// Keep what the app holds of the floor now: the record as the client holds it, and a
    /// divergence the client reported that Paykit hasn't taken yet (a pending
    /// `AppEvent::RecordDivergent`), so a view a listing, the feed or a `409` showed is kept
    /// before any later read replaces it (module docs). Run before every floor decision that
    /// reads the Dispatch again, before every write, at a load, at each receive's end and
    /// before a backup.
    pub(crate) async fn keep_held_floor(&mut self) -> Result<()> {
        self.keep_held_floor_listed(None).await
    }

    /// [`Paykit::keep_held_floor`] with `listing` as a receive read it, or read here when it
    /// is needed.
    pub(crate) async fn keep_held_floor_listed(&mut self, listing: Option<&Listing>) -> Result<()> {
        self.keep_added_app_loss().await?;
        let key = self.app.record_key(&floor_target(&self.identity()))?;
        if let Some(held) = self.app.shared_record(&key).await? {
            self.keep_floor_view(&held, false).await?;
        } else {
            // The continuity copy follows `fk` with no record held too, as `keep_floor_view`
            // keeps it with one.
            let kept = self.floor_kept().await?;
            self.protocol.keep_floor_seen(kept.seen_in, None);
            let lost = self.app.own_identity().body().recovery_from;
            self.floor_rewrite_due = lost.is_some();
            if self.holds("paykit_pay")
                && self.app.alarm().is_none()
                && !match listing {
                    Some(listing) => listing.side_unlisted(RecordSide::Payer, self.app.cert()),
                    None => self.side_unlisted(RecordSide::Payer).await?,
                }
            {
                // Listed and absent, at an app whose certificate reads the floor, after a
                // floor seen live with no provider loss to explain it: the rollback alarm
                // (Paykit wire 5.6, Seen floor and permanence, an authorized reader). The
                // alarm then holds what it holds; this keep goes on.
                self.floor_rewrite_due |=
                    kept.divergent_at.is_some() || kept.loss_bound_ms.is_some();
                if kept.absence_unlawful(lost) {
                    self.app
                        .raise_rollback(crate::protocol::BACKUP_NAME, ABSENT_FLOOR)
                        .await?;
                }
            }
        }
        if let Some(event) = self.pending_floor_report(&key).await? {
            self.keep_floor_divergent(&event).await?;
        }
        Ok(())
    }

    /// The raises this app owes and hasn't written ([`OwedRaises`]).
    pub(crate) async fn owed_raises(&self) -> Result<OwedRaises> {
        if !self.holds("paykit_pay") {
            return Ok(OwedRaises::default());
        }
        Ok(OwedRaises::of(
            self.local_get(key::BLOCK_FLOOR).await?,
            self.local_get::<crate::hold::RestoreHold>(key::RESTORE_HOLD)
                .await?
                .as_ref(),
            self.local_scan::<crate::marks::MissedWidening>(key::BLOCKED_WIDENINGS)
                .await?
                .into_iter()
                .map(|(_, widening)| widening),
        ))
    }

    /// The highest time a raise this app owes is to, applied as a floor meanwhile (module docs).
    async fn owed_floor(&self) -> Result<Option<u64>> {
        Ok(self.owed_raises().await?.to_ms())
    }

    /// Whether an ask to `to` waits for a raise this app owes: its unblock's, or any widening's,
    /// until it is written (Paykit wire 5.6, Raising).
    pub(crate) async fn raise_holds_asks_to(&self, to: &[u8; 32]) -> Result<bool> {
        Ok(self.owed_raises().await?.holds_asks_to(to))
    }

    /// Refuse an ask to `to` while a raise this app owes isn't written ([`OwedRaises`]): it is
    /// asked nothing until then (Paykit wire 5.6, Raising).
    pub(crate) async fn refuse_while_raise_owed_to(&self, to: &[u8; 32]) -> Result<()> {
        if self.raise_holds_asks_to(to).await? {
            // The next receive tries the raise owed again.
            return Err(Refusal::NotNow(crate::NotNowReason::EarlierWriteUnresolved(
                "Paykit wire 5.6: no one is asked while a floor raise this app owes isn't \
                 written",
            ))
            .into());
        }
        Ok(())
    }

    /// Whether the lists are due for a raise this app owes: while a `missed` item's widening
    /// waits for its read, and while a raise is owed that doesn't wait. It goes with that read,
    /// at the next receive (Paykit wire 5.6, Raising).
    pub(crate) async fn raise_owed(&self) -> Result<bool> {
        let owed = self.owed_raises().await?;
        if owed.unread() {
            return Ok(true);
        }
        // One read of the lists in a pass tries the raise; a `missed` item taken after it
        // still has its own read, above.
        if self.lists_read_this_pass {
            return Ok(false);
        }
        if !owed.any() {
            return Ok(false);
        }
        Ok(!self.raise_waits().await?)
    }

    /// Whether a raise or a rewrite left unwritten in a row waits now, so no lists or floor
    /// are read for it and no read of the lists made for another cause tries it
    /// ([`RaiseRetry`]).
    async fn raise_waits(&self) -> Result<bool> {
        let Some(retry) = self.raise_retry().await? else {
            return Ok(false);
        };
        Ok(!self.retry_due(&retry).await?)
    }

    /// The raise this app left unwritten, as kept (`rr`).
    async fn raise_retry(&self) -> Result<Option<RaiseRetry>> {
        match self.local_get(key::RAISE_RETRY).await {
            // It only paces the tries: one that doesn't read is none, so the raise is tried
            // at once and a fresh record written.
            Err(error) if error.is_corrupt_state() => Ok(None),
            result => result,
        }
    }

    /// The floor record the app holds, named as it holds it ([`floor_state_of`]).
    async fn held_floor_state(&self) -> Result<RaiseId> {
        let key = self.app.record_key(&floor_target(&self.identity()))?;
        let held = self.app.shared_record(&key).await?;
        let condition = self.app.record_condition(&key).await?;
        Ok(floor_state_of(held.as_ref(), &condition))
    }

    /// What the floor needs to read for a raise, as it stands now ([`FloorReadiness`]).
    async fn floor_readiness(&self) -> Result<FloorReadiness> {
        let opened = !matches!(self.shared_floor().await?, SharedFloor::Unknown(_));
        let bound = self.loss_bound(&self.floor_kept().await?).await?;
        Ok(FloorReadiness {
            keys: self.holds_scope_keys(),
            listed: !self.side_unlisted(RecordSide::Payer).await?,
            opened,
            bound_known: bound != Some(BOUND_UNKNOWN),
        })
    }

    /// Whether the tries in a row of `retry` ended: the record the app holds changed, the
    /// floor became readable, or the raise owed is to another time.
    async fn floor_changed_since(&self, retry: &RaiseRetry) -> Result<bool> {
        Ok(self.held_floor_state().await? != retry.floor
            || self.floor_readiness().await?.came_since(&retry.ready)
            || self
                .owed_raises()
                .await?
                .ids()
                .iter()
                .any(|id| retry.tried.binary_search(id).is_err()))
    }

    /// Whether a raise left unwritten is tried again at this receive: once its wait passed,
    /// which after one such try is at once, or once the floor changed (Paykit wire 5.6,
    /// Raising).
    async fn retry_due(&self, retry: &RaiseRetry) -> Result<bool> {
        let now = self.now();
        // A handle that made no try since it started can't tell how long the raise waited,
        // and a clock it saw at a later time since its last try went back, part of the way
        // included: the wait is over either way (the stored time alone can't tell a partial
        // step back).
        let tried_at = self.raise_tried_at.lock().ok().and_then(|at| *at);
        let Some(tried_at) = tried_at else {
            return Ok(true);
        };
        let monotonic = u64::try_from(tried_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let seen = self.raise_clock_seen.fetch_max(now, Ordering::SeqCst);
        Ok(now < seen || retry.waited(now, monotonic) || self.floor_changed_since(retry).await?)
    }

    /// Note a try that left the raise unwritten: one more in a row, or the first after the
    /// floor changed ([`RaiseRetry`]).
    async fn note_raise_unwritten(&mut self) -> Result<()> {
        let tried = self.owed_raises().await?.ids().to_vec();
        // One read of the lists counts one try: a second raise it leaves unwritten, a
        // widening's and an unblock's say, keeps the tries and the wait, the clocks it counts
        // on included.
        if self.raise_tried_in_read {
            if let Some(retry) = self.raise_retry().await? {
                return self
                    .local_put(key::RAISE_RETRY, &RaiseRetry { tried, ..retry })
                    .await;
            }
        }
        self.raise_tried_in_read = true;
        // The wait counts from this try: the device times seen and the monotonic count start
        // from it.
        self.raise_clock_seen.store(self.now(), Ordering::SeqCst);
        if let Ok(mut at) = self.raise_tried_at.lock() {
            *at = Some(web_time::Instant::now());
        }
        let previous = match self.raise_retry().await? {
            Some(retry) if !self.floor_changed_since(&retry).await? => Some(retry),
            _ => None,
        };
        let tries = previous.map_or(1, |retry| retry.tries.saturating_add(1));
        let retry = RaiseRetry {
            tries,
            tried_at_ms: self.now(),
            tried,
            floor: self.held_floor_state().await?,
            ready: self.floor_readiness().await?,
        };
        self.local_put(key::RAISE_RETRY, &retry).await
    }

    /// At a receive's end: while a raise this app owes, or the floor's rewrite, is tried and
    /// left unwritten, its payer records listed and no kept batch waiting for its answer, tell
    /// the host ([`crate::NoticeKind::FloorRaiseWaiting`]). Once none is owed, forget the try
    /// and the notice, which a later raise left unwritten tells again.
    pub(crate) async fn settle_raise_waiting(&mut self) -> Result<()> {
        let kind = crate::NoticeKind::FloorRaiseWaiting;
        let owed = self.owed_raises().await?.any() || self.floor_needs_rewrite().await?;
        if !owed {
            self.raise_unwritten = false;
            // Deleted unread: nothing it holds matters once nothing is owed.
            if self.local_holds(key::RAISE_RETRY).await? {
                self.local_delete(key::RAISE_RETRY).await?;
            }
            self.identity_told.retain(|told| *told != kind);
            let key = key::identity_notice(kind);
            if self.kept_notice(&key).await?.is_some() {
                self.local_delete(&key).await?;
            }
            return Ok(());
        }
        if (self.raise_unwritten || self.raise_retry().await?.is_some())
            && !self.side_unlisted(RecordSide::Payer).await?
            && !self.floor_write_is_kept().await?
        {
            self.tell_identity_notice(kind).await?;
        }
        Ok(())
    }

    /// Whether `stored` is a one-time request the floor holds from automatic payment, as this
    /// app holds the floor now: settled as dated before it by an own write of the floor
    /// ([`Paykit::floor_settled`]), or dated before the floor, shared or owed
    /// ([`dated_before`]). It is paid only by hand.
    pub(crate) async fn floor_holds(&self, stored: &StoredMessage) -> Result<bool> {
        self.floor_holds_with(&mut None, stored).await
    }

    /// [`Paykit::floor_holds`], with the floor, the raise owed and the settled records taken
    /// from `floor`, read into it once when first needed: a list read shares it across its
    /// records.
    pub(crate) async fn floor_holds_with(
        &self,
        floor: &mut Option<FloorReads>,
        stored: &StoredMessage,
    ) -> Result<bool> {
        if !floor_applies(stored) {
            return Ok(false);
        }
        if floor.is_none() {
            *floor = Some(FloorReads {
                owed: self.owed_floor().await?,
                shared: self.shared_floor().await?,
                settled: self.floor_settled_records().await?,
            });
        }
        let Some(reads) = floor.as_ref() else {
            return Ok(true);
        };
        if reads.settled.contains(&self.request_record_key(stored)?) {
            return Ok(true);
        }
        Ok(dated_before(stored, reads.shared, reads.owed))
    }

    /// Whether an own write of the floor settled `stored`'s record as dated before the floor
    /// (`fh/`, [`Paykit::settle_floor_checks`]): until the check after a read marks it
    /// `manual_only`, the note is what holds it from automatic payment. Every reader of the
    /// floor's hold asks this ([`Paykit::floor_holds_with`], the wait of an automatic attempt).
    pub(crate) async fn floor_settled(&self, stored: &StoredMessage) -> Result<bool> {
        if !floor_applies(stored) {
            return Ok(false);
        }
        let record_key = self.request_record_key(stored)?;
        Ok(self
            .local_get::<bool>(&key::floor_held(&record_key))
            .await?
            .is_some())
    }

    /// The record keys an own write of the floor settled (`fh/`), read once for a list.
    async fn floor_settled_records(&self) -> Result<std::collections::BTreeSet<[u8; 32]>> {
        self.local_scan::<bool>(key::FLOOR_HELD)
            .await?
            .into_iter()
            .map(|(rest, _)| {
                pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                    .map_err(|_| crate::error::PaykitError::corrupt())
            })
            .collect()
    }

    /// The key of the payer's record of `stored`, a request.
    fn request_record_key(&self, stored: &StoredMessage) -> Result<[u8; 32]> {
        let request = crate::activity::ActivityTarget::payer(natural_key::request_record(
            &stored.sender(),
            &stored.hash(),
        ));
        Ok(self.app.record_key(&request.record_target())?)
    }

    /// The floor record as the Dispatch holds it now (`GET /records/{key}`, Dispatch wire 7.4.9):
    /// the Dispatch's current write, as the app holds it once taken, or `None` inside when the
    /// Dispatch holds no record (`404`) and the app holds none either. `None` when nothing read
    /// now shows the Dispatch's write: a read that fails or that the Dispatch refuses, a write the
    /// app refuses or that is no newer than the one it holds, or a `404` for a record the app
    /// holds; none of them counts as a floor that doesn't hold a request, and a copy this app
    /// keeps is never taken for the Dispatch's. With it, the position of the signed head the
    /// answer was verified at (Dispatch wire 6.7). Read before an automatic handoff (module
    /// docs, "Applied before every automatic attempt"), as the deny list is read again there
    /// (Paykit spec 8.1, How fresh the deny list is). What the read shows is kept first
    /// ([`Paykit::keep_floor_view`]), its divergence included.
    ///
    /// The floor is permanent, so the Dispatch refuses every delete of it, and only a service
    /// that breaks its own rules can show one. While an unauthenticated delete is what this app
    /// read last, with no floor ever seen, the floor counts as unread and holds (Paykit wire
    /// 5.6); a `404` after it gains such a service nothing over a `404` from the start, which an
    /// app that never saw a floor takes as no floor.
    ///
    /// # Errors
    ///
    /// A store failure, the client's alarm, or the rollback alarm for a floor seen live that
    /// reads absent with no provider loss.
    pub(crate) async fn floor_read_now(&mut self) -> Result<Option<FloorRead>> {
        let target = self.before_floor_read().await?;
        let answer = self.app.read_record_fresh_with_head(&target).await;
        self.take_floor_read(answer.map_err(Into::into)).await
    }

    /// What goes before the request of a [`Paykit::floor_read_now`], and the record it reads.
    ///
    /// # Errors
    ///
    /// A store failure: nothing is asked then.
    pub(crate) async fn before_floor_read(&mut self) -> Result<RecordTarget> {
        // A copy a failed or dropped read may have left is started again first.
        if self.floor_seen_unsettled {
            self.start_floor_seen().await?;
            self.floor_seen_unsettled = false;
        }
        self.keep_held_floor().await?;
        Ok(floor_target(&self.identity()))
    }

    /// Take the `answer` to the request of a [`Paykit::floor_read_now`].
    pub(crate) async fn take_floor_read(
        &mut self,
        answer: Result<(RecordRead, Option<FeedPosition>)>,
    ) -> Result<Option<FloorRead>> {
        let (read, head) = match answer {
            Ok(read) => read,
            // A wallet-wide stop, the app's own state, is never a floor to wait for.
            Err(error) => {
                crate::pay::unless_stop(error)?;
                return Ok(None);
            }
        };
        if let RecordRead::Kept { reason, .. } = &read {
            if let Some(stop) = crate::pay::kept_read_stop(reason) {
                return Err(stop);
            }
        }
        let shown = match read {
            RecordRead::Fresh(record) => {
                self.keep_floor_view(&record, true).await?;
                Some(Some(record))
            }
            RecordRead::Kept {
                record,
                reason: KeptReason::NotFound,
            } => {
                // A floor seen live that the Dispatch now says it holds no record of, with no
                // provider loss to explain it, is the rollback alarm (Paykit wire 5.6, Seen
                // floor and permanence), as the client raises it for a copy it still holds.
                let lost = self.app.own_identity().body().recovery_from;
                if self.floor_kept().await?.absence_unlawful(lost) {
                    let alarm = self
                        .app
                        .raise_rollback(crate::protocol::BACKUP_NAME, ABSENT_FLOOR)
                        .await?;
                    return Err(pubky_dispatch_client::app::AppError::Alarm(alarm).into());
                }
                match record {
                    None => Some(None),
                    // A record the app holds that the Dispatch answered absent now: the
                    // Dispatch holds none when the client took the absence as current, and
                    // the next write then creates it ([`FloorView`]).
                    Some(record) => {
                        self.keep_floor_view(&record, false).await?;
                        let key = self.app.record_key(&floor_target(&self.identity()))?;
                        let condition = self.app.record_condition(&key).await?;
                        FloorView::of(Some(&record), &condition, None, lost, false)
                            .held
                            .is_none()
                            .then_some(None)
                    }
                }
            }
            RecordRead::Kept {
                record: Some(record),
                ..
            } => {
                // Not the Dispatch's write, but a divergence it shows is kept all the same.
                // A refusal tells nothing either: the client gives the same answer for a
                // refused write of this record, the lower floor it ignores included, and for
                // an answer about another record (`KeptReason::Refused`).
                self.keep_floor_view(&record, false).await?;
                None
            }
            _ => None,
        };
        Ok(shown.map(|record| FloorRead { record, head }))
    }

    /// Whether this app holds the floor as the Dispatch does, for [`Paykit::floor_holds`] to
    /// judge at an automatic handoff, by `read`, the read of it beside the deny list, whose
    /// answer was verified at `deny_list_at`. An app raises the floor before it unblocks a
    /// sender, so a floor read from before the deny list's answer could miss the raise of an
    /// unblock that answer shows: one at an earlier position, or at one this app can't compare,
    /// is read again once, and then holds the handoff (Paykit spec 14, "Payment checks";
    /// Dispatch spec 8.3).
    ///
    /// # Errors
    ///
    /// As [`Paykit::floor_read_now`].
    pub(crate) async fn floor_read_since(
        &mut self,
        read: Option<FloorRead>,
        deny_list_at: Option<FeedPosition>,
    ) -> Result<bool> {
        let since = |app: &App, read: &FloorRead| {
            read.head
                .zip(deny_list_at)
                .and_then(|(floor, deny)| app.received_order(floor, deny))
                .is_some_and(std::cmp::Ordering::is_ge)
        };
        let Some(read) = read else {
            return Ok(false);
        };
        if since(&self.app, &read) {
            return Ok(true);
        }
        let again = self.floor_read_now().await?;
        Ok(again.is_some_and(|read| since(&self.app, &read)))
    }

    /// Whether this app, holding `paykit_pay`, owes the floor's rewrite (module docs,
    /// "Rewriting"), as it holds the floor now.
    pub(crate) async fn floor_needs_rewrite(&self) -> Result<bool> {
        Ok(self.floor_rewrite_due
            && self.holds("paykit_pay")
            && matches!(self.shared_floor().await?, SharedFloor::Rewrite(_)))
    }

    /// The shared floor for a write over the floor the Dispatch holds now, with that floor:
    /// the record as the Dispatch holds it, read alone, with what this app holds and keeps of
    /// it, a divergence it shows kept first ([`Paykit::floor_read_now`]). When nothing read now
    /// shows the Dispatch's write, the copy decides a write that is needed, whose conditional
    /// write checks its version at the service; a raise to `to_ms` that the copy may spare
    /// needs the Dispatch's write. A read that fails leaves it unknown, as does a scope key the
    /// app waits for.
    async fn floor_for_write(&mut self, to_ms: Option<u64>) -> Result<(SharedFloor, Option<u64>)> {
        let value = |record: Option<&SharedRecord>| {
            record
                .and_then(|record| record.content.value())
                .and_then(|value| BlockFloorRecord::read(value).ok())
                .map(|record| record.floor_ms)
        };
        // Sealed under `paykit_pay` at the current data epoch: without that key nothing is written,
        // and nothing read while the copy waits for a wider certificate's keys.
        if !self.holds_scope_keys() {
            return Ok((SharedFloor::Unknown(FloorUnknown::Unread), None));
        }
        let key = self.app.record_key(&floor_target(&self.identity()))?;
        if let Some(FloorRead { record: read, .. }) = self.floor_read_now().await? {
            // A write the app refused isn't the floor the Dispatch holds: its content is the
            // higher floor the app trusts.
            let at_dispatch = value(read.as_ref().filter(|held| !held.flagged));
            let shared = self.floor_of_read(&key, read.as_ref()).await?;
            // A floor needing rewriting whose payer records aren't listed yet is waited for,
            // not rewritten (Paykit wire 5.6, Rewriting the floor), as the copy's is
            // ([`Paykit::shared_floor`]).
            if matches!(shared, SharedFloor::Rewrite(_))
                && self.side_unlisted(RecordSide::Payer).await?
            {
                return Ok((SharedFloor::Unknown(FloorUnknown::Unread), None));
            }
            return Ok((shared, at_dispatch));
        }
        let copy = self.app.shared_record(&key).await?;
        let view = self
            .floor_view(&key, copy.as_ref(), &self.floor_kept().await?)
            .await?;
        // A current write the app refused, a lower floor it ignores: the copy keeps the higher
        // floor it trusts, which the Dispatch doesn't hold, so nothing at the Dispatch spares the
        // raise, and it writes that floor over the write (Paykit wire 5.6, Seen floor and
        // permanence). Nor does a copy of a record the Dispatch no longer holds.
        let at_dispatch = value(view.held.filter(|held| !held.flagged));
        let held = self.shared_floor().await?;
        Ok(match held {
            SharedFloor::Known(_)
                if at_dispatch.is_some_and(|floor| to_ms.is_some_and(|to| floor >= to)) =>
            {
                (SharedFloor::Unknown(FloorUnknown::Unread), None)
            }
            SharedFloor::Known(_) | SharedFloor::Rewrite(_) => (held, at_dispatch),
            SharedFloor::Unknown(why) => (SharedFloor::Unknown(why), None),
        })
    }

    /// The floor a rewrite writes at least (Paykit wire 5.6, Rewriting the floor): the
    /// higher of this app's loss bound and the service time of its latest verified read plus
    /// the clock tolerance.
    async fn rewrite_to(&self) -> Result<u64> {
        let read = self.service_time().ok_or_else(unreadable_floor)?;
        let bound = self.loss_bound(&self.floor_kept().await?).await?;
        // No rewrite goes before the bound is known: the floor needs rewriting until then,
        // and holds what it holds (Paykit wire 5.6, Rewriting the floor).
        if bound == Some(BOUND_UNKNOWN) {
            return Err(unreadable_floor());
        }
        Ok(read
            .saturating_add(CLOCK_TOLERANCE_MS)
            .max(bound.unwrap_or(0)))
    }

    /// Prepare a conditional write of the floor: a raise to `to_ms`, of the higher of the
    /// floor held and `to_ms` (Paykit wire 5.6, Raising), and, while the floor needs rewriting,
    /// its rewrite, carrying the raise (Rewriting the floor). Only a floor applied at the
    /// Dispatch at least as high spares a raise; a floor this app saw alone doesn't, since
    /// another own app reads the Dispatch. With no raise (`None`), nothing is written unless
    /// the floor needs rewriting. A base taken from a recovery upload names its exact
    /// application (`record_current`), which the client adds from the write's base.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotNow`] while the floor can't be read; the rollback alarm for a floor
    /// deleted or unlawfully absent; the client's errors.
    async fn floor_batch(&mut self, to_ms: Option<u64>) -> Result<Option<OpBatch>> {
        // One own floor write at a time: while the client keeps one, the floor waits for it;
        // a marker whose batch has ended is cleared here, so the next write's marker is free
        // ([`Paykit::floor_write_is_kept`]).
        if self.floor_write_is_kept().await? {
            return Err(unreadable_floor());
        }
        let (shared, at_dispatch) = self.floor_for_write(to_ms).await?;
        let target = floor_target(&self.identity());
        let key = self.app.record_key(&target)?;
        let held = self.app.shared_record(&key).await?;
        // A floor read known settles the waiting checks by their dates, with the write; one
        // that needs rewriting holds them all, before it ([`Paykit::settle_floor_checks`]).
        let known = matches!(shared, SharedFloor::Known(_));
        let (floor, to) = match (shared, to_ms) {
            (SharedFloor::Rewrite(floor), _) => {
                // Every rewrite carries the highest raise this app owes, whichever raise or
                // none it writes for (Paykit wire 5.6, Rewriting the floor).
                let owed = self.owed_raises().await?.to_ms;
                let at = self.rewrite_to().await?.max(owed.unwrap_or(0));
                (floor, floor.max(to_ms).map_or(at, |floor| floor.max(at)))
            }
            (SharedFloor::Known(_), None) => return Ok(None),
            (SharedFloor::Known(_), Some(to_ms))
                if at_dispatch.is_some_and(|floor| floor >= to_ms) =>
            {
                return Ok(None)
            }
            (SharedFloor::Known(floor), Some(to_ms)) => {
                (floor, floor.map_or(to_ms, |floor| floor.max(to_ms)))
            }
            (SharedFloor::Unknown(FloorUnknown::Unread), _) => return Err(unreadable_floor()),
            // The permanent floor deleted or unlawfully absent is the rollback alarm's case:
            // the alarm the client holds is returned, as a read that finds the absence
            // returns it ([`Paykit::floor_read_now`]), and raised where none is held yet.
            (SharedFloor::Unknown(FloorUnknown::Gone), _) => {
                let alarm = match self.app.alarm().cloned() {
                    Some(alarm) => alarm,
                    None => {
                        self.app
                            .raise_rollback(crate::protocol::BACKUP_NAME, ABSENT_FLOOR)
                            .await?
                    }
                };
                return Err(pubky_dispatch_client::app::AppError::Alarm(alarm).into());
            }
        };
        let seen = self.app.record_seen(&key).await?;
        let base = write_base(
            held.as_ref().and_then(|held| held.content.value()),
            seen.as_deref(),
            floor,
        );
        // A base already at `to`, seen but not at the Dispatch, is written back as it is.
        let raised = base.raised(to).unwrap_or(base);
        let entry = self
            .app
            .record_op(&target, Some(&raised.to_json()?), Vec::new())
            .await?;
        // The waiting checks against the floor are settled: under a floor that needs
        // rewriting, at once, before the write; under a known one, in the same batch
        // ([`Paykit::settle_floor_checks`]).
        let settled = self.settle_floor_checks(known.then_some(to)).await?;
        // A batch the client keeps unanswered is marked (`fb`) until it settles, whichever own
        // write of the floor it is: the check of a request opened meanwhile waits until the
        // batch ends ([`Paykit::sweep_floor`]), since the batch's writes were built before it,
        // and the reads that wait for a kept floor write see it
        // ([`Paykit::floor_write_is_kept`]).
        let marker = key::FLOOR_BATCH.as_bytes().to_vec();
        Ok(Some(
            OpBatch::for_protocol(crate::protocol::BACKUP_NAME)
                .entry(entry)
                .locals(settled)
                .keep_id_at(marker.clone())
                .local(pubky_dispatch_client::app::LocalWrite::Delete { key: marker }),
        ))
    }

    /// Submit `batch`; after a `409 conflict` the floor is read again before the error
    /// returns, so the next try builds on what the Dispatch holds, and writes only if the
    /// floor it reads still needs rewriting or a raise is still owed (Paykit wire 5.6,
    /// Rewriting the floor).
    pub(crate) async fn submit_floor(&mut self, batch: OpBatch) -> Result<()> {
        // Never the write of the call that reads the lists.
        let reads = self.reads_apart();
        let submitted = self.submit(batch).await;
        self.reading = reads;
        match submitted {
            // The write taken is kept as any view read: it ends a divergence kept for an
            // earlier write.
            Ok(_) => self.keep_held_floor().await,
            Err(error) => {
                // A batch that ended unapplied leaves its marker, which only an applied batch
                // deletes: it is cleared here, and one the client still keeps stays.
                self.floor_write_is_kept().await?;
                if error.code() == Some(ErrorCode::Conflict) {
                    let target = floor_target(&self.identity());
                    if let Some(read) = self.app.read_record(&target).await? {
                        self.keep_floor_view(&read, false).await?;
                    }
                }
                Err(error.into())
            }
        }
    }

    /// A payer uses the latest verified service time for a closed block window.
    pub(crate) fn unblock_floor(&self) -> Result<u64> {
        self.service_time()
            .map(|at| at.saturating_add(CLOCK_TOLERANCE_MS))
            .ok_or_else(unreadable_floor)
    }

    /// Whether an own write of the floor is kept now, from what the client holds: the kept
    /// batch under the ID the marker (`fb`) stores. The client deletes the marker only with a
    /// batch that applies, so a marker whose batch ended any other way, refused or dropped, is
    /// cleared here as part of answering. Every reader of the marker asks this: the receive
    /// step reads none, and the checks after a read wait while this answers yes. An unanswered
    /// raise still owns its applied-only local writes: a new list read waits for the client
    /// to settle them before preparing another snapshot.
    pub(crate) async fn floor_write_is_kept(&mut self) -> Result<bool> {
        let Some(id) = self.local_get::<[u8; 16]>(key::FLOOR_BATCH).await? else {
            return Ok(false);
        };
        if matches!(
            self.app.kept_batch(id).await?,
            Some(pubky_dispatch_client::app::KeptBatchStatus::Kept { .. })
        ) {
            return Ok(true);
        }
        self.local_delete(key::FLOOR_BATCH).await?;
        Ok(false)
    }

    /// [`Paykit::write_with_floor`], noting a raise it leaves unwritten for the host
    /// ([`Paykit::settle_raise_waiting`]).
    pub(crate) async fn commit_with_floor(&mut self, to_ms: u64, tx: Tx) -> Result<()> {
        // A raise that waits isn't tried by a read of the lists made for another cause: the
        // floor isn't read for it, and the try isn't counted (Paykit wire 5.6, Raising).
        if self.holds("paykit_pay") && self.raise_waits().await? {
            self.settle_raise_waiting().await?;
            return Err(raise_waiting());
        }
        let result = self.write_with_floor(to_ms, tx).await;
        // A raise a read of the lists leaves owed, a conflict after its retry included, is
        // told to the host as waiting.
        if result.as_ref().is_err_and(is_raise_left_owed) {
            self.raise_unwritten = true;
        }
        // A `409 conflict` neither starts nor ends a wait (Paykit wire 5.6, Raising).
        if result.as_ref().is_err_and(is_raise_unwritten) {
            self.note_raise_unwritten().await?;
        }
        // Wherever a raise is written or left unwritten, the host is told as it stands now.
        self.settle_raise_waiting().await?;
        result
    }

    /// Apply local effects with the shared raise, or directly if a sufficient floor
    /// already applied. An unanswered batch keeps its local effects with it.
    async fn write_with_floor(&mut self, to_ms: u64, tx: Tx) -> Result<()> {
        if !self.holds("paykit_pay") {
            return self.local_commit(tx).await;
        }
        let Some(batch) = self.floor_batch(Some(to_ms)).await? else {
            return self.local_commit(tx).await;
        };
        let writes = tx.into_writes();
        let with_writes = |batch: OpBatch| batch.locals(writes.iter().cloned());
        match self.submit_floor(with_writes(batch)).await {
            Err(error) if error.code() == Some(ErrorCode::Conflict) => {
                // A competing payer can close the same window first. submit_floor refreshed
                // the record, so retry once on that version, keeping the original cutoff.
                if self.floor_write_is_kept().await? {
                    return Err(error);
                }
                if let Some(batch) = self.floor_batch(Some(to_ms)).await? {
                    self.submit_floor(with_writes(batch))
                        .await
                        .map_err(floor_write_error)
                } else {
                    self.app
                        .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                        .await?;
                    Ok(())
                }
            }
            result => result.map_err(floor_write_error),
        }
    }

    /// A user's unblock writes its raise as a read of the lists does
    /// ([`Paykit::write_with_floor`]): a `409 conflict` is retried once on the floor read
    /// again, so a competing writer that wins the first write doesn't fail the unblock. An
    /// unanswered write, or a conflict after the retry, returns directly: the sender stays
    /// denied, and the next user call starts from the current list. The batch of an unanswered
    /// one isn't the unblock's, which the user still has to ask for again ([`raise_kept`]).
    pub(crate) async fn apply_floor_before_unblock(&mut self) -> Result<()> {
        let to_ms = self.unblock_floor()?;
        self.write_with_floor(to_ms, Tx::default())
            .await
            .map_err(raise_kept)
    }

    /// At a receive, once its reads are done: write the floor again while it needs rewriting
    /// (Paykit wire 5.6, Rewriting the floor), by itself, with no user confirmation. A raise
    /// this app owes carries the rewrite instead, with the read of the lists that writes it
    /// ([`Paykit::raise_owed`]). An app without `paykit_pay` writes nothing. After a
    /// `409 conflict` the record is read again, and the next receive writes nothing if it no
    /// longer needs rewriting; a rewrite left unwritten follows the raise's retry wait and
    /// host notice ([`RaiseRetry`]).
    pub(crate) async fn rewrite_floor(&mut self) -> Result<()> {
        if self.first_read_pending() || !self.floor_needs_rewrite().await? {
            return Ok(());
        }
        if self.owed_raises().await?.any()
            || self.raise_waits().await?
            || self.floor_write_is_kept().await?
        {
            return self.settle_raise_waiting().await;
        }
        let written = match self.floor_batch(None).await {
            Ok(Some(batch)) => self.submit_floor(batch).await.map_err(floor_write_error),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        match written {
            Ok(()) => {}
            // A rewrite left owed, by a floor that doesn't read or by `409 conflict` after
            // its retry with no batch kept, is told to the host as waiting while it still
            // needs rewriting. Only one left unwritten counts a try: a `409 conflict` neither
            // starts nor ends a wait (Paykit wire 5.6, Raising). The conflict refreshed the
            // floor this app holds, so the settling below drops the notice when another app's
            // write has already rewritten it.
            Err(error) if is_raise_left_owed(&error) => {
                self.raise_unwritten = true;
                if is_raise_unwritten(&error) {
                    self.note_raise_unwritten().await?;
                }
            }
            // A rewrite the client keeps, whatever kept it (no answer, a failed send, or a
            // conflict answered to a batch it keeps), is sent again by the client. Nothing
            // waits on a try and the receive goes on; while it is kept, its marker holds the
            // next own write of the floor, and the checks of the records opened meanwhile
            // wait until it ends.
            Err(error) if error.kept_batch().is_some() => {}
            Err(error) => return Err(error),
        }
        self.settle_raise_waiting().await
    }
}

impl Paykit {
    /// Check the request records the reads opened without `manual_only` (`fo/`) against the
    /// floor this app holds now that they are done (module docs, "Applied by every payer app
    /// at record creation"), and mark `manual_only` on each still open whose one-time request
    /// is dated before it: a raise the read took before the entry wasn't committed when the
    /// entry's step opened the record. The mark is never lifted, and an executor's batch built
    /// on the version before it fails (Paykit spec 8.3, Manual only). Each record checked
    /// drops its note, but one whose write meets a conflict, kept for the next receive. A
    /// record an own write of the floor settled as dated before it (`fh/`,
    /// [`Paykit::settle_floor_checks`]) is marked whatever the floor reads now. A note goes
    /// only once its check is made, or once its record is known not to exist
    /// ([`FloorNoteRecord`]): one whose record doesn't read yet waits. While an own write of
    /// the floor is kept, nothing is checked, whichever step calls this: the notes wait until
    /// the client no longer keeps it ([`Paykit::floor_write_is_kept`]). The check is the
    /// payer's step: an app without `paykit_pay` writes no payer record, and its notes wait
    /// for the scope.
    pub(crate) async fn sweep_floor(&mut self) -> Result<()> {
        self.require_first_read()?;
        if !self.holds("paykit_pay") {
            return Ok(());
        }
        // While an own write of the floor is kept, the check waits, whichever step reaches it:
        // that write may still change the floor the records are checked against, and its
        // batch settles only the notes waiting when it was built (Paykit wire 5.6, Rewriting
        // the floor).
        if self.floor_write_is_kept().await? {
            return Ok(());
        }
        let opened = self.local_scan::<bool>(key::FLOOR_OPENED).await?;
        let settled = self.local_scan::<bool>(key::FLOOR_HELD).await?;
        // A floor that needs rewriting marks every open one-time request; an unknown one
        // leaves the records opened under it waiting.
        let floor = if opened.is_empty() {
            None
        } else {
            Some(self.shared_floor().await?)
                .filter(|floor| !matches!(floor, SharedFloor::Unknown(_)))
        };
        let owed = match floor {
            Some(_) => self.owed_floor().await?,
            None => None,
        };
        let notes = settled
            .into_iter()
            .map(|(rest, _)| (key::FLOOR_HELD, rest))
            .chain(
                floor
                    .is_some()
                    .then_some(opened)
                    .into_iter()
                    .flatten()
                    .map(|(rest, _)| (key::FLOOR_OPENED, rest)),
            )
            .collect::<Vec<_>>();
        for (prefix, rest) in notes {
            let note = format!("{prefix}{rest}");
            let record_key = pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                .map_err(|_| crate::error::PaykitError::corrupt())?;
            let (mut record, held) = match self.floor_note_record(&record_key).await? {
                FloorNoteRecord::Held(record, held) => (*record, held),
                // Known not to exist: no check is left to make.
                FloorNoteRecord::Gone => {
                    self.local_delete(&note).await?;
                    continue;
                }
                // Its check isn't made yet: the note waits.
                FloorNoteRecord::BaseChanged | FloorNoteRecord::NotReadable => continue,
            };
            if let Some(hash) = floor_note_marks(&record, floor, owed, prefix == key::FLOOR_HELD) {
                if !held.divergent && !self.lost_a_provider() {
                    let pause = Box::pin(self.pause_of(&held)).await?;
                    if pause.paused || pause.writes_waiting {
                        continue;
                    }
                }
                let target = crate::activity::ActivityTarget::payer(natural_key::request_record(
                    &record.counterparty,
                    &hash,
                ));
                record.manual_only = true;
                match self
                    .app
                    .put_record(&target.record_target(), &record.to_json()?, Vec::new())
                    .await
                {
                    Ok(_) => {}
                    Err(error) if error.code() == Some(ErrorCode::Conflict) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            self.local_delete(&note).await?;
        }
        Ok(())
    }

    /// The payer's request record a note of the check against the floor names, at
    /// `record_key` ([`FloorNoteRecord`]). Takes the record's pause view so a divergent or
    /// paused record, one with kept writes waiting, or an undecidable or unauthenticated copy
    /// waits instead of being overwritten (Paykit spec 6, Paykit wire 5.6).
    async fn floor_note_record(&mut self, record_key: &[u8; 32]) -> Result<FloorNoteRecord> {
        let held = self.app.shared_record(record_key).await?;
        if let Some(held) = held.as_ref() {
            if held.divergent || self.lost_a_provider() {
                let pause = Box::pin(self.pause_of(held)).await?;
                if pause.paused || pause.writes_waiting {
                    return Ok(FloorNoteRecord::BaseChanged);
                }
            }
            if !held.authenticated || crate::records::undecidable(held) {
                return Ok(FloorNoteRecord::BaseChanged);
            }
            if held.may_be_deleted {
                return Ok(FloorNoteRecord::NotReadable);
            }
            if !held.deleted {
                let payer = paykit_lib::records::ActivitySide::Payer;
                if let Some(record) = self.bind_held(held, payer, None) {
                    return Ok(FloorNoteRecord::Held(
                        Box::new(record),
                        Box::new(held.clone()),
                    ));
                }
            }
        } else if self.lost_a_provider() {
            let pause = Box::pin(self.pause_at(record_key)).await?;
            if pause.paused || pause.writes_waiting {
                return Ok(FloorNoteRecord::BaseChanged);
            }
        }
        // Absent or deleted is known only once the payer's side is listed: a copy that may
        // lack records (a restore's listing not finished, a `missed` item, a certificate not
        // listed under) doesn't show a record gone.
        let gone = held
            .as_ref()
            .is_none_or(|held| held.deleted || !crate::receive::holds_activity(Some(held)))
            && !self.side_unlisted(RecordSide::Payer).await?
            && !self.app.listing_owed().await?;
        Ok(if gone {
            FloorNoteRecord::Gone
        } else {
            FloorNoteRecord::NotReadable
        })
    }

    /// Settle, for an own write of the floor, the request records a read opened that still
    /// wait for their check against the floor (`fo/`): each one taken as dated before the
    /// floor has its note moved to `fh/`, which withholds its automatic handoff
    /// ([`Paykit::floor_holds`]) until the next check marks it `manual_only`
    /// ([`Paykit::sweep_floor`]). Every own floor write builds its batch in
    /// [`Paykit::floor_batch`], which calls this first.
    ///
    /// When the floor read for the write needs rewriting (`to_ms` `None`), every waiting note
    /// is taken as dated before it (Paykit wire 5.6, Rewriting the floor), whether or not the
    /// write then applies, so no write of this app can turn a check that waits on a floor not
    /// known into one against the floor it wrote. Those moves are committed here, before the
    /// write is sent, so a backup taken while its answer is lost carries them; the batch
    /// carries none. When the floor is known, each note is judged as the check after a read
    /// judges it ([`floor_note_marks`]), against the higher of the floor held and `to_ms`, the
    /// floor the write writes, with the raises this app owes: the moves of the requests dated
    /// before it are returned for the batch, which settles them only if it applies, and any
    /// other note stays for that check, the one place a note ends with its request left
    /// payable. A record whose base changed, or that doesn't read, is settled as dated before
    /// the floor. Nothing waits: the write goes, and a request settled is left for the user.
    async fn settle_floor_checks(
        &mut self,
        to_ms: Option<u64>,
    ) -> Result<Vec<pubky_dispatch_client::app::LocalWrite>> {
        let opened = self.local_scan::<bool>(key::FLOOR_OPENED).await?;
        let owed = match (to_ms, opened.is_empty()) {
            (Some(_), false) => self.owed_floor().await?,
            _ => None,
        };
        let mut writes = Vec::new();
        for (rest, _) in opened {
            if let Some(to_ms) = to_ms {
                let record_key = pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                    .map_err(|_| crate::error::PaykitError::corrupt())?;
                let left = matches!(
                    self.floor_note_record(&record_key).await?,
                    FloorNoteRecord::Held(record, _)
                        if floor_note_marks(&record, Some(SharedFloor::Known(Some(to_ms))), owed, false)
                            .is_none()
                );
                if left {
                    continue;
                }
            }
            writes.push(pubky_dispatch_client::app::LocalWrite::Delete {
                key: format!("{}{rest}", key::FLOOR_OPENED).into_bytes(),
            });
            writes.push(crate::state::local_put(
                &format!("{}{rest}", key::FLOOR_HELD),
                &true,
            )?);
        }
        if to_ms.is_none() && !writes.is_empty() {
            self.app
                .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                .await?;
            return Ok(Vec::new());
        }
        Ok(writes)
    }
}

/// What a note of the check against the floor finds at its record
/// ([`Paykit::floor_note_record`]). The note stands for a check not made yet: it goes once the
/// check is made on a record held, or once the record is known not to exist, and waits
/// otherwise (Paykit wire 5.6, Rewriting the floor).
enum FloorNoteRecord {
    /// The payer's request record, bound, alongside its held shared record.
    Held(
        Box<paykit_lib::records::ActivityRecord>,
        Box<pubky_dispatch_client::app::SharedRecord>,
    ),
    /// Its base changed: it is held for the user (`crate::divergent`).
    BaseChanged,
    /// It doesn't read now: absent while the payer's side may lack records, a value that
    /// waits for its scope key, or one that doesn't read or bind.
    NotReadable,
    /// Absent or deleted, with the payer's side listed.
    Gone,
}

/// The hash of the one-time request in `record` that the check against the floor marks
/// `manual_only`: it is still open (not marked already, paid, cancelled or rejected), and
/// its note is `held` (`fh/`, settled by an own write of the floor) or it is dated before
/// `floor` with `owed` ([`dated_before`]). `None` for a record the check only drops the note
/// of.
fn floor_note_marks(
    record: &paykit_lib::records::ActivityRecord,
    floor: Option<SharedFloor>,
    owed: Option<u64>,
    held: bool,
) -> Option<[u8; 32]> {
    let (stored, _) = crate::requests::request_of(record)?;
    let open = !(record.manual_only
        || record.shows_paid()
        || crate::requests::cancelled(record)
        || crate::requests::rejected(record));
    let before = match floor {
        _ if held => true,
        Some(floor) => dated_before(stored, floor, owed),
        None => false,
    };
    (open && before).then(|| stored.hash())
}

/// The refusal while a raise left unwritten waits ([`RaiseRetry`]).
fn raise_waiting() -> crate::error::PaykitError {
    Refusal::NotNow(crate::NotNowReason::FloorRaiseWaiting).into()
}

/// The rollback alarm's reason for a floor seen live that reads absent with no provider loss.
const ABSENT_FLOOR: &str =
    "Paykit wire 5.6: a permanent block floor seen live reads absent with no provider loss";

/// The refusal while the floor a raise builds on can't be read.
pub(crate) fn unreadable_floor() -> crate::error::PaykitError {
    Refusal::NotNow(crate::NotNowReason::FloorUnreadable).into()
}

/// Report an unavailable floor for retryable service failures. Preserve definite refusals,
/// conflicts, kept batch identities and errors that require action by the host. An answer with
/// a code the client doesn't know is final for nothing, whatever its status (Dispatch wire 7.6):
/// the floor counts as unavailable, so the raise stays owed, holding what waits for it, and a
/// read of the lists goes on.
pub(crate) fn floor_write_error(error: crate::error::PaykitError) -> crate::error::PaykitError {
    use pubky_dispatch_client::app::{AppError, Refusal as ClientRefusal};
    use pubky_dispatch_core::http::Retry;
    if error.kept_batch().is_some() || error.code() == Some(ErrorCode::Conflict) {
        return error;
    }
    match &error {
        crate::error::PaykitError::Client(AppError::Dispatch(answer))
            if answer.retry() == Some(Retry::No) =>
        {
            error
        }
        crate::error::PaykitError::Client(
            AppError::Dispatch(_)
            | AppError::Transport(_)
            | AppError::NotAnsweringAsAccount { .. }
            | AppError::Refused(ClientRefusal::NotNow(_)),
        ) => unreadable_floor(),
        _ => error,
    }
}

/// Whether the floor is temporarily unavailable: told by the reason, never by its text.
pub(crate) fn is_unreadable_floor(error: &crate::error::PaykitError) -> bool {
    matches!(
        error.refusal(),
        Some(Refusal::NotNow(crate::NotNowReason::FloorUnreadable))
    )
}

/// Whether a raise couldn't be written: the floor can't be read now, or a raise left unwritten
/// waits. Neither fails a read of the lists: the raise stays owed (module docs).
pub(crate) fn is_raise_unwritten(error: &crate::error::PaykitError) -> bool {
    is_unreadable_floor(error)
        || matches!(
            error.refusal(),
            Some(Refusal::NotNow(crate::NotNowReason::FloorRaiseWaiting))
        )
}

/// Whether a raise a read of the lists tried stays owed and the read goes on: unwritten
/// ([`is_raise_unwritten`]), or still meeting `409 conflict` after its retry, no batch kept.
/// The conflict refreshed the floor this app holds, never lowering it, and the raise owed
/// holds what waits for it meanwhile; the raise is built anew at the next read (Paykit wire
/// 5.6, Raising). A user's own unblock retries once, then returns the conflict.
pub(crate) fn is_raise_left_owed(error: &crate::error::PaykitError) -> bool {
    is_raise_unwritten(error)
        || (error.code() == Some(ErrorCode::Conflict) && error.kept_batch().is_none())
}

/// The error of a read of the lists whose raise got no answer: the client keeps the raise's
/// batch, which isn't the batch of the call the lists were read for, so it isn't named to the
/// caller ([`crate::error::PaykitError::kept_batch`]). It reads as the floor does until that
/// batch settles ([`Paykit::floor_write_is_kept`]): not readable now, the copy of the deny list
/// not known, so what it decides waits. A wallet-wide stop stays the error; so does any error
/// that names no batch.
pub(crate) fn raise_kept(error: crate::error::PaykitError) -> crate::error::PaykitError {
    if error.kept_batch().is_none() {
        return error;
    }
    let error = error.of_an_earlier_step();
    if crate::pay::stops_resume(&error) {
        return error;
    }
    unreadable_floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The floor record as an app holds it: `content`, authenticated or not, divergent or not.
    fn held(content: RecordContent, authenticated: bool, divergent: bool) -> SharedRecord {
        SharedRecord {
            deleted: false,
            key: [4; 32],
            collection: Collection::BlockFloor.name().into(),
            policy: Collection::BlockFloor.fixed_policy(),
            version: pubky_dispatch_core::ops::RecordVersion::new(1, 2),
            authenticated,
            writer: [1; 16],
            written_at_ms: Some(10),
            content,
            doubtful: false,
            flagged: false,
            not_taken: false,
            may_be_deleted: false,
            deleted_as_held: false,
            different_write_at_held_version: false,
            divergent,
        }
    }

    fn value(floor_ms: u64) -> RecordContent {
        RecordContent::Value(BlockFloorRecord::new(floor_ms).to_json().unwrap())
    }

    fn kept(seen_ms: Option<u64>, seen_in: Option<u64>, live_in: Option<u64>) -> FloorKept {
        FloorKept {
            seen_ms,
            seen_in,
            loss_bound_ms: None,
            live_in,
            divergent_at: None,
            divergent_event: None,
        }
    }

    #[test]
    fn test_floor_untrusted_writes_need_rewriting() {
        // Paykit wire 5.6, Rewriting the floor: a write the app refused or didn't take, and
        // a value that doesn't read, with or without a floor seen. The client keeps the
        // content it trusts under a refused write.
        let taken = held(value(70), true, false);
        assert_eq!(
            shared_floor_of(Some(&taken), None, FloorKept::default(), None, None),
            SharedFloor::Known(Some(70))
        );
        for untrusted in [
            SharedRecord {
                flagged: true,
                ..taken.clone()
            },
            SharedRecord {
                not_taken: true,
                ..taken.clone()
            },
        ] {
            assert_eq!(
                shared_floor_of(Some(&untrusted), None, FloorKept::default(), None, None),
                SharedFloor::Rewrite(Some(70))
            );
            let higher = BlockFloorRecord::new(90).to_json().unwrap();
            assert_eq!(
                shared_floor_of(
                    Some(&untrusted),
                    Some(&higher),
                    FloorKept::default(),
                    None,
                    None
                ),
                SharedFloor::Rewrite(Some(90))
            );
        }
        let seen = BlockFloorRecord::new(90).to_json().unwrap();
        for content in [
            RecordContent::Value(br#"{"v":1}"#.to_vec()),
            RecordContent::Unreadable(Unopened::DoesNotOpen),
            RecordContent::Unreadable(Unopened::Refused),
        ] {
            let unreadable = held(content, true, false);
            assert_eq!(
                shared_floor_of(Some(&unreadable), None, FloorKept::default(), None, None),
                SharedFloor::Rewrite(None)
            );
            assert_eq!(
                shared_floor_of(
                    Some(&unreadable),
                    Some(&seen),
                    FloorKept::default(),
                    None,
                    None
                ),
                SharedFloor::Rewrite(Some(90))
            );
        }
    }

    #[test]
    fn test_floor_unknown_without_a_value_or_a_seen_floor() {
        let none = FloorKept::default();
        assert_eq!(
            shared_floor_of(None, None, none, None, None),
            SharedFloor::Known(None)
        );
        let seen = BlockFloorRecord::new(70).to_json().unwrap();
        assert_eq!(
            shared_floor_of(None, Some(&seen), none, None, None),
            SharedFloor::Known(Some(70))
        );
        // A value sealed under a key not held yet is waited for, not rewritten.
        let sealed = RecordContent::Unreadable(Unopened::KeyNotHeld { data_epoch: 1 });
        assert_eq!(
            shared_floor_of(
                Some(&held(sealed, true, false)),
                Some(&seen),
                none,
                Some(1),
                None
            ),
            SharedFloor::Unknown(FloorUnknown::Unread)
        );
    }

    #[test]
    fn test_floor_applies_the_highest_of_the_value_the_mark_and_the_kept_floor() {
        let seen = BlockFloorRecord::new(70).to_json().unwrap();
        let kept = kept(Some(90), None, None);
        // A later lower write, an in-place restore or a lost mark never lowers the floor.
        let current = held(value(50), true, false);
        assert_eq!(
            shared_floor_of(Some(&current), Some(&seen), kept, None, None),
            SharedFloor::Known(Some(90))
        );
        assert_eq!(
            shared_floor_of(None, None, kept, None, None),
            SharedFloor::Known(Some(90))
        );
        let higher = held(value(120), true, false);
        assert_eq!(
            shared_floor_of(Some(&higher), Some(&seen), kept, None, None),
            SharedFloor::Known(Some(120))
        );
    }

    #[test]
    fn test_floor_needs_rewriting_below_the_loss_bound_whoever_wrote_it() {
        // Paykit wire 5.6, Rewriting the floor: generation 1 lost, the app's loss bound 100.
        // Below it, from before the loss, an upload, or proved after it, a write signed again
        // included: rewritten, up to the highest floor seen.
        let before = held(value(80), true, false);
        let upload = SharedRecord {
            version: pubky_dispatch_core::ops::RecordVersion::new(2, 3),
            ..held(value(80), false, false)
        };
        let after = SharedRecord {
            version: pubky_dispatch_core::ops::RecordVersion::new(2, 3),
            ..before.clone()
        };
        for below in [&before, &upload, &after] {
            assert_eq!(
                shared_floor_of(Some(below), None, FloorKept::default(), Some(1), Some(100)),
                SharedFloor::Rewrite(Some(80))
            );
        }
        // Absent after the loss, also after a floor seen live in a generation it covers.
        assert_eq!(
            shared_floor_of(
                None,
                None,
                kept(Some(70), Some(1), Some(1)),
                Some(1),
                Some(100)
            ),
            SharedFloor::Rewrite(Some(70))
        );
        // At the bound or above it, whoever wrote it and whenever: no rewrite.
        for at in [100, 120] {
            let floor = held(value(at), true, false);
            assert_eq!(
                shared_floor_of(Some(&floor), None, FloorKept::default(), Some(1), Some(100)),
                SharedFloor::Known(Some(at))
            );
        }
        // An app with no bound, as one added after the loss, or a key change in place with no
        // loss, rewrites nothing for the loss.
        assert_eq!(
            shared_floor_of(Some(&before), None, FloorKept::default(), Some(1), None),
            SharedFloor::Known(Some(80))
        );
        assert_eq!(
            shared_floor_of(Some(&after), None, FloorKept::default(), None, None),
            SharedFloor::Known(Some(80))
        );
    }

    #[test]
    fn test_floor_apps_with_different_bounds_rewrite_to_the_higher_one() {
        // Paykit wire 5.6, Rewriting the floor: two apps follow one loss, one of them keeping
        // a later window from another loss, so different bounds. The first writes its bound;
        // the second, whose bound is higher, finds it below and rewrites; then neither needs
        // to.
        let (low, high) = (100, 130);
        let first = held(value(low), true, false);
        assert_eq!(
            shared_floor_of(Some(&first), None, FloorKept::default(), Some(1), Some(low)),
            SharedFloor::Known(Some(low))
        );
        assert_eq!(
            shared_floor_of(
                Some(&first),
                None,
                FloorKept::default(),
                Some(1),
                Some(high)
            ),
            SharedFloor::Rewrite(Some(low))
        );
        let second = held(value(high), true, false);
        for bound in [low, high] {
            assert_eq!(
                shared_floor_of(
                    Some(&second),
                    None,
                    FloorKept::default(),
                    Some(1),
                    Some(bound)
                ),
                SharedFloor::Known(Some(high))
            );
        }
    }

    #[test]
    fn test_floor_lower_than_one_seen_before_a_loss_rewritten_up_to_it() {
        // Paykit wire 5.6, Rewriting the floor: seen at 90 in generation 1, which the loss of
        // generation 2 covers. A lower floor after it, or none, is rewritten up to 90, with
        // no loss bound, as at an app added after an earlier loss.
        let lower = SharedRecord {
            version: pubky_dispatch_core::ops::RecordVersion::new(3, 1),
            ..held(value(50), true, false)
        };
        assert_eq!(
            shared_floor_of(
                Some(&lower),
                None,
                kept(Some(90), Some(1), Some(3)),
                Some(2),
                None
            ),
            SharedFloor::Rewrite(Some(90))
        );
        // A generation not known is taken as covered.
        assert_eq!(
            shared_floor_of(
                Some(&lower),
                None,
                kept(Some(90), None, Some(3)),
                Some(2),
                None
            ),
            SharedFloor::Rewrite(Some(90))
        );
        // Seen in generation 3, after the loss: no loss since, the floor seen applies.
        assert_eq!(
            shared_floor_of(
                Some(&lower),
                None,
                kept(Some(90), Some(3), Some(3)),
                Some(2),
                None
            ),
            SharedFloor::Known(Some(90))
        );
        // At or above the floor seen, nothing to rewrite.
        let higher = held(value(90), true, false);
        assert_eq!(
            shared_floor_of(
                Some(&higher),
                None,
                kept(Some(90), Some(1), Some(1)),
                Some(2),
                None
            ),
            SharedFloor::Known(Some(90))
        );
    }

    #[test]
    fn test_floor_lower_than_seen_with_no_bound_stays_ignored() {
        // Paykit wire 5.6, Seen floor and permanence: a lower floor with no loss since the
        // floor seen is ignored, not rewritten, its writer shown; the floor seen applies.
        let lower = held(value(50), true, false);
        assert_eq!(
            shared_floor_of(
                Some(&lower),
                None,
                kept(Some(90), Some(1), Some(1)),
                None,
                None
            ),
            SharedFloor::Known(Some(90))
        );
        // With a bound above it, it is rewritten.
        assert_eq!(
            shared_floor_of(
                Some(&lower),
                None,
                kept(Some(90), Some(2), Some(2)),
                Some(1),
                Some(60)
            ),
            SharedFloor::Rewrite(Some(90))
        );
    }

    #[test]
    fn test_floor_absence_after_a_live_floor_holds_unless_a_loss_covers_it() {
        // Paykit wire 5.6, Seen floor and permanence: seen live in generation 3.
        let kept = kept(Some(70), Some(3), Some(3));
        // No loss, or one before the floor was seen live: the absence is unlawful.
        for lost in [None, Some(2)] {
            assert_eq!(
                shared_floor_of(None, None, kept, lost, Some(100)),
                SharedFloor::Unknown(FloorUnknown::Gone)
            );
        }
        // A loss of that generation or a later one covers it: rewritten below the bound, the
        // floor seen kept.
        for lost in [Some(3), Some(4)] {
            assert_eq!(
                shared_floor_of(None, None, kept, lost, Some(100)),
                SharedFloor::Rewrite(Some(70))
            );
        }
        // A record held decides as before.
        assert_eq!(
            shared_floor_of(Some(&held(value(80), true, false)), None, kept, None, None),
            SharedFloor::Known(Some(80))
        );
    }

    #[test]
    fn test_floor_unauthenticated_delete_keeps_the_floor_seen() {
        // Paykit wire 5.6: the service's word, never absence. With a floor seen it keeps it;
        // with none it can't be read.
        let delete = held(RecordContent::Deleted, false, false);
        let seen = BlockFloorRecord::new(70).to_json().unwrap();
        assert_eq!(
            shared_floor_of(Some(&delete), Some(&seen), FloorKept::default(), None, None),
            SharedFloor::Known(Some(70))
        );
        assert_eq!(
            shared_floor_of(Some(&delete), None, FloorKept::default(), None, None),
            SharedFloor::Unknown(FloorUnknown::Unread)
        );
        // An authenticated one, which the permanent policy forbids, holds whatever was seen.
        let authenticated = held(RecordContent::Deleted, true, false);
        assert_eq!(
            shared_floor_of(
                Some(&authenticated),
                Some(&seen),
                FloorKept::default(),
                None,
                None
            ),
            SharedFloor::Unknown(FloorUnknown::Gone)
        );
    }

    #[test]
    fn test_floor_divergence_needs_rewriting_until_a_strictly_later_write() {
        let seen = BlockFloorRecord::new(70).to_json().unwrap();
        // A divergent view needs rewriting, however high the floor it shows.
        let divergent = held(value(9_000_000_000_000), true, true);
        assert_eq!(
            shared_floor_of(
                Some(&divergent),
                Some(&seen),
                FloorKept::default(),
                None,
                None
            ),
            SharedFloor::Rewrite(Some(9_000_000_000_000))
        );
        // Kept over the write held then, version 2 of generation 1: a cleared view of that
        // write still needs it. A missing record is the absence alarm, as for any floor seen.
        // Reported with no write held, any write ends it.
        let none_held = FloorKept::default().with(FloorKept::divergent(None));
        assert_eq!(none_held.divergent_at, Some([0, 0]));
        assert_eq!(
            none_held.after_view(&held(value(10), true, false)),
            FloorKept::default()
        );
        let kept = FloorKept::default().with(FloorKept::of_view(&divergent, Some(1)));
        assert_eq!(kept.divergent_at, Some([1, 2]));
        let cleared = held(value(10_000), true, false);
        assert_eq!(kept.after_view(&cleared), kept);
        assert!(matches!(
            shared_floor_of(Some(&cleared), Some(&seen), kept, None, None),
            SharedFloor::Rewrite(_)
        ));
        assert_eq!(
            shared_floor_of(None, Some(&seen), kept, None, None),
            SharedFloor::Unknown(FloorUnknown::Gone)
        );
        // A strictly later write that isn't divergent ends it; a divergent one moves it.
        let later = SharedRecord {
            version: pubky_dispatch_core::ops::RecordVersion::new(1, 3),
            ..held(value(10_000), true, false)
        };
        assert_eq!(kept.after_view(&later).divergent_at, None);
        let later_divergent = SharedRecord {
            divergent: true,
            ..later.clone()
        };
        let moved = kept.with(FloorKept::of_view(&later_divergent, Some(1)));
        assert_eq!(
            moved.after_view(&later_divergent).divergent_at,
            Some([1, 3])
        );
        // The client's report over no record holds until any write.
        let reported = FloorKept::divergent(None);
        assert_eq!(reported.divergent_at, Some([0, 0]));
        assert_eq!(reported.after_view(&later).divergent_at, None);
    }

    /// The condition at `version` of the floor record (`App::record_condition`).
    fn condition_at(version: RecordVersion) -> Condition {
        Condition::RecordVersion {
            key: [4; 32],
            version,
        }
    }

    #[test]
    fn test_floor_lower_write_refused_stays_ignored_with_no_loss() {
        // Paykit wire 5.6, Seen floor and permanence: another app writes 50 over the floor of
        // 90 the app holds. The client refuses it as a lower floor, keeping 90 as the content
        // it trusts and the write flagged at version 3: the floor stays 90, not rewritten.
        let refused = SharedRecord {
            flagged: true,
            ..held(value(90), true, false)
        };
        let at = RecordVersion::new(1, 3);
        let view = FloorView::of(Some(&refused), &condition_at(at), Some(at), None, false);
        assert!(view.refused_lower);
        let kept_90 = kept(Some(90), Some(1), Some(1));
        assert_eq!(
            shared_floor_of(view, None, kept_90, None, None),
            SharedFloor::Known(Some(90))
        );
        // With a loss since the floor seen, or a loss bound the lower write may be below,
        // it is rewritten up to the floor seen.
        let view = FloorView::of(Some(&refused), &condition_at(at), Some(at), None, false);
        assert_eq!(
            shared_floor_of(view, None, kept_90, Some(1), None),
            SharedFloor::Rewrite(Some(90))
        );
        let view = FloorView::of(Some(&refused), &condition_at(at), Some(at), None, false);
        assert_eq!(
            shared_floor_of(
                view,
                None,
                kept(Some(90), Some(2), Some(2)),
                Some(1),
                Some(60)
            ),
            SharedFloor::Rewrite(Some(90))
        );
        // A write refused by another rule, a value that doesn't read, or one whose refusal
        // the condition doesn't name, is rewritten.
        for refused_at in [None, Some(RecordVersion::new(1, 2))] {
            let view = FloorView::of(Some(&refused), &condition_at(at), refused_at, None, false);
            assert!(!view.refused_lower);
            assert_eq!(
                shared_floor_of(view, None, kept_90, None, None),
                SharedFloor::Rewrite(Some(90))
            );
        }
        // Not flagged: the client took the write, whatever it kept refused before.
        let taken = held(value(90), true, false);
        assert!(
            !FloorView::of(Some(&taken), &condition_at(at), Some(at), None, false).refused_lower
        );
    }

    #[test]
    fn test_floor_held_record_absent_since_is_no_record() {
        // Paykit wire 5.6, Seen floor and permanence and Rewriting the floor: the app holds
        // the floor of 90 it saw live in generation 1, and the service of generation 2, whose
        // loss covers generation 1, answers it absent; the client's next write creates it
        // (its condition at version none). The service holds no floor: rewritten up to the
        // floor seen, never taken as the copy's 90.
        let copy = held(value(90), true, false);
        let absent = condition_at(RecordVersion::NONE);
        let view = FloorView::of(Some(&copy), &absent, None, None, false);
        assert!(view.held.is_none());
        let kept_90 = kept(Some(90), Some(1), Some(1));
        assert_eq!(
            shared_floor_of(view, None, kept_90, Some(1), Some(60)),
            SharedFloor::Rewrite(Some(90))
        );
        // The copy, taken as the service's, would spare the rewrite.
        assert_eq!(
            shared_floor_of(Some(&copy), None, kept_90, Some(1), Some(60)),
            SharedFloor::Known(Some(90))
        );
        // Seen live in a generation no loss covers: the rollback alarm's case.
        let view = FloorView::of(Some(&copy), &absent, None, None, false);
        assert_eq!(
            shared_floor_of(view, None, kept(Some(90), Some(2), Some(2)), Some(1), None),
            SharedFloor::Unknown(FloorUnknown::Gone)
        );
        // Still current there: the copy.
        let view = FloorView::of(
            Some(&copy),
            &condition_at(RecordVersion::new(1, 2)),
            None,
            None,
            false,
        );
        assert!(view.held.is_some());
    }

    #[test]
    fn test_floor_seen_generation_unknown_for_a_higher_mark() {
        // Paykit wire 5.6, Rewriting the floor: the floor kept was seen in generation 3, after
        // the loss of generation 2, but the mark of the newest value taken holds a higher
        // floor whose generation isn't kept: a loss may have lost it, so a lower floor is
        // rewritten up to it.
        let lower = held(value(50), true, false);
        let mark = BlockFloorRecord::new(95).to_json().unwrap();
        assert_eq!(
            shared_floor_of(
                Some(&lower),
                Some(&mark),
                kept(Some(90), Some(3), Some(3)),
                Some(2),
                None
            ),
            SharedFloor::Rewrite(Some(95))
        );
        // A mark no higher than the floor kept keeps its generation.
        let mark = BlockFloorRecord::new(90).to_json().unwrap();
        assert_eq!(
            shared_floor_of(
                Some(&lower),
                Some(&mark),
                kept(Some(90), Some(3), Some(3)),
                Some(2),
                None
            ),
            SharedFloor::Known(Some(90))
        );
    }

    #[test]
    fn test_floor_readiness_wakes_once_the_loss_bound_is_known() {
        // Paykit wire 5.6, Raising: a raise or rewrite left unwritten while the loss's
        // declaration time wasn't known is tried again once it is, whatever the wait.
        let waiting = FloorReadiness {
            keys: true,
            listed: true,
            opened: true,
            bound_known: false,
        };
        let known = FloorReadiness {
            bound_known: true,
            ..waiting
        };
        assert!(known.came_since(&waiting));
        assert!(!waiting.came_since(&known));
        assert!(!known.came_since(&known));
    }

    #[test]
    fn test_floor_divergence_report_taken_once() {
        // Paykit wire 5.6, Rewriting the floor: a report of the client's is of the write held
        // when it was first taken; the same report again marks nothing.
        let id = |epoch: u8, counter: u8| {
            let mut bytes = [epoch; EVENT_ID_LEN];
            bytes[EVENT_ID_LEN - 8..].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, counter]);
            EventId::from_bytes(&bytes).unwrap()
        };
        let kept = FloorKept {
            divergent_event: Some(id(1, 5).to_bytes()),
            ..FloorKept::default()
        };
        assert!(kept.has_taken(&id(1, 5)));
        assert_eq!(
            kept.has_taken(&id(1, 4)),
            id(1, 4).cmp_same_store(&id(1, 5)) != Some(std::cmp::Ordering::Greater)
        );
        assert!(!kept.has_taken(&id(1, 6)));
        assert!(!kept.has_taken(&id(2, 5)));
        assert!(!FloorKept::default().has_taken(&id(1, 5)));
        // Kept by both, the later of one store is kept.
        let later = FloorKept {
            divergent_event: Some(id(1, 6).to_bytes()),
            ..FloorKept::default()
        };
        let both = kept.with(later);
        assert!(both.has_taken(&id(1, 6)) && both.has_taken(&id(1, 5)));
    }

    #[test]
    fn test_floor_kept_write_deletes_what_keeps_nothing() {
        // What keeps nothing is deleted, never stored: its own check refuses it.
        assert!(matches!(
            FloorKept::default().write().unwrap(),
            pubky_dispatch_client::app::LocalWrite::Delete { key } if key == b"fk"
        ));
        let some = kept(Some(90), Some(1), Some(1));
        assert!(matches!(
            some.write().unwrap(),
            pubky_dispatch_client::app::LocalWrite::Put { key, .. } if key == b"fk"
        ));
        // A divergence alone ends at a strictly later write, leaving nothing.
        let later = SharedRecord {
            version: RecordVersion::new(1, 3),
            ..held(value(90), true, false)
        };
        let divergent = FloorKept::divergent(Some(&held(value(90), true, false)));
        assert!(divergent.after_view(&later).is_empty());
        // A delete nothing authenticates ends nothing.
        let unauthenticated = SharedRecord {
            version: RecordVersion::new(1, 3),
            ..held(RecordContent::Deleted, false, false)
        };
        assert_eq!(divergent.after_view(&unauthenticated), divergent);
    }

    fn missed(floor_ms: u64, deny: Option<Vec<[u8; 32]>>) -> crate::marks::MissedWidening {
        crate::marks::MissedWidening {
            id: crate::hold::HoldEpoch::new().unwrap(),
            windows: vec![crate::marks::BlockedWindow {
                from_ms: 1,
                until_ms: floor_ms,
                floor_ms,
            }],
            deny,
        }
    }

    #[test]
    fn test_floor_owed_raises_named_apart_when_they_share_a_time() {
        // An unblock's raise and two `missed` items' widenings, all to the same time, are three
        // raises: a retry record tried for one doesn't count the others as tried.
        let unblock = PendingUnblocks {
            to_ms: 90,
            senders: vec![[2; 32]],
        };
        let first = missed(90, Some(vec![[3; 32]]));
        let second = missed(90, Some(vec![[3; 32]]));
        let both = OwedRaises::of(Some(unblock.clone()), None, vec![first.clone(), second]);
        assert_eq!(both.to_ms(), Some(90));
        assert_eq!(both.ids().len(), 3);
        let one = OwedRaises::of(Some(unblock), None, vec![first]);
        assert!(both.ids().iter().any(|id| !one.ids().contains(id)));
        // The same raise is named the same at every read, a restart's included.
        let held = |hold| crate::marks::MissedWidening {
            id: crate::hold::HoldEpoch::from_bytes(hold),
            ..missed(90, Some(vec![[3; 32]]))
        };
        let read = OwedRaises::of(None, None, vec![held([9; 16])]);
        assert_eq!(read, OwedRaises::of(None, None, vec![held([9; 16])]));
        assert_ne!(
            read.ids(),
            OwedRaises::of(None, None, vec![held([8; 16])]).ids()
        );
        // A window of the same hold and ends with another floor is another raise.
        let lower = crate::marks::MissedWidening {
            windows: vec![crate::marks::BlockedWindow {
                from_ms: 1,
                until_ms: 90,
                floor_ms: 80,
            }],
            ..held([9; 16])
        };
        assert_ne!(read.ids(), OwedRaises::of(None, None, vec![lower]).ids());
    }

    /// The condition of a write built on version `(generation, version)`.
    fn version_at(generation: u64, version: u64) -> Condition {
        Condition::RecordVersion {
            key: [4; 32],
            version: pubky_dispatch_core::ops::RecordVersion::new(generation, version),
        }
    }

    #[test]
    fn test_floor_state_tells_a_floor_moved_at_its_version() {
        // The same floor record at the same version, whose write a recovery installed at
        // another application, names another state; so does a different write at that
        // version, a delete and none. The same record and condition name the same state.
        let at = held(value(70), true, false);
        let by_version = version_at(1, 2);
        let before = floor_state_of(Some(&at), &by_version);
        assert_eq!(before, floor_state_of(Some(&at.clone()), &by_version));
        let application = |seq| Condition::RecordCurrent {
            key: [4; 32],
            revision: pubky_dispatch_core::shared::ApplicationRef {
                generation: 2,
                seq,
                item_hash: [5; 32],
            },
            deleted: false,
        };
        let recovered = floor_state_of(Some(&at), &application(7));
        assert_ne!(before, recovered);
        assert_ne!(recovered, floor_state_of(Some(&at), &application(8)));
        let other_write = SharedRecord {
            different_write_at_held_version: true,
            ..at.clone()
        };
        assert_ne!(before, floor_state_of(Some(&other_write), &by_version));
        let deleted = held(RecordContent::Deleted, true, false);
        assert_ne!(before, floor_state_of(Some(&deleted), &by_version));
        assert_ne!(before, floor_state_of(None, &version_at(0, 0)));
    }

    #[test]
    fn test_floor_owed_raises_cover_unblocks_restores_and_missed_items() {
        // Nothing owed: no floor, no ask held.
        let none = OwedRaises::of(None, None, Vec::new());
        assert!(!none.any() && !none.holds_asks_to(&[1; 32]));
        // An unblock's raise holds its senders' one-time requests and asks, no one else's.
        let unblock = OwedRaises::of(
            Some(PendingUnblocks {
                to_ms: 50,
                senders: vec![[1; 32]],
            }),
            None,
            Vec::new(),
        );
        assert_eq!(unblock.to_ms(), Some(50));
        assert!(unblock.holds_one_time_requests_of(&[1; 32]) && unblock.holds_asks_to(&[1; 32]));
        assert!(!unblock.holds_one_time_requests_of(&[2; 32]) && !unblock.holds_asks_to(&[2; 32]));
        // A restore's owed widening names no sender: every ask waits, no entry does.
        let mut hold = crate::hold::RestoreHold::of(10, None);
        hold.verdict = crate::hold::RestoreVerdict::NotClean;
        hold.widening_read = Some(crate::marks::WideningRead {
            at_ms: 70,
            deny: Vec::new(),
        });
        let restore = OwedRaises::of(None, Some(&hold), Vec::new());
        assert_eq!(restore.to_ms(), Some(70));
        assert!(restore.holds_asks_to(&[2; 32]) && !restore.holds_one_time_requests_of(&[2; 32]));
        // A missed item's widening owes a raise from its write: before its read of the lists,
        // which is then due, and once that read holds a blocked sender. A read that holds none
        // owes none.
        let read = OwedRaises::of(None, None, vec![missed(90, Some(vec![[3; 32]]))]);
        assert_eq!(read.to_ms(), Some(90));
        assert!(read.holds_asks_to(&[2; 32]) && !read.unread());
        let unread = OwedRaises::of(None, None, vec![missed(80, None)]);
        assert_eq!(unread.to_ms(), Some(80));
        assert!(unread.holds_asks_to(&[2; 32]) && unread.unread());
        assert!(!OwedRaises::of(None, None, vec![missed(90, Some(Vec::new()))]).any());
        // The floor applied meanwhile is the highest owed.
        let all = OwedRaises::of(
            Some(PendingUnblocks {
                to_ms: 50,
                senders: vec![[1; 32]],
            }),
            Some(&hold),
            vec![missed(90, Some(vec![[3; 32]]))],
        );
        assert_eq!(all.to_ms(), Some(90));
    }

    #[test]
    fn test_floor_raise_retry_waits_from_the_second_try_up_to_ten_minutes() {
        // Paykit wire 5.6, Raising: no wait after one unwritten try; a minute after a second
        // in a row, doubling after each further one, up to 10 minutes.
        let waits: Vec<u64> = (1..=8).map(RaiseRetry::wait_after).collect();
        assert_eq!(
            waits,
            [0, 60_000, 120_000, 240_000, 480_000, 600_000, 600_000, 600_000]
        );
        assert_eq!(RaiseRetry::wait_after(u32::MAX), 600_000);
        let kept = |tries| RaiseRetry {
            tries,
            tried_at_ms: 1_000_000,
            tried: vec![RaiseId::of("unblock")],
            floor: floor_state_of(None, &version_at(0, 0)),
            ready: FloorReadiness::default(),
        };
        assert!(kept(1).reads() && kept(9).reads() && !kept(0).reads());
        // The wait counts from the try; a clock that went back since ends it at once.
        assert!(kept(1).waited(1_000_000, 0));
        assert!(!kept(2).waited(1_059_999, 0) && kept(2).waited(1_060_000, 0));
        assert!(!kept(9).waited(1_599_999, 0) && kept(9).waited(1_600_000, 0));
        assert!(kept(9).waited(999_999, 0) && kept(2).waited(0, 0));
        // A clock set back between checks: 21 s on it, 61 s on the monotonic clock.
        assert!(kept(2).waited(1_021_000, 61_000) && !kept(2).waited(1_021_000, 21_000));
        let future = RaiseRetry {
            tried_at_ms: u64::MAX,
            ..kept(9)
        };
        assert!(future.waited(1_000_000, 0));
    }

    #[test]
    fn test_floor_kept_only_grows() {
        let a = FloorKept {
            seen_ms: Some(70),
            seen_in: Some(3),
            loss_bound_ms: Some(3),
            live_in: Some(3),
            divergent_at: Some([3, 1]),
            divergent_event: None,
        };
        let b = FloorKept {
            seen_ms: Some(90),
            seen_in: Some(2),
            loss_bound_ms: Some(2),
            live_in: Some(2),
            divergent_at: None,
            divergent_event: None,
        };
        let both = FloorKept {
            seen_ms: Some(90),
            seen_in: Some(2),
            loss_bound_ms: Some(3),
            live_in: Some(3),
            divergent_at: Some([3, 1]),
            divergent_event: None,
        };
        assert_eq!(a.with(b), both);
        assert_eq!(b.with(a), both);
        assert_eq!(FloorKept::default().with(a), a);
        assert!(FloorKept::default().is_empty());
        let view = held(value(80), true, true);
        assert_eq!(
            FloorKept::of_view(&view, Some(4)),
            FloorKept {
                seen_ms: Some(80),
                seen_in: Some(4),
                loss_bound_ms: None,
                live_in: Some(4),
                divergent_at: Some([1, 2]),
                divergent_event: None,
            }
        );
        // A delete is no live floor; an installation's copy tells no generation.
        let deleted = held(RecordContent::Deleted, false, false);
        assert_eq!(FloorKept::of_view(&deleted, Some(4)).live_in, None);
        assert_eq!(FloorKept::of_view(&view, None).seen_in, None);
        assert_eq!(FloorKept::of_view(&view, None).live_in, None);
    }

    /// A floor value of `floor_ms` with a member no writer here knows.
    fn with_unknown_member(floor_ms: u64) -> Vec<u8> {
        let json = BlockFloorRecord::new(floor_ms).to_json().unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        value["later_member"] = serde_json::json!({"kinds": ["a", {"b": null}]});
        serde_json::to_vec(&value).unwrap()
    }

    #[test]
    fn test_floor_write_base_keeps_the_seen_unknown_members_over_a_value_that_does_not_read() {
        let seen = with_unknown_member(70);
        let expected = BlockFloorRecord::read(&seen).unwrap();
        assert!(!expected.unknown.is_empty());
        // The value held doesn't read: the value seen is the base.
        let malformed = br#"{"v":1}"#;
        assert_eq!(write_base(Some(malformed), Some(&seen), Some(70)), expected);
        assert_eq!(write_base(None, Some(&seen), Some(70)), expected);
        // Raised, it writes those members back as read.
        let raised = expected.raised(90).unwrap().to_json().unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&seen).unwrap();
        value["floor"] =
            serde_json::from_slice::<serde_json::Value>(&raised).unwrap()["floor"].clone();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&raised).unwrap(),
            value
        );
    }

    fn client(error: pubky_dispatch_client::app::AppError) -> crate::error::PaykitError {
        crate::error::PaykitError::Client(error)
    }

    fn answered(code: ErrorCode) -> pubky_dispatch_client::app::AppError {
        pubky_dispatch_client::app::AppError::Dispatch(
            pubky_dispatch_client::error::ClientError::Dispatch {
                status: 400,
                code,
                message: String::new(),
                current: serde_json::Value::Null,
                known_version: None,
                retry_after: None,
                head_present: false,
            },
        )
    }

    fn lost() -> pubky_dispatch_client::app::AppError {
        pubky_dispatch_client::app::AppError::Transport(
            pubky_dispatch_client::error::TransportError::Connect("down".into()),
        )
    }

    #[test]
    fn test_floor_write_error_keeps_a_failure_of_the_app_itself() {
        use pubky_dispatch_client::app::{Alarm, AppError, Refusal as ClientRefusal, StoreFailure};
        use pubky_dispatch_client::error::StoreError;
        // A store failure, the protocol's included, an alarm and an app stopped are returned
        // as they are: none is a floor to wait for.
        let failures = [
            AppError::Store(StoreError::Unavailable),
            AppError::Protocol(StoreFailure::unavailable(StoreError::Unavailable)),
            AppError::Alarm(Alarm::Equivocation { version: 3 }),
            AppError::Refused(ClientRefusal::Stopped),
        ];
        for failure in failures {
            let text = failure.to_string();
            let error = floor_write_error(client(failure));
            assert!(!is_unreadable_floor(&error), "{text}");
            let crate::error::PaykitError::Client(kept) = &error else {
                panic!("{text}");
            };
            assert_eq!(kept.to_string(), text);
        }
    }

    #[test]
    fn test_floor_write_error_keeps_a_kept_batch_and_a_conflict() {
        use pubky_dispatch_client::app::AppError;
        // A batch the client kept goes at the next write or read: never "nothing queued",
        // whatever failed, an answer lost included.
        for inner in [lost(), answered(ErrorCode::Unavailable)] {
            let error = floor_write_error(client(AppError::Kept {
                batch_id: [7; 16],
                error: Box::new(inner),
            }));
            assert_eq!(error.kept_batch(), Some([7; 16]));
            assert!(!is_unreadable_floor(&error));
        }
        let conflict = floor_write_error(client(answered(ErrorCode::Conflict)));
        assert_eq!(conflict.code(), Some(ErrorCode::Conflict));
    }

    #[test]
    fn test_floor_raise_left_owed_after_a_conflict_with_nothing_kept() {
        use pubky_dispatch_client::app::AppError;
        use pubky_dispatch_client::error::StoreError;
        // A conflict after the retry leaves the raise owed and the read of the lists going;
        // a batch the client kept goes at the next write or read, so the read waits for it.
        let conflict = floor_write_error(client(answered(ErrorCode::Conflict)));
        assert!(is_raise_left_owed(&conflict));
        let kept = floor_write_error(client(AppError::Kept {
            batch_id: [7; 16],
            error: Box::new(answered(ErrorCode::Conflict)),
        }));
        assert_eq!(kept.code(), Some(ErrorCode::Conflict));
        assert!(!is_raise_left_owed(&kept));
        // Told to the caller of the read as a floor not readable now, never as its own batch;
        // a store failure or a stop of the app stays itself, the batch not named either.
        assert!(is_unreadable_floor(&raise_kept(kept)));
        for stop in [
            AppError::Store(StoreError::Unavailable),
            answered(ErrorCode::NotCurrent),
        ] {
            let told = raise_kept(client(AppError::Kept {
                batch_id: [7; 16],
                error: Box::new(stop),
            }));
            assert!(!is_unreadable_floor(&told), "{told}");
            assert_eq!(told.kept_batch(), None);
        }
        assert_eq!(
            raise_kept(client(answered(ErrorCode::Conflict))).code(),
            Some(ErrorCode::Conflict)
        );
        assert!(is_raise_left_owed(&unreadable_floor()));
        assert!(!is_raise_left_owed(&floor_write_error(client(answered(
            ErrorCode::PermissionMissing
        )))));
    }

    #[test]
    fn test_floor_write_error_waits_for_a_dispatch_that_may_answer_otherwise_or_does_not_answer() {
        // With nothing kept, an answer the Dispatch may change, no answer, or a batch the
        // client refuses for now queues nothing: the ask waits as for a floor that can't be
        // read.
        let not_now = pubky_dispatch_client::app::AppError::Refused(
            pubky_dispatch_client::app::Refusal::NotNow("kept batches at their bound".into()),
        );
        for error in [
            answered(ErrorCode::Unavailable),
            answered(ErrorCode::RateLimited),
            lost(),
            not_now,
        ] {
            assert!(is_unreadable_floor(&floor_write_error(client(error))));
        }
    }

    #[test]
    fn test_floor_write_error_unknown_code_leaves_the_raise_owed() {
        use pubky_dispatch_client::app::AppError;
        // Final for nothing, whatever its status (Dispatch wire 7.6): the raise stays owed and
        // the read of the lists goes on. A batch the client kept stays the call's own.
        for status in [400, 403, 404, 409, 429, 503] {
            let unknown = || {
                AppError::Dispatch(pubky_dispatch_client::error::ClientError::UnknownCode {
                    status,
                    code: "a_later_code".into(),
                    retry_after: None,
                })
            };
            let error = floor_write_error(client(unknown()));
            assert!(is_unreadable_floor(&error), "{status}: {error}");
            assert!(is_raise_left_owed(&error), "{status}: {error}");
            let kept = floor_write_error(client(AppError::Kept {
                batch_id: [7; 16],
                error: Box::new(unknown()),
            }));
            assert_eq!(kept.kept_batch(), Some([7; 16]), "{status}");
            assert!(!is_unreadable_floor(&kept), "{status}");
        }
    }

    #[test]
    fn test_floor_unreadable_told_by_its_reason() {
        assert!(is_unreadable_floor(&unreadable_floor()));
        assert_eq!(
            unreadable_floor().to_string(),
            "refused: not now: Paykit wire 5.6: the block floor can't be read now"
        );
    }

    #[test]
    fn test_floor_unreadable_not_told_by_text_alone() {
        use crate::NotNowReason;
        // Another wait whose text reads the same is not the floor's: only the reason tells.
        let text = crate::NotNowReason::FloorUnreadable.to_string();
        let same_text: crate::error::PaykitError =
            Refusal::HeldForUser(crate::HeldForUserReason::DispatchClient(text.clone())).into();
        assert!(!is_unreadable_floor(&same_text));
        let other: crate::error::PaykitError =
            Refusal::NotNow(NotNowReason::ReadAgain("the deny list must be read again")).into();
        assert!(!is_unreadable_floor(&other));
        assert!(!is_unreadable_floor(&Refusal::Usage(text).into()));
    }

    #[test]
    fn test_floor_write_error_keeps_a_refusal_the_same_request_does_not_change() {
        use pubky_dispatch_core::http::Retry;
        // An answer the Retry column says "No" to is the Dispatch's refusal, as it is: never a
        // floor to wait for.
        for code in [ErrorCode::PermissionMissing, ErrorCode::CertExpired] {
            assert_eq!(code.retry(), Retry::No);
            let error = floor_write_error(client(answered(code)));
            assert!(!is_unreadable_floor(&error), "{error}");
            assert_eq!(error.code(), Some(code));
        }
    }

    #[test]
    fn test_floor_write_base_is_the_value_held_when_it_reads() {
        let held = with_unknown_member(40);
        let seen = BlockFloorRecord::new(70).to_json().unwrap();
        assert_eq!(
            write_base(Some(&held), Some(&seen), Some(70)),
            BlockFloorRecord::read(&held).unwrap()
        );
        // With nothing that reads, a record of the floor alone.
        assert_eq!(
            write_base(Some(br#"{"v":1}"#), None, None),
            BlockFloorRecord::new(0)
        );
    }
}
