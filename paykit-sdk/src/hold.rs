//! The hold after a restore (Paykit spec 7.2, "What a restore loses"), one-time branch, and
//! the same hold after a `missed` item.
//!
//! A backup can predate a payee's cancellation of a request it holds open: the restored app
//! would see the request payable. So every restore from a backup holds the open requests,
//! as the restore itself sets it: [`crate::protocol::PaykitProtocol`]'s restore step adds the
//! hold to the writes it installs, in the restore's one commit, so no restore can leave it
//! out. The hold stays in force until the client's verdict on the restore is known
//! (`App::restore_held_cursor`; Dispatch spec 12.4, "The held cursor"): a clean one, the first
//! feed page read after the restore reporting a cursor at or behind the backup's position,
//! lifts it with no question to the user and no re-send asked for it, since no entry after
//! the backup's position was passed; ahead or unknown leaves it as below
//! ([`Paykit::take_restore_verdict`]). Every write carries the restored cursor move, which
//! would leave the verdict unknown, so while it isn't known a call that writes or reconciles
//! makes the first read itself first ([`Paykit::first_read_before_writing`]). The holds from
//! before the restore, of an earlier restore or a `missed` item, are carried whatever the
//! verdict: the backup's, with the user's confirmations of them (`hb/`), which never release
//! this restore's own hold, and those of an installation a restore in place replaces
//! (`hold/restored.rs`). A `missed` item (Dispatch spec 8.2)
//! shows the service deleted entries before the app read them, a payee's cancellation
//! possibly among them: the protocol's `missed` step sets the same hold (`mh`) and drops
//! every confirmation of an earlier one, in the commit that passes the item.
//!
//! Every hold reaches up to its bound, by one rule ([`Reach`]), so a request made later
//! isn't held. A `missed` item's is its last acceptance time. A restore's, and that of an
//! item whose end isn't known (the client's `u64::MAX`, `mu`), is the service time verified
//! at the first read that completes with a feed page of the identity's service now, once the
//! hold is in force ([`Paykit::bound_holds`]); until then it holds every open request. A request past the
//! bound can still be an old one its payee dated ahead, come again without its cancellation:
//! nothing marks a copy sent again. So one accepted far from its date is paid or accepted
//! only by hand ([`Paykit::left_to_the_user`]). While a request is held:
//!
//! - no automatic attempt is made on it, and a handoff made before is not repeated at a
//!   resume;
//! - a manual one only once the user has seen that the payee may have cancelled it
//!   ([`crate::PayOptions::possibly_cancelled_confirmed`]), which ends the hold for that
//!   request;
//! - a cancellation the record shows, or the app keeps, stops it for good, and no
//!   confirmation overrides it (Paykit spec 8.1).
//!
//! After a restore whose verdict isn't clean, once the records are read again, the app
//! asks every counterparty with an open request to re-send what its inbox accepted from
//! the acceptance time of the last entry the backup's cursor had passed, less the clock
//! tolerance (Paykit spec 9). A cancellation that comes back is kept and placed as any
//! other. The asks wait for the verdict, as the widening of the block marks does
//! (`marks.rs`): none goes while it isn't known, and none for a clean restore. A host that
//! ends reconcile mode before any verdict is known gets none from the client any more, so
//! the restore counts as not clean then ([`Paykit::finish_reconcile`]).

mod restored;

pub(crate) use restored::RestoredHolds;

use paykit_lib::collections::Collection;
use paykit_lib::records::ActivityRecord;
use pubky_dispatch_client::app::Protocol as _;
use pubky_dispatch_client::app::{
    AppError, Collection as DispatchCollection, HeldCursor, Initiator, PolicyFamily, RecordContent,
    Refusal as ClientRefusal, ReplyGrantOnRelease, Unopened,
};
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::http::Retry;
use pubky_dispatch_core::records::{AppCert, CLOCK_TOLERANCE_MS};
use pubky_dispatch_core::scopes::Permission;
use pubky_dispatch_core::sig::SignedDoc;
use serde::{Deserialize, Serialize};

use crate::allowances::{Consent, ConsentEntry};
use crate::error::{PaykitError, Refusal, Result};
use crate::marks::WideningRead;
use crate::paykit::Paykit;
use crate::requests::{cancelled, payment_ended, rejected};
use crate::state::{key, Tx};

/// A request held after a restore or a `missed` item, as the user is shown it
/// ([`Refusal::HeldAfterRestore`], [`crate::RequestView::held`]; Paykit spec 7.2, "What a
/// restore loses"): its record, and the holds in force over it then. The user's answer
/// carries it back ([`crate::PayOptions::with_possibly_cancelled_confirmed`],
/// [`crate::AcceptOptions::with_possibly_cancelled_confirmed`],
/// [`Paykit::confirm_possibly_cancelled`]), and ends only that hold: once a newer restore
/// or `missed` item holds the request again, or a clean verdict a later report ends, the
/// answer is refused with the hold in force now, and nothing is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldRequest {
    record: [u8; 32],
    epoch: HoldEpoch,
    restored: bool,
    missed_bound_ms: Option<u64>,
    missed_end_unknown: bool,
    newest_missed_item_ms: Option<u64>,
}

/// Identifies the restore or missed item that most recently established a hold. Times
/// alone cannot distinguish two gaps at the same service time or two restores of a backup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HoldEpoch(#[serde(with = "serde_b64")] [u8; 16]);

impl HoldEpoch {
    pub(crate) fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub(crate) fn new() -> pubky_dispatch_core::Result<Self> {
        pubky_dispatch_core::enc::random_bytes().map(Self)
    }

    #[cfg(test)]
    pub(crate) fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

/// The hold a user's confirmation ends ([`Paykit::pass_hold`]): the request record and the
/// hold identifier the user confirmed it under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HoldEnd {
    record: [u8; 32],
    epoch: HoldEpoch,
}

impl HoldEnd {
    /// The `hc/` key that records the confirmation, under the hold it was given for: a
    /// write the client applies after a newer hold neither confirms it nor replaces the
    /// newer hold's own confirmation.
    pub(crate) fn confirmation(&self) -> String {
        key::hold_confirmed(&self.record, &self.epoch)
    }
}

impl HeldRequest {
    /// Whether both views are of the same request under the same hold.
    fn names(&self, other: &Self) -> bool {
        self.record == other.record && self.epoch == other.epoch
    }

    /// The request's activity record key.
    pub fn record(&self) -> [u8; 32] {
        self.record
    }
}

/// An Allowance as the user is shown it to confirm its automatic payment again
/// ([`Refusal::AllowanceConfirmationNeeded`], [`crate::AllowanceView::hold`]; Paykit spec
/// 8.3, "Ends reach the executor"): its record, and the hold in force when it was shown, set
/// by the latest restore or `missed` item, if any. The user's confirmation carries it back
/// ([`Paykit::confirm_allowance_executor`]) and counts only for that hold: once a newer
/// restore or `missed` item has set another, the confirmation is refused with the hold in
/// force now, and nothing is written, so the user is asked again. It also carries the
/// provider loss the app had followed: a confirmation shown before a newer loss is refused
/// the same way (Paykit spec 8.3, "After provider loss").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowanceHold {
    record: [u8; 32],
    epoch: Option<HoldEpoch>,
    loss: Option<u64>,
}

impl AllowanceHold {
    /// The Allowance's record key.
    pub fn record(&self) -> [u8; 32] {
        self.record
    }
}

/// The hold a restore set (`p/rh`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestoreHold {
    /// From when the counterparties are asked to re-send: the acceptance time of the last
    /// entry the backup's cursor passed, less the clock tolerance.
    pub(crate) resend_from_ms: u64,
    /// The re-sends are all queued.
    pub(crate) asks_queued: bool,
    /// The counterparties asked already while a record of the copy was sealed, in
    /// increasing order ([`Paykit::queue_restore_asks`]).
    pub(crate) asked: Vec<[u8; 32]>,
    /// Whether the backup, or the installation a restore in place replaces, held a restore's
    /// hold in force itself, of an earlier restore that isn't clean, or one that restore
    /// carried: that hold goes on up to its own bound, whatever this restore's verdict, and a
    /// confirmation carried from the backup (`hb/`) releases it.
    pub(crate) earlier: bool,
    /// The bound of that earlier hold ([`Reach`]), the later of two, as carried or as set
    /// since: `None` while it holds every open request.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) earlier_bound_ms: Option<u64>,
    /// Whether an earlier restore's re-sends were still to be asked for: they are asked for,
    /// from the earliest of the restores' times, whatever this restore's verdict.
    pub(crate) earlier_asks: bool,
    /// The client's verdict on this restore, as Paykit took it
    /// ([`Paykit::take_restore_verdict`]).
    pub(crate) verdict: RestoreVerdict,
    /// The bound of this restore's own hold ([`Reach`]), set once the verdict isn't clean
    /// ([`Paykit::bound_holds`]): `None` while it holds every open request.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) bound_ms: Option<u64>,
    /// The start of this restore's block window until its marks and floor are applied.
    /// A clean restore keeps it in case a later cursor report ends the clean verdict.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) widening_from_ms: Option<u64>,
    /// The first read of the lists after this restore, even if it preceded the verdict.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) widening_read: Option<WideningRead>,
    /// A widening a previous restore still owed.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) earlier_widening: Option<OwedWidening>,
    /// The earliest start among previous restores still waiting for their first list read.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) earlier_unread_from_ms: Option<u64>,
}

/// A restore's widening of the block marks owed as of a read of the lists
/// ([`RestoreHold::earlier_widening`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwedWidening {
    /// The widening's start.
    pub(crate) from_ms: u64,
    /// The read it is applied as of.
    pub(crate) read: WideningRead,
}

impl OwedWidening {
    /// One widening covering `self` and `other`: from the earlier start, as of the later
    /// read, with the counterparties either read's deny list holds.
    pub(crate) fn covering(self, other: Self) -> Self {
        let mut deny = self.read.deny;
        deny.extend(other.read.deny);
        deny.sort_unstable();
        deny.dedup();
        Self {
            from_ms: self.from_ms.min(other.from_ms),
            read: WideningRead {
                at_ms: self.read.at_ms.max(other.read.at_ms),
                deny,
            },
        }
    }

    /// The one of the two owed, or one that covers both.
    fn covering_both(one: Option<Self>, other: Option<Self>) -> Option<Self> {
        match (one, other) {
            (Some(one), Some(other)) => Some(one.covering(other)),
            (one, other) => one.or(other),
        }
    }
}

/// The client's verdict on a restore, as Paykit took it (Dispatch spec 12.4, "The held
/// cursor"; `App::restore_held_cursor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RestoreVerdict {
    /// Not known yet: the hold is in force, as after a restore that isn't clean.
    Open,
    /// Clean: the hold is lifted; it holds nothing and asks for nothing.
    Clean,
    /// Ahead or unknown, or a clean verdict a later report ended: the hold is in force for
    /// good.
    NotClean,
}

impl RestoreHold {
    /// The hold of a restore whose backup's cursor had passed entries accepted up to
    /// `cursor_time_ms`, over the holds of `before`: the backup's, and the one of the
    /// installation a restore in place replaces.
    pub(crate) fn of<'a>(
        cursor_time_ms: u64,
        before: impl IntoIterator<Item = &'a RestoreHold>,
    ) -> Self {
        let own = resend_from(cursor_time_ms);
        let mut hold = Self {
            resend_from_ms: own,
            asks_queued: false,
            asked: Vec::new(),
            earlier: false,
            earlier_bound_ms: None,
            earlier_asks: false,
            verdict: RestoreVerdict::Open,
            bound_ms: None,
            widening_from_ms: Some(own),
            widening_read: None,
            earlier_widening: None,
            earlier_unread_from_ms: None,
        };
        for before in before {
            hold.carry(before);
        }
        hold
    }

    /// Carry `before`, a hold from before this restore, beside any carried already: up to the
    /// later bound, owing what either still owes.
    fn carry(&mut self, before: &RestoreHold) {
        if before.asks_owed() {
            self.earlier_asks = true;
            self.resend_from_ms = self.resend_from_ms.min(before.resend_from_ms);
        }
        let earlier = Reach::covering_both(self.earlier_reach(), before.reach());
        self.earlier = earlier.is_some();
        self.earlier_bound_ms = earlier.and_then(Reach::bound_ms);
        self.earlier_widening =
            OwedWidening::covering_both(self.earlier_widening.take(), before.owed_before());
        let unread = before
            .widening_from_ms
            .filter(|_| before.in_force() && before.widening_read.is_none());
        self.earlier_unread_from_ms = [
            self.earlier_unread_from_ms,
            unread,
            before.earlier_unread_from_ms,
        ]
        .into_iter()
        .flatten()
        .min();
    }

    /// Whether re-sends are still to be asked for: this restore's while its hold is in
    /// force, or an earlier one's. What a restore carries over from this state
    /// ([`RestoreHold::earlier_asks`]).
    pub(crate) fn asks_owed(&self) -> bool {
        !self.asks_queued && (self.in_force() || self.earlier_asks)
    }

    /// Whether the re-sends owed are asked for now: this restore's only once a verdict
    /// that isn't clean is known, so a clean restore asks nothing for itself; an earlier
    /// one's the backup owed whatever this verdict.
    pub(crate) fn asks_due(&self) -> bool {
        !self.asks_queued && self.has_resend_duty()
    }

    fn has_resend_duty(&self) -> bool {
        self.verdict == RestoreVerdict::NotClean || self.earlier_asks
    }

    /// Whether this restore's own hold holds: until a clean verdict lifts it.
    pub(crate) fn in_force(&self) -> bool {
        self.verdict != RestoreVerdict::Clean
    }

    /// How far this restore's own hold reaches, while it is in force.
    fn own_reach(&self) -> Option<Reach> {
        self.in_force().then(|| Reach::of(self.bound_ms))
    }

    /// How far the earlier hold carried reaches, if there is one.
    fn earlier_reach(&self) -> Option<Reach> {
        self.earlier.then(|| Reach::of(self.earlier_bound_ms))
    }

    /// How far the holds reach together, this restore's own and an earlier one: what a
    /// restore carries over from this state ([`RestoreHold::earlier`]).
    fn reach(&self) -> Option<Reach> {
        Reach::covering_both(self.own_reach(), self.earlier_reach())
    }

    /// Set the bounds still missing to `verified_ms`: this restore's own once its verdict
    /// isn't clean, never while that isn't known, and an earlier hold's whatever the
    /// verdict. A bound once set stays.
    fn bound_by(&mut self, verified_ms: u64) {
        if self.verdict == RestoreVerdict::NotClean {
            self.bound_ms.get_or_insert(verified_ms);
        }
        if self.earlier {
            self.earlier_bound_ms.get_or_insert(verified_ms);
        }
    }

    /// Whether a hold in force has no bound yet.
    fn bound_owed(&self) -> bool {
        self.verdict == RestoreVerdict::NotClean && self.bound_ms.is_none()
            || self.earlier && self.earlier_bound_ms.is_none()
    }

    /// The widening still to be applied as of the first read it kept, once a later report
    /// ended its clean verdict: its start and that read.
    pub(crate) fn widening_owed(&self) -> Option<OwedWidening> {
        match (self.verdict, self.widening_from_ms, &self.widening_read) {
            (RestoreVerdict::NotClean, Some(from_ms), Some(read)) => Some(OwedWidening {
                from_ms,
                read: read.clone(),
            }),
            _ => None,
        }
    }

    /// What a restore from a backup holding this hold still owes of its widenings: this
    /// hold's own owed one, and an earlier one it carried, kept as one that covers both.
    fn owed_before(&self) -> Option<OwedWidening> {
        let own = self
            .widening_from_ms
            .zip(self.widening_read.clone())
            .filter(|_| self.in_force())
            .map(|(from_ms, read)| OwedWidening { from_ms, read });
        OwedWidening::covering_both(own, self.earlier_widening.clone())
    }

    /// Earlier re-sends and an earlier bound belong to a carried hold, and a restore's own
    /// bound to a verdict that isn't clean. Partial or completed progress belongs to a
    /// restore that had re-sends to queue.
    pub(crate) fn is_valid(&self) -> bool {
        (!self.earlier_asks || self.earlier)
            && (!self.asks_queued || self.has_resend_duty())
            && (self.asked.is_empty() || self.asks_due())
            && self.asked.windows(2).all(|pair| pair[0] < pair[1])
            && (self.bound_ms.is_none() || self.verdict == RestoreVerdict::NotClean)
            && (self.earlier_bound_ms.is_none() || self.earlier)
            && self.in_order()
    }

    /// A stored read must belong to a window and be at or after its start.
    fn in_order(&self) -> bool {
        (self.verdict == RestoreVerdict::NotClean || self.widening_from_ms.is_some())
            && self.widening_read.as_ref().is_none_or(|read| {
                self.widening_from_ms
                    .is_some_and(|from_ms| read.at_ms >= from_ms)
            })
            && self
                .earlier_widening
                .as_ref()
                .is_none_or(|owed| owed.read.at_ms >= owed.from_ms)
    }
}

