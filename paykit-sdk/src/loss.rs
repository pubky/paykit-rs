//! After a provider loss (Paykit spec 7.3; Dispatch spec 12.6): which obligations stay in
//! doubt at the new service.
//!
//! An obligation is uncertain when its request or Billing Period was payable before the
//! declaration plus the residual window: another own app may have paid it at the old service,
//! and nothing of that reaches the new one. The app keeps the loss it followed last
//! ([`LossBoundary`], `p/pl`): the generation recovered at, the declaration time and the end
//! of the residual window. The app keeps it as soon as the client's registration at the new
//! service has measured it, and the protocol's loss step writes it again with the loss's
//! re-sends, in their one commit, both through [`loss_writes`]'s writes; a newer loss
//! replaces it and drops the user's statements about the older one, an older one leaves it.
//! A backup carries it, with those statements; an app restored from a backup taken before it
//! learned of the loss writes it again when it follows the loss. While the client follows a
//! newer loss than the one kept, before its registration has measured the window, the
//! client's view of that loss counts instead, with no statement of the user's. A recorded
//! loss (`p/rl`) no kept or followed boundary covers leaves history unverified.
//!
//! An uncertain one-time request or Billing Period stays in doubt, whichever own app attempted
//! it or may have, this app included, until its claim at the new service shows it SETTLED or,
//! for a one-time request, the user states that it wasn't paid before the loss
//! ([`Paykit::confirm_not_paid_before_loss`]):
//!
//! - a payment by hand is refused [`crate::Refusal::MayBePaid`], its doubt showing
//!   [`crate::PaymentDoubt::before_loss`], and goes ahead only once the user has seen it and
//!   confirmed it ([`crate::PayOptions::with_may_be_paid_confirmed`]); a confirmed payment
//!   that fails leaves the doubt as it was;
//! - no automatic payment is made on it, with no confirmation passing it, and a resume never
//!   repeats a handoff made before the loss;
//! - the request's status reads [`crate::RequestStatus::MayBePaid`], a period's view
//!   [`crate::PeriodView::may_be_paid`].
//!
//! Each Billing Period is an obligation of its own, and confirming to pay a period early
//! doesn't confirm its doubt. The first period the user pays over that doubt confirms the
//! subscription after that loss ([`Paykit::subscription_confirmed`]): a later period, one
//! that starts at or after the end of the window, is then in no doubt from the loss, for an
//! automatic payment too. An earlier one keeps its doubt, whatever was confirmed. The
//! confirmation is kept beside the statements, so a newer loss drops it with them, and under a
//! key of its own, so no statement confirms a subscription.
//! An obligation the app can't place before or after the loss, such as one whose request it
//! can't date, is in doubt.
//!
//! **An app added after the loss** keeps no recorded loss of its own and can't verify when the
//! loss was declared: it takes the service time of the first answer it verified after it
//! joined, plus the residual window, as the end of the loss's window, and
//! keeps it, in its backup too, never moving it ([`Paykit::keep_added_app_loss`]). Until it
//! has it, every obligation is in doubt. An app restored from a backup taken after its
//! client moved to the new generation but before its registration there holds nothing that
//! tells it from an added app, and takes the same window: from a service time after the
//! declaration, so never one that ends before the loss's own.
//! An app that followed the loss keeps its loss bound: the end of the window it keeps plus
//! the clock tolerance, never lowered.
//! The block floor needs rewriting while it is below that bound (`crate::floor`), which holds
//! every automatic one-time payment until it is rewritten; and while the declaration time
//! isn't known, so is the bound, and the floor needs rewriting until it is.

use paykit_lib::periods::PeriodRef;
use paykit_lib::records::StoredMessage;
use pubky_dispatch_client::app::{
    DeliveryView, LocalView, LocalWrite, ProviderLoss, ReceiveContext, StoreFailure, UserConfirmed,
    LOSS_WINDOW_MS,
};
use pubky_dispatch_core::chain::TransitionProof;
use pubky_dispatch_core::records::CLOCK_TOLERANCE_MS;
use serde::{Deserialize, Serialize};

use crate::error::{PaykitError, Refusal, Result};
use crate::history::Absent;
use crate::journal::JournalEntry;
use crate::paykit::Paykit;
use crate::state::{self, key};

mod reports;
pub use reports::{RecoveryMembers, RecoveryReport};

/// The reason of a [`crate::Refusal::MayBePaid`] for an obligation a provider loss leaves
/// in doubt.
pub(crate) const LOSS_DOUBT: &str =
    "Paykit spec 7.3: payable before a provider loss, and not SETTLED at the new service";

/// The reason of a [`Refusal::NotNow`] for an attempt from before a provider loss whose claim
/// may still come.
const CLAIM_MAY_COME: &str =
    "Paykit spec 7.3: another own app may bring the attempt's claim to the new service until the \
     provider loss's window is over";

/// Whether the loss bound of `window`, the loss window the app keeps or the client's view of
/// the loss it follows, is unknown: its declaration time isn't known, so no bound holds, and
/// the floor needs rewriting until it is (Paykit wire 5.6, Rewriting the floor). The client's
/// next receive finishes the loss's Register step, which gives that time (Dispatch spec 12.6).
/// A moving time would make the floor need rewriting at every read.
pub(crate) fn bound_unknown(window: Option<&LossBoundary>) -> bool {
    window.is_some_and(|window| window.generation > 0 && window.bound_ms().is_none())
}

/// A provider loss, as Paykit keeps the one the app followed last (`p/pl`) for the doubt it
/// leaves (Paykit spec 7.3), and as a doubt after a loss names the loss that decides it
/// ([`crate::PaymentDoubt::before_loss`], [`crate::Doubtful::before_loss`]). The user's answer
/// to that doubt carries it back ([`crate::PayOptions::with_may_be_paid_confirmed`],
/// [`Paykit::confirm_not_paid_before_loss`]), and is refused once another loss decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LossBoundary {
    /// The generation recovered at: the newer of two losses is the one at the later
    /// generation.
    pub(crate) generation: u64,
    /// When the loss was declared: the recovery record's service time, in Unix
    /// milliseconds; 0 when the client doesn't know it yet. At an app added after the loss
    /// ([`Paykit::keep_added_app_loss`]), the service time of the first answer it verified
    /// stands for it.
    pub(crate) declared_at_ms: u64,
    /// Until when an attempt could have been authorized at the old service, by that
    /// service's time: the declaration plus the residual window, which has both services'
    /// clocks in it ([`LOSS_WINDOW_MS`]).
    pub(crate) uncertain_until_ms: u64,
}

impl LossBoundary {
    /// The generation the loss recovered at: of two losses, the newer is the one at the
    /// later generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// When the loss was declared, in Unix milliseconds of the service; 0 while the client
    /// doesn't know it.
    pub fn declared_at_ms(&self) -> u64 {
        self.declared_at_ms
    }

    /// Until when, in Unix milliseconds of the service, an attempt could have been
    /// authorized at the old service.
    pub fn uncertain_until_ms(&self) -> u64 {
        self.uncertain_until_ms
    }

    /// The loss bound this window gives an app that followed a loss (Paykit wire 5.6,
    /// Rewriting the floor): its `uncertain_until_ms` plus the clock tolerance. A floor an
    /// unblock raised at the lost service within the window is that service's time then plus
    /// the tolerance, so the bound is never below it while that service stamped within its
    /// trusted-time range (Paykit wire 5.6, Why the rewrite is enough, and Not covered).
    ///
    /// `None` while the declaration time isn't known, or on overflow: the bound is then
    /// unknown, and the floor needs rewriting until it is known ([`bound_unknown`]).
    pub(crate) fn bound_ms(&self) -> Option<u64> {
        if self.declared_at_ms == 0 {
            return None;
        }
        self.uncertain_until_ms.checked_add(CLOCK_TOLERANCE_MS)
    }

    /// From which service time a list asked of a payee can count as from after the loss: the
    /// loss bound ([`LossBoundary::bound_ms`]) plus the clock tolerance once more, as the payee
    /// dates the list by its own clock (Paykit spec 8.4, "No usable list"). `None` while the
    /// bound is unknown.
    fn lists_asked_from_ms(&self) -> Option<u64> {
        self.bound_ms()?.checked_add(CLOCK_TOLERANCE_MS)
    }

    /// The boundary an app added after a provider loss takes (Paykit spec 7.3): one at
    /// `generation`, the one it follows, from `first_ms`, the service time of the first
    /// answer it verified after it joined, plus the residual window (Dispatch spec 12.6,
    /// Residual risk).
    pub(crate) fn added_after(generation: u64, first_ms: u64) -> Self {
        Self {
            generation,
            declared_at_ms: first_ms,
            uncertain_until_ms: first_ms.saturating_add(LOSS_WINDOW_MS),
        }
    }

    /// The payment method must date a settlement strictly after the residual window.
    pub(crate) fn settlement_uncertain(&self, paid_at: u64) -> bool {
        self.declared_at_ms == 0 || paid_at <= self.uncertain_until_ms
    }

    /// The boundary of `loss`, as the client tells of it, its window never ending before the
    /// declaration plus the residual window (Paykit spec 7.3; Dispatch spec 12.6, Residual
    /// risk).
    pub(crate) fn of(loss: &ProviderLoss) -> Self {
        let least = if loss.declared_at_ms == 0 {
            0
        } else {
            loss.declared_at_ms.saturating_add(LOSS_WINDOW_MS)
        };
        Self {
            generation: loss.generation,
            declared_at_ms: loss.declared_at_ms,
            uncertain_until_ms: loss.uncertain_until_ms.max(least),
        }
    }

    /// `self`, a loss followed after `kept`, the one kept before it, with the one window the
    /// app keeps: the later of theirs, never moved earlier (Paykit spec 7.3).
    pub(crate) fn over(self, kept: Option<&LossBoundary>) -> Self {
        Self {
            uncertain_until_ms: self
                .uncertain_until_ms
                .max(kept.map_or(0, |kept| kept.uncertain_until_ms)),
            ..self
        }
    }

    /// Whether the residual window is over by `service_time`, the highest one verified. Never
    /// while either time isn't known.
    fn window_over(&self, service_time: Option<u64>) -> bool {
        self.declared_at_ms != 0 && service_time.is_some_and(|now| now >= self.uncertain_until_ms)
    }

    /// Whether it is one the protocol's loss step writes: recovered at a generation after
    /// another, its residual window ending no earlier than its declaration.
    pub(crate) fn valid(&self) -> bool {
        self.generation > 0 && self.uncertain_until_ms >= self.declared_at_ms
    }

    /// Whether `period` starts at or after the end of the residual window, so that only a
    /// payment by hand before its start could have paid it at the lost service (Paykit spec
    /// 7.3, Going on with a subscription). None does while the declaration time isn't known.
    pub(crate) fn before_period(&self, period: &PeriodRef) -> bool {
        self.declared_at_ms != 0 && period.starts_at >= self.uncertain_until_ms
    }

    /// A request could have been paid if it was accepted before the residual window
    /// ended or created within its clock tolerance. A Billing Period of such a request
    /// could also have been paid early. Missing times leave the payment uncertain
    /// (Paykit spec 7.3, 8.2).
    pub(crate) fn uncertain(&self, request: Option<&StoredMessage>) -> bool {
        let Some(request) = request else {
            return true;
        };
        if self.declared_at_ms == 0 {
            return true;
        }
        let held = request
            .accepted_at()
            .is_none_or(|at| at < self.uncertain_until_ms);
        held || self.occurrence_uncertain(Some(request.message().created_at_ms))
    }

    /// Whether an occurrence whose parent request was created at `request_created_at_ms`
    /// could have been credited at the lost service before this boundary ended, including
    /// the clock tolerance (Paykit spec 6, "Continuous history"; Paykit spec 7.3).
    pub(crate) fn occurrence_uncertain(&self, request_created_at_ms: Option<u64>) -> bool {
        self.declared_at_ms == 0
            || request_created_at_ms.is_none_or(|created| {
                created < self.uncertain_until_ms.saturating_add(CLOCK_TOLERANCE_MS)
            })
    }
}

/// The protocol's writes for `loss` (Dispatch spec 12.6 step 4), with its re-sends in one
/// commit: the boundary kept, `view` holding the one kept before. A newer loss replaces it
/// and drops every statement of the user's about the older one; the same loss again
/// replaces it and keeps them; an older loss writes nothing.
///
/// # Errors
///
/// A store failure, or a corrupt store for a kept boundary that doesn't read.
pub(crate) fn loss_writes(
    loss: &ProviderLoss,
    view: &LocalView<'_>,
) -> std::result::Result<Vec<LocalWrite>, StoreFailure> {
    let kept = state::view_get::<LossBoundary>(view, key::LOSS_BOUNDARY)
        .map_err(crate::protocol::view_failure)?;
    let recorded =
        state::view_get::<u64>(view, key::LOSS_RECORDED).map_err(crate::protocol::view_failure)?;
    let floor = state::view_get::<crate::floor::FloorKept>(view, key::FLOOR_KEPT)
        .map_err(crate::protocol::view_failure)?
        .unwrap_or_default();
    window_writes(kept, recorded, floor, LossBoundary::of(loss))
        .map_err(crate::protocol::view_failure)
}

/// The writes of a loss this app followed (Paykit spec 7.3; Paykit wire 5.6, Rewriting the
/// floor): `boundary` over `kept` and `recorded`, the boundary and the recorded loss kept
/// before it ([`writes_over`]), with `floor`'s loss bound raised to it. The protocol's loss
/// step writes through it, and so does the keep of a window the client has measured before
/// that step runs ([`Paykit::keep_added_app_loss`]). An app added after a loss writes its
/// boundary and recorded loss through [`writes_over`] alone: it followed no loss, so it has
/// no loss bound and never rewrites the floor for it. A restore writes the three by its own
/// merge, each never lowered ([`restored_loss`]).
fn window_writes(
    kept: Option<LossBoundary>,
    recorded: Option<u64>,
    floor: crate::floor::FloorKept,
    boundary: LossBoundary,
) -> Result<Vec<LocalWrite>> {
    let boundary = boundary.over(kept.as_ref());
    let mut writes = writes_over(kept, recorded, boundary)?;
    if let Some(after) = bound_kept(floor, &boundary) {
        writes.push(after.write()?);
    }
    Ok(writes)
}

/// This app's loss bound (Paykit wire 5.6, Rewriting the floor), the one rule every reader
/// uses: for an app that has followed a loss (a bound kept in `kept`, or `following`, the
/// client's view of the loss it follows now), the later of every bound it has: the one kept,
/// the one the window it keeps gives (`window`), whatever raised that window, and the one
/// `following` gives ([`LossBoundary::bound_ms`]). `None` at an app that has followed none, as
/// one added after the loss, whose own window covers what the loss may hide (Paykit spec 7.3).
/// [`crate::floor::BOUND_UNKNOWN`] while the declaration time of the window kept or the loss
/// followed isn't known.
pub(crate) fn loss_bound_of(
    kept: &crate::floor::FloorKept,
    window: Option<&LossBoundary>,
    following: Option<&LossBoundary>,
) -> Option<u64> {
    if bound_unknown(window) || bound_unknown(following) {
        return Some(crate::floor::BOUND_UNKNOWN);
    }
    if kept.loss_bound_ms.is_none() && following.is_none() {
        return None;
    }
    kept.loss_bound_ms
        .max(window.and_then(LossBoundary::bound_ms))
        .max(following.and_then(LossBoundary::bound_ms))
}

/// `floor` with its loss bound raised to the one `window` gives, at an app that keeps a bound
/// (it followed a loss): every write that widens the window it keeps writes this in the same
/// commit, so the bound kept is never below the window kept (Paykit wire 5.6, Rewriting the
/// floor). `None` when that changes nothing, or at an app that keeps no bound.
pub(crate) fn raised_bound(
    floor: crate::floor::FloorKept,
    window: &LossBoundary,
) -> Option<crate::floor::FloorKept> {
    floor.loss_bound_ms.is_some().then_some(())?;
    bound_kept(floor, window)
}

/// What the app keeps of the floor once it follows the loss at `boundary`, the one window it
/// keeps then, over `floor`, kept before: its loss bound, which never goes down (Paykit wire
/// 5.6, Rewriting the floor). `None` when that changes nothing.
fn bound_kept(
    floor: crate::floor::FloorKept,
    boundary: &LossBoundary,
) -> Option<crate::floor::FloorKept> {
    // A bound not known yet keeps nothing: it is judged from the window kept
    // ([`bound_unknown`]).
    let bound = boundary.bound_ms().max(floor.loss_bound_ms);
    (bound != floor.loss_bound_ms).then_some(crate::floor::FloorKept {
        loss_bound_ms: bound,
        ..floor
    })
}

/// The writes of [`loss_writes`] for `boundary`, the loss followed, over `kept`, the boundary
/// kept before it, and `recorded`, the loss recorded (Paykit spec 6, 7.3). A loss older than
/// the newer of the two writes nothing. The user's statements are about the boundary kept,
/// never the recorded loss: they stay only when `kept` is of the generation written, and go
/// in every other case, with no boundary kept too. The one window the app keeps is the
/// later of theirs, never moved earlier.
fn writes_over(
    kept: Option<LossBoundary>,
    recorded: Option<u64>,
    boundary: LossBoundary,
) -> Result<Vec<LocalWrite>> {
    let boundary = boundary.over(kept.as_ref());
    let put = || state::local_put(key::LOSS_BOUNDARY, &boundary);
    // The recorded loss, never lowered: an older loss writes nothing at all.
    let recorded_put = || state::local_put(key::LOSS_RECORDED, &boundary.generation);
    let newest = kept.map(|kept| kept.generation).max(recorded);
    let same_kept = kept.is_some_and(|kept| kept.generation == boundary.generation);
    Ok(match newest {
        Some(newest) if newest > boundary.generation => Vec::new(),
        _ if same_kept => vec![put()?, recorded_put()?],
        _ => vec![
            put()?,
            recorded_put()?,
            LocalWrite::DeletePrefix {
                prefix: key::NOT_PAID_BEFORE_LOSS.as_bytes().to_vec(),
            },
        ],
    })
}