/// From when a restore whose backup's cursor had passed entries accepted up to
/// `cursor_time_ms` asks its counterparties to re-send: that time less the clock tolerance.
pub(crate) fn resend_from(cursor_time_ms: u64) -> u64 {
    cursor_time_ms.saturating_sub(CLOCK_TOLERANCE_MS)
}

/// How far a hold reaches: the one rule for a restore's and a `missed` item's (Paykit spec
/// 7.2, "What a restore loses" and "What a `missed` item loses").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    /// Its bound isn't known yet: every open request.
    Every,
    /// Up to its bound, a service time in Unix milliseconds: no earlier than any time at
    /// which a cancellation this app never saw may have been accepted.
    UpTo(u64),
}

impl Reach {
    /// The reach of a hold whose bound is kept as `bound_ms`, `None` while it isn't known.
    fn of(bound_ms: Option<u64>) -> Self {
        bound_ms.map_or(Self::Every, Self::UpTo)
    }

    /// The bound as it is kept.
    fn bound_ms(self) -> Option<u64> {
        match self {
            Self::Every => None,
            Self::UpTo(bound) => Some(bound),
        }
    }

    /// The reach that covers both holds, `None` for one not in force.
    fn covering_both(one: Option<Self>, other: Option<Self>) -> Option<Self> {
        match (one, other) {
            (Some(Self::UpTo(a)), Some(Self::UpTo(b))) => Some(Self::UpTo(a.max(b))),
            (Some(_), Some(_)) => Some(Self::Every),
            (one, other) => one.or(other),
        }
    }

    /// What the hold makes of the open request of `record` (Paykit spec 7.2, "What a restore
    /// loses"). Up to a bound, one the app's inbox accepted no later than it is held whatever
    /// its signed `created_at` says, a date its payee chooses: that the app first saw a
    /// request later rests on the service's time alone. One accepted later is held only when
    /// created earlier than the bound plus the clock tolerance, as an old request sent again
    /// is: a request created later can't have had its cancellation among what this app never
    /// saw. A request with no acceptance time is held; a record with no request has none to
    /// hold.
    ///
    /// One the hold leaves alone may still be an old one, dated ahead by its payee, read with
    /// its cancellation by the lost installation, and sent again alone. Its date can't tell,
    /// so one accepted more than the clock tolerance before or after it is left to the user,
    /// however long after the bound: the app can't see its first acceptance, nor rely on a
    /// sender to stop at its replay deadline (Paykit spec 9). One accepted close to its date
    /// is taken as sent when it was made. A recurring request already accepted is past the
    /// answer this decides.
    fn judge(self, record: &ActivityRecord) -> Judged {
        let Self::UpTo(bound) = self else {
            return Judged::Held;
        };
        let Some((request, body)) = crate::requests::request_of(record) else {
            return Judged::New;
        };
        let created = request.message().created_at_ms;
        match request.accepted_at() {
            Some(accepted)
                if accepted > bound && created >= bound.saturating_add(CLOCK_TOLERANCE_MS) =>
            {
                let answered = body.is_recurring() && crate::requests::accepted(record);
                if !answered && accepted.abs_diff(created) > CLOCK_TOLERANCE_MS {
                    Judged::LeftToTheUser
                } else {
                    Judged::New
                }
            }
            _ => Judged::Held,
        }
    }

    /// Whether the open request of `record` is held.
    fn holds(self, record: &ActivityRecord) -> bool {
        self.judge(record) == Judged::Held
    }
}

/// The refusal of an automatic payment or acceptance of a request no hold covers, left to
/// the user ([`Paykit::left_to_the_user`]).
pub(crate) fn may_be_sent_again() -> Refusal {
    Refusal::NotAutomatic(
        "Paykit spec 7.2: the request may be an old one sent again after a restore or a \
         `missed` item"
            .into(),
    )
}

/// What a hold makes of an open request ([`Reach::judge`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Judged {
    /// Held until the user confirms it.
    Held,
    /// Not held, and paid or accepted only by hand: it may be an old one that came again
    /// without its cancellation.
    LeftToTheUser,
    /// Made after everything the hold covers.
    New,
}

/// The hold a `missed` item set (`p/mh`), bounded. An item whose end isn't known sets `p/mu`
/// instead, which holds every open request until [`Paykit::bound_holds`] writes this.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MissedHold {
    /// No earlier than the acceptance time of any entry the items told of: an item's last
    /// acceptance time (`MissedEntries::accepted_until_ms`), or, for one whose end isn't
    /// known, a service time verified after the read that handed it.
    pub(crate) bound_ms: u64,
}

impl MissedHold {
    /// The hold bounded by `bound_ms` ([`MissedHold::bound_ms`]).
    pub(crate) fn bounded_by(bound_ms: u64) -> Self {
        Self { bound_ms }
    }
}

/// Which side waits for a wider certificate's scope keys ([`Paykit::scope_keys_awaited`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeysAwaited {
    /// The payer's records, claims or `paykit_pay` key: a resume writes nothing to the dispatch.
    PayerSide,
    /// Only records the payer's side doesn't read: a resume goes on.
    PayeeSideOnly,
}

/// A side of the shared records, by the collections it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecordSide {
    /// `payer_activity`, `payment_lists`, `block_floor` and `payer_history`.
    Payer,
    /// `payee_activity` and `payee_history`, every label's, and `settlements`.
    Payee,
    /// Pending proposals, accepted Allowances and their spending ledgers (Paykit spec 8.1, "Records not listed yet";
    /// Paykit spec 8.3).
    Allowances,
    /// Every collection of Paykit's.
    All,
}

impl RecordSide {
    /// The collections of the side.
    pub(crate) fn collections(self) -> Vec<DispatchCollection> {
        let payer = crate::activity::family(Collection::PayerActivity);
        let payee = crate::activity::family(Collection::PayeeActivity);
        let settlements = crate::activity::family(Collection::Settlements);
        let lists = crate::activity::family(Collection::PaymentLists);
        let floor = crate::activity::family(Collection::BlockFloor);
        let proposals = crate::activity::family(Collection::AllowanceProposals);
        let allowances = crate::activity::family(Collection::Allowances);
        let ledgers = crate::activity::family(Collection::AllowanceLedgers);
        let payer_history = crate::activity::family(Collection::PayerHistory);
        let payee_history = crate::activity::family(Collection::PayeeHistory);
        match self {
            Self::Payer => vec![payer, lists, floor, payer_history],
            Self::Payee => vec![payee, settlements, payee_history],
            Self::Allowances => vec![proposals, allowances, ledgers],
            Self::All => vec![
                payer,
                payee,
                lists,
                floor,
                proposals,
                allowances,
                ledgers,
                settlements,
                payer_history,
                payee_history,
            ],
        }
    }
}

/// Whether `scope` reads `collection`, or a member of it: its read scope, or, in a sub-scope
/// family, one of its sub-scopes (Dispatch spec 3.3, 10.3).
fn read_by_scope(collection: &DispatchCollection, scope: &str) -> bool {
    scope == collection.policy.read_scope
        || (collection.family == PolicyFamily::SubScopes
            && pubky_dispatch_core::scopes::split(scope)
                .is_some_and(|(name, sub)| sub.is_some() && name == collection.policy.read_scope))
}

/// Whether the app's copy of `side`'s records may lack records, so a record's absence there
/// decides nothing yet (Paykit spec 8.1, "Records not listed yet"): a restore's or a `missed`
/// item's mark (`marked`, `p/nl` or `p/ml`), no certificate kept as listed under (`p/lc`),
/// or `held`, the certificate held now, another than `listed` while it reads a collection
/// of the side, or a member of one. The one rule for every caller: [`Paykit::unlisted`],
/// [`Paykit::payer_waits`], and the receive step, which reads the same state through its
/// context.
///
/// Any other certificate counts, not only one that reads more than `listed`: one held
/// between the two may have read less, and the copy then lacks what was written meanwhile
/// though `held` reads no more than `listed`. Nothing of Paykit's can say which certificates
/// were held between: the client takes each in a commit of its own, and one read can take
/// several, at its start and at each `identity.json` that lists a renewal it keeps (Dispatch
/// spec 3.2). So only a listing ends it, which keeps the certificate it ran under
/// ([`Paykit::list_records`]); a side `held` reads none of lacks nothing it reads.
pub(crate) fn side_unlisted(
    side: RecordSide,
    marked: bool,
    listed: Option<&AppCert>,
    held: &AppCert,
) -> bool {
    marked
        || listed.is_none_or(|listed| {
            listed.hash() != held.hash()
                && side
                    .collections()
                    .iter()
                    .any(|collection| collection.readable_by(held))
        })
}

/// Why the shared records aren't listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unlisted {
    /// No certificate has been listed yet. A wallet action can run the initial listing.
    FirstListing,
    /// A restore set `p/nl`: the client owes a listing too, which its next read makes
    /// before the feed (Dispatch spec 12.4 step 2.1).
    Restore,
    /// A `missed` item set `p/ml` (Dispatch spec 8.2): the client lists again at the start of
    /// its next read, so entries later in the read that passed the item, and calls before
    /// the next one, would decide from the copy as it was. A listing Paykit makes
    /// ([`Paykit::list_records`]) ends this, at the end of that receive.
    Missed,
    /// The certificate the app holds is another than the one the records were last listed
    /// under (`p/lc`, [`side_unlisted`]). A client owes a listing too for
    /// one that reads collections, or members of one, that the certificate before it didn't
    /// (Dispatch spec 8.3), made at the start of a later read once it holds the scope keys,
    /// but tells no caller when it made it: a listing Paykit makes ([`Paykit::list_records`])
    /// ends this.
    Certificate,
}

/// What the store holds of the records' last listing, read once for a receive's steps
/// ([`Paykit::update_listing`]).
pub(crate) struct Listing {
    /// A restore's mark (`p/nl`).
    restored: bool,
    /// A `missed` item's mark (`p/ml`).
    missed: bool,
    /// The certificate the records were last listed under (`p/lc`).
    cert: Option<AppCert>,
}

impl Listing {
    /// Why the shared records aren't listed under `held`, the certificate held now, if they
    /// aren't: a restore's mark, a `missed` item's, or `held` being another than the one last
    /// listed under. All of it is stored, and only a listing writes `p/lc`, so a read that
    /// takes a certificate and fails, a failed write, a crash or a restart before the next
    /// listing loses nothing.
    pub(crate) fn unlisted(&self, held: &AppCert) -> Option<Unlisted> {
        if self.missed && !self.restored {
            return Some(Unlisted::Missed);
        }
        self.unlisted_besides_missed(held)
    }

    /// [`Listing::unlisted`] without a `missed` item's mark, which can stand beside another
    /// cause.
    fn unlisted_besides_missed(&self, held: &AppCert) -> Option<Unlisted> {
        if self.restored {
            return Some(Unlisted::Restore);
        }
        let Some(listed) = &self.cert else {
            return Some(Unlisted::FirstListing);
        };
        side_unlisted(RecordSide::All, false, Some(listed), held).then_some(Unlisted::Certificate)
    }

    /// [`side_unlisted`] for `side` under `held`, the certificate held now.
    pub(crate) fn side_unlisted(&self, side: RecordSide, held: &AppCert) -> bool {
        side_unlisted(side, self.restored || self.missed, self.cert.as_ref(), held)
    }
}

impl Paykit {
    /// The certificate the shared records were last listed under (`p/lc`), if one is kept.
    async fn listed_cert(&self) -> Result<Option<AppCert>> {
        let Some(signed) = self.local_get::<SignedDoc>(key::LISTED_CERT).await? else {
            return Ok(None);
        };
        AppCert::verify(&signed, &self.identity())
            .map(Some)
            .map_err(|_| PaykitError::corrupt())
    }

    /// What the store holds of the last listing.
    async fn listing(&self) -> Result<Listing> {
        Ok(Listing {
            restored: self
                .local_get::<bool>(key::RECORDS_UNLISTED)
                .await?
                .is_some(),
            missed: self
                .local_get::<bool>(key::MISSED_UNLISTED)
                .await?
                .is_some(),
            cert: self.listed_cert().await?,
        })
    }

    /// Bring `listing`, read earlier in this receive, up to date: read again only while it
    /// leaves records unlisted, since a step in between may have listed them. Nothing after
    /// a receive's read of the feed takes a listing back: only a restore and a `missed` item
    /// set their marks, and a certificate taken since is the one it is compared with.
    pub(crate) async fn update_listing(&self, listing: &mut Listing) -> Result<()> {
        if listing.unlisted(self.app.cert()).is_some() {
            *listing = self.listing().await?;
        }
        Ok(())
    }

    /// Why the shared records aren't listed, if they aren't ([`Listing::unlisted`]).
    pub(crate) async fn unlisted(&self) -> Result<Option<Unlisted>> {
        Ok(self.listing().await?.unlisted(self.app.cert()))
    }

    /// [`side_unlisted`] for `side`, from what the store holds. With no certificate kept as
    /// listed under, as after a join, the copy may be empty, and a call that only reads is
    /// refused rather than answer from it.
    pub(crate) async fn side_unlisted(&self, side: RecordSide) -> Result<bool> {
        Ok(self.listing().await?.side_unlisted(side, self.app.cert()))
    }