/// The loss window an in-place restore keeps (Paykit spec 7.3): of the installation's,
/// `previous`, and the backup's, the newer loss, its window the later of the two, so it never
/// moves earlier. A fresh destination has no `previous`.
pub(crate) fn restored_loss(
    previous: Option<LossBoundary>,
    backup: Option<LossBoundary>,
) -> Option<LossBoundary> {
    match (previous, backup) {
        (Some(previous), Some(backup)) if previous.generation > backup.generation => {
            Some(previous.over(Some(&backup)))
        }
        // The same loss, its declaration known only to the installation: a backup taken
        // before the client gave it never replaces a known one with none.
        (Some(previous), Some(backup))
            if previous.generation == backup.generation
                && backup.declared_at_ms == 0
                && previous.declared_at_ms > 0 =>
        {
            Some(previous.over(Some(&backup)))
        }
        (Some(previous), Some(backup)) => Some(backup.over(Some(&previous))),
        (previous, backup) => previous.or(backup),
    }
}

/// The loss that decides the doubt: the boundary kept, or the client's view of a newer loss
/// it follows; and whether the user's statements count, which they do for the kept one only.
pub(crate) struct Decisive {
    pub(crate) boundary: LossBoundary,
    pub(crate) statements_count: bool,
}

/// The provider-loss and chain-continuity state governing holds and doubts: keeps an active
/// chain gap or uncovered `recovery_from` / `LOSS_RECORDED` hold separate from a real kept
/// or followed [`Decisive`] boundary so loss reports never see a synthetic `{0, 0}` boundary
/// and [`Paykit::confirm_not_paid_before_loss`] returns a non-retryable refusal while history
/// is unverified.
pub(crate) enum LossState {
    /// No provider loss and no active unverified chain gap.
    None,
    /// A real kept or followed provider loss covers the identity's `recovery_from` and
    /// `LOSS_RECORDED`, and there is no active unverified chain gap.
    Decisive(Decisive),
    /// History continuity is held because of an active unverified chain gap or an uncovered
    /// `recovery_from` / `LOSS_RECORDED` without a covering `LossBoundary`.
    Unverified {
        real: Option<Decisive>,
        chain_gap: bool,
    },
}

impl LossState {
    /// The real kept or followed [`LossBoundary`], if any (never a synthetic placeholder).
    pub(crate) fn real_boundary(&self) -> Option<LossBoundary> {
        match self {
            Self::None => None,
            Self::Decisive(decisive) => Some(decisive.boundary),
            Self::Unverified { real, .. } => real.as_ref().map(|d| d.boundary),
        }
    }
}

/// Whether a provider loss or unverified continuity hold leaves an obligation in doubt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LossDoubt {
    None,
    Boundary(LossBoundary),
    Unverified { real: Option<LossBoundary> },
}

impl LossDoubt {
    pub(crate) fn is_doubtful(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) fn real_boundary(&self) -> Option<LossBoundary> {
        match self {
            Self::None => None,
            Self::Boundary(boundary) => Some(*boundary),
            Self::Unverified { real } => *real,
        }
    }
}

/// The Private Payment Lists from before a provider loss (Paykit spec 6, A list from before a
/// provider loss): whoever brought a list's record to the new service, another own app may
/// have used the list, or read a newer one, at the lost service.
pub(crate) enum ListsBeforeLoss {
    /// The app knows of no loss.
    None,
    /// Every list: the app doesn't know the window of the newest loss it knows of.
    Every,
    /// Every list dated before the end of this loss's window.
    Before(LossBoundary),
}

impl ListsBeforeLoss {
    /// Whether `list` is one of them.
    pub(crate) fn contains(&self, list: &StoredMessage) -> bool {
        match self {
            Self::None => false,
            Self::Every => true,
            Self::Before(loss) => loss.uncertain(Some(list)),
        }
    }
}

/// Why a statement about `loss` doesn't count against `state`, the loss/continuity state that
/// decides the doubt now, or `None` when it counts (Paykit spec 7.3): another loss decides;
/// the loss is followed but its step hasn't run, which the step clears; continuity or the
/// loss boundary is unverified (non-retryable); or no loss is followed, which leaves nothing
/// to state.
fn statement_refused(state: LossState, loss: &LossBoundary) -> Option<Refusal> {
    match state {
        LossState::Decisive(Decisive {
            boundary,
            statements_count: true,
        }) if boundary == *loss => None,
        LossState::Decisive(Decisive { boundary, .. }) if boundary != *loss => {
            Some(Refusal::LossChanged {
                decisive: Some(boundary),
            })
        }
        LossState::Decisive(_) => Some(Refusal::NotNow(crate::NotNowReason::ReadAgain(
            "Paykit spec 7.3: the provider loss followed has no window measured yet, so nothing \
             is in doubt after it",
        ))),
        LossState::Unverified {
            chain_gap: true, ..
        } => Some(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
            "Paykit spec 6: chain continuity is unverified; finish reconciliation before \
             confirming payments before a provider loss",
        ))),
        LossState::Unverified {
            chain_gap: false, ..
        } => Some(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
            "Paykit spec 7.3: the provider loss boundary is unavailable, so no statement about \
             it can be recorded",
        ))),
        LossState::None => Some(Refusal::Usage(
            "Paykit spec 7.3: no provider loss is kept, so nothing is in doubt after one".into(),
        )),
    }
}

/// Continuity snapshot of the Dispatch client's in-memory state, mirrored onto
/// [`crate::PaykitProtocol`] so receive-step intake can check history continuity
/// (Paykit spec 6, "Continuous history" and "Missing history").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Continuity {
    /// `identity.json`'s `recovery_from`, if any.
    pub(crate) recovery_from: Option<u64>,
    /// The version of the block floor's current write when the client refused it as a lower
    /// floor, as the app last kept its view of the floor (`Paykit::keep_floor_view`; Paykit
    /// wire 5.6, Seen floor and permanence). The step can't read the client's refused writes;
    /// a write refused since doesn't match the version, so the step takes it as a write that
    /// needs rewriting, which holds a request rather than letting one through.
    pub(crate) floor_refused_lower: Option<pubky_dispatch_core::ops::RecordVersion>,
    /// The generation the app saw its highest floor in, as it last kept its view of the
    /// floor (`FloorKept::seen_in`), `None` where it can't tell: with a loss since that
    /// generation, a lower floor is no regression to name (Paykit wire 5.6, Seen floor and
    /// permanence).
    pub(crate) floor_seen_in: Option<u64>,
    /// The outcome of the newest regression check of the floor's own record the client asked
    /// for in this read ([`FloorVerdict`]): set by that check, inside the client's read, so a
    /// step later in the same read knows what the client has just judged. Each read starts
    /// with none.
    pub(crate) floor_verdict: Option<FloorVerdict>,
    /// The bound the hold of the `missed` items has (`mh`, `crate::hold`), 0 without one: a
    /// later item never lowers it (Paykit spec 7.2, What a `missed` item loses), and the step
    /// that passes the item can't read what the app keeps.
    pub(crate) missed_bound_ms: u64,
}

/// The outcome of a regression check of the block floor (Paykit wire 5.6, Seen floor and
/// permanence), with the write it judged as the check can name it: the mark it was judged
/// against and the version it builds on. The check is given no version of the write itself;
/// a write builds on the version before it, so one built on the version the app holds is the
/// first write after it, and a later write over a write refused builds on that one instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FloorVerdict {
    /// The floor of the mark the write was judged against.
    pub(crate) over: u64,
    /// The version the write builds on: the `expected_version` its operation signed.
    pub(crate) built_on: pubky_dispatch_core::ops::RecordVersion,
    /// Whether the check refused it as a lower floor ([`crate::protocol::LOWER_FLOOR`]).
    pub(crate) refused_lower: bool,
}

/// What the history at an absent `paykit.payment_lists` key says for a list that arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListHistory {
    /// It is continuous for the list, whose record was never written.
    Continuous,
    /// The app can't tell yet whether the record was moved. Each receive asks again
    /// ([`Paykit::continuous_history_for_list`]).
    Untold,
    /// It isn't continuous (Paykit spec 6, "Missing history").
    Missing,
}