    /// The certificate the records were last listed under, when the one held now leaves
    /// them unlisted ([`side_unlisted`]). With none kept, as after a join or a restore, every
    /// side is unlisted: its records are listed once.
    async fn unlisted_since(&self) -> Result<Option<Option<AppCert>>> {
        match self.listed_cert().await? {
            None => Ok(Some(None)),
            Some(listed) => {
                Ok(
                    side_unlisted(RecordSide::All, false, Some(&listed), self.app.cert())
                        .then_some(Some(listed)),
                )
            }
        }
    }

    /// Whether the app waits for a certificate's scope keys, which the signer stores when it
    /// is next online (Dispatch spec 3.5), and on which side: the records aren't listed under
    /// it ([`side_unlisted`]), and can't be until the keys come. The payer's side waits when
    /// the app lacks the current key of `paykit_pay`, the certificate reads claims the one listed
    /// under didn't, or the payer's side isn't listed under it; otherwise only the payee's
    /// side does, which a payment's resume doesn't touch.
    pub(crate) async fn scope_keys_awaited(&self) -> Result<Option<KeysAwaited>> {
        if self.holds_scope_keys() {
            return Ok(None);
        }
        let Some(since) = self.unlisted_since().await? else {
            return Ok(None);
        };
        let held = self.app.cert();
        // Nothing listed yet: every side waits.
        let Some(listed) = since else {
            return Ok(Some(KeysAwaited::PayerSide));
        };
        // Without the current `paykit_pay` key the payer's records can't be written, as after a
        // data epoch rotation.
        let pay_key = self
            .app
            .scope_key(self.app.data_epoch(), "paykit_pay")
            .is_some();
        // Claims read now and not under the certificate listed under. Today this follows from the
        // payer collections' term or from `paykit_pay` not held, where a resume reads nothing:
        // `claims.read` comes with `paykit_pay`, which reads `payer_activity`, or with
        // `paykit_allowance` (paykit-lib `scopes.rs`), which doesn't hold `paykit_pay`. It is kept
        // so the rule doesn't lean on that table.
        let claims = !listed.has_permission(Permission::ClaimsRead)
            && held.has_permission(Permission::ClaimsRead);
        let payer =
            !pay_key || claims || side_unlisted(RecordSide::Payer, false, Some(&listed), held);
        Ok(Some(if payer {
            KeysAwaited::PayerSide
        } else {
            KeysAwaited::PayeeSideOnly
        }))
    }

    /// Whether the payer's side waits ([`KeysAwaited`], `keys` as
    /// [`Paykit::scope_keys_awaited`] gave it): the payer's records, claims or `paykit_pay` key
    /// wait, or keys wait while the payer's side of the copy isn't listed yet
    /// ([`side_unlisted`]), as a restore's isn't. Nothing built on the payer's records is
    /// written then, at a resume or a receive.
    pub(crate) async fn payer_waits(&self, keys: Option<KeysAwaited>) -> Result<bool> {
        Ok(keys == Some(KeysAwaited::PayerSide)
            || (keys.is_some() && self.side_unlisted(RecordSide::Payer).await?))
    }

    /// Whether the app holds, at the current data epoch, the key of every scope of its
    /// certificate that reads a collection of Paykit's (Dispatch spec 3.5): a certificate
    /// just taken that reads more gets them with the key bundle the next read fetches, and
    /// a listing before then keeps values it can't open, so it waits for them. The client
    /// skips its own listing exactly while this doesn't hold, so it also tells whether a
    /// read listed ([`Paykit::records_listed`]).
    pub(crate) fn holds_scope_keys(&self) -> bool {
        let epoch = self.app.data_epoch();
        let collections = RecordSide::All.collections();
        self.app
            .cert()
            .scopes()
            .iter()
            .filter(|scope| self.protocol.has_keys(scope))
            .filter(|scope| collections.iter().any(|c| read_by_scope(c, scope)))
            .all(|scope| self.app.scope_key(epoch, scope).is_some())
    }

    /// The current hold identifier (`he`), `None` before any restore or `missed` item.
    pub(crate) async fn current_hold(&self) -> Result<Option<HoldEpoch>> {
        self.local_get::<HoldEpoch>(key::HOLD_EPOCH).await
    }

    /// The Allowance at `record` with the hold in force now, as the user is shown it.
    pub(crate) async fn allowance_hold(&self, record: &[u8; 32]) -> Result<AllowanceHold> {
        Ok(AllowanceHold {
            record: *record,
            epoch: self.current_hold().await?,
            loss: self.app.own_identity().body().recovery_from,
        })
    }

    /// Whether this app holds the user's approval of automatic execution of the Allowance
    /// at `record`, given under the current hold.
    pub(crate) async fn execution_approved(&self, record: &[u8; 32]) -> Result<bool> {
        let hold = self.current_hold().await?;
        Ok(self
            .local_get::<bool>(&key::execution_approval(record, hold.as_ref()))
            .await?
            .unwrap_or_default())
    }

    /// Whether the request record at `record_key`, `record`, is held after a restore or a
    /// `missed` item: one of them set the hold, the user hasn't confirmed this request
    /// since, and it is open.
    /// After a restore every open request is held until the client's verdict shows the
    /// restore clean, which lifts the hold ([`Paykit::take_restore_verdict`]). After any
    /// other restore, and after a `missed` item, the hold reaches up to its bound
    /// ([`Reach`]): a request made later isn't held, and nothing releases one that is
    /// automatically (Paykit spec 7.2, "What a restore loses"). While a bound isn't known,
    /// every open request is held ([`Paykit::bound_holds`]).
    ///
    /// A restore carries the holds its backup held: an earlier restore's
    /// ([`RestoreHold::earlier`]) and a `missed` item's (`mh`, `mu`), with the user's
    /// confirmations of them (`hb/`). This restore's own hold, while in force, is released
    /// only by a confirmation given since it (`hc/`); a carried one by either.
    ///
    /// A confirmation is kept under the hold identifier (`he`) it was given under, and only
    /// the current one's counts: each restore, `missed` item, and clean verdict a later
    /// report ends sets a new one. A confirmation the client applies only later, such as one
    /// in an attempt's batch kept to send again, lands under its own hold, so it neither
    /// confirms a newer hold nor touches that hold's confirmation.
    pub(crate) async fn held(
        &self,
        record_key: &[u8; 32],
        record: &ActivityRecord,
    ) -> Result<bool> {
        self.held_with(&mut HoldReads::default(), record_key, record)
            .await
    }

    /// [`Paykit::held`], with the hold's own values taken from `reads`, which a list read
    /// shares across its records so it reads each of them once.
    pub(crate) async fn held_with(
        &self,
        reads: &mut HoldReads,
        record_key: &[u8; 32],
        record: &ActivityRecord,
    ) -> Result<bool> {
        self.held_across_with(reads, record_key, record, None).await
    }

    /// A seller stop crossing an accepted first handoff leaves any restore or missed-item
    /// hold in force (Paykit spec 7.2, 8.1).
    pub(crate) async fn held_across_payee_stop(
        &self,
        record_key: &[u8; 32],
        record: &ActivityRecord,
        crossing_payee: Option<[u8; 32]>,
    ) -> Result<bool> {
        self.held_across_with(
            &mut HoldReads::default(),
            record_key,
            record,
            crossing_payee,
        )
        .await
    }

    async fn held_across_with(
        &self,
        reads: &mut HoldReads,
        record_key: &[u8; 32],
        record: &ActivityRecord,
        crossing_payee: Option<[u8; 32]>,
    ) -> Result<bool> {
        let hold = reads.restore_hold(self).await?;
        let holds = |reach: Option<Reach>| reach.is_some_and(|reach| reach.holds(record));
        let own = holds(hold.as_ref().and_then(RestoreHold::own_reach));
        if !own
            && !holds(hold.as_ref().and_then(RestoreHold::earlier_reach))
            && !holds(reads.missed_reach(self).await?)
        {
            return Ok(false);
        }
        if payment_ended(record, crossing_payee) {
            return Ok(false);
        }
        let Some(epoch) = reads.epoch(self).await? else {
            // A hold with no identifier is one no confirmation can be matched to.
            return Ok(true);
        };
        if self
            .local_get::<bool>(&key::hold_confirmed(record_key, &epoch))
            .await?
            .is_some()
        {
            return Ok(false);
        }
        Ok(own
            || self
                .local_get::<bool>(&key::hold_confirmed_before(record_key, &epoch))
                .await?
                .is_none())
    }

    /// Whether the open request of `record`, which no hold covers, is paid or accepted only
    /// by hand after a restore that isn't clean or a `missed` item: it may be an old one that
    /// came again without its cancellation ([`Judged::LeftToTheUser`]). The user needs no
    /// confirmation for it.
    pub(crate) async fn left_to_the_user(&self, record: &ActivityRecord) -> Result<bool> {
        self.left_to_the_user_with(&mut HoldReads::default(), record)
            .await
    }

    /// [`Paykit::left_to_the_user`], with the hold's own values taken from `reads`.
    pub(crate) async fn left_to_the_user_with(
        &self,
        reads: &mut HoldReads,
        record: &ActivityRecord,
    ) -> Result<bool> {
        let hold = reads.restore_hold(self).await?;
        let restored = hold.as_ref().and_then(RestoreHold::reach);
        let reach = Reach::covering_both(restored, reads.missed_reach(self).await?);
        Ok(reach.is_some_and(|reach| reach.judge(record) == Judged::LeftToTheUser))
    }

    /// The hold over the request at `record_key`, as [`HeldRequest`] shows it: what
    /// [`Paykit::held`] holds it by now. Every restore and every `missed` item changes it,
    /// and so does a clean verdict a later report ends.
    pub(crate) async fn held_request(&self, record_key: &[u8; 32]) -> Result<HeldRequest> {
        self.held_request_with(&mut HoldReads::default(), record_key)
            .await
    }

    /// [`Paykit::held_request`], with the hold's own values taken from `reads`.
    pub(crate) async fn held_request_with(
        &self,
        reads: &mut HoldReads,
        record_key: &[u8; 32],
    ) -> Result<HeldRequest> {
        let hold = reads.restore_hold(self).await?;
        let newest_missed_item_ms = reads.newest_missed_item(self).await?;
        Ok(HeldRequest {
            record: *record_key,
            epoch: reads.epoch(self).await?.ok_or_else(PaykitError::corrupt)?,
            restored: hold.as_ref().is_some_and(RestoreHold::in_force),
            missed_bound_ms: reads.missed_hold(self).await?.map(|missed| missed.bound_ms),
            missed_end_unknown: reads.missed_end_unknown(self).await?,
            newest_missed_item_ms,
        })
    }

    /// Whether the request at `record_key`, its record `record`, may go on over its hold:
    /// not held, or held as the user was shown it and confirmed, `confirmed`. `Ok(None)` when
    /// not held; `Ok(Some(end))` with the hold the confirmation ends, which its writer keeps
    /// under `hc/` ([`HoldEnd::confirmation`]).
    ///
    /// # Errors
    ///
    /// [`Refusal::HeldAfterRestore`] with the hold in force now, for a held request the
    /// user didn't confirm as held so; a store failure.
    pub(crate) async fn pass_hold(
        &self,
        record_key: &[u8; 32],
        record: &ActivityRecord,
        confirmed: Option<&HeldRequest>,
    ) -> Result<Option<HoldEnd>> {
        if !self.held(record_key, record).await? {
            return Ok(None);
        }
        let held = self.held_request(record_key).await?;
        // The identifier tells which hold the user saw, since every new one changes it. What
        // else the view shows may change under the same hold, as when its bound is set.
        if !confirmed.is_some_and(|seen| seen.names(&held)) {
            return Err(Refusal::HeldAfterRestore {
                held: Box::new(held),
            }
            .into());
        }
        Ok(Some(HoldEnd {
            record: held.record,
            epoch: held.epoch,
        }))
    }