/// What the history at an absent `paykit.payment_lists` key says for `list`
/// inside a receive step (Paykit spec 6, "Continuous history" and "Missing history";
/// Paykit spec 7.3).
///
/// To be continuous it requires no unverified chain gap (read directly from `cx` so mid-receive
/// transitions such as a provider move's chain gap take effect in the same `App::receive`),
/// complete listing, and either no provider loss or a known `LossBoundary` covering the
/// recorded loss and `identity.json`'s `recovery_from` whose residual window
/// (`accepted_at >= uncertain_until_ms` and `created_at >= uncertain_until_ms + CLOCK_TOLERANCE_MS`)
/// `list` is past; and that no newer list can have been moved with the record
/// ([`crate::history::step_absent`]; Paykit spec 6.1, "Not here"). Note: a clean backup
/// restore without a chain gap or provider loss still has continuous history (`Paykit spec 6,
/// "First creation"`), so we check `cx.chain_gap()` rather than `cx.reconcile_mode()`. An alarm
/// needs no check: the client runs no step while one stands, and the read that ends one goes on
/// with the feed (Dispatch spec 10.1, "What ends an alarm").
pub(crate) fn history_for_list_in_cx(
    cx: &ReceiveContext<'_>,
    continuity: Continuity,
    list: &StoredMessage,
) -> std::result::Result<ListHistory, crate::receive::Fail> {
    let target = crate::records::list_target(&list.sender(), &list.message().from.app_id);
    let held = cx.record(&target)?;
    let created_at = list.message().created_at_ms;
    let recovery_from = continuity.recovery_from;
    let absent =
        crate::history::step_absent(cx, &target, held.as_ref(), created_at, recovery_from, None)?;
    let told = match absent {
        Absent::Untold => ListHistory::Untold,
        absent if absent.outdates_a_list() => return Ok(ListHistory::Missing),
        _ => ListHistory::Continuous,
    };
    if cx.chain_gap() {
        return Ok(ListHistory::Missing);
    }
    let kept = state::cx_get::<LossBoundary>(cx, key::LOSS_BOUNDARY)?;
    let recorded = state::cx_get::<u64>(cx, key::LOSS_RECORDED)?;
    let has_loss = recovery_from.is_some() || recorded.is_some() || kept.is_some();
    if !has_loss {
        return Ok(told);
    }
    let Some(boundary) = kept else {
        return Ok(ListHistory::Missing);
    };
    if recorded.is_some_and(|gen| gen > boundary.generation)
        || recovery_from.is_some_and(|from| boundary.generation <= from)
        || boundary.uncertain(Some(list))
    {
        return Ok(ListHistory::Missing);
    }
    Ok(told)
}

/// Whether what is dated `date_ms` is from before the end of the residual window of the newest
/// provider loss, the clock tolerance included ([`LossBoundary::occurrence_uncertain`]; Paykit
/// spec 6, "Continuous history", and 7.3). `known` is the newest whose window the app knows, and
/// `start` the first generation after every loss it knows of ([`first_generation_after`]): with a
/// loss whose window it doesn't know, every date is. An unproved stretch of the chain is no loss.
fn before_a_loss(known: Option<&LossBoundary>, start: Option<u64>, date_ms: u64) -> bool {
    start.is_some_and(|start| {
        known
            .filter(|loss| loss.generation >= start)
            .is_none_or(|loss| loss.occurrence_uncertain(Some(date_ms)))
    })
}

/// [`Paykit::dated_before_a_loss`] in the receive step, with `identity.json`'s `recovery_from`.
pub(crate) fn step_dated_before_a_loss(
    cx: &ReceiveContext<'_>,
    recovery_from: Option<u64>,
    date_ms: u64,
) -> std::result::Result<bool, crate::receive::Fail> {
    let kept = state::cx_get::<LossBoundary>(cx, key::LOSS_BOUNDARY)?;
    let recorded = state::cx_get::<u64>(cx, key::LOSS_RECORDED)?;
    let known = kept.as_ref().map(|loss| loss.generation);
    let start = first_generation_after(known.max(recorded), recovery_from);
    Ok(before_a_loss(kept.as_ref(), start, date_ms))
}

/// The first generation after the newest of the provider loss that began the generation
/// `recorded` and the one that lost the generation `lost` (`recovery_from`).
fn first_generation_after(recorded: Option<u64>, lost: Option<u64>) -> Option<u64> {
    recorded.max(lost.map(|lost| lost.saturating_add(1)))
}

/// Whether a `private_payment_list_request` waits, queued, for the end of a provider loss this
/// app knows of (Paykit spec 8.4, "No usable list"): the list that answered it now would be
/// from before the loss too ([`ListsBeforeLoss`]), and a payee sends only one on the payer's
/// word. It waits too while the app doesn't know the loss's window. Only a service time the app
/// verified ends the wait: one aged by the device clock is early if that clock jumps ahead.
pub(crate) fn list_request_waits(delivery: &DeliveryView<'_>) -> Result<bool> {
    let recorded = state::delivery_get::<u64>(delivery, key::LOSS_RECORDED)?;
    let Some(start) = first_generation_after(recorded, delivery.recovery_from()) else {
        return Ok(false);
    };
    let from_ms = state::delivery_get::<LossBoundary>(delivery, key::LOSS_BOUNDARY)?
        .filter(|loss| loss.generation >= start)
        .and_then(|loss| loss.lists_asked_from_ms());
    let verified_ms = state::delivery_get::<u64>(delivery, key::SERVICE_TIME)?;
    Ok(from_ms.is_none_or(|from_ms| verified_ms.is_none_or(|at_ms| at_ms < from_ms)))
}

impl Paykit {
    /// Whether an unproved stretch of the chain currently leaves history continuity
    /// unverified (Paykit spec 6, "Continuous history"; Dispatch spec 8.3). Read directly
    /// from the Dispatch client's durable chain-gap state, which clears when reconciliation
    /// finishes ([`Paykit::finish_reconcile`]).
    pub(crate) fn chain_gap(&self) -> bool {
        self.app.chain_gap()
    }

    /// The real kept or followed provider loss boundary, without substituting a synthetic
    /// placeholder for unverified continuity or uncovered recovery state.
    pub(crate) async fn real_decisive_loss(&self) -> Result<Option<Decisive>> {
        let kept = self.local_get::<LossBoundary>(key::LOSS_BOUNDARY).await?;
        let following = self
            .app
            .recovery_info()
            .await?
            .map(|info| LossBoundary::of(&info.loss));
        Ok(match (kept, following) {
            // The one window the app keeps never moves earlier (Paykit spec 7.3).
            (Some(kept), Some(following)) if following.generation > kept.generation => {
                Some(Decisive {
                    boundary: following.over(Some(&kept)),
                    statements_count: false,
                })
            }
            (Some(kept), _) => Some(Decisive {
                boundary: kept,
                statements_count: true,
            }),
            (None, Some(following)) => Some(Decisive {
                boundary: following,
                statements_count: false,
            }),
            (None, None) => None,
        })
    }

    /// The loss / continuity state governing holds, doubts, and statements.
    pub(crate) async fn loss_state(&self) -> Result<LossState> {
        let real = self.real_decisive_loss().await?;
        let recovery_from = self.app.own_identity().body().recovery_from;
        let uncovered_identity = recovery_from
            .is_some_and(|from| real.as_ref().is_none_or(|d| d.boundary.generation <= from));
        // The recorded loss is read by itself: one no kept or followed boundary covers
        // leaves history unverified, whatever else the app holds (Paykit spec 6, 7.3).
        let recorded = self.local_get::<u64>(key::LOSS_RECORDED).await?;
        let uncovered_recorded =
            recorded.is_some_and(|gen| real.as_ref().is_none_or(|d| d.boundary.generation < gen));
        let chain_gap = self.chain_gap();
        if uncovered_identity || uncovered_recorded || chain_gap {
            return Ok(LossState::Unverified { real, chain_gap });
        }
        Ok(match real {
            Some(decisive) => LossState::Decisive(decisive),
            None => LossState::None,
        })
    }

    /// At an app added after the provider loss the newest own `identity.json` names, which
    /// keeps no loss covering it: keep, once, the boundary it takes from the service time of
    /// the first answer it verified ([`LossBoundary::added_after`]; Paykit spec 7.3), in its
    /// backup too. It never moves, and it is no loss bound for the block floor. Until it is
    /// kept, every obligation is in doubt ([`LossState::Unverified`]).
    ///
    /// # Errors
    ///
    /// A store failure, or a kept loss that doesn't read.
    pub(crate) async fn keep_added_app_loss(&mut self) -> Result<()> {
        let Some(lost) = self.app.own_identity().body().recovery_from else {
            return Ok(());
        };
        self.keep_measured_loss().await?;
        let Some(first_ms) = self.service_time() else {
            return Ok(());
        };
        let covered = self
            .real_decisive_loss()
            .await?
            .is_some_and(|loss| loss.boundary.generation > lost);
        if covered {
            return Ok(());
        }
        let generation = self.app.service_cursor().generation;
        if generation <= lost {
            return Ok(());
        }
        let kept = self.local_get::<LossBoundary>(key::LOSS_BOUNDARY).await?;
        let recorded = self.local_get::<u64>(key::LOSS_RECORDED).await?;
        let added = LossBoundary::added_after(generation, first_ms).over(kept.as_ref());
        let mut writes = writes_over(kept, recorded, added)?;
        // An app that followed an earlier loss keeps a bound: the wider window raises it in
        // the same commit ([`raised_bound`]). One that followed none keeps no bound.
        if !writes.is_empty() {
            if let Some(after) = raised_bound(self.floor_kept().await?, &added) {
                writes.push(after.write()?);
            }
        }
        self.app
            .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
            .await?;
        Ok(())
    }

    /// Keep the window of the loss the client follows as soon as its registration has
    /// measured it, before the protocol's loss step runs (Paykit spec 7.3: the window an
    /// app knows is kept, in its backup too). The client's backup leaves out a recovery
    /// before that step, so a backup or an in-place restore meanwhile would otherwise lose
    /// the window. Written as the loss step writes it ([`window_writes`]); the step then
    /// finds the same loss kept and keeps the user's statements about it.
    ///
    /// # Errors
    ///
    /// A store failure, or a kept loss that doesn't read.
    async fn keep_measured_loss(&mut self) -> Result<()> {
        let Some(info) = self.app.recovery_info().await? else {
            return Ok(());
        };
        // Before the registration the declaration isn't known, and nothing is measured.
        if info.loss.declared_at_ms == 0 {
            return Ok(());
        }
        let following = LossBoundary::of(&info.loss);
        let kept = self.local_get::<LossBoundary>(key::LOSS_BOUNDARY).await?;
        let floor = self.floor_kept().await?;
        // Kept already, the loss bound included: a window an in-place restore brought back
        // over one an added app kept may lack the bound, and one kept before the client gave
        // the declaration time lacks that time, which the bound needs.
        let bound_kept = floor.loss_bound_ms >= following.over(kept.as_ref()).bound_ms();
        if bound_kept
            && kept.is_some_and(|kept| {
                kept.generation > following.generation
                    || (kept.generation == following.generation
                        && kept.declared_at_ms > 0
                        && kept.uncertain_until_ms >= following.uncertain_until_ms)
            })
        {
            return Ok(());
        }
        let recorded = self.local_get::<u64>(key::LOSS_RECORDED).await?;
        let writes = window_writes(kept, recorded, floor, following)?;
        if !writes.is_empty() {
            self.app
                .protocol_commit(crate::protocol::BACKUP_NAME, &writes)
                .await?;
        }
        Ok(())
    }

    /// Whether the history at an absent `paykit.payment_lists` key is continuous for `list`
    /// (Paykit spec 6, "Continuous history" and "Missing history"; Paykit spec 7.3): no
    /// rollback/other alarm, no unverified chain gap, complete listing of the payer's side,
    /// and either no provider loss or `list`'s inbox acceptance is at or after
    /// `uncertain_until_ms` and its signed `created_at` is at or after `uncertain_until_ms`
    /// plus the clock tolerance; and that no newer list can have been moved with the record
    /// ([`Paykit::absent`]; Paykit spec 6.1, "Not here").
    pub(crate) async fn continuous_history_for_list(&self, list: &StoredMessage) -> Result<bool> {
        if self.app.alarm().is_some() || self.chain_gap() {
            return Ok(false);
        }
        if self.side_unlisted(crate::hold::RecordSide::Payer).await?
            || self.app.listing_owed().await?
        {
            return Ok(false);
        }
        let target = crate::records::list_target(&list.sender(), &list.message().from.app_id);
        let held = self
            .app
            .shared_record(&self.app.record_key(&target)?)
            .await?;
        let absent = self
            .absent(&target, held.as_ref(), list.message().created_at_ms, None)
            .await?;
        if absent.outdates_a_list() {
            return Ok(false);
        }
        match self.loss_state().await? {
            LossState::None => Ok(true),
            LossState::Unverified { .. } => Ok(false),
            LossState::Decisive(loss) => Ok(!loss.boundary.uncertain(Some(list))),
        }
    }

    /// Whether what is dated `date_ms` is from before the end of the residual window of the
    /// newest provider loss this app knows of ([`before_a_loss`]).
    pub(crate) async fn dated_before_a_loss(&self, date_ms: u64) -> Result<bool> {
        Ok(self.before_a_loss().await?(date_ms))
    }

    /// [`Paykit::dated_before_a_loss`] for any number of dates, by one read.
    pub(crate) async fn before_a_loss(&self) -> Result<impl Fn(u64) -> bool> {
        let known = self.settlement_loss().await?;
        let recorded = self.local_get::<u64>(key::LOSS_RECORDED).await?;
        let recorded = known.as_ref().map(|loss| loss.generation).max(recorded);
        let start = first_generation_after(recorded, self.app.own_identity().body().recovery_from);
        Ok(move |date_ms| before_a_loss(known.as_ref(), start, date_ms))
    }

    /// The newest declared loss known to this wallet or its current service.
    pub(crate) async fn settlement_loss(&self) -> Result<Option<LossBoundary>> {
        Ok(self.real_decisive_loss().await?.map(|loss| loss.boundary))
    }

    /// The Private Payment Lists from before the newest provider loss this app knows of. An
    /// unproved stretch of the chain alone makes none one of them: their records are the
    /// service's current ones. Every loss is named by the newest own `identity.json` or
    /// recorded, so an app that knows of none makes one read of its own store.
    pub(crate) async fn lists_before_loss(&self) -> Result<ListsBeforeLoss> {
        let recorded = self.local_get::<u64>(key::LOSS_RECORDED).await?;
        let lost = self.app.own_identity().body().recovery_from;
        let Some(start) = first_generation_after(recorded, lost) else {
            return Ok(ListsBeforeLoss::None);
        };
        Ok(match self.settlement_loss().await? {
            Some(loss) if loss.generation >= start => ListsBeforeLoss::Before(loss),
            _ => ListsBeforeLoss::Every,
        })
    }

    /// From which service time this app asks for lists after the newest provider loss it knows of
    /// ([`LossBoundary::lists_asked_from_ms`]): 0 without a loss, and `None` while its window is
    /// unknown.
    pub(crate) async fn lists_asked_from_ms(&self) -> Result<Option<u64>> {
        Ok(match self.lists_before_loss().await? {
            ListsBeforeLoss::None => Some(0),
            ListsBeforeLoss::Before(loss) => loss.lists_asked_from_ms(),
            ListsBeforeLoss::Every => None,
        })
    }

    /// Whether a provider loss or unverified continuity hold leaves `obligation`, of `request`
    /// or of its Billing Period named by `period`, in doubt (Paykit spec 7.3), its claim at
    /// the new service not SETTLED, which the caller judges first: the loss that decides now,
    /// when it makes the obligation uncertain ([`LossBoundary::uncertain`]) and the user
    /// hasn't stated a one-time request wasn't paid before it, or confirmed the subscription
    /// after it, which counts for its later periods only ([`LossBoundary::before_period`]).
    /// `request` is `None` for one the app holds no copy of, which it can't place.
    ///
    /// The statement about a one-time request counts only for `by` the user: an automatic
    /// payment, and a resume's repeat, the repeat of an attempt the user started included, are
    /// judged without it (Paykit spec 7.3, Consent to one attempt). The confirmation of a
    /// subscription counts for them too (Paykit spec 7.3, Going on with a subscription).
    pub(crate) async fn loss_doubt(
        &self,
        obligation: &[u8; 32],
        request: Option<&StoredMessage>,
        period: Option<PeriodRef>,
        by: pubky_dispatch_client::app::Initiator,
    ) -> Result<LossDoubt> {
        match self.loss_state().await? {
            LossState::None => Ok(LossDoubt::None),
            LossState::Unverified { real, .. } => Ok(LossDoubt::Unverified {
                real: real.map(|d| d.boundary),
            }),
            LossState::Decisive(loss) => {
                if !loss.boundary.uncertain(request) {
                    return Ok(LossDoubt::None);
                }
                let answer = match period {
                    None => (by == pubky_dispatch_client::app::Initiator::User)
                        .then(|| key::not_paid_before_loss(obligation)),
                    Some(period) => request
                        .filter(|_| loss.boundary.before_period(&period))
                        .map(|request| self.subscription_key(&request.sender(), &request.hash())),
                };
                if let Some(answer) = answer.filter(|_| loss.statements_count) {
                    if self.local_get::<bool>(&answer).await?.is_some() {
                        return Ok(LossDoubt::None);
                    }
                }
                Ok(LossDoubt::Boundary(loss.boundary))
            }
        }
    }

    /// Whether a provider loss leaves `obligation` in doubt for the user
    /// ([`Paykit::loss_doubt`]): the request's status, which shows what the user may pay.
    pub(crate) async fn in_doubt_after_loss(
        &self,
        obligation: &[u8; 32],
        request: Option<&StoredMessage>,
        period: Option<PeriodRef>,
    ) -> Result<bool> {
        Ok(self
            .loss_doubt(
                obligation,
                request,
                period,
                pubky_dispatch_client::app::Initiator::User,
            )
            .await?
            .is_doubtful())
    }

    /// Whether a provider loss holds a journaled automatic payment of a Billing Period: the
    /// signed subscription is checked again before its exact period is reserved or handed
    /// off (Paykit spec 7.3, 8.2).
    pub(crate) async fn period_recovery_held(&self, entry: &JournalEntry) -> Result<bool> {
        let Some(period) = entry.period()? else {
            return Ok(false);
        };
        if matches!(self.loss_state().await?, LossState::None) {
            return Ok(false);
        }
        let request = entry.request.as_ref().ok_or_else(PaykitError::corrupt)?;
        let stored = request.stored(&self.identity())?;
        let paykit_lib::Body::PaymentRequest(body) = stored.body() else {
            return Err(PaykitError::corrupt());
        };
        if stored.sender() != entry.payee
            || entry.request_hash()? != Some(stored.hash())
            || body.named_period(&period).is_err()
            || self.obligation(&entry.payee, &stored.hash(), period.start_secs())
                != entry.obligation
        {
            return Err(PaykitError::corrupt());
        }
        Ok(self
            .loss_doubt(
                &entry.obligation,
                Some(&stored),
                Some(period),
                pubky_dispatch_client::app::Initiator::Automatic,
            )
            .await?
            .is_doubtful())
    }