    /// Whether [`Paykit::pass_hold`] refuses the request: held, and not `confirmed` as held so.
    pub(crate) async fn hold_unconfirmed(
        &self,
        record_key: &[u8; 32],
        record: &ActivityRecord,
        confirmed: Option<&HeldRequest>,
    ) -> Result<bool> {
        match self.pass_hold(record_key, record, confirmed).await {
            Ok(_) => Ok(false),
            Err(error) if matches!(error.refusal(), Some(Refusal::HeldAfterRestore { .. })) => {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// The bound of the `missed` items' hold, as the app keeps it: 0 without one.
    pub(crate) async fn missed_bound(&self) -> Result<u64> {
        let hold = self.local_get::<MissedHold>(key::MISSED_HOLD).await?;
        Ok(hold.map_or(0, |hold| hold.bound_ms))
    }

    /// Set the bounds still missing ([`Reach`]): of a restore's hold once its verdict isn't
    /// clean, of an earlier one its backup held, and of a `missed` item whose end isn't
    /// known (`mu`). Called at a receive whose read completed with a feed page of generation
    /// `page_generation`, once the verdict is taken: the client noted that page's time, so
    /// the highest service time it verified (Dispatch spec 10.1) is that time or a later one,
    /// never only one kept from before the read (Paykit spec 7.2, "What a restore loses"). It
    /// is no earlier than anything the lost installation read, which its inbox had accepted
    /// before the restore, or before the report that ended a clean verdict, nor than any entry
    /// the item stands for.
    ///
    /// That holds for a page of the service the identity uses now. One it has moved away from
    /// may still answer, and its clock says nothing of what the new one accepted. So the own
    /// `identity.json` is read again here, once per bound, and must name the generation the
    /// page is of. When it doesn't, or can't be read, no bound is set, every open request stays
    /// held, and the next read tries again. The receive told any held change before its read
    /// ([`Paykit::held_change_settled_before_read`]), so a renewal may be taken here.
    ///
    /// An item's bound is the later of it and the bound of an earlier item, which the
    /// `missed` step left in place. All in one commit, so a crash before it leaves every
    /// open request held. The hold's identifier stays: a bound sets no new hold, so an
    /// answer the user gives to it counts.
    pub(crate) async fn bound_holds(&mut self, page_generation: u64) -> Result<()> {
        let restored = if self.hold_bound_owed {
            self.local_get::<RestoreHold>(key::RESTORE_HOLD)
                .await?
                .filter(RestoreHold::bound_owed)
        } else {
            None
        };
        let end_unknown = self
            .local_get::<bool>(key::MISSED_END_UNKNOWN)
            .await?
            .is_some();
        if restored.is_none() && !end_unknown {
            self.hold_bound_owed = false;
            return Ok(());
        }
        if Box::pin(self.own_identity_read_now()).await?.is_err()
            || self.app.own_identity().generation() != page_generation
        {
            return Ok(());
        }
        let Some(verified) = self.service_time() else {
            return Ok(());
        };
        let mut tx = Tx::default();
        let mut missed_bound = None;
        if let Some(mut hold) = restored {
            hold.bound_by(verified);
            tx.put(key::RESTORE_HOLD, &hold)?;
        }
        if end_unknown {
            let bound = self.missed_bound().await?.max(verified);
            tx.put(key::MISSED_HOLD, &MissedHold::bounded_by(bound))?;
            missed_bound = Some(bound);
            tx.delete(key::MISSED_END_UNKNOWN);
        }
        self.local_commit(tx).await?;
        if let Some(bound) = missed_bound {
            self.protocol.keep_missed_bound(bound);
        }
        self.hold_bound_owed = false;
        Ok(())
    }

    /// The user has seen that the payee may have cancelled `request` since the backup the
    /// app was restored from, or a `missed` item, and lets its payment go on: the request's
    /// hold ends, as a payment confirmed with
    /// [`crate::PayOptions::possibly_cancelled_confirmed`] ends it, so a handoff made before
    /// the hold is repeated at a later resume (Paykit spec 7.2). It never overrides a
    /// cancellation the record shows or the app keeps. A later `missed` item holds the
    /// request again. `held` must be the exact value the user saw, from
    /// [`crate::RequestView::held`] or [`Refusal::HeldAfterRestore`].
    ///
    /// # Errors
    ///
    /// [`Refusal::NotNow`] while the app can't tell whether it holds the request: its record
    /// is sealed under a scope key the app doesn't hold yet, or it is missing from a copy
    /// that may lack records; [`Refusal::HeldForUser`] while its value doesn't read; [`Refusal::NotFound`] when the copy
    /// holds no record of it. [`Refusal::HeldAfterRestore`] with the current hold when
    /// `held` differs; nothing is confirmed. A store failure.
    pub async fn confirm_possibly_cancelled(
        &mut self,
        request: &crate::requests::RequestRef,
        held: &HeldRequest,
        _confirmed: pubky_dispatch_client::app::UserConfirmed,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        let target = crate::activity::ActivityTarget::payer(
            paykit_lib::derive::natural_key::request_record(&request.payee, &request.request_hash),
        );
        let record_key = self.activity_key(&target)?;
        self.activity_write_base(&record_key).await?;
        let Some(record) = self.held_activity(&target).await? else {
            return Err(self.request_record_refusal(&target).await?);
        };
        if let Some(end) = self.pass_hold(&record_key, &record, Some(held)).await? {
            self.local_put(&end.confirmation(), &true).await?;
        }
        Ok(())
    }

    /// A restored time above the backup's highest verified service time plus the clock
    /// tolerance is clamped to that bound: the cursor time (`ct`), with the hold's re-send
    /// time, the two times of each mark of dropped messages (`pd/`, `ud/`, `kw/`), and the
    /// acceptance time of each stop (`kc/`, an Allowance's `ae/`) and kept reply (`pr/`). A
    /// cursor time ahead of
    /// any the backup verified would ask counterparties to re-send from the future, so
    /// nothing would come back (Paykit spec 7.2, "What a restore loses"); a mark or a kept
    /// message dated there would never expire. Clamped, not refused: the times decide only
    /// where the re-sends start and when the items go, and a restore must not fail on them.
    /// Without a verified time the device clock is the bound. Each value is read bound to its
    /// key first, as a restore reads it.
    pub(crate) async fn bound_restored_cursor_time(&mut self) -> Result<()> {
        let bound = self
            .service_time()
            .unwrap_or_else(|| self.now())
            .saturating_add(CLOCK_TOLERANCE_MS);
        let mut tx = Tx::default();
        let mut hold = self.local_get::<RestoreHold>(key::RESTORE_HOLD).await?;
        self.hold_bound_owed = hold.as_ref().is_some_and(RestoreHold::bound_owed);
        let held = hold.clone();
        if let Some(cursor) = self.local_get::<u64>(key::CURSOR_TIME).await? {
            if cursor > bound {
                tx.put(key::CURSOR_TIME, &bound)?;
                if let Some(hold) = hold.as_mut() {
                    hold.resend_from_ms = hold.resend_from_ms.min(resend_from(bound));
                }
            }
        }
        for family in [
            crate::marks::MarkFamily::Replies,
            crate::marks::MarkFamily::Unverified,
            crate::marks::MarkFamily::Blocked,
        ] {
            for (rest, mut mark) in self
                .local_scan::<crate::marks::DropMark>(family.prefix())
                .await?
            {
                if mark.clamp(bound) {
                    tx.put(&format!("{}{rest}", family.prefix()), &mark)?;
                }
            }
        }
        let family = crate::marks::MarkFamily::KeyWaits;
        for (rest, mut held) in self
            .local_scan::<crate::marks::KeyWaitMark>(family.prefix())
            .await?
        {
            if held.mark.clamp(bound) {
                tx.put(&format!("{}{rest}", family.prefix()), &held)?;
            }
        }
        // A missed item's window and a restore's first list read have independent effects
        // even when their start times coincide.
        for (_, mut widening) in self
            .local_scan::<crate::marks::MissedWidening>(key::BLOCKED_WIDENINGS)
            .await?
        {
            let mut changed = false;
            for window in &mut widening.windows {
                if window.until_ms > bound {
                    window.from_ms = window.from_ms.min(bound);
                    window.until_ms = bound;
                    window.floor_ms = window.floor_ms.min(bound);
                    changed = true;
                }
            }
            if changed {
                tx.put(&key::blocked_widening(widening.id.as_bytes()), &widening)?;
            }
        }
        if let Some(hold) = hold.as_mut() {
            hold.widening_from_ms = hold.widening_from_ms.map(|start| start.min(bound));
            hold.earlier_unread_from_ms = hold.earlier_unread_from_ms.map(|start| start.min(bound));
            if let Some(read) = hold.widening_read.as_mut() {
                read.at_ms = read.at_ms.min(bound);
            }
            if let Some(owed) = hold.earlier_widening.as_mut() {
                owed.from_ms = owed.from_ms.min(bound);
                owed.read.at_ms = owed.read.at_ms.min(bound);
            }
        }
        if hold != held {
            if let Some(hold) = &hold {
                tx.put(key::RESTORE_HOLD, hold)?;
            }
        }
        for prefix in [
            key::KEPT_CANCELLATIONS,
            key::KEPT_REPLIES,
            key::ALLOWANCE_ENDS,
        ] {
            for (rest, mut kept) in self
                .local_scan::<crate::records::KeptMessage>(prefix)
                .await?
            {
                if kept.bound_acceptance(bound) {
                    tx.put(&format!("{prefix}{rest}"), &kept)?;
                }
            }
        }
        self.local_commit(tx).await
    }

    /// The shared records known, not an empty copy: after a restore the client's copy is
    /// empty until they are listed again (Dispatch spec 12.4 step 2.1), and under another
    /// certificate than the one they were listed under it may lack what was written since,
    /// so while either holds they are listed first. A listing the network or the Dispatch couldn't
    /// answer now refuses the call as not now: a record's absence then decides nothing,
    /// never "gone". Any other failure (a store failure, an alarm, the Dispatch's refusal for
    /// good, or the held change the listing must tell first and can't) is that error: the
    /// call is refused all the same.
    pub(crate) async fn records_known(&mut self) -> Result<()> {
        self.refuse_while_scope_keys_missing().await?;
        if self.unlisted().await?.is_none() {
            return Ok(());
        }
        self.list_records(crate::ListingRetry::OriginalAction)
            .await
            .map_err(|error| {
                if unanswered(&error) {
                    unlisted()
                } else {
                    error
                }
            })
    }

    /// `wait`, the refusal of a call until the app has read more, or in a paused app the
    /// client's `Paused`: it reads nothing more, so calling again changes nothing until it is
    /// restored on this device (Dispatch spec 3.6).
    pub(crate) fn wait_unless_paused(&self, wait: PaykitError) -> PaykitError {
        match self.app.pause() {
            Some(_) => AppError::Refused(ClientRefusal::Paused).into(),
            None => wait,
        }
    }

    /// Refused as not now while a wider certificate's scope keys are still missing: the
    /// records it adds can't be listed yet, and a call that acts on what they hold waits,
    /// with a reason of its own, so the host can tell the user the signer must come online.
    /// A paused app never takes them ([`Paykit::wait_unless_paused`]).
    pub(crate) async fn refuse_while_scope_keys_missing(&self) -> Result<()> {
        if self.scope_keys_awaited().await?.is_some() {
            return Err(self.wait_unless_paused(keys_awaited()));
        }
        Ok(())
    }

    /// List every collection the app's certificate reads, then clear the restore's and a
    /// `missed` item's marks and keep that certificate as the one listed under, in one
    /// commit: a crash before it leaves the records to be listed again. Refused while a wider certificate's scope
    /// keys are missing ([`Paykit::refuse_while_scope_keys_missing`]): a listing before them
    /// keeps values the app can't open, and keeping the certificate then would mark them
    /// listed for good. Every listing of the shared collections Paykit makes comes here,
    /// except the discovery of the Private Payment List records in
    /// `Paykit::tend_private_lists`, which tells a held change itself. The client's first one
    /// is taken without another ([`Paykit::records_listed`]). The listing reads the own
    /// directory, which can take a renewed certificate, and the client then signs Paykit's
    /// member (Dispatch spec 3.2, 4.2), so a held change is told first, as before a
    /// receive's read ([`Paykit::held_change_settled_before_read`]).
    pub(crate) async fn list_records(&mut self, retry: crate::ListingRetry) -> Result<()> {
        self.refuse_while_scope_keys_missing().await?;
        Box::pin(self.held_change_settled_before_read()).await?;
        // A certificate change or missed feed requires a new pass. The client's owed
        // listing shares its continuation with list_collections and finishes on receive.
        if self.app.listing_owed().await?
            && matches!(
                self.unlisted().await?,
                Some(Unlisted::Certificate | Unlisted::Missed)
            )
        {
            return Err(listing_continues(crate::ListingRetry::Receive));
        }
        let signed = self.app.cert().signed().clone();
        if self.app.list_collections().await? {
            return Err(listing_continues(retry));
        }
        let mut tx = Tx::default();
        tx.delete(key::RECORDS_UNLISTED);
        tx.delete(key::MISSED_UNLISTED);
        tx.put(key::LISTED_CERT, &signed)?;
        self.local_commit(tx).await
    }

    /// The hash of the certificate the client's first listing is made under, at the load or
    /// after a provider loss, `None` when it owes none. Once a read got a feed page and left none
    /// owed, later reads don't ask the store.
    pub(crate) async fn first_listing_owed(&self) -> Result<Option<[u8; 32]>> {
        let owed = !self.feed_reads().listed && self.app.listing_owed().await?;
        Ok(owed.then(|| self.app.cert().hash()))
    }

    /// Clear the restore's mark once the client finishes its owed listing with the scope
    /// keys held before and after the read. A read may use its page budget before then.
    /// A certificate taken during the read and a missed item received after its listing
    /// each require their own listing.
    ///
    /// The client's listing is also the records' first one ([`Unlisted::FirstListing`]) when
    /// it was owed before the read under the certificate still held, whose hash is `first`:
    /// that certificate is kept as the one listed under, in the same commit. The client
    /// starts a listing anew under another certificate, so one that took several reads was
    /// made under this one too (Dispatch spec 8.3). The service generation isn't compared:
    /// a move or a provider loss leaves the certificate kept before it in place as well.
    pub(crate) async fn records_listed(
        &mut self,
        keys_held_before: bool,
        first: Option<[u8; 32]>,
    ) -> Result<()> {
        if !keys_held_before || !self.holds_scope_keys() {
            return Ok(());
        }
        let restored = self
            .local_get::<bool>(key::RECORDS_UNLISTED)
            .await?
            .is_some();
        let first = first.is_some_and(|cert| cert == self.app.cert().hash());
        if !(restored || first) || self.app.listing_owed().await? {
            return Ok(());
        }
        let mut tx = Tx::default();
        if restored {
            tx.delete(key::RECORDS_UNLISTED);
        }
        // A `missed` item's mark stays, and asks for a listing whatever certificate is kept.
        if first && self.listing().await?.cert.is_none() {
            tx.put(key::LISTED_CERT, self.app.cert().signed())?;
        }
        self.local_commit(tx).await
    }

    /// At a receive, under another certificate than the one the records were listed under,
    /// or after a `missed` item: they are listed now, so the calls that only read see them,
    /// and the item's deleted entries left out nothing. A listing that fails leaves the
    /// records unlisted, for the next receive or write, and its error's text is returned for
    /// the host ([`crate::ReceiveSummary::records_unlisted`]): the read went through, so its
    /// report isn't lost to it. A store failure or an alarm is the receive's error. Returned
    /// with it is the listing as it stands now, for the steps after this one.
    pub(crate) async fn list_under_new_cert(&mut self) -> Result<(Option<String>, Listing)> {
        let listing = self.listing().await?;
        let owed = matches!(
            listing.unlisted(self.app.cert()),
            Some(Unlisted::FirstListing | Unlisted::Certificate | Unlisted::Missed)
        );
        if !owed || !self.holds_scope_keys() {
            return Ok((None, listing));
        }
        let failed = match self.list_records(crate::ListingRetry::Receive).await {
            Ok(()) => None,
            Err(error) if local_failure(&error) => return Err(error),
            Err(error) => Some(error.to_string()),
        };
        Ok((failed, self.listing().await?))
    }

    /// For a call that decides something, or answers for one record: refused as not now while
    /// the records aren't listed since a restore, or under the certificate held now, rather than
    /// taking a copy that may lack them as the records. The lists answer from what the app has
    /// and say so ([`Paykit::all_listed`]).
    ///
    /// A paused app lists nothing more. It shows what it held when a `missed` item alone
    /// leaves its records unlisted, as the read that pauses it can leave behind: it held them
    /// all before that item. For any other cause it may never have held some, and says that
    /// it is paused ([`Paykit::wait_unless_paused`]).
    pub(crate) async fn refuse_while_unlisted(&self) -> Result<()> {
        self.refuse_while_scope_keys_missing().await?;
        let listing = self.listing().await?;
        let cause = if self.app.pause().is_some() {
            listing.unlisted_besides_missed(self.app.cert())
        } else {
            listing.unlisted(self.app.cert())
        };
        match cause {
            Some(_) => Err(self.wait_unless_paused(unlisted())),
            None => Ok(()),
        }
    }

    /// Whether the lists have every record ([`crate::ActivityList::complete`]): not while
    /// [`Paykit::refuse_while_unlisted`] refuses, and not in an app that paused after a `missed`
    /// item either. That one still answers for each record it holds, and may lack the item's. Nor
    /// while the client owes a listing of its own, as after a provider loss: until then the app
    /// lacks what the user's other apps brought to the new service. While a certificate's scope
    /// keys are awaited, its records aren't listed.
    pub(crate) async fn all_listed(&self) -> Result<bool> {
        Ok(self.unlisted().await?.is_none() && !self.app.listing_owed().await?)
    }

    /// Whether a reconcile still owes the payer pass since a restore: the restore sets the
    /// mark in its own commit ([`PayerPass::Owed`]). A [`Paykit::reconcile`] that ran the
    /// pass, under `paykit_pay`, ends the wait, and so does a [`Paykit::finish_reconcile`]
    /// that ran it and ended the mode. Until then no new attempt is made and nothing is handed
    /// off, also once reconcile mode ended after a pass skipped for want of `paykit_pay`.
    pub(crate) async fn payer_pass_owed(&self) -> Result<bool> {
        Ok(self.payer_pass().await? == Some(PayerPass::Owed))
    }

    async fn payer_pass(&self) -> Result<Option<PayerPass>> {
        self.local_get::<PayerPass>(key::PAYER_PASS_OWED).await
    }

    /// Whether a payer record the last pass couldn't open is open now, or gone: the pass runs
    /// again for what it showed no one ([`PayerPass::Sealed`]). Nothing waits for that.
    pub(crate) async fn payer_pass_due_again(&self) -> Result<bool> {
        let Some(PayerPass::Sealed(before)) = self.payer_pass().await? else {
            return Ok(false);
        };
        // Those records alone: a host asks after each receive, for as long as a key is missing.
        for record in &before {
            let held = self.app.shared_record(record).await?;
            if !held.is_some_and(|held| awaits_key(&held.content)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The keys of the payer's activity records that wait for a scope key ([`awaits_key`]), in
    /// ascending order.
    async fn sealed_payer_records(&self) -> Result<Vec<[u8; 32]>> {
        let held = self
            .app
            .records_of(Collection::PayerActivity.name())
            .await?;
        let mut sealed: Vec<_> = held
            .iter()
            .filter(|held| awaits_key(&held.content))
            .map(|held| held.key)
            .collect();
        sealed.sort_unstable();
        Ok(sealed)
    }

    /// Refused with [`crate::RecoveryReason::PayerPassOwed`] while [`Paykit::payer_pass_owed`]:
    /// a reconcile runs the pass (Paykit spec 7.3).
    pub(crate) async fn refuse_while_payer_pass_owed(&self) -> Result<()> {
        if self.payer_pass_owed().await? {
            return Err(payer_pass_refusal().into());
        }
        Ok(())
    }

    /// A reconcile ran the payer pass, over every payer record the app could open: the
    /// restore's mark goes, or names the ones it couldn't, for a pass once they open.
    pub(crate) async fn payer_pass_ran(&mut self) -> Result<()> {
        let Some(before) = self.payer_pass().await? else {
            return Ok(());
        };
        let sealed = self.sealed_payer_records().await?;
        if sealed.is_empty() {
            return self.local_delete(key::PAYER_PASS_OWED).await;
        }
        let after = PayerPass::Sealed(sealed);
        if after != before {
            self.local_put(key::PAYER_PASS_OWED, &after).await?;
        }
        Ok(())
    }

    /// Whether an activity or Allowance record in the copy holds a value sealed under
    /// a scope key the app doesn't hold yet ([`awaits_key`]): its counterparty and status
    /// can't be read, so the re-sends a restore or a `missed` item asks for wait for it.
    pub(crate) async fn copy_awaits_key(&self) -> Result<bool> {
        for collection in [
            Collection::PayerActivity,
            Collection::PayeeActivity,
            Collection::Allowances,
        ] {
            if self.collection_awaits_key(collection.name()).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the copy holds a record of the collection `name` that waits for its key
    /// ([`awaits_key`]).
    pub(crate) async fn collection_awaits_key(&self, name: &str) -> Result<bool> {
        let held = self.app.records_of(name).await?;
        Ok(held.iter().any(|held| awaits_key(&held.content)))
    }

    /// Deliver locally held answers once their record and counterparty permit it. After a
    /// restore, inspect the signed activity and Allowance messages for the host to reconcile.
    /// A shared record or an answer copied from a backup cannot establish that this
    /// installation still owes delivery (Paykit spec 7.2).
    pub(crate) async fn queue_own_again(&mut self) -> Result<()> {
        let owed = self
            .local_get::<OwnResendOwed>(key::OWN_RESEND_OWED)
            .await?;
        let held: std::collections::BTreeMap<String, HeldAnswer> = self
            .local_scan::<HeldAnswer>(key::HELD_ANSWERS)
            .await?
            .into_iter()
            .map(|(_, answer)| (answer.msg_id.clone(), answer))
            .collect();
        if owed.is_none() && held.is_empty() {
            return Ok(());
        }
        let own = self.identity();
        let app_id = self.app.cert().app_id();
        let mut waiting = std::collections::BTreeSet::new();
        let mut still_held = std::collections::BTreeSet::new();
        let mut done = std::collections::BTreeSet::new();
        let mut given_up = Vec::new();
        let mut unread = false;
        for (collection, side) in [
            (
                Collection::PayerActivity,
                paykit_lib::records::ActivitySide::Payer,
            ),
            (
                Collection::PayeeActivity,
                paykit_lib::records::ActivitySide::Payee,
            ),
        ] {
            for record_held in self.app.records_of(collection.name()).await? {
                // A record under a policy that isn't Paykit's holds nothing of Paykit's, and a
                // delete holds no message: neither is a record the pass can't read.
                let Some(label) = collection.policy_label(&record_held.policy) else {
                    continue;
                };
                if crate::records::content_disputed(&record_held) {
                    unread = true;
                    continue;
                }
                if record_held.content == RecordContent::Deleted {
                    continue;
                }
                let record = record_held.content.value().and_then(|value| {
                    crate::records::bind_activity(
                        value,
                        &own,
                        side,
                        label.as_ref(),
                        &record_held.key,
                        |t| self.app.record_key(t).ok(),
                    )
                });
                // A record that doesn't open, read or bind shows nothing to send now: the
                // restored-record scan judges every record again at the next receive, until 30
                // days after the restore (`restored_at_ms`), and a held answer it may hold
                // stays (`answer_record`).
                let Some(record) = record else {
                    unread = true;
                    continue;
                };
                let counterparty = record.counterparty;
                let restore_owes = owed
                    .as_ref()
                    .is_some_and(|owed| owed.includes(&counterparty));
                // Only open period details can raise a delivery notice. If the request
                // record cannot establish whether they are open, check again while an
                // original is still within its replay window.
                let details = if restore_owes {
                    own_details(&record, &own, &app_id)
                } else {
                    Vec::new()
                };
                let stop = if details.is_empty() {
                    DetailsStop::Goes
                } else {
                    Box::pin(self.details_stop(&record, label.as_ref())).await?
                };
                let details_wait = stop == DetailsStop::Unknown
                    && details
                        .iter()
                        .any(|stored| !self.past_replay_window(stored));
                let details_go = stop == DetailsStop::Goes;
                let messages: Vec<_> = own_to_send_again(&record, &own, &app_id, details_go)
                    .into_iter()
                    .filter(|stored| restore_owes || held.contains_key(&stored.message().msg_id))
                    .collect();
                if messages.is_empty() && !details_wait {
                    continue;
                }
                if details_wait {
                    waiting.insert(counterparty);
                }
                for stored in messages {
                    let msg_id = &stored.message().msg_id;
                    let answer = held.get(msg_id);
                    if answer.is_none_or(|answer| answer.restored) {
                        self.note_restored_delivery(stored).await?;
                        if answer.is_some() {
                            done.insert(msg_id.clone());
                        }
                        continue;
                    }
                    // Released only on the deny decision its delivery takes, so it is
                    // never queued to wait as one not known (Paykit spec 8.1).
                    if self.delivery_held(&counterparty).await? {
                        still_held.insert(msg_id.clone());
                        continue;
                    }
                    done.insert(msg_id.clone());
                    // Kept before it is queued, so its outbox copy is never without it
                    // ([`crate::send_holds::QueuedStop`]); the receive step drops it once no
                    // copy is queued.
                    if let Some(answer) = answer {
                        self.local_put(
                            &key::queued_stop(msg_id),
                            &crate::send_holds::QueuedStop::stored(stored, answer.request_hash),
                        )
                        .await?;
                    }
                    let queued = self.queue_from_record(stored, ReplyGrantOnRelease::IfOwed);
                    match queued.await {
                        Ok(msg_id) => {
                            if let Err(error) =
                                self.send_message(&msg_id, Initiator::Automatic).await
                            {
                                crate::pay::unless_stop(error)?;
                            }
                        }
                        // Refused for good: nothing is queued; the pass doesn't ask again. A
                        // held answer never went, so the host is told.
                        Err(AppError::Refused(ClientRefusal::WontDeliver(_))) => {
                            if let Some(answer) = held.get(&stored.message().msg_id) {
                                given_up.push(answer.clone());
                            }
                        }
                        // Not this app's own: nothing is queued and nothing is told.
                        Err(AppError::Refused(ClientRefusal::Usage(_))) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        // Check an Allowance only after binding the record to its key (Paykit spec 7.2, 8.3).
        if let Some(restore) = owed.as_ref() {
            for record_held in Box::pin(self.app.records_of(Collection::Allowances.name())).await? {
                // As for an activity record: one under another policy holds nothing of
                // Paykit's and a delete holds no message, while one that doesn't open, read or
                // bind keeps the scan due on the next receive.
                if record_held.policy != Collection::Allowances.fixed_policy()
                    || record_held.content == RecordContent::Deleted
                {
                    continue;
                }
                let Some(record) = Box::pin(self.held_allowance(&record_held.key)).await? else {
                    unread = true;
                    continue;
                };
                let counterparty = record.counterparty;
                if !restore.includes(&counterparty) {
                    continue;
                }
                // Nothing is sent for a conflicted Allowance, nor under a counterparty's end
                // kept as the stop, which the record doesn't show yet. Evidence that may still
                // establish a conflict doesn't hold the own end noted here (Paykit spec 8.3,
                // "Conflicted").
                if Box::pin(self.conflict_kept(&record_held.key)).await?
                    || Box::pin(self.allowance_stopped(&record_held.key)).await?
                {
                    continue;
                }
                let messages =
                    crate::allowances::own_allowance_to_send_again(&record, &own, &app_id);
                for stored in messages {
                    self.note_restored_delivery(stored).await?;
                }
            }
        }
        // Each held answer is queued, given up with its notice, or shown to send by no record
        // any more, unless its payee's sends are still held. Nothing is decided on a record
        // that can't be read now, or that is paused as divergent and not confirmed since: such
        // a record may still hold the answer, and the answer stays. A record the user has
        // confirmed, or never saw divergent, that lacks the answer and holds no stop gives it
        // up with the host told, never silently: the user may answer again.
        let mut gone = Vec::new();
        for answer in held.values() {
            if still_held.contains(&answer.msg_id) || done.contains(&answer.msg_id) {
                if done.contains(&answer.msg_id) {
                    gone.push(answer.clone());
                }
                continue;
            }
            // One a pass queued before it stopped short of its last commit is the outbox's
            // now, which its entry (`qs/`) ends: never told given up while its copy may go
            // (Paykit spec 8.1, "Undelivered messages").
            if self.app.delivery(&answer.msg_id).await?.is_some() {
                gone.push(answer.clone());
                continue;
            }
            match Box::pin(self.answer_record(&answer.payee, &answer.request_hash, &answer.msg_id))
                .await?
            {
                AnswerRecord::Undecided => {}
                AnswerRecord::Gone | AnswerRecord::Holds | AnswerRecord::Covered => {
                    gone.push(answer.clone())
                }
                AnswerRecord::Lacks => {
                    if !answer.restored {
                        given_up.push(answer.clone());
                    }
                    gone.push(answer.clone());
                }
            }
        }
        let mut tx = Tx::default();
        let at = self.service_time().unwrap_or(0);
        for answer in given_up {
            let notice = key::message_notice(&answer.payee, &answer.msg_id);
            // Its queued-stop entry, kept before the client refused to queue it, is told in
            // the same commit, so it stays while the notice does and an in-place restore
            // keeps the notice with it (Paykit spec 8.1, [`crate::send_holds::QueuedStop`]).
            let entry = key::queued_stop(&answer.msg_id);
            // One never queued, lost from its record, gets one so.
            let mut stop = self
                .local_get::<crate::send_holds::QueuedStop>(&entry)
                .await?
                .unwrap_or_else(|| crate::send_holds::QueuedStop::never_queued(&answer));
            stop.given_up = Some(crate::send_holds::GivenUp::Told);
            stop.told = true;
            tx.put(&entry, &stop)?;
            if self.kept_notice(&notice).await?.is_none() {
                tx.put(
                    &notice,
                    &crate::notices::KeptNotice::given_up(
                        answer.payee,
                        &answer.msg_id,
                        Some(answer.request_hash),
                        at,
                        crate::notices::GivenUpFrom::Origin(
                            crate::notices::GivenUpOrigin::HeldAnswer,
                        ),
                    ),
                )?;
            }
        }
        for answer in gone {
            tx.delete(&key::held_answer(&answer.payee, &answer.msg_id));
        }
        if let Some(owed) = &owed {
            // The restore's time, kept for the life of the mark. A mark without it, after a
            // restore that stopped before writing it, takes the time of the first pass that
            // finds a record it can't read, which is later: the wait never ends early.
            let restored_at_ms = owed
                .restored_at_ms
                .or_else(|| unread.then(|| self.window_now()));
            let unread_waits =
                unread && restored_at_ms.is_some_and(|at| !self.past_restore_window(at));
            if unread_waits {
                // A record that can't be read names no counterparty: the next pass judges
                // every record again, whoever its counterparty.
                tx.put(
                    key::OWN_RESEND_OWED,
                    &OwnResendOwed {
                        waiting: None,
                        restored_at_ms,
                    },
                )?;
            } else if waiting.is_empty() {
                tx.delete(key::OWN_RESEND_OWED);
            } else {
                tx.put(
                    key::OWN_RESEND_OWED,
                    &OwnResendOwed {
                        waiting: Some(waiting.into_iter().collect()),
                        restored_at_ms,
                    },
                )?;
            }
        }
        self.local_commit(tx).await
    }

    /// What the request record of `payee`'s request `request_hash`, which an answer
    /// `msg_id` was recorded in, says of the answer ([`AnswerRecord`]): for one held in its
    /// record, which shows no message of it to send now, and for one held in the outbox past
    /// its window, whose host notice requires a record that holds it or lost it (Paykit spec
    /// 8.1, "Undelivered messages").
    pub(crate) async fn answer_record(
        &mut self,
        payee: &[u8; 32],
        request_hash: &[u8; 32],
        msg_id: &str,
    ) -> Result<AnswerRecord> {
        let target = crate::activity::ActivityTarget::payer(
            paykit_lib::derive::natural_key::request_record(payee, request_hash),
        );
        Box::pin(self.record_outcome(&target, msg_id)).await
    }

    /// What the activity record at `target` says of the own message `msg_id`
    /// ([`AnswerRecord`]), on either side.
    pub(crate) async fn record_outcome(
        &mut self,
        target: &crate::activity::ActivityTarget,
        msg_id: &str,
    ) -> Result<AnswerRecord> {
        let key = self.activity_key(target)?;
        let Some(held) = self.app.shared_record(&key).await? else {
            return Ok(AnswerRecord::Gone);
        };
        if held.different_write_at_held_version
            || matches!(held.content, RecordContent::Unreadable(_))
        {
            return Ok(AnswerRecord::Undecided);
        }
        // A record seen divergent whose user hasn't confirmed it since, its current write a
        // delete or not: the upload may hold the answer, so nothing is decided on the write
        // held (Paykit spec 6).
        if Box::pin(self.pause_of(&held)).await?.paused {
            return Ok(AnswerRecord::Undecided);
        }
        if let RecordContent::Deleted = held.content {
            return Ok(AnswerRecord::Gone);
        }
        let Some(record) = self.held_activity(target).await? else {
            return Ok(AnswerRecord::Undecided);
        };
        Ok(if record.reflects(msg_id) {
            AnswerRecord::Holds
        } else if rejected(&record) || cancelled(&record) {
            AnswerRecord::Covered
        } else {
            AnswerRecord::Lacks
        })
    }

    /// Queue `stored` again ([`Paykit::queue_from_record`]), to be sent right after the call
    /// ([`Paykit::send_owed_ends`]). One the client refuses for good, or as not this app's
    /// own, is neither queued nor told, and isn't asked for again; a store failure is the
    /// call's error.
    pub(crate) async fn queue_stored_again(
        &mut self,
        stored: &paykit_lib::records::StoredMessage,
        reply_grant: ReplyGrantOnRelease,
    ) -> Result<()> {
        match self.queue_from_record(stored, reply_grant).await {
            Ok(msg_id) => {
                if let Err(error) = self.send_message(&msg_id, Initiator::Automatic).await {
                    crate::pay::unless_stop(error)?;
                }
                Ok(())
            }
            // Refused for good, or not this app's own: nothing is queued and nothing is
            // told; the pass doesn't ask again.
            Err(AppError::Refused(ClientRefusal::WontDeliver(_) | ClientRefusal::Usage(_))) => {
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The time the client judges a message's replay window by: the later of the device
    /// clock and the highest service time verified (`App::queue_stored`). No counterparty
    /// sets either.
    pub(crate) fn window_now(&self) -> u64 {
        self.now().max(self.service_time().unwrap_or(0))
    }

    /// Whether the restored-record scan has reached its bound for unreadable records.
    fn past_restore_window(&self, since_ms: u64) -> bool {
        self.window_now() > since_ms.saturating_add(pubky_dispatch_client::app::SENT_RETENTION_MS)
    }

    /// Write the restore time into the restored-record scan mark after the client's
    /// restore commit ([`OwnResendOwed::restored_at_ms`]): the restore's own step reads no
    /// clock. A mark that has one keeps it.
    pub(crate) async fn stamp_restore_time(&mut self) -> Result<()> {
        let Some(mut owed) = self
            .local_get::<OwnResendOwed>(key::OWN_RESEND_OWED)
            .await?
        else {
            return Ok(());
        };
        if owed.restored_at_ms.is_some() {
            return Ok(());
        }
        owed.restored_at_ms = Some(self.window_now());
        self.local_put(key::OWN_RESEND_OWED, &owed).await
    }

    /// Whether a later stop covers the period details the payee period record `record`,
    /// under `label`, keeps (Paykit spec 7.2, "What a restore loses"): its period credited,
    /// the record holding the receipt every credit leaves in it, or its request record
    /// holding a rejection or a cancellation from either side. A request record the app
    /// doesn't hold, or holds as a value that doesn't read or bind, can't show it:
    /// [`DetailsStop::Unknown`].
    async fn details_stop(
        &self,
        record: &ActivityRecord,
        label: Option<&paykit_lib::Label>,
    ) -> Result<DetailsStop> {
        if record.receipt.is_some() {
            return Ok(DetailsStop::Stopped);
        }
        let Ok(paykit_lib::records::RecordBinding::Period { request_hash, .. }) = record.binding()
        else {
            return Ok(DetailsStop::Unknown);
        };
        let target = crate::activity::ActivityTarget::payee(
            paykit_lib::derive::natural_key::request_record(&self.identity(), &request_hash),
            label,
        );
        let request_key = self.activity_key(&target)?;
        if self.activity_base_changed(&request_key).await? {
            return Ok(DetailsStop::Unknown);
        }
        // A request record seen divergent, not confirmed, whose upload may hold a rejection
        // or a cancellation, can't show that no stop covers the details either (Paykit spec 6).
        if Box::pin(self.pause_seen(&request_key))
            .await?
            .adds_no_stop_waits()
        {
            return Ok(DetailsStop::Unknown);
        }
        Ok(match self.held_activity(&target).await? {
            None => DetailsStop::Unknown,
            Some(request) if rejected(&request) || cancelled(&request) => DetailsStop::Stopped,
            Some(_) => DetailsStop::Goes,
        })
    }

    /// Whether the client refuses to queue `stored` again by now: past 30 days from its
    /// `created_at`, less the clock tolerance, by the later of the device clock and the
    /// service time verified (Dispatch spec 11, `App::queue_stored`).
    pub(crate) fn past_replay_window(&self, stored: &paykit_lib::records::StoredMessage) -> bool {
        let until = stored
            .message()
            .created_at_ms
            .saturating_sub(CLOCK_TOLERANCE_MS)
            .saturating_add(pubky_dispatch_client::app::SENT_RETENTION_MS);
        self.window_now() > until
    }

    /// Queue, once after a restore whose verdict isn't clean, a `resend_request` to every
    /// counterparty with an open request or Allowance, from the restore's re-send time;
    /// [`Paykit::receive`] sends them. Nothing is asked for the restore while its verdict
    /// isn't known ([`RestoreHold::asks_due`]). The start is
    /// bounded where it is used as well as at the restore and the load: no ordering of a
    /// load, a renewal and a crash leaves the re-sends starting in the future. A request
    /// record sealed under a scope key the app doesn't hold yet shows no counterparty: the
    /// counterparties the other records show are asked now, each once, and the hold names
    /// them, so the one a sealed record shows is asked once it opens; the asks are all
    /// queued once no record is sealed.
    pub(crate) async fn queue_restore_asks(&mut self) -> Result<()> {
        let Some(mut hold) = self.local_get::<RestoreHold>(key::RESTORE_HOLD).await? else {
            return Ok(());
        };
        let bound = self
            .service_time()
            .unwrap_or_else(|| self.now())
            .saturating_add(CLOCK_TOLERANCE_MS);
        hold.resend_from_ms = hold.resend_from_ms.min(resend_from(bound));
        // The asks wait for the client's verdict on the restore: a clean one asks for
        // nothing, since no entry after the backup's position was passed, so none is lost
        // (Paykit spec 7.2); one that isn't clean, or a clean one a later report ends, asks.
        // An earlier restore's asks the backup owed go whatever this verdict.
        if !hold.asks_due() {
            return Ok(());
        }
        let mut counterparties = std::collections::BTreeSet::new();
        for view in self.held_requests().await? {
            if view.asks_payee_again() {
                counterparties.insert(view.request.payee);
            }
        }
        // And every counterparty of an Allowance not ended or rejected: the backup may
        // predate its end, which comes back with the re-sends (Paykit spec 8.3).
        counterparties.extend(self.open_allowance_counterparties().await?);
        let mut asked: std::collections::BTreeSet<[u8; 32]> = hold.asked.iter().copied().collect();
        let mut tx = Tx::default();
        for counterparty in counterparties {
            if asked.insert(counterparty) {
                self.queue_ask(&mut tx, counterparty, hold.resend_from_ms)
                    .await?;
            }
        }
        if self.copy_awaits_key().await? {
            hold.asked = asked.into_iter().collect();
        } else {
            hold.asks_queued = true;
            hold.asked = Vec::new();
        }
        tx.put(key::RESTORE_HOLD, &hold)?;
        self.local_commit(tx).await
    }

    /// A restore whose verdict Paykit hasn't taken yet counts as not clean, as an unknown
    /// verdict does: at the end of reconcile mode, after which the client may keep no
    /// verdict ([`Paykit::finish_reconcile`]). Its asks and its widening of the block marks go
    /// then, the lists made due for the widening.
    pub(crate) async fn restore_verdict_not_known_holds(&mut self) -> Result<()> {
        let Some(mut hold) = self.local_get::<RestoreHold>(key::RESTORE_HOLD).await? else {
            return Ok(());
        };
        if hold.verdict != RestoreVerdict::Open {
            return Ok(());
        }
        hold.verdict = RestoreVerdict::NotClean;
        let mut tx = Tx::default();
        if hold.widening_from_ms.is_some() {
            tx.delete(key::LISTS_READ);
        }
        for (rest, _) in self.local_scan::<bool>(key::RESTORE_APPROVALS).await? {
            tx.delete(&format!("{}{rest}", key::RESTORE_APPROVALS));
        }
        tx.put(key::RESTORE_HOLD, &hold)?;
        self.hold_bound_owed = true;
        self.local_commit(tx).await
    }

    /// Apply the Dispatch's held cursor to this restore (Dispatch spec 12.4, Paykit spec 7.2).
    /// A confirmed clean page releases only this restore's hold and the consents it marked.
    /// An ahead or unknown verdict keeps the hold. If a later page ends a clean verdict,
    /// replace the confirmation epoch and require the re-sends and block window again.
    /// All changes from one verdict commit together. A verdict that isn't clean sets no
    /// bound: the hold holds every open request until [`Paykit::bound_holds`], so its bound
    /// is never from before the report. Returns whether the lists are due.
    pub(crate) async fn take_restore_verdict(&mut self) -> Result<bool> {
        let clean = match self.app.restore_held_cursor() {
            None => return Ok(false),
            Some(HeldCursor::Clean) if self.first_read_pending() => return Ok(false),
            Some(HeldCursor::Clean) => true,
            Some(_) => false,
        };
        let Some(mut hold) = self.local_get::<RestoreHold>(key::RESTORE_HOLD).await? else {
            return Ok(false);
        };
        let mut tx = Tx::default();
        let mut lists_due = false;
        if self.floor_write_is_kept().await? {
            return Ok(false);
        }
        match (hold.verdict, clean) {
            (RestoreVerdict::Open, true) => {
                let missed = self
                    .local_get::<bool>(key::MISSED_CONSENTS)
                    .await?
                    .is_some();
                let marked = Consent::Held {
                    confirm_again: true,
                };
                for (rest, _) in self.local_scan::<bool>(key::RESTORE_CONSENTS).await? {
                    let consent_key = format!("{}{rest}", key::CONSENTS);
                    let entry = self.local_get::<ConsentEntry>(&consent_key).await?;
                    if let Some(entry) = entry.filter(|entry| !missed && entry.consent == marked) {
                        let confirmed = Consent::Held {
                            confirm_again: false,
                        };
                        tx.put(&consent_key, &entry.with(confirmed))?;
                    }
                    tx.delete(&format!("{}{rest}", key::RESTORE_CONSENTS));
                }
                // A clean restore keeps the approvals for execution its backup held, now
                // under the current hold, unless a `missed` item came meanwhile.
                let hold_now = self.current_hold().await?;
                for (rest, _) in self.local_scan::<bool>(key::RESTORE_APPROVALS).await? {
                    if !missed {
                        let record = pubky_dispatch_core::enc::unb64_array::<32>(&rest)
                            .map_err(|_| crate::error::PaykitError::corrupt())?;
                        tx.put(&key::execution_approval(&record, hold_now.as_ref()), &true)?;
                    }
                    tx.delete(&format!("{}{rest}", key::RESTORE_APPROVALS));
                }
                hold.verdict = RestoreVerdict::Clean;
            }
            (RestoreVerdict::Open, false) => {
                // The approvals the backup held approve nothing after a restore that isn't
                // clean (Paykit spec 8.3, After a restore).
                for (rest, _) in self.local_scan::<bool>(key::RESTORE_APPROVALS).await? {
                    tx.delete(&format!("{}{rest}", key::RESTORE_APPROVALS));
                }
                // The restore's widening of the block marks, which waited for the verdict, is
                // applied at the next read of the lists, made due now (`marks.rs`).
                if hold.widening_from_ms.is_some() {
                    tx.delete(key::LISTS_READ);
                    lists_due = true;
                }
                hold.verdict = RestoreVerdict::NotClean;
            }
            (RestoreVerdict::Clean, false) => {
                // A confirmation or re-send for an older gap cannot cover this new one.
                tx.put(key::HOLD_EPOCH, &HoldEpoch::new()?)?;
                hold.asks_queued = false;
                hold.asked.clear();
                for (rest, entry) in self.local_scan::<ConsentEntry>(key::CONSENTS).await? {
                    let again = entry.consent.confirm_again();
                    if again != entry.consent {
                        tx.put(&format!("{}{rest}", key::CONSENTS), &entry.with(again))?;
                    }
                }
                for prefix in [
                    key::HOLD_CONFIRMED,
                    key::HOLD_CONFIRMED_BEFORE,
                    key::EXECUTION_APPROVALS,
                ] {
                    for (rest, _) in self.local_scan::<bool>(prefix).await? {
                        tx.delete(&format!("{prefix}{rest}"));
                    }
                }
                // Apply the window as of the first list read kept by this restore.
                if hold.widening_from_ms.is_some() {
                    tx.delete(key::LISTS_READ);
                    lists_due = true;
                }
                hold.verdict = RestoreVerdict::NotClean;
            }
            (RestoreVerdict::Clean, true) | (RestoreVerdict::NotClean, _) => return Ok(false),
        }
        if !clean {
            for (rest, _) in self.local_scan::<bool>(key::RESTORE_CONSENTS).await? {
                tx.delete(&format!("{}{rest}", key::RESTORE_CONSENTS));
            }
            self.hold_bound_owed = true;
        }
        tx.put(key::RESTORE_HOLD, &hold)?;
        self.local_commit(tx).await?;
        Ok(lists_due)
    }
}

/// What a restore still owes of the payer pass (`p/pp`), which reads every own attempt on the
/// payer's obligations: the backup doesn't hold the attempts made after it, and only that pass
/// finds them (Paykit spec 7.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PayerPass {
    /// No pass ended since the restore: no payment goes until one does.
    Owed,
    /// A pass ended, over all but these payer records, sealed under a scope key the app
    /// doesn't hold: their keys, sorted and unique. Payments go, and the pass runs again once
    /// one of them opens, so a payment made after the backup still sends its proof.
    Sealed(Vec<[u8; 32]>),
}

/// The restored-record scan (`p/ro`). Each restore starts a fresh scan. It finishes
/// once every readable record can be judged and the host's notices are durable.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnResendOwed {
    /// `None` checks every counterparty, including after an unreadable record. Otherwise
    /// these counterparties, sorted and unique, have period details whose request record
    /// may still show a later stop ([`DetailsStop::Unknown`]).
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) waiting: Option<Vec<[u8; 32]>>,
    /// The restore time bounds retries of unreadable records. A restart before it was
    /// written takes the time of the first pass that needs the bound.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) restored_at_ms: Option<u64>,
}

impl OwnResendOwed {
    pub(crate) fn includes(&self, peer: &[u8; 32]) -> bool {
        self.waiting
            .as_ref()
            .is_none_or(|waiting| waiting.binary_search(peer).is_ok())
    }
}

/// Whether a later stop covers the period details a payee period record keeps, for the
/// restored-record scan ([`Paykit::queue_own_again`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DetailsStop {
    /// No stop is known for these details.
    Goes,
    /// The period is credited, or its request is rejected or cancelled: they aren't.
    Stopped,
    /// The request record can't show it yet: they wait, neither sent nor dropped, until it
    /// can or the client would refuse them by now anyway.
    Unknown,
}

/// This app's current and earlier period details while no response or cancellation closes them.
pub(crate) fn own_details<'a>(
    record: &'a ActivityRecord,
    own: &[u8; 32],
    app_id: &[u8; 16],
) -> Vec<&'a paykit_lib::records::StoredMessage> {
    if record.response.is_some() || record.cancellation.is_some() {
        return Vec::new();
    }
    record
        .earlier_details
        .iter()
        .chain(record.period_details.iter())
        .filter(|stored| own_signed(stored, own, app_id))
        .collect()
}

/// What a request record says of a held answer it shows no message of to send now
/// ([`Paykit::queue_own_again`]), or of a stop whose outbox copy is past its window
/// ([`Paykit::give_up_expired_stops`]).
pub(crate) enum AnswerRecord {
    /// It can't be read now, or is paused as divergent and not confirmed since, a delete
    /// included: it may still hold the answer, which stays.
    Undecided,
    /// It is absent, or deleted and not paused: the request is gone, and the answer goes
    /// with nothing sent.
    Gone,
    /// It holds the answer: one held in its record goes with nothing sent, and one held in
    /// the outbox past its window is given up with the host told.
    Holds,
    /// It holds another stop that covers the answer: the answer goes with nothing sent.
    Covered,
    /// It reads, isn't paused, and holds neither the answer nor any stop: the answer was lost
    /// with a write, and is given up with the host told, so the user may answer again.
    Lacks,
}

/// A rejection or payer's cancellation this app recorded in its request record while sends
/// to the payee were held (`p/ha/<payee>/<msg_id>`), written in the batch that writes the
/// record, which queues nothing (Paykit spec 8.1, "Blocked counterparties"): the record holds
/// the signed message, so no own app pays or accepts the request, and
/// [`Paykit::queue_own_again`] queues it from there once sends to the payee aren't held. Kept
/// through a reload. A restore marks the answer as possibly delivered (Paykit spec 7.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HeldAnswer {
    /// A backup carried this answer. Its signed record does not show its delivery outcome.
    pub(crate) restored: bool,
    /// The payee it goes to.
    #[serde(with = "pubky_dispatch_core::enc::serde_b64")]
    pub(crate) payee: [u8; 32],
    /// Its `msg_id`.
    pub(crate) msg_id: String,
    /// The request it answers.
    #[serde(with = "pubky_dispatch_core::enc::serde_b64")]
    pub(crate) request_hash: [u8; 32],
}

/// Outgoing messages whose disposition a shared activity record leaves open. A response,
/// cancellation or credited period can close an earlier message (Paykit spec 7.2). A
/// receipt can be stored without requesting delivery (Paykit wire 5.7), so its owner
/// must establish original delivery intent separately.
pub(crate) fn own_to_send_again<'a>(
    record: &'a ActivityRecord,
    own: &[u8; 32],
    app_id: &[u8; 16],
    details_go: bool,
) -> Vec<&'a paykit_lib::records::StoredMessage> {
    let answered = record.response.is_some()
        || record.cancellation.is_some()
        || record.proof.is_some()
        || record.receipt.is_some();
    let request = record.request.iter().filter(|_| !answered);
    let details = if details_go {
        own_details(record, own, app_id)
    } else {
        Vec::new()
    };
    let later = [
        (
            &record.response,
            record.cancellation.is_none() && record.receipt.is_none(),
        ),
        (&record.proof, record.receipt.is_none()),
        (&record.cancellation, true),
    ]
    .into_iter()
    .filter_map(|(stored, send)| stored.as_ref().filter(|_| send));
    let mut all: Vec<_> = request
        .filter(|stored| own_signed(stored, own, app_id))
        .collect();
    all.extend(details);
    all.extend(later.filter(|stored| own_signed(stored, own, app_id)));
    all
}

/// Whether `stored` is a message this app, `app_id` of identity `own`, signed.
pub(crate) fn own_signed(
    stored: &paykit_lib::records::StoredMessage,
    own: &[u8; 32],
    app_id: &[u8; 16],
) -> bool {
    stored.sender() == *own && stored.cert().app_id() == *app_id
}

/// The refusal while a reconcile owes the payer pass since a restore.
pub(crate) fn payer_pass_refusal() -> Refusal {
    Refusal::RecoveryNeeded(crate::RecoveryReason::PayerPassOwed)
}

/// The refusal while a listing goes on, naming the call that continues it.
fn listing_continues(retry: crate::ListingRetry) -> crate::error::PaykitError {
    Refusal::NotNow(crate::NotNowReason::RecordsUnlisted { retry }).into()
}

/// The refusal while the shared records aren't listed since a restore.
pub(crate) fn unlisted() -> crate::error::PaykitError {
    Refusal::NotNow(crate::NotNowReason::RecordsNotListed).into()
}

/// The refusal while a wider certificate's scope keys are missing.
pub(crate) fn keys_awaited() -> crate::error::PaykitError {
    Refusal::NotNow(crate::NotNowReason::ScopeKeysAwaited).into()
}

/// Whether a record's value isn't open for now only: sealed under a scope key the app
/// doesn't hold yet (Dispatch spec 3.5). The client opens it once the key comes, so a value
/// that is only waiting is never treated as one that doesn't read: nothing offers to write
/// over it, which would drop what it holds unseen, such as single-use marks.
pub(crate) fn awaits_key(content: &RecordContent) -> bool {
    matches!(
        content,
        RecordContent::Unreadable(Unopened::KeyNotHeld { .. })
    )
}

/// The refusal of a write over a value that is only waiting for its scope key
/// ([`awaits_key`]).
pub(crate) fn value_awaits_key() -> crate::error::PaykitError {
    Refusal::NotNow(crate::NotNowReason::ValueAwaitsKey).into()
}

/// A listing the network or the Dispatch couldn't answer now, as a payment's Dispatch read
/// counts it ([`crate::pay::dispatch_unavailable`]), or a `429` asking for a later try, one
/// with a code the client doesn't know included (Dispatch wire 7.6): a record's absence then
/// decides nothing.
pub(crate) fn unanswered(error: &PaykitError) -> bool {
    let PaykitError::Client(client) = error else {
        return false;
    };
    crate::pay::dispatch_unavailable(client)
        || matches!(client.unkept(), AppError::Dispatch(answer)
            if answer.retry() == Some(Retry::AfterRetryAfter))
}

/// A failure of this app's own: its store or an alarm.
pub(crate) fn local_failure(error: &PaykitError) -> bool {
    matches!(error, PaykitError::Client(client) if matches!(client.unkept(), AppError::Store(_) | AppError::Alarm(_)))
}

/// The hold's own values, each read from the store at most once, when first needed: a list
/// read shares one across its records, so it reads them once rather than once per record,
/// and reads none it didn't need. Nothing is written between its reads (the list reads
/// take `&self`), so each is the value the store holds for the whole read.
#[derive(Default)]
pub(crate) struct HoldReads {
    restore_hold: Option<Option<RestoreHold>>,
    missed_end_unknown: Option<bool>,
    missed_hold: Option<Option<MissedHold>>,
    epoch: Option<Option<HoldEpoch>>,
    newest_missed_item: Option<Option<u64>>,
}

impl HoldReads {
    pub(crate) async fn restore_hold(&mut self, app: &Paykit) -> Result<Option<RestoreHold>> {
        if self.restore_hold.is_none() {
            self.restore_hold = Some(app.local_get::<RestoreHold>(key::RESTORE_HOLD).await?);
        }
        Ok(self.restore_hold.clone().flatten())
    }

    async fn missed_end_unknown(&mut self, app: &Paykit) -> Result<bool> {
        if self.missed_end_unknown.is_none() {
            self.missed_end_unknown = Some(
                app.local_get::<bool>(key::MISSED_END_UNKNOWN)
                    .await?
                    .is_some(),
            );
        }
        Ok(self.missed_end_unknown.unwrap_or_default())
    }

    async fn missed_hold(&mut self, app: &Paykit) -> Result<Option<MissedHold>> {
        if self.missed_hold.is_none() {
            self.missed_hold = Some(app.local_get::<MissedHold>(key::MISSED_HOLD).await?);
        }
        Ok(self.missed_hold.flatten())
    }

    /// How far the hold of the `missed` items reaches, if there was one.
    async fn missed_reach(&mut self, app: &Paykit) -> Result<Option<Reach>> {
        if self.missed_end_unknown(app).await? {
            return Ok(Some(Reach::Every));
        }
        let missed = self.missed_hold(app).await?;
        Ok(missed.map(|hold| Reach::UpTo(hold.bound_ms)))
    }

    async fn epoch(&mut self, app: &Paykit) -> Result<Option<HoldEpoch>> {
        if self.epoch.is_none() {
            self.epoch = Some(app.local_get::<HoldEpoch>(key::HOLD_EPOCH).await?);
        }
        Ok(self.epoch.flatten())
    }

    async fn newest_missed_item(&mut self, app: &Paykit) -> Result<Option<u64>> {
        if self.newest_missed_item.is_none() {
            self.newest_missed_item = Some(
                app.local_scan::<crate::protocol::MissedItemMark>(key::MISSED_ITEMS)
                    .await?
                    .iter()
                    .map(|(_, mark)| mark.from_ms)
                    .max(),
            );
        }
        Ok(self.newest_missed_item.flatten())
    }
}

#[cfg(test)]
mod tests {
    use pubky_dispatch_client::error::{ClientError, StoreError, TransportError};
    use pubky_dispatch_core::http::ErrorCode;

    use super::*;

    fn hold_with_read(verdict: RestoreVerdict, from_ms: Option<u64>, at_ms: u64) -> RestoreHold {
        RestoreHold {
            verdict,
            widening_from_ms: from_ms,
            widening_read: Some(WideningRead {
                at_ms,
                deny: vec![[7; 32]],
            }),
            ..RestoreHold::of(10_000, None)
        }
    }

    #[test]
    fn test_restore_hold_first_read_is_bound_to_its_window() {
        assert!(RestoreHold::of(10_000, None).in_order());
        assert!(hold_with_read(RestoreVerdict::Clean, Some(5), 9).in_order());
        assert!(hold_with_read(RestoreVerdict::NotClean, Some(5), 5).in_order());
        assert!(hold_with_read(RestoreVerdict::Open, Some(5), 9).in_order());
        assert!(!hold_with_read(RestoreVerdict::Clean, Some(5), 4).in_order());
        assert!(!hold_with_read(RestoreVerdict::Clean, None, 9).in_order());
        // Only a verdict that is not clean goes without a window, with no read either.
        let no_window = RestoreHold {
            verdict: RestoreVerdict::Clean,
            widening_from_ms: None,
            ..RestoreHold::of(10_000, None)
        };
        assert!(!no_window.in_order());
    }

    #[test]
    fn test_restore_hold_widening_owed_only_once_a_clean_verdict_ended() {
        let ended = hold_with_read(RestoreVerdict::NotClean, Some(5), 9);
        let owed = ended.widening_owed().unwrap();
        assert_eq!((owed.from_ms, owed.read.at_ms), (5, 9));
        assert!(hold_with_read(RestoreVerdict::Clean, Some(5), 9)
            .widening_owed()
            .is_none());
        assert!(RestoreHold::of(10_000, None).widening_owed().is_none());
    }

    #[test]
    fn test_restore_hold_of_carries_the_widenings_its_backup_owed() {
        let owed = |from_ms, at_ms, deny: [u8; 32]| OwedWidening {
            from_ms,
            read: WideningRead {
                at_ms,
                deny: vec![deny],
            },
        };
        // Its own owed widening, and none when the backup's hold owed none.
        let ended = hold_with_read(RestoreVerdict::NotClean, Some(5), 9);
        assert_eq!(
            RestoreHold::of(20_000, Some(&ended)).earlier_widening,
            Some(owed(5, 9, [7; 32]))
        );
        let clean = hold_with_read(RestoreVerdict::Clean, Some(5), 9);
        assert_eq!(RestoreHold::of(20_000, Some(&clean)).earlier_widening, None);
        // With one it carried too: one covering both.
        let both = RestoreHold {
            earlier_widening: Some(owed(3, 6, [8; 32])),
            ..ended
        };
        let covering = RestoreHold::of(20_000, Some(&both))
            .earlier_widening
            .unwrap();
        assert_eq!((covering.from_ms, covering.read.at_ms), (3, 9));
        assert_eq!(covering.read.deny, vec![[7; 32], [8; 32]]);
        // Out of order: read before its start.
        let reversed = RestoreHold {
            earlier_widening: Some(owed(9, 5, [8; 32])),
            ..RestoreHold::of(10_000, None)
        };
        assert!(!reversed.in_order());
    }

    /// Alice's record of bob's request, one-time or recurring, signed at `created_ms` and
    /// accepted by her inbox at `accepted_at`.
    fn record(created_ms: u64, accepted_at: Option<u64>, recurring: bool) -> ActivityRecord {
        use crate::testkit::Party;
        let alice = Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]);
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_settlements", "paykit_contacts"],
        );
        let mut body = serde_json::json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": "order-1",
            "proposal_expires_at": null,
            "payment_endpoints": { "btc-lightning-bolt11": "lnbc1invoice" },
        });
        if recurring {
            body["recurrence"] = serde_json::json!({
                "anchor": "2026-01-01T00:00:00.000Z", "ends_at": null, "every": 1,
                "starts_at": "2026-01-01T00:00:00.000Z", "unit": "month",
            });
        }
        let body = body.as_object().cloned().unwrap();
        let kind = "paykit.payment_request";
        let request = bob.message_accepted(&alice, kind, body, created_ms, accepted_at);
        let side = paykit_lib::records::ActivitySide::Payer;
        let mut record = crate::activity::empty(side, bob.id());
        crate::activity::place(&mut record, crate::activity::Role::Request, request);
        record
    }

    #[test]
    fn test_restore_hold_reaches_a_request_by_its_acceptance_then_its_date() {
        use crate::testkit::NOW;
        let reach = Reach::UpTo(NOW);
        let far = NOW + pubky_dispatch_core::records::DAY_MS;
        for (created, accepted, held) in [
            // Accepted by the bound, or at a time not known: held whatever the date.
            (far, Some(NOW - 1), true),
            (far, Some(NOW), true),
            (NOW + CLOCK_TOLERANCE_MS, Some(NOW), true),
            (far, None, true),
            // Accepted later: the date decides.
            (NOW + CLOCK_TOLERANCE_MS - 1, Some(NOW + 1), true),
            (NOW + CLOCK_TOLERANCE_MS, Some(NOW + 1), false),
            (far, Some(NOW + 1), false),
        ] {
            let record = record(created, accepted, false);
            assert_eq!(reach.holds(&record), held, "{created} {accepted:?}");
            assert!(Reach::Every.holds(&record));
        }
    }

    #[test]
    fn test_restore_hold_leaves_a_request_accepted_far_from_its_date_to_the_user() {
        use crate::testkit::NOW;
        use pubky_dispatch_core::records::DAY_MS;
        let reach = Reach::UpTo(NOW);
        let created = NOW + 5 * DAY_MS;
        for (accepted, left) in [
            (created, false),
            (created - CLOCK_TOLERANCE_MS, false),
            (created + CLOCK_TOLERANCE_MS, false),
            (created - CLOCK_TOLERANCE_MS - 1, true),
            (created + CLOCK_TOLERANCE_MS + 1, true),
            // However long after the bound.
            (NOW + 31 * DAY_MS, true),
            (NOW + 300 * DAY_MS, true),
            // Held: the hold decides.
            (NOW, false),
        ] {
            for recurring in [false, true] {
                let record = record(created, Some(accepted), recurring);
                assert_eq!(
                    reach.judge(&record) == Judged::LeftToTheUser,
                    left,
                    "{accepted}"
                );
                assert_eq!(Reach::Every.judge(&record), Judged::Held);
            }
        }
    }

    #[test]
    fn test_restore_hold_bounds_set_once_where_a_hold_is_in_force() {
        let restored = |verdict, earlier| RestoreHold {
            verdict,
            earlier,
            ..RestoreHold::of(10_000, None)
        };
        // The verdict not known, or clean: this restore's own hold gets no bound.
        for verdict in [RestoreVerdict::Open, RestoreVerdict::Clean] {
            let mut hold = restored(verdict, false);
            assert!(!hold.bound_owed());
            hold.bound_by(20_000);
            assert_eq!((hold.bound_ms, hold.earlier_bound_ms), (None, None));
            // The earlier hold's is set whatever this verdict.
            let mut hold = restored(verdict, true);
            assert!(hold.bound_owed());
            hold.bound_by(20_000);
            assert_eq!((hold.bound_ms, hold.earlier_bound_ms), (None, Some(20_000)));
        }
        let mut hold = restored(RestoreVerdict::NotClean, true);
        assert!(hold.bound_owed());
        hold.bound_by(20_000);
        assert_eq!(
            (hold.bound_ms, hold.earlier_bound_ms),
            (Some(20_000), Some(20_000))
        );
        // Once set, a bound stays.
        assert!(!hold.bound_owed());
        hold.bound_by(30_000);
        assert_eq!(
            (hold.bound_ms, hold.earlier_bound_ms),
            (Some(20_000), Some(20_000))
        );
    }

    #[test]
    fn test_restore_hold_of_carries_the_bound_that_covers_every_hold() {
        let carried = |verdict, bound_ms, earlier, earlier_bound_ms| {
            let before = RestoreHold {
                verdict,
                bound_ms,
                earlier,
                earlier_bound_ms,
                ..RestoreHold::of(10_000, None)
            };
            let hold = RestoreHold::of(20_000, Some(&before));
            assert_eq!(hold.bound_ms, None);
            (hold.earlier, hold.earlier_bound_ms)
        };
        use RestoreVerdict::{Clean, NotClean, Open};
        // Nothing in force: nothing carried.
        assert_eq!(carried(Clean, None, false, None), (false, None));
        // One hold in force: its bound, or none while it has none.
        assert_eq!(carried(NotClean, Some(7), false, None), (true, Some(7)));
        assert_eq!(carried(NotClean, None, false, None), (true, None));
        assert_eq!(carried(Open, None, false, None), (true, None));
        assert_eq!(carried(Clean, None, true, Some(5)), (true, Some(5)));
        // Two: the later bound, and none while either has none.
        assert_eq!(carried(NotClean, Some(7), true, Some(5)), (true, Some(7)));
        assert_eq!(carried(NotClean, Some(5), true, Some(7)), (true, Some(7)));
        assert_eq!(carried(NotClean, Some(7), true, None), (true, None));
        assert_eq!(carried(NotClean, None, true, Some(5)), (true, None));
        assert_eq!(carried(Open, None, true, Some(5)), (true, None));
    }

    #[test]
    fn test_restore_hold_of_covers_the_holds_of_both_sides() {
        use RestoreVerdict::{Clean, NotClean};
        let held = |bound_ms, resend_from_ms, asks_queued| RestoreHold {
            verdict: NotClean,
            bound_ms,
            resend_from_ms,
            asks_queued,
            ..hold_with_read(NotClean, Some(resend_from_ms), 9_000)
        };
        let both = |one: &RestoreHold, other: &RestoreHold| {
            let hold = RestoreHold::of(1_000_000, [one, other]);
            let turned = RestoreHold::of(1_000_000, [other, one]);
            assert_eq!(
                serde_json::to_value(&hold).unwrap(),
                serde_json::to_value(turned).unwrap()
            );
            assert!(hold.in_order());
            hold
        };
        // The later bound, and the re-sends of the side that still owes them.
        let hold = both(&held(Some(7), 5_000, true), &held(Some(9), 6_000, false));
        assert_eq!((hold.earlier, hold.earlier_bound_ms), (true, Some(9)));
        assert_eq!((hold.earlier_asks, hold.resend_from_ms), (true, 6_000));
        assert_eq!(hold.earlier_widening.unwrap().from_ms, 5_000);
        // None while one side has none, and the earlier start of two still asked from.
        let hold = both(&held(None, 5_000, false), &held(Some(9), 6_000, false));
        assert_eq!((hold.earlier, hold.earlier_bound_ms), (true, None));
        assert_eq!((hold.earlier_asks, hold.resend_from_ms), (true, 5_000));
        // A side that holds nothing adds nothing.
        let clean = RestoreHold {
            verdict: Clean,
            ..held(None, 5_000, false)
        };
        let hold = both(&clean, &held(Some(9), 6_000, true));
        assert_eq!((hold.earlier, hold.earlier_bound_ms), (true, Some(9)));
        assert!(!hold.earlier_asks);
        // Two reads of the lists still owed: from the earlier start.
        let unread = |from_ms| RestoreHold {
            widening_from_ms: Some(from_ms),
            widening_read: None,
            ..held(Some(9), 6_000, true)
        };
        let hold = both(&unread(4_000), &unread(3_000));
        assert_eq!(hold.earlier_unread_from_ms, Some(3_000));
    }

    fn extra<T: serde::de::DeserializeOwned + Serialize>(value: T) {
        let mut value = serde_json::to_value(value).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("extra".into(), serde_json::json!({"nested": [7]}));
        assert!(serde_json::from_value::<T>(value).is_err());
    }

    #[test]
    fn test_recovery_state_restore_hold_rejects_unknown() {
        extra(RestoreHold::of(300_000, None));
    }

    #[test]
    fn test_restore_hold_requires_its_block_window_and_bound_members() {
        let hold = serde_json::to_value(RestoreHold::of(300_000, None)).unwrap();
        for name in [
            "widening_from_ms",
            "widening_read",
            "earlier_widening",
            "earlier_unread_from_ms",
            "bound_ms",
            "earlier_bound_ms",
        ] {
            let mut missing = hold.clone();
            missing.as_object_mut().unwrap().remove(name).unwrap();
            assert!(
                serde_json::from_value::<RestoreHold>(missing).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn test_recovery_state_restore_hold_round_trip() {
        let value = RestoreHold::of(300_000, None);
        let bytes = serde_json::to_vec(&value).unwrap();
        let read: RestoreHold = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read, value);
    }

    #[test]
    fn test_recovery_state_missed_hold_rejects_unknown() {
        extra(MissedHold::bounded_by(300_000));
    }

    #[test]
    fn test_recovery_state_missed_hold_round_trip() {
        let value = MissedHold::bounded_by(300_000);
        let bytes = serde_json::to_vec(&value).unwrap();
        let read: MissedHold = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read, value);
    }

    #[test]
    fn test_recovery_state_own_resend_rejects_unknown() {
        extra(OwnResendOwed::default());
    }

    #[test]
    fn test_recovery_state_held_answer_rejects_unknown() {
        extra(HeldAnswer {
            restored: false,
            payee: [7; 32],
            msg_id: "223e4567-e89b-42d3-a456-426614174000".into(),
            request_hash: [8; 32],
        });
    }

    #[test]
    fn test_recovery_state_held_answer_round_trip() {
        let value = HeldAnswer {
            restored: false,
            payee: [7; 32],
            msg_id: "223e4567-e89b-42d3-a456-426614174000".into(),
            request_hash: [8; 32],
        };
        let bytes = serde_json::to_vec(&value).unwrap();
        let read: HeldAnswer = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read, value);
    }

    #[test]
    fn test_recovery_state_own_resend_requires_waiting() {
        assert!(serde_json::from_value::<OwnResendOwed>(
            serde_json::json!({"restored_at_ms": null})
        )
        .is_err());
    }

    #[test]
    fn test_recovery_state_own_resend_requires_time() {
        assert!(
            serde_json::from_value::<OwnResendOwed>(serde_json::json!({"waiting": null})).is_err()
        );
    }

    #[test]
    fn test_recovery_state_own_resend_preserves_nullable_values() {
        for waiting in [None, Some(vec![]), Some(vec![[1; 32], [2; 32]])] {
            for restored_at_ms in [None, Some(300_000)] {
                let owed = OwnResendOwed {
                    waiting: waiting.clone(),
                    restored_at_ms,
                };
                let value = serde_json::to_value(&owed).unwrap();
                assert!(value.get("waiting").is_some());
                assert!(value.get("restored_at_ms").is_some());
                let read: OwnResendOwed = serde_json::from_value(value).unwrap();
                assert_eq!(read, owed);
            }
        }
    }

    #[test]
    fn test_recovery_state_duplicate_members_refused() {
        let hold = serde_json::to_string(&RestoreHold::of(0, None)).unwrap();
        let duplicate = hold.replacen('{', "{\"resend_from_ms\":1,", 1);
        assert!(serde_json::from_str::<RestoreHold>(&duplicate).is_err());
        assert!(serde_json::from_str::<MissedHold>(r#"{"bound_ms":1,"bound_ms":1}"#).is_err());
        assert!(serde_json::from_str::<OwnResendOwed>(
            r#"{"waiting":null,"waiting":null,"restored_at_ms":null}"#
        )
        .is_err());
        assert!(serde_json::from_str::<OwnResendOwed>(
            r#"{"waiting":null,"restored_at_ms":null,"restored_at_ms":null}"#
        )
        .is_err());
        let answer = HeldAnswer {
            restored: false,
            payee: [7; 32],
            msg_id: "223e4567-e89b-42d3-a456-426614174000".into(),
            request_hash: [8; 32],
        };
        let text = serde_json::to_string(&answer).unwrap().replacen(
            "{",
            &format!("{{\"msg_id\":\"{}\",", answer.msg_id),
            1,
        );
        assert!(serde_json::from_str::<HeldAnswer>(&text).is_err());
    }

    #[test]
    fn test_recovery_state_wrong_types_refused() {
        let mut hold = serde_json::to_value(RestoreHold::of(0, None)).unwrap();
        hold["asks_queued"] = serde_json::json!("false");
        assert!(serde_json::from_value::<RestoreHold>(hold).is_err());
        assert!(
            serde_json::from_value::<MissedHold>(serde_json::json!({"bound_ms": null})).is_err()
        );
        assert!(serde_json::from_value::<OwnResendOwed>(serde_json::json!({
            "waiting": false, "restored_at_ms": null
        }))
        .is_err());
        assert!(serde_json::from_value::<OwnResendOwed>(serde_json::json!({
            "waiting": null, "restored_at_ms": "1"
        }))
        .is_err());
        let answer = HeldAnswer {
            restored: false,
            payee: [7; 32],
            msg_id: "223e4567-e89b-42d3-a456-426614174000".into(),
            request_hash: [8; 32],
        };
        let mut value = serde_json::to_value(answer).unwrap();
        value["request_hash"] = serde_json::json!([]);
        assert!(serde_json::from_value::<HeldAnswer>(value).is_err());
    }

    fn dispatch(code: ErrorCode) -> PaykitError {
        PaykitError::Client(AppError::Dispatch(ClientError::Dispatch {
            status: code.status(),
            code,
            message: "scripted".into(),
            current: serde_json::Value::Null,
            known_version: None,
            retry_after: None,
            head_present: false,
        }))
    }

    /// Alice's wallet's certificate for `scopes`, issued `after_ms` after the fixtures' time.
    fn cert(scopes: &[&str], after_ms: u64) -> AppCert {
        use pubky_dispatch_core::records::{AppCertBody, DEFAULT_CERT_LIFETIME_MS};
        let party = crate::testkit::Party::new("alice", "wallet", scopes);
        let owned: Vec<String> = scopes.iter().map(|s| (*s).to_owned()).collect();
        let issued_at = crate::testkit::NOW + after_ms;
        AppCert::issue(
            &party.key,
            AppCertBody::new(
                party.key.public(),
                party.keys.signing_public(),
                party.keys.bundle_public(),
                owned.clone(),
                &paykit_lib::scopes::permissions_for(&owned),
                issued_at,
                issued_at + DEFAULT_CERT_LIFETIME_MS,
            ),
        )
        .unwrap()
    }

    #[test]
    fn test_side_unlisted_under_any_other_certificate_that_reads_the_side() {
        let listed = cert(&["paykit_pay", "paykit_contacts", "paykit_request"], 0);
        for held in [
            // Narrower: one held between may have read less again.
            cert(&["paykit_pay", "paykit_contacts"], 1),
            // The same scopes, renewed: one held between may have read less.
            cert(&["paykit_pay", "paykit_contacts", "paykit_request"], 2),
            // Wider.
            cert(
                &[
                    "paykit_pay",
                    "paykit_contacts",
                    "paykit_request",
                    "paykit_allowance",
                ],
                3,
            ),
        ] {
            for side in [RecordSide::Payer, RecordSide::All] {
                assert!(side_unlisted(side, false, Some(&listed), &held));
            }
        }
        assert!(side_unlisted(RecordSide::Payee, false, None, &listed));
        assert!(side_unlisted(
            RecordSide::Payee,
            true,
            Some(&listed),
            &listed
        ));
    }

    #[test]
    fn test_side_unlisted_not_under_the_certificate_listed_under_or_for_a_side_unread() {
        let listed = cert(&["paykit_pay", "paykit_contacts", "paykit_request"], 0);
        for side in [RecordSide::Payer, RecordSide::Payee, RecordSide::All] {
            assert!(!side_unlisted(side, false, Some(&listed), &listed));
        }
        let payer_only = cert(&["paykit_pay", "paykit_contacts"], 1);
        assert!(!side_unlisted(
            RecordSide::Payee,
            false,
            Some(&listed),
            &payer_only
        ));
    }

    #[test]
    fn test_listing_unanswered_as_a_dispatch_read_counts_it() {
        let lost = PaykitError::Client(AppError::Transport(TransportError::Connect("down".into())));
        assert!(unanswered(&lost));
        assert!(unanswered(&PaykitError::Client(
            AppError::NotAnsweringAsAccount { since_ms: 1 }
        )));
        assert!(unanswered(&PaykitError::Client(AppError::Dispatch(
            ClientError::BadServiceSignature { status: 502 }
        ))));
        assert!(unanswered(&dispatch(ErrorCode::RateLimited)));
        assert!(unanswered(&dispatch(ErrorCode::Unavailable)));
        assert!(!unanswered(&dispatch(ErrorCode::PermissionMissing)));
        assert!(!unanswered(&dispatch(ErrorCode::QuotaExceeded)));
    }

    #[test]
    fn test_listing_unanswered_by_an_unknown_code_only_where_its_status_asks_for_a_later_try() {
        // Dispatch wire 7.6: read by its status.
        for (status, later) in [
            (400, false),
            (403, false),
            (404, false),
            (409, false),
            (408, true),
            (425, true),
            (429, true),
            (500, true),
            (503, true),
        ] {
            let error = PaykitError::Client(AppError::Dispatch(ClientError::UnknownCode {
                status,
                code: "a_later_code".into(),
                retry_after: None,
            }));
            assert_eq!(unanswered(&error), later, "{status}");
        }
    }

    #[test]
    fn test_listing_failure_of_the_app_own_is_the_store_or_an_alarm() {
        assert!(local_failure(&PaykitError::Client(AppError::Store(
            StoreError::Unavailable
        ))));
        assert!(!local_failure(&dispatch(ErrorCode::PermissionMissing)));
        assert!(!local_failure(&PaykitError::Client(AppError::InvalidData(
            "bad".into()
        ))));
    }
}