    /// The write that keeps the user's confirmation of the subscription `entry` pays a period
    /// of (Paykit spec 7.3, Going on with a subscription), for the batch of an attempt the
    /// user made over a provider loss's doubt: applied with it, so an attempt never applied
    /// confirms nothing. It counts for the loss kept, and the next one kept drops it with the
    /// other statements ([`writes_over`]).
    pub(crate) fn subscription_confirmed(&self, entry: &JournalEntry) -> Result<LocalWrite> {
        let request = entry.request_hash()?.ok_or_else(PaykitError::corrupt)?;
        state::local_put(&self.subscription_key(&entry.payee, &request), &true)
    }

    /// Where the confirmation of the subscription `payee` requested in `request_hash` is kept.
    /// No statement of the user's is ([`Paykit::confirm_not_paid_before_loss`]), whatever
    /// obligation it names: a Billing Period that starts at the Unix epoch has the obligation
    /// the key is named by.
    fn subscription_key(&self, payee: &[u8; 32], request_hash: &[u8; 32]) -> String {
        key::subscription_confirmed(&self.obligation(payee, request_hash, 0))
    }

    /// Whether `entry`'s handoff was made before a provider loss the app follows or followed:
    /// its attempt written at a generation before the one the loss recovered at, or one whose
    /// proof the entry doesn't hold or that doesn't read. A resume never repeats it
    /// (Paykit spec 7.3).
    pub(crate) async fn handed_off_before_loss(&self, entry: &JournalEntry) -> Result<bool> {
        let loss = match self.loss_state().await? {
            LossState::None => return Ok(false),
            LossState::Unverified { .. } => return Ok(true),
            LossState::Decisive(loss) => loss,
        };
        let generation = entry
            .attempt_proof
            .as_ref()
            .and_then(|signed| TransitionProof::peek(signed).ok())
            .map(|proof| proof.envelope().generation);
        Ok(generation.is_none_or(|generation| generation < loss.boundary.generation))
    }

    /// Refuses the user's resolution of `entry`, a handoff of this installation no claim shows,
    /// while another own app may still bring its claim to the service after a provider loss
    /// (Paykit spec 7.3; Dispatch spec 12.6): the claim shows how it ended, or takes the
    /// resolution. The residual window is over only at a loss the app keeps, which it does once
    /// it brought what it holds itself. A payment made offline and never recorded has no claim.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotNow`] for an attempt from before a provider loss, until the loss's window
    /// is over or while the app's history isn't verified.
    pub(crate) async fn refuse_while_claim_may_come(&self, entry: &JournalEntry) -> Result<()> {
        if entry.awaits_first_recording() || !self.handed_off_before_loss(entry).await? {
            return Ok(());
        }
        match self.loss_state().await? {
            LossState::Decisive(Decisive {
                boundary,
                statements_count: true,
            }) if boundary.window_over(self.service_time()) => Ok(()),
            _ => Err(Refusal::NotNow(crate::NotNowReason::ReadAgain(CLAIM_MAY_COME)).into()),
        }
    }

    /// Record the user's statement about a one-time obligation before `loss`, the provider loss its
    /// doubt named when the user was shown it (Paykit spec 7.3): its doubt after the loss
    /// ends, for it alone, so a payment of it by hand goes as any other, the claim's own doubt
    /// still counting. It lifts no automatic payment and no repeat of one: those are judged
    /// without it. The host asks only after showing the user that another own app may
    /// have paid it at the old service: the obligation is the one a
    /// [`crate::Refusal::MayBePaid`] showed with [`crate::PaymentDoubt::before_loss`]. A
    /// payment the user makes over that doubt instead
    /// ([`crate::PayOptions::with_may_be_paid_confirmed`]) states nothing: one that fails
    /// leaves the obligation in doubt. The statement holds for the loss it was given after;
    /// a newer loss puts the obligation in doubt again. Without a loss kept, it is refused
    /// and nothing is written: no loss followed leaves nothing in doubt, and a statement given
    /// before the loss's window is kept, at the client's registration, would be dropped when
    /// it is, the loss being newer than any kept. The statement is of `loss` alone: an answer
    /// that comes once another loss decides, a newer one kept or one followed before its
    /// window is kept, is refused
    /// and writes nothing, so it never ends the doubt of a loss the user wasn't shown.
    /// It counts for no Billing Period: the user pays one over the doubt instead, which
    /// confirms the subscription's later ones.
    ///
    /// # Errors
    ///
    /// [`crate::Refusal::LossChanged`] when `loss` isn't the loss that decides the doubt now,
    /// with the one that does; [`crate::Refusal::Usage`] while the app follows no provider
    /// loss, so nothing is in doubt after one; [`crate::Refusal::NotNow`] while the one
    /// followed, `loss`, has no window kept yet; [`crate::Refusal::HeldForUser`] while chain
    /// continuity or the provider loss boundary is unverified.
    /// A store failure.
    pub async fn confirm_not_paid_before_loss(
        &mut self,
        obligation: &[u8; 32],
        loss: &LossBoundary,
        _confirmed: UserConfirmed,
    ) -> Result<()> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.refresh_own()?;
        if let Some(refusal) = statement_refused(self.loss_state().await?, loss) {
            return Err(refusal.into());
        }
        self.local_put(&key::not_paid_before_loss(obligation), &true)
            .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testkit::{object, Party, NOW};

    const DECLARED: u64 = NOW + 1_000_000;
    const UNTIL: u64 = DECLARED + 70_000;

    #[test]
    fn test_loss_history_starts_after_the_newest_loss_covered_or_not() {
        assert_eq!(first_generation_after(None, None), None);
        // One recorded only, and one only the own `identity.json` names.
        assert_eq!(first_generation_after(Some(5), Some(2)), Some(5));
        assert_eq!(first_generation_after(Some(3), Some(4)), Some(5));
        assert_eq!(first_generation_after(None, Some(1)), Some(2));
    }

    #[test]
    fn test_loss_dates_before_it_until_its_window_ends() {
        // The dates are signed by a clock that may be off by the tolerance.
        const PAST: u64 = UNTIL + CLOCK_TOLERANCE_MS;
        let loss = boundary();
        let started = Some(loss.generation);
        for (known, start, date, before) in [
            // No loss, also while a stretch of the chain is unproved.
            (None, None, 0, false),
            (Some(&loss), started, 0, true),
            (Some(&loss), started, PAST - 1, true),
            (Some(&loss), started, PAST, false),
            // One whose window isn't known: any date may be from before it.
            (None, started, PAST, true),
            (Some(&loss), Some(loss.generation + 1), PAST, true),
        ] {
            assert_eq!(
                before_a_loss(known, start, date),
                before,
                "{start:?} {date}"
            );
        }
        let undated = LossBoundary {
            declared_at_ms: 0,
            ..loss
        };
        assert!(before_a_loss(Some(&undated), started, PAST));
    }

    #[test]
    fn test_loss_restored_window_never_moves_earlier() {
        let first = boundary();
        let second = LossBoundary {
            generation: 3,
            declared_at_ms: DECLARED + 5_000,
            uncertain_until_ms: UNTIL + 5_000,
        };
        let longer = LossBoundary {
            uncertain_until_ms: UNTIL + 9_000,
            ..first
        };
        // The installation's newer loss stands over an older backup's, and the reverse.
        assert_eq!(restored_loss(Some(second), Some(first)), Some(second));
        assert_eq!(restored_loss(Some(first), Some(second)), Some(second));
        // The same loss keeps the later window, whichever holds it.
        assert_eq!(restored_loss(Some(longer), Some(first)), Some(longer));
        assert_eq!(restored_loss(Some(first), Some(longer)), Some(longer));
        // An older loss's longer window still raises a newer one's.
        let raised = restored_loss(
            Some(LossBoundary {
                uncertain_until_ms: UNTIL + 99_000,
                ..first
            }),
            Some(second),
        )
        .unwrap();
        assert_eq!(
            (raised.generation, raised.uncertain_until_ms),
            (3, UNTIL + 99_000)
        );
        assert_eq!(restored_loss(None, Some(first)), Some(first));
        assert_eq!(restored_loss(Some(first), None), Some(first));
        assert_eq!(restored_loss(None, None), None);
    }

    fn boundary() -> LossBoundary {
        LossBoundary {
            generation: 2,
            declared_at_ms: DECLARED,
            uncertain_until_ms: UNTIL,
        }
    }

    #[test]
    fn test_loss_before_period_takes_only_a_period_started_after_a_known_window() {
        let starting = |starts_at| PeriodRef {
            starts_at,
            ends_at: starts_at + 1_000,
        };
        assert!(boundary().before_period(&starting(UNTIL)));
        assert!(!boundary().before_period(&starting(UNTIL - 1)));
        assert!(!boundary().before_period(&starting(DECLARED)));
        // No window decides while the declaration time isn't known.
        let undated = LossBoundary {
            declared_at_ms: 0,
            uncertain_until_ms: 0,
            ..boundary()
        };
        assert!(!undated.before_period(&starting(UNTIL)));
    }

    /// A request from bob to alice, signed as created at `created_at_ms` and stored as
    /// accepted at `accepted_at`.
    fn request(created_at_ms: u64, accepted_at: Option<u64>) -> StoredMessage {
        let alice = Party::new(
            "alice",
            "wallet",
            &["paykit_pay", "paykit_contacts", "paykit_settlements"],
        );
        let bob = Party::new(
            "bob",
            "shop",
            &["paykit_request", "paykit_contacts", "paykit_settlements"],
        );
        let body = object(json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": "order-1",
            "proposal_expires_at": null
        }));
        bob.message_accepted(
            &alice,
            "paykit.payment_request",
            body,
            created_at_ms,
            accepted_at,
        )
    }

    #[test]
    fn test_loss_bound_of_takes_every_window_kept() {
        let window = |declared_at_ms, uncertain_until_ms| LossBoundary {
            generation: 2,
            declared_at_ms,
            uncertain_until_ms,
        };
        let with_bound = |bound| crate::floor::FloorKept {
            loss_bound_ms: Some(bound),
            ..Default::default()
        };
        let wide = window(1_000, 10_000_000);
        let wide_bound = wide.bound_ms().unwrap();
        // A bound kept below the window kept rises to the window's.
        assert_eq!(
            loss_bound_of(&with_bound(5), Some(&wide), None),
            Some(wide_bound)
        );
        // One above it stays.
        assert_eq!(
            loss_bound_of(&with_bound(wide_bound + 1), Some(&wide), None),
            Some(wide_bound + 1)
        );
        // The loss followed counts too.
        assert_eq!(
            loss_bound_of(&crate::floor::FloorKept::default(), None, Some(&wide)),
            Some(wide_bound)
        );
        // An app that followed no loss keeps none, whatever window it keeps.
        assert_eq!(
            loss_bound_of(&crate::floor::FloorKept::default(), Some(&wide), None),
            None
        );
        // An unknown declaration holds.
        assert_eq!(
            loss_bound_of(&with_bound(5), Some(&window(0, 10)), None),
            Some(crate::floor::BOUND_UNKNOWN)
        );
    }

    #[test]
    fn test_loss_raised_bound_only_at_an_app_that_keeps_one() {
        let wide = LossBoundary {
            generation: 2,
            declared_at_ms: 1_000,
            uncertain_until_ms: 10_000_000,
        };
        let kept = crate::floor::FloorKept {
            loss_bound_ms: Some(5),
            ..Default::default()
        };
        assert_eq!(
            raised_bound(kept, &wide).and_then(|after| after.loss_bound_ms),
            wide.bound_ms()
        );
        assert_eq!(
            raised_bound(crate::floor::FloorKept::default(), &wide),
            None
        );
        let above = crate::floor::FloorKept {
            loss_bound_ms: wide.bound_ms(),
            ..Default::default()
        };
        assert_eq!(raised_bound(above, &wide), None);
    }

    #[test]
    fn test_loss_uncertain_request_held_or_created_before() {
        let loss = boundary();
        // Held in local state: accepted before the end of the residual window.
        assert!(loss.uncertain(Some(&request(UNTIL, Some(UNTIL - 1)))));
        // Created before the declaration, accepted after the residual window.
        assert!(loss.uncertain(Some(&request(DECLARED - 1, Some(UNTIL + 5)))));
        // Created and accepted after: not uncertain.
        let created = UNTIL + CLOCK_TOLERANCE_MS;
        assert!(!loss.uncertain(Some(&request(created, Some(UNTIL)))));
    }

    #[test]
    fn test_loss_uncertain_request_created_inside_the_residual_window() {
        let loss = boundary();
        // Created after the declaration plus the clock tolerance, but while the old service
        // could still take an attempt, and accepted only after the residual window.
        let created = DECLARED + CLOCK_TOLERANCE_MS;
        assert!(loss.uncertain(Some(&request(created, Some(UNTIL + 5)))));
        let created = UNTIL + CLOCK_TOLERANCE_MS - 1;
        assert!(loss.uncertain(Some(&request(created, Some(UNTIL + 5)))));
        // From the end of the residual window plus the clock tolerance on: not uncertain.
        let created = UNTIL + CLOCK_TOLERANCE_MS;
        assert!(!loss.uncertain(Some(&request(created, Some(UNTIL + 5)))));
    }

    #[test]
    fn test_loss_uncertain_what_can_not_be_placed() {
        let loss = boundary();
        let after = UNTIL + CLOCK_TOLERANCE_MS + 1;
        assert!(loss.uncertain(None));
        assert!(loss.uncertain(Some(&request(after, None))));
        let unknown = LossBoundary {
            declared_at_ms: 0,
            ..loss
        };
        assert!(unknown.uncertain(Some(&request(after, Some(UNTIL + 1)))));
    }

    /// The boundary of a loss recovered at `generation`.
    fn at(generation: u64) -> LossBoundary {
        LossBoundary {
            generation,
            ..boundary()
        }
    }

    fn put(boundary: LossBoundary) -> LocalWrite {
        state::local_put(key::LOSS_BOUNDARY, &boundary).unwrap()
    }

    fn recorded(boundary: LossBoundary) -> LocalWrite {
        state::local_put(key::LOSS_RECORDED, &boundary.generation).unwrap()
    }

    fn statements_dropped() -> LocalWrite {
        LocalWrite::DeletePrefix {
            prefix: key::NOT_PAID_BEFORE_LOSS.as_bytes().to_vec(),
        }
    }

    #[test]
    fn test_loss_statement_counts_for_the_kept_loss() {
        let kept = Decisive {
            boundary: at(2),
            statements_count: true,
        };
        assert_eq!(statement_refused(LossState::Decisive(kept), &at(2)), None);
        let other = Decisive {
            boundary: at(3),
            statements_count: true,
        };
        assert_eq!(
            statement_refused(LossState::Decisive(other), &at(2)),
            Some(Refusal::LossChanged {
                decisive: Some(at(3))
            })
        );
    }

    #[test]
    fn test_loss_statement_waits_for_the_followed_loss_step() {
        let followed = Decisive {
            boundary: at(2),
            statements_count: false,
        };
        assert!(matches!(
            statement_refused(LossState::Decisive(followed), &at(2)),
            Some(Refusal::NotNow(crate::NotNowReason::ReadAgain(_)))
        ));
    }

    #[test]
    fn test_loss_statement_without_a_loss_is_a_usage_error() {
        assert!(matches!(
            statement_refused(LossState::None, &at(2)),
            Some(Refusal::Usage(_))
        ));
    }

    #[test]
    fn test_loss_statement_under_unverified_continuity_is_non_retryable() {
        assert!(matches!(
            statement_refused(
                LossState::Unverified {
                    real: None,
                    chain_gap: true,
                },
                &at(2),
            ),
            Some(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
                _
            )))
        ));
        assert!(matches!(
            statement_refused(
                LossState::Unverified {
                    real: Some(Decisive {
                        boundary: at(2),
                        statements_count: true,
                    }),
                    chain_gap: true,
                },
                &at(2),
            ),
            Some(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
                _
            )))
        ));
        assert!(matches!(
            statement_refused(
                LossState::Unverified {
                    real: None,
                    chain_gap: false,
                },
                &at(2),
            ),
            Some(Refusal::HeldForUser(crate::HeldForUserReason::Unresolved(
                _
            )))
        ));
    }

    #[test]
    fn test_loss_writes_newer_loss_drops_the_statements() {
        let newer = LossBoundary {
            declared_at_ms: UNTIL + 1,
            uncertain_until_ms: UNTIL + 70_000,
            ..at(3)
        };
        assert_eq!(
            writes_over(Some(at(2)), None, newer).unwrap(),
            vec![put(newer), recorded(newer), statements_dropped()]
        );
        // The first loss the app keeps drops any statement as well.
        assert_eq!(
            writes_over(None, None, at(2)).unwrap(),
            vec![put(at(2)), recorded(at(2)), statements_dropped()]
        );
    }

    #[test]
    fn test_loss_writes_same_loss_keeps_the_statements() {
        let again = LossBoundary {
            uncertain_until_ms: UNTIL + 1,
            ..at(2)
        };
        assert_eq!(
            writes_over(Some(at(2)), None, again).unwrap(),
            vec![put(again), recorded(again)]
        );
    }

    #[test]
    fn test_loss_writes_older_loss_writes_nothing() {
        assert!(writes_over(Some(at(3)), None, at(2)).unwrap().is_empty());
    }

    #[test]
    fn test_loss_writes_judge_the_recorded_loss_by_itself() {
        // Paykit spec 6, 7.3: a recorded loss newer than the one followed writes nothing,
        // with no boundary kept too.
        assert!(writes_over(None, Some(3), at(2)).unwrap().is_empty());
        assert!(writes_over(Some(at(2)), Some(3), at(2)).unwrap().is_empty());
        // The statements are about the boundary kept: with none kept, or an older one kept
        // under a newer recorded loss, they go.
        assert_eq!(
            writes_over(None, Some(2), at(2)).unwrap(),
            vec![put(at(2)), recorded(at(2)), statements_dropped()]
        );
        assert_eq!(
            writes_over(Some(at(2)), Some(3), at(3)).unwrap(),
            vec![put(at(3)), recorded(at(3)), statements_dropped()]
        );
        assert_eq!(
            writes_over(None, Some(1), at(2)).unwrap(),
            vec![put(at(2)), recorded(at(2)), statements_dropped()]
        );
    }

    #[test]
    fn test_loss_bound_is_the_later_window_end_plus_the_tolerance() {
        // Paykit wire 5.6, Rewriting the floor: a window kept from another loss, wider than
        // this one's own, gives its end plus one tolerance.
        let loss = LossBoundary {
            generation: 2,
            declared_at_ms: UNTIL,
            uncertain_until_ms: UNTIL + 10 * CLOCK_TOLERANCE_MS,
        };
        assert_eq!(loss.bound_ms(), Some(UNTIL + 11 * CLOCK_TOLERANCE_MS));
    }

    /// The boundary of a loss declared at `declared` seconds whose window ends at `until`
    /// seconds, as the client tells of it, with a tolerance of 300 seconds.
    fn in_seconds(declared: u64, until: u64) -> LossBoundary {
        assert_eq!(CLOCK_TOLERANCE_MS, 300_000);
        LossBoundary::of(&ProviderLoss {
            lost_generation: 1,
            generation: 2,
            declared_at_ms: declared * 1_000,
            unverified: 0,
            accepted_from_ms: 0,
            uncertain_until_ms: until * 1_000,
        })
    }

    #[test]
    fn test_loss_bound_covers_a_floor_raised_within_the_loss_window() {
        // Dispatch spec 12.6, Residual risk: the window is 35 minutes from the declaration,
        // with both services' clocks in it; Paykit wire 5.6, Rewriting the floor: the bound is
        // its end plus one tolerance. Declared at 9710, the window ends at 11810, the bound is
        // 12110, above a floor of 10580 raised at the lost service. Declared at 9460, the
        // bound is 11860, so a request dated 11070 stays before the rewritten floor.
        for (declared, window, bound, before) in [
            (9_710, 11_810, 12_110_000, 10_580_000),
            (9_460, 11_560, 11_860_000, 11_070_000),
        ] {
            let loss = in_seconds(declared, window);
            assert_eq!(loss.uncertain_until_ms, window * 1_000);
            assert_eq!(
                loss.uncertain_until_ms,
                loss.declared_at_ms + LOSS_WINDOW_MS
            );
            assert_eq!(loss.bound_ms(), Some(bound));
            assert!(before < bound);
        }
        // A window told shorter than that never shortens the one kept.
        assert_eq!(in_seconds(9_710, 10_070), in_seconds(9_710, 11_810));
    }

    #[test]
    fn test_loss_bound_unknown_without_a_declaration_time_or_on_overflow() {
        // Paykit wire 5.6, Rewriting the floor: no moving time stands in for the declaration;
        // the bound is unknown, and the floor needs rewriting until it is known.
        let undeclared = LossBoundary {
            generation: 2,
            declared_at_ms: 0,
            uncertain_until_ms: LOSS_WINDOW_MS,
        };
        assert_eq!(undeclared.bound_ms(), None);
        assert!(bound_unknown(Some(&undeclared)));
        assert_eq!(
            bound_kept(crate::floor::FloorKept::default(), &undeclared),
            None
        );
        let overflowing = LossBoundary {
            generation: 2,
            declared_at_ms: u64::MAX - 1,
            uncertain_until_ms: u64::MAX,
        };
        assert_eq!(overflowing.bound_ms(), None);
        assert!(!bound_unknown(None));
        assert!(!bound_unknown(Some(&at(2))));
    }

    #[test]
    fn test_loss_window_kept_never_moves_earlier() {
        // Paykit spec 7.3: one window per app, the later of the one kept and the new loss's.
        // An app added after a loss keeps its join-time window when it follows a second loss
        // whose window ends earlier, and takes the second's when it ends later.
        let joined = LossBoundary::added_after(2, UNTIL);
        let second = LossBoundary {
            generation: 3,
            declared_at_ms: UNTIL - 1_000,
            uncertain_until_ms: UNTIL - 1_000 + LOSS_WINDOW_MS,
        };
        let kept = LossBoundary {
            uncertain_until_ms: joined.uncertain_until_ms,
            ..second
        };
        assert_eq!(second.over(Some(&joined)), kept);
        assert_eq!(
            writes_over(Some(joined), None, second).unwrap(),
            vec![put(kept), recorded(kept), statements_dropped()]
        );
        let later = LossBoundary {
            uncertain_until_ms: joined.uncertain_until_ms + 1,
            ..second
        };
        assert_eq!(later.over(Some(&joined)), later);
        // The same loss again doesn't move it earlier either.
        let again = LossBoundary {
            uncertain_until_ms: UNTIL - 1,
            ..at(2)
        };
        assert_eq!(
            writes_over(Some(at(2)), None, again).unwrap(),
            vec![put(at(2)), recorded(at(2))]
        );
    }

    #[test]
    fn test_loss_lists_are_asked_for_from_its_window_plus_twice_the_tolerance() {
        let loss = LossBoundary {
            generation: 2,
            declared_at_ms: DECLARED,
            uncertain_until_ms: UNTIL,
        };
        let from_ms = UNTIL + 2 * CLOCK_TOLERANCE_MS;
        assert_eq!(loss.lists_asked_from_ms(), Some(from_ms));
        // Dated then by a clock behind by the tolerance, a list is from after the loss.
        assert!(!loss.occurrence_uncertain(Some(from_ms - CLOCK_TOLERANCE_MS)));
        assert!(loss.occurrence_uncertain(Some(from_ms - CLOCK_TOLERANCE_MS - 1)));
        let undated = LossBoundary {
            declared_at_ms: 0,
            ..loss
        };
        assert_eq!(undated.lists_asked_from_ms(), None);
        let endless = LossBoundary {
            uncertain_until_ms: u64::MAX - CLOCK_TOLERANCE_MS,
            ..loss
        };
        assert_eq!(endless.lists_asked_from_ms(), None);
    }

    #[test]
    fn test_loss_bound_kept_is_the_highest_across_losses() {
        let first = LossBoundary {
            generation: 2,
            declared_at_ms: UNTIL,
            uncertain_until_ms: UNTIL + 10 * CLOCK_TOLERANCE_MS,
        };
        let kept = bound_kept(crate::floor::FloorKept::default(), &first).unwrap();
        assert_eq!(kept.loss_bound_ms, first.bound_ms());
        // A second loss whose window ends earlier than the one kept keeps the first's bound:
        // nothing changes.
        let second = LossBoundary {
            generation: 3,
            declared_at_ms: UNTIL + 1,
            uncertain_until_ms: UNTIL + 1 + LOSS_WINDOW_MS,
        };
        assert!(second.bound_ms() < first.bound_ms());
        assert_eq!(bound_kept(kept, &second), None);
        // One whose window ends later raises it, keeping the rest.
        let third = LossBoundary {
            generation: 4,
            declared_at_ms: UNTIL + 20 * CLOCK_TOLERANCE_MS,
            uncertain_until_ms: UNTIL + 21 * CLOCK_TOLERANCE_MS,
        };
        let seen = crate::floor::FloorKept {
            seen_ms: Some(7),
            ..kept
        };
        assert_eq!(
            bound_kept(seen, &third),
            Some(crate::floor::FloorKept {
                seen_ms: Some(7),
                loss_bound_ms: third.bound_ms(),
                ..kept
            })
        );
    }

    #[test]
    fn test_loss_added_app_window_from_its_first_verified_time() {
        // Paykit spec 7.3; Dispatch spec 12.6, Residual risk: the first verified service time
        // plus the residual window, 35 minutes.
        let added = LossBoundary::added_after(3, UNTIL);
        assert_eq!(added.generation, 3);
        assert_eq!(added.uncertain_until_ms, UNTIL + LOSS_WINDOW_MS);
        // In seconds: an app joining at 9470 keeps 11570, and holds in doubt a request
        // accepted at 10800 and one created before 11870.
        let joined = LossBoundary::added_after(3, 9_470_000);
        assert_eq!(joined.uncertain_until_ms, 11_570_000);
        assert!(10_800_000 < joined.uncertain_until_ms);
        assert!(joined.occurrence_uncertain(Some(11_070_000)));
        assert!(joined.occurrence_uncertain(Some(11_869_999)));
        assert!(!joined.occurrence_uncertain(Some(11_870_000)));
        assert!(added.valid());
        // An obligation dated before it is in doubt; one after it plus the tolerance isn't.
        assert!(added.occurrence_uncertain(Some(added.uncertain_until_ms)));
        assert!(!added.occurrence_uncertain(Some(added.uncertain_until_ms + CLOCK_TOLERANCE_MS)));
    }
}
