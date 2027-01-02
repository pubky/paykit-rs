//! Reserve a one-time payment under the current executor grant (Paykit spec 8.3).

use paykit_lib::allowances::{
    check_limits, EntryOutcome, Ledger, LedgerEntry, LimitKind, TermsRefusal,
};
use paykit_lib::collections::Collection;
use paykit_lib::kinds::Kind;
use paykit_lib::records::ActivityRecord;
use paykit_lib::{AllowanceId, PaymentEndpointIdentifier};
use pubky_dispatch_client::app::{OpBatch, RecordRead, RecordTarget};
use pubky_dispatch_core::claims::ClaimView;
use pubky_dispatch_core::enc::serde_b64;
use pubky_dispatch_core::ops::Condition;
use pubky_dispatch_core::shared::ApplicationRef;
use serde::{Deserialize, Serialize};

use super::checkpoint::ledger_target;
use super::ledger::reserved_ledger;
use super::restore::{LedgerRead, ReconciledLedger};
use super::ExecutorHistory;
use crate::allowances::{
    allowance_target, bind_at, named_allowance, Consent, ConsentEnd, ConsentEntry, ConsentState,
};
use crate::divergent::Pause;
use crate::journal::JournalEntry;
use crate::marks::{DropMark, MarkFamily};
use crate::pay::Handoff;
use crate::records::KeptMessage;
use crate::state::key;
use crate::stored::{parked_message, BoundNote};
use crate::{AllowanceRole, AllowanceStatus, AllowanceView, Paykit, Refusal, Result};

/// The original grant the atomic opening claim and ledger write were conditioned on.
/// The permanent key is derived from the entry's payee and this exact Allowance ID.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JournalAllowance {
    pub(crate) id: String,
    generation: u64,
    seq: u64,
    #[serde(with = "serde_b64")]
    item_hash: [u8; 32],
}

impl JournalAllowance {
    pub(crate) fn id(&self) -> Result<AllowanceId> {
        Ok(AllowanceId::parse(&self.id)?)
    }

    pub(crate) fn valid(&self) -> bool {
        let r = self.revision();
        self.id().is_ok()
            && r.seq > 0
            && r.generation > 0
            && r.seq <= pubky_dispatch_core::json::MAX_INT
            && r.generation <= pubky_dispatch_core::json::MAX_INT
    }

    pub(super) fn revision(&self) -> ApplicationRef {
        ApplicationRef {
            generation: self.generation,
            seq: self.seq,
            item_hash: self.item_hash,
        }
    }
    pub(super) fn new(id: &AllowanceId, revision: ApplicationRef) -> Self {
        Self {
            id: id.as_str().into(),
            generation: revision.generation,
            seq: revision.seq,
            item_hash: revision.item_hash,
        }
    }
}

pub(crate) struct AllowanceReservation {
    key: [u8; 32],
    pub(crate) id: AllowanceId,
    checked: ReconciledLedger,
}

/// Whether `sightings`, of the ledger's attempts of `obligation`, show it paid. A sighting
/// of another obligation is a corrupt store, as for the claim's attempts.
fn seen_paid_for(
    obligation: &[u8; 32],
    sightings: &std::collections::BTreeMap<paykit_lib::AttemptId, crate::journal::PaidSeen>,
) -> Result<bool> {
    if sightings
        .values()
        .any(|seen| &seen.obligation != obligation)
    {
        return Err(crate::PaykitError::corrupt());
    }
    Ok(!sightings.is_empty())
}

/// Why an obligation is held from automatic payment ([`ReconciledLedger::resume_held`]).
const RESUME_HELD: &str = "Paykit spec 8.3: an earlier attempt of this obligation may have been \
     paid, or may be another installation's: it is paid only by hand";

/// A payment the Allowance's terms don't cover: final for automatic payment, though the
/// user may still pay it by hand (Paykit spec 8.3).
fn not_automatic(why: &str) -> crate::PaykitError {
    Refusal::NotAutomatic(why.into()).into()
}

/// The first period limit a payment of `value` never fits, whatever later outcomes do: the
/// payment alone above a period's amount limit, or a period that admits no payment (Paykit
/// spec 8.3). Periods are taken in order, each one's amount before its count, as
/// `check_limits` takes them (Paykit wire 5.5). `None` when every period may yet fit it.
fn period_never_fits(
    terms: &paykit_lib::allowances::AllowanceTerms,
    value: &paykit_lib::Decimal,
) -> Option<LimitKind> {
    terms.period_limits.iter().find_map(|period| {
        if period
            .amount_limit
            .as_ref()
            .is_some_and(|cap| value.scaled() > cap.scaled())
        {
            Some(LimitKind::PeriodAmount)
        } else if period.payment_count_limit == Some(0) {
            Some(LimitKind::PeriodCount)
        } else {
            None
        }
    })
}

/// Where the lifetime limit leaves a payment (Paykit spec 8.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifetimeRoom {
    /// It fits now.
    Now,
    /// It fits once the entries still reserved give their room back, by their outcomes,
    /// with no one acting.
    Automatic,
    /// It never fits.
    Never,
}

/// [`LifetimeRoom`] for a payment of `value`, from the same counting as `usage`: the room
/// that may come back is the entries `usage` holds reserved, whose outcomes are still to
/// come; a failed outcome gives it back with no one acting (Paykit spec 8.3). An entry spent
/// or released already frees nothing more.
fn lifetime_room(
    terms: &paykit_lib::allowances::AllowanceTerms,
    usage: &paykit_lib::allowances::Usage,
    value: &paykit_lib::Decimal,
) -> LifetimeRoom {
    let Some(cap) = &terms.lifetime_amount_limit else {
        return LifetimeRoom::Now;
    };
    let used = usage.lifetime().scaled();
    // Usage never holds more reserved than it counts; if it did, nothing fits (fails closed).
    let fits = |freed: u128| {
        used.checked_sub(freed)
            .and_then(|kept| kept.checked_add(value.scaled()))
            .is_some_and(|sum| sum <= cap.scaled())
    };
    if fits(0) {
        LifetimeRoom::Now
    } else if fits(usage.reserved_amount().scaled()) {
        LifetimeRoom::Automatic
    } else {
        LifetimeRoom::Never
    }
}

/// Terms whose start is still ahead: the same call once it has passed clears this (Paykit
/// spec 8.3).
fn terms_not_active() -> crate::PaykitError {
    waits(crate::NotNowReason::CallAgain(
        "the Allowance's terms aren't active yet",
    ))
}

/// The condition an executor's batch built at service time `at` lands on (Paykit spec 8.3,
/// Paykit wire 5.5): only while its figures and its entries' periods still hold, and before
/// the Allowance expires.
pub(super) fn entry_window(
    terms: &paykit_lib::allowances::AllowanceTerms,
    at: u64,
) -> Result<Condition> {
    let mut end = terms.entry_window_end(at)?;
    if let Some(expiry) = &terms.expires_at {
        end = end.min(expiry.ms());
    }
    Ok(Condition::ServerTimeIn {
        start: Some(at),
        end: Some(end),
    })
}

/// Why the Allowance's terms pay nothing at service time `at`: ended once `expires_at` is
/// reached, and not active before `active_from` (Paykit spec 8.3). Every automatic payment
/// and every resume after a restore ([`crate::Paykit::allowance_resume`]) asks this one rule.
pub(crate) fn outside_window(
    terms: &paykit_lib::allowances::AllowanceTerms,
    at: u64,
) -> Option<crate::PaykitError> {
    if terms.expires_at.as_ref().is_some_and(|e| at >= e.ms()) {
        return Some(Refusal::AllowanceEnded.into());
    }
    if terms
        .active_from
        .as_ref()
        .is_some_and(|from| at < from.ms())
    {
        return Some(terms_not_active());
    }
    None
}

/// A payment that waits: a later read, an earlier attempt's answer or room in a limit
/// clears it (Paykit spec 8.3).
fn waits(reason: crate::NotNowReason) -> crate::PaykitError {
    Refusal::NotNow(reason).into()
}

/// The refusal of a payment the first failing `limit` has no room for (Paykit spec 8.3),
/// given the period limit it never fits, if any, and where the lifetime limit leaves it.
/// A final refusal names the limit that makes it final, which need not be the first one
/// failing in Paykit wire 5.5 order; a payment that waits names the first one failing.
fn limit_refusal(
    limit: LimitKind,
    period_never: Option<LimitKind>,
    room: LifetimeRoom,
) -> crate::PaykitError {
    let no_room =
        |named: LimitKind| not_automatic(&format!("the {} limit has no room", named.as_str()));
    match limit {
        LimitKind::PerPayment => no_room(limit),
        // Usage of other terms: no window or release mends it (Paykit spec 8.3).
        LimitKind::InconsistentUsage => execution_held(INCONSISTENT_USAGE).into(),
        LimitKind::PeriodAmount | LimitKind::PeriodCount | LimitKind::Lifetime => {
            // A period limit the payment never fits comes before the lifetime limit in
            // Paykit wire 5.5 order, so it is the one named when both make it final.
            match period_never.or((room == LifetimeRoom::Never).then_some(LimitKind::Lifetime)) {
                Some(final_limit) => no_room(final_limit),
                // A window rolling, or a reserved entry's outcome, gives the room back.
                None => waits(crate::NotNowReason::AllowanceLimit {
                    limit: limit.as_str().into(),
                }),
            }
        }
    }
}

/// Check a payment of `value` against the Allowance's limits (Paykit wire 5.5), refusing
/// it as [`limit_refusal`] says when one has no room for it (Paykit spec 8.3).
fn check_spend_limits(
    terms: &paykit_lib::allowances::AllowanceTerms,
    usage: &paykit_lib::allowances::Usage,
    value: &paykit_lib::Decimal,
) -> Result<()> {
    check_limits(terms, usage, value).map_err(|limit| {
        limit_refusal(
            limit,
            period_never_fits(terms, value),
            lifetime_room(terms, usage, value),
        )
    })
}

/// Where an Allowance stands for a payment by this app as its executor (Paykit spec 8.3,
/// "Executor", "Ends reach the executor"): the one classification the payment paths, the
/// executor's grant paths and [`crate::AllowanceView::confirmation_needed`] follow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    /// Nothing in the Allowance's own state stops this app paying under it.
    Payable,
    /// Accepted, and this app hasn't taken up its execution yet
    /// ([`Paykit::resume_allowance_executor`]).
    NotTakenUp,
    /// The user must confirm it again, which [`Paykit::confirm_allowance_executor`] lifts.
    Confirm,
    /// A later read, answer or the user's own action may change it: the typed refusal says
    /// which.
    Temporary(Refusal),
    /// Nothing later changes it.
    Final(Refusal),
}

impl Standing {
    /// The refusal a payment under the Allowance `hold` names gets, if any.
    pub(crate) fn refusal(self, hold: &crate::AllowanceHold) -> Option<Refusal> {
        match self {
            Self::Payable => None,
            Self::NotTakenUp => Some(execution_held(NOT_TAKEN_UP)),
            Self::Confirm => Some(Refusal::AllowanceConfirmationNeeded { hold: hold.clone() }),
            Self::Temporary(refusal) => Some(refusal),
            Self::Final(refusal) => Some(refusal),
        }
    }
}

/// Where the Allowance `view` shows stands for `app`, given its consent to execute it. In
/// this order: the Allowance's status, then whether this identity pays under it and this
/// app may execute it, its consent removed, its executor and its expiry, then the
/// counterparty's block and the knowledge of the deny list, and only then the user's
/// confirmation, so the user is asked only when confirming lifts the refusal.
pub(crate) fn standing(app: &Paykit, view: &AllowanceView, consent: ConsentState) -> Standing {
    if let Some(standing) = status_standing(view.status, view.proposed_here) {
        return standing;
    }
    if view.role != Some(AllowanceRole::Allower) {
        return Standing::Final(Refusal::Usage(
            "this identity doesn't pay under this Allowance".into(),
        ));
    }
    if !app.holds("paykit_allowance_execute") {
        return Standing::Final(Refusal::ScopeMissing("paykit_allowance_execute".into()));
    }
    if let ConsentState::Removed(reason) = consent {
        return Standing::Final(removed_refusal(reason));
    }
    let own = match view.executor_app_id {
        Some(executor) if executor == app.app_id() => true,
        Some(_) => {
            return Standing::Final(Refusal::Usage("another app executes this Allowance".into()))
        }
        None => false,
    };
    // An Allowance that expired at its terms' `expires_at` has ended (Paykit spec 8.3).
    let expired = view
        .terms
        .as_ref()
        .and_then(|terms| terms.expires_at.as_ref())
        .zip(app.service_time())
        .is_some_and(|(at, now)| now >= at.ms());
    if expired {
        return Standing::Final(Refusal::AllowanceEnded);
    }
    // After a provider loss an Allowance set up in an earlier generation and never granted
    // here can't be granted now (Paykit spec 8.3, Acceptance): it pays nothing automatically,
    // and no resume is offered.
    if view.granted_before_loss && !own {
        return Standing::Final(Refusal::NotAutomatic(SET_UP_BEFORE_LOSS.into()));
    }
    // Blocking pauses what is open with the counterparty and revokes nothing (Paykit spec
    // 8.1): unblocking ends the pause.
    match view.blocked {
        Some(false) => {}
        Some(true) => {
            return Standing::Temporary(Refusal::HeldForUser(
                crate::HeldForUserReason::CounterpartyBlocked("the counterparty is blocked"),
            ))
        }
        None => return Standing::Temporary(read_again("the deny list isn't known")),
    }
    // A known wait comes first: confirming wouldn't lift it.
    // A missed item or a record not held as executing needs: one whose newer write this app
    // refused or couldn't take can stay so, so it is shown, not waited on.
    if let ConsentState::Waiting(why) = consent {
        return Standing::Temporary(why);
    }
    // One this app executes, granted before the last provider loss: its user confirms its
    // usage in a resume, which writes its grant and ledger again, or ends it where none is
    // offered (Paykit spec 8.3, After provider loss). The resume writes over the record: while
    // that waits for the user's confirmation of the record, or for the messages kept over it,
    // so does the Allowance's (Paykit spec 6).
    if view.granted_before_loss {
        return Standing::Temporary(match view.record_write_waits {
            true => execution_held(WAITS_FOR_RECORD_WRITE),
            false => super::not_resumed(),
        });
    }
    match (consent, own) {
        (ConsentState::Held, true) => Standing::Payable,
        // Asked again only where this app holds a grant it can stand on: confirming lifts
        // nothing on a record whose executor doesn't verify.
        (ConsentState::ConfirmAgain, true) => Standing::Confirm,
        (ConsentState::ConfirmAgain, false) => Standing::NotTakenUp,
        // The grant path lands the kept batch: the host calls again.
        (ConsentState::GrantKept, _) => Standing::Temporary(Refusal::NotNow(
            crate::NotNowReason::EarlierWriteUnresolved(
                "the executor grant's write waits to be sent again",
            ),
        )),
        // Applied here: resuming writes the consent the user approved under this hold, and
        // without that approval the user confirms it.
        (ConsentState::Unconsented { approved: false }, _) => Standing::Confirm,
        (
            ConsentState::Held | ConsentState::Unrecorded | ConsentState::Unconsented { .. },
            false,
        )
        | (ConsentState::Unconsented { approved: true }, true) => Standing::NotTakenUp,
        // The grant came from a backup taken before this device's consent was written.
        (ConsentState::Unrecorded, true) => {
            Standing::Temporary(execution_held(CONSENT_NOT_ON_DEVICE))
        }
        (ConsentState::Waiting(why), _) => Standing::Temporary(why),
        (ConsentState::Removed(reason), _) => Standing::Final(removed_refusal(reason)),
    }
}

/// Where an Allowance stands by its status alone: `None` for an accepted one, which the
/// rest of [`standing`] decides.
fn status_standing(status: AllowanceStatus, proposed_here: bool) -> Option<Standing> {
    Some(match status {
        AllowanceStatus::Accepted => return None,
        AllowanceStatus::Ended => Standing::Final(Refusal::AllowanceEnded),
        AllowanceStatus::Conflicted => Standing::Final(Refusal::AllowanceConflicted),
        AllowanceStatus::Rejected => Standing::Final(Refusal::Rejected),
        AllowanceStatus::AwaitingConflictCheck => {
            Standing::Temporary(execution_held(CONFLICT_CHECK))
        }
        // A proposal of this identity waits for the counterparty's answer; one the
        // counterparty proposed waits for this user's.
        // An answer may never come, or the proposal may have lapsed: shown, not waited on.
        _ if proposed_here => {
            Standing::Temporary(execution_held("the Allowance isn't accepted yet"))
        }
        _ => Standing::Temporary(execution_held(
            "the Allowance waits for this wallet's acceptance",
        )),
    })
}

/// Why an Allowance set up before a provider loss, and never granted here, pays nothing
/// automatically.
pub(crate) const SET_UP_BEFORE_LOSS: &str = "the Allowance was set up before a provider loss and never granted here, so it can't be granted now: the user can end it and set up a new one";

/// Why an Allowance granted before a provider loss waits before its user confirms a resume.
pub(crate) const WAITS_FOR_RECORD_WRITE: &str = "the Allowance record was seen divergent or has messages to write first: the user confirms the record as shown, or the next receive writes the messages";

/// Why a payment waits on usage that doesn't follow the Allowance's terms.
const INCONSISTENT_USAGE: &str =
    "the Allowance's usage doesn't follow its terms: the user ends it and sets up a new one";

/// Why an accepted Allowance waits for its conflict check.
const CONFLICT_CHECK: &str = "the Allowance waits for its conflict check";

/// Why this app doesn't pay under an Allowance it hasn't taken up the execution of.
const NOT_TAKEN_UP: &str = "this app hasn't taken up the Allowance's execution";

/// Why this app doesn't pay under a grant it holds from a backup taken before its consent.
const CONSENT_NOT_ON_DEVICE: &str =
    "this app's grant is held, but its consent isn't on this device";

/// A wait that a later read clears; `why` names it.
fn read_again(why: &'static str) -> Refusal {
    Refusal::NotNow(crate::NotNowReason::ReadAgain(why))
}

/// A hold on this app's execution of the Allowance that the user or the host acts on;
/// `why` names it.
fn execution_held(why: &'static str) -> Refusal {
    Refusal::HeldForUser(crate::HeldForUserReason::AllowanceExecutionHeld(why))
}

/// The refusal for an Allowance taken off this app's consent list for `reason`: final, as no
/// later read puts it back (Paykit spec 8.3, "Executor", "Ends reach the executor").
pub(super) fn removed_refusal(reason: ConsentEnd) -> Refusal {
    match reason {
        ConsentEnd::Ended => Refusal::AllowanceEnded,
        ConsentEnd::Conflicted => Refusal::AllowanceConflicted,
        ConsentEnd::Rejected => Refusal::Rejected,
        ConsentEnd::HandedOff => Refusal::Usage("another app executes this Allowance".into()),
    }
}

/// Entries and compacted failures retain the same obligation and attempt identity.
pub(super) fn accounts_for_attempt(
    ledger: &Ledger,
    obligation: [u8; 32],
    attempt: [u8; 16],
) -> bool {
    ledger
        .entries
        .iter()
        .any(|e| e.obligation == obligation && e.attempt_id.to_bytes() == attempt)
        || ledger
            .failed
            .iter()
            .any(|e| e.obligation == obligation && e.attempt_id.to_bytes() == attempt)
}

impl AllowanceReservation {
    pub(crate) fn request(
        &self,
        record: &ActivityRecord,
        claim: Option<&ClaimView>,
        period_start: Option<u64>,
    ) -> Result<()> {
        let (_, request) = crate::requests::request_of(record).ok_or(Refusal::NotFound)?;
        if record.manual_only {
            return Err(Refusal::ManualOnly.into());
        }
        // Conversion terms decide per endpoint, not for the request: one a rate prices is
        // never paid under an Allowance, and one of the requested asset that none prices is,
        // as in v0.1 (Paykit spec 7.2 step 1; `specs/payment-conversion.md`).
        if request.amount.asset != self.checked.terms.asset
            || period_start
                .map_or(record.allowance_id.as_ref(), |start| {
                    record.allowance_for(start)
                })
                .is_some_and(|id| id != &self.id)
        {
            return Err(not_automatic(
                "the request does not qualify under this Allowance",
            ));
        }
        if let Some(claim) = claim {
            let ledger = &self.checked.ledger;
            if claim.tombstone
                || !claim.attempts.iter().all(|attempt| {
                    accounts_for_attempt(ledger, claim.claim_key, attempt.attempt_id)
                })
            {
                // A claim gone, or an attempt another app or the user made outside the ledger:
                // no read adds it, so it is shown, and the user may pay by hand.
                return Err(execution_held(
                    "an earlier attempt is not accounted for under this Allowance",
                )
                .into());
            }
        }
        Ok(())
    }

    pub(crate) async fn subscription(
        &self,
        app: &mut Paykit,
        request: &crate::RequestRef,
        record: &ActivityRecord,
    ) -> Result<()> {
        self.request(record, None, None)?;
        let (stored, body) = crate::requests::request_of(record).ok_or(Refusal::NotFound)?;
        let terms = &self.checked.terms;
        if self.expired() {
            return Err(Refusal::AllowanceEnded.into());
        }
        if terms
            .active_from
            .as_ref()
            .is_some_and(|t| self.checked.at < t.ms())
        {
            return Err(terms_not_active());
        }
        if terms
            .per_payment_amount
            .as_ref()
            .is_some_and(|r| body.amount.value < r.minimum || body.amount.value > r.maximum)
        {
            return Err(not_automatic(
                "the subscription is outside the Allowance's terms",
            ));
        }
        if let Some(ids) = self.endpoints() {
            let pricing = crate::pay::Pricing::of_request(
                body,
                *request,
                None,
                pubky_dispatch_client::app::Initiator::Automatic,
            )
            .under_allowance();
            Box::pin(app.request_destination(
                &request.payee,
                stored,
                body,
                &crate::PayOptions::default(),
                Some(ids),
                &pricing,
                &mut None,
                &mut Vec::new(),
            ))
            .await?;
        }
        Ok(())
    }

    /// Whether the Allowance's terms expired at the service time this check read: it then
    /// has ended (Paykit spec 8.3).
    fn expired(&self) -> bool {
        self.checked
            .terms
            .expires_at
            .as_ref()
            .is_some_and(|t| self.checked.at >= t.ms())
    }

    /// Refused as already paid when this Allowance's ledger lists an attempt of
    /// `obligation` this installation has seen paid ([`Paykit::paid_seen`]), or one its read
    /// of the claim shows `done` ([`ReconciledLedger::shown_done`]). Reading the account
    /// inventory to build the reservation keeps a payment it shows made
    /// ([`Paykit::saw_paid`]). Either may be one the claim's check, read before, didn't yet
    /// see answered paid (Paykit spec 7.1, No new attempt once paid; 7.2, "a payment reported
    /// failed may still complete").
    ///
    /// Then refused as not automatic when `obligation` is held
    /// ([`ReconciledLedger::resume_held`]): a confirmed resume after a restore counted an
    /// attempt of it spent for good, or an attempt of it that isn't `done` may be another
    /// installation's. The user can still pay it by hand (Paykit spec 8.3, Own lookups outside
    /// a restore; Resuming on confirmation; Doubtful obligations).
    pub(crate) async fn refuse_seen_paid(&self, app: &Paykit, obligation: &[u8; 32]) -> Result<()> {
        self.refuse_seen_paid_only(app, obligation).await?;
        if self.checked.resume_held.contains(obligation) {
            return Err(not_automatic(RESUME_HELD));
        }
        Ok(())
    }

    async fn refuse_seen_paid_only(&self, app: &Paykit, obligation: &[u8; 32]) -> Result<()> {
        let ledger = &self.checked.ledger;
        let attempts: Vec<_> = ledger
            .entries
            .iter()
            .filter(|entry| &entry.obligation == obligation)
            .map(|entry| entry.attempt_id)
            .chain(
                ledger
                    .failed
                    .iter()
                    .filter(|item| &item.obligation == obligation)
                    .map(|item| item.attempt_id),
            )
            .collect();
        if attempts.is_empty() {
            return Ok(());
        }
        if attempts
            .iter()
            .any(|id| self.checked.shown_done.contains(id))
            || seen_paid_for(obligation, &app.paid_seen_of(&attempts).await?)?
        {
            return Err(crate::Refusal::AlreadyPaid.into());
        }
        Ok(())
    }

    /// Refuse an automatic payment of `obligation` while an attempt of it the ledger lists is
    /// still pending at the payment method, as this read found it
    /// ([`ReconciledLedger::pending_at_method`]): its money may still move, whatever a lookup
    /// of it answered, so no attempt of the obligation is opened or handed off automatically
    /// meanwhile (Paykit spec 7.1, No automatic payment of doubtful claims; 8.3, Pending
    /// holds a failure).
    ///
    /// `own` is the attempt a renewed first handoff is about to hand off, `None` at an
    /// opening. That attempt is still unsubmitted, yet the method may already list it
    /// pending: a host can record its own funding before it asks for the handoff, as a swap
    /// does. Its own listing never holds it; every other attempt of the obligation still
    /// does. At an opening no attempt of the obligation is excluded.
    ///
    /// # Errors
    ///
    /// [`Refusal::MayBePaid`], as any doubt refuses an automatic payment: it holds, and the
    /// payment goes once the method no longer reports the earlier attempt pending.
    pub(crate) fn refuse_pending_at_method(
        &self,
        obligation: &[u8; 32],
        own: Option<&paykit_lib::AttemptId>,
    ) -> Result<()> {
        let pending = &self.checked.pending_at_method;
        if super::restore::ledger_attempts(&self.checked.ledger)
            .into_iter()
            .any(|(id, of)| &of == obligation && Some(&id) != own && pending.contains(&id))
        {
            return Err(Refusal::MayBePaid {
                reason: "Paykit spec 7.1, 8.3: an earlier attempt's payment is still pending at the payment method".into(),
                doubt: None,
            }
            .into());
        }
        Ok(())
    }

    /// Check the limits again for the attempt `attempt`, reserved in this read's ledger,
    /// as its reservation was checked ([`check_spend_limits`]): against the usage without
    /// its own entry, so it counts once. Usage that can't hold the entry reserved, or a
    /// ledger that doesn't list it, holds the payment (Paykit spec 7.2 step 1, 8.3).
    pub(crate) fn limits_hold_own(&self, attempt: &paykit_lib::AttemptId) -> Result<()> {
        let unaccounted = || {
            crate::PaykitError::from(execution_held(
                "the attempt's reservation isn't accounted for under this Allowance",
            ))
        };
        let checked = &self.checked;
        let own = checked
            .ledger
            .entries
            .iter()
            .find(|entry| &entry.attempt_id == attempt)
            .ok_or_else(unaccounted)?;
        let others = checked
            .usage
            .without_reserved(own, checked.at)
            .map_err(|_| unaccounted())?;
        check_spend_limits(&checked.terms, &others, &own.value)
    }

    pub(crate) fn active_window(&self) -> Option<Condition> {
        let terms = &self.checked.terms;
        let start = terms.active_from.as_ref().map(|t| t.ms());
        let end = terms.expires_at.as_ref().map(|t| t.ms());
        (start.is_some() || end.is_some()).then_some(Condition::ServerTimeIn { start, end })
    }

    pub(crate) fn endpoints(&self) -> Option<&[PaymentEndpointIdentifier]> {
        self.checked
            .terms
            .allowed_payment_endpoint_identifiers
            .as_deref()
    }

    pub(crate) fn grant(&self) -> Condition {
        self.checked.grant
    }

    /// Check the Allowance's asset and active window before inspecting candidate endpoints
    /// or invoking an Executor pre-execution hook (Paykit spec 8.3).
    pub(crate) fn check_window_and_asset(&self, amount: &paykit_lib::PaymentAmount) -> Result<()> {
        let terms = &self.checked.terms;
        let at = self.checked.at;
        if amount.asset != terms.asset {
            return Err(not_automatic(
                "the transfer does not satisfy the Allowance terms",
            ));
        }
        match outside_window(terms, at) {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    /// Check whether a candidate rounded transfer `amount` satisfies the Allowance's asset
    /// and spending limits before invoking an Executor pre-execution hook (Paykit spec 7.2,
    /// 8.3). Revalidated with the chosen endpoint and transfer amount in
    /// [`AllowanceReservation::reserve`].
    pub(crate) fn check_amount_limits(&self, amount: &paykit_lib::PaymentAmount) -> Result<()> {
        let terms = &self.checked.terms;
        if amount.asset != terms.asset {
            return Err(not_automatic(
                "the transfer does not satisfy the Allowance terms",
            ));
        }
        check_spend_limits(terms, &self.checked.usage, &amount.value)
    }

    pub(crate) async fn reserve(
        self,
        app: &mut Paykit,
        entry: &mut JournalEntry,
        batch: OpBatch,
    ) -> Result<OpBatch> {
        let expired = self.expired();
        let mut checked = self.checked;
        let amount = entry
            .paid_amount()?
            .ok_or_else(|| not_automatic("the transfer amount is unknown"))?;
        let endpoint = entry.destination.endpoint_id()?;
        checked
            .terms
            .check_payment(&amount, &endpoint, checked.at)
            .map_err(|refused| match refused {
                TermsRefusal::NotActive if expired => Refusal::AllowanceEnded.into(),
                TermsRefusal::NotActive => terms_not_active(),
                TermsRefusal::Asset | TermsRefusal::Endpoint => {
                    not_automatic("the transfer does not satisfy the Allowance terms")
                }
            })?;
        check_spend_limits(&checked.terms, &checked.usage, &amount.value)?;
        checked.ledger = reserved_ledger(
            &checked.terms,
            checked.ledger,
            LedgerEntry {
                obligation: entry.obligation,
                attempt_id: entry.attempt()?,
                value: amount.value,
                asset: amount.asset,
                at: checked.at,
                outcome: None,
            },
        )?;
        let Condition::RecordCurrent {
            key,
            revision,
            deleted: false,
        } = checked.grant
        else {
            return Err(crate::PaykitError::corrupt());
        };
        if key != self.key {
            return Err(crate::PaykitError::corrupt());
        }
        entry.allowance = Some(JournalAllowance::new(&self.id, revision));
        entry.allowance_expires_at_ms = checked.terms.expires_at.as_ref().map(|t| t.ms());
        let window = entry_window(&checked.terms, checked.at)?;
        checked.stage(app, batch, vec![window], false).await
    }
}

impl Paykit {
    /// An incorporated reply supplies the exact application of this app's own
    /// prepared write. Retain it before the first handoff or return from the outcome. The
    /// answer proved the ledger and the claim of the batch, at the Allowance version the batch
    /// is conditioned on, and the app holds all three: the service is read only where those
    /// copies don't establish the write (Paykit spec 8.3, Last ledger version).
    pub(crate) async fn keep_executor_reply(
        &mut self,
        entry: &JournalEntry,
        proofs: &[pubky_dispatch_core::chain::TransitionProof],
    ) -> Result<bool> {
        let Some(under) = &entry.allowance else {
            return Ok(true);
        };
        let id = under.id()?;
        let target = ledger_target(&entry.payee, &id);
        let name = pubky_dispatch_core::enc::b64(&self.app.record_key(&target)?);
        let Some(revision) = proofs
            .iter()
            .find(|p| p.body().object == name)
            .and_then(|p| p.record_revision().ok())
        else {
            return Ok(false);
        };
        let key = self.app.record_key(&allowance_target(&entry.payee, &id))?;
        Ok(self
            .executor_base(&key, LedgerRead::Applied(revision))
            .await?
            .is_some())
    }

    /// Whether this app opened `attempt` on `obligation` by hand, though its request goes
    /// under an Allowance: read from the attempt's own signed opening, which the claim shows
    /// and which names no Allowance's record. A record it names that this app doesn't hold may
    /// be one, so it isn't by hand then. A payment by hand counts under no Allowance: its
    /// outcome and its proof need no reservation.
    pub(crate) async fn restored_by_hand(
        &mut self,
        obligation: &[u8; 32],
        attempt: paykit_lib::AttemptId,
    ) -> Result<bool> {
        let Some(read) = self.read_claim(obligation).await? else {
            return Ok(false);
        };
        let of_claim = self.app.kept_claim_ops(obligation).await?;
        let Some(named) = of_claim.iter().find_map(|op| {
            super::evidence::named_by_opening(&self.app, op, obligation, attempt, &read)
        }) else {
            return Ok(false);
        };
        for key in named {
            let held = self.app.shared_record(&key).await?;
            if held.is_none_or(|held| held.collection == Collection::Allowances.name()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Recover the original Allowance of an own paid attempt from its accepted
    /// reservation and authenticated claim before signing its payment proof.
    pub(crate) async fn restored_payment_allowance(
        &mut self,
        payee: &[u8; 32],
        id: &AllowanceId,
        obligation: &[u8; 32],
        attempt: paykit_lib::AttemptId,
    ) -> Result<Option<JournalAllowance>> {
        let key = self.app.record_key(&allowance_target(payee, id))?;
        let Some(checked) = self.executor_base(&key, LedgerRead::Inventory).await? else {
            return Ok(None);
        };
        let Some(entry) = checked
            .ledger
            .entries
            .iter()
            .find(|e| e.attempt_id == attempt && &e.obligation == obligation)
        else {
            return Ok(None);
        };
        let Some(read) = self.read_claim(obligation).await? else {
            return Ok(None);
        };
        let Some(application) = super::evidence::AppliedRecord::retained(
            &self.app,
            &ledger_target(payee, id),
            &checked.evidence,
        ) else {
            return Ok(None);
        };
        let of_claim = self.app.kept_claim_ops(obligation).await?;
        if !of_claim.iter().any(|op| {
            checked
                .signers
                .original(entry.attempt_id, op)
                .is_some_and(|op| {
                    application
                        .accepted_opening(&self.app, &op, entry, &read, &checked.grant)
                        .is_some()
                })
        }) {
            return Ok(None);
        }
        let Condition::RecordCurrent { revision, .. } = checked.grant else {
            return Ok(None);
        };
        Ok(Some(JournalAllowance::new(id, revision)))
    }

    /// A verified current base may record an outcome together with the claim. An
    /// unverifiable base grants no ledger write (Paykit spec 8.3). `held` takes the Allowance
    /// and the ledger as this app holds them, where they are the ones it accepted last: the
    /// write names both exact versions, so one that changed since is a `409 conflict`, never
    /// written over, and the caller tries again without it.
    pub(crate) async fn executor_outcome(
        &mut self,
        entry: &JournalEntry,
        paid: bool,
        held: bool,
        batch: OpBatch,
    ) -> Result<OpBatch> {
        let Some(under) = &entry.allowance else {
            return Ok(batch);
        };
        // No `failed` goes into the ledger for a payment this installation saw made by a
        // strong source (Paykit spec 8.3, `failed` releases; [`Paykit::paid_seen`]).
        if !paid && self.paid_seen(&entry.attempt()?).await?.is_some() {
            return Ok(batch);
        }
        let id = under.id()?;
        let key = self.app.record_key(&allowance_target(&entry.payee, &id))?;
        // A payment the ledger's own lookups show made is kept as seen, with its proof, and
        // no `failed` goes into the ledger for it; the caller then writes nothing of the
        // failure (Paykit spec 7.2, "Failed means definitively not paid").
        let base = Box::pin(self.executor_base(&key, LedgerRead::Outcome { held })).await;
        let Some(mut checked) = base? else {
            return Ok(batch);
        };
        if !paid && self.paid_seen(&entry.attempt()?).await?.is_some() {
            return Ok(batch);
        }
        if !matches!(checked.grant, Condition::RecordCurrent { revision, .. } if revision == under.revision())
        {
            return Ok(batch);
        }
        let attempt = entry.attempt()?;
        let Some(reserved) = checked
            .ledger
            .entries
            .iter_mut()
            .find(|e| e.attempt_id == attempt && e.obligation == entry.obligation)
        else {
            return Ok(batch);
        };
        let outcome = if paid {
            EntryOutcome::Done
        } else {
            EntryOutcome::Failed
        };
        if reserved.outcome == Some(EntryOutcome::Done) || reserved.outcome == Some(outcome) {
            return Ok(batch);
        }
        reserved.outcome = Some(outcome);
        checked.stage(self, batch, Vec::new(), false).await
    }

    /// The checks before a payment under the Allowance at `record` to `payee` starts (Paykit
    /// spec 8.3, "Executor"): first where the Allowance stands ([`standing`]), which refuses
    /// for good, for the user's confirmation, or for now; then a request of another
    /// counterparty, for good ([`Refusal::Usage`]); then what a later read or answer changes
    /// ([`Refusal::NotNow`]).
    pub(crate) async fn allowance_reservation(
        &mut self,
        record: &[u8; 32],
        payee: &[u8; 32],
    ) -> Result<AllowanceReservation> {
        let stopped = || {
            crate::PaykitError::from(execution_held(
                "the accepted executor grant, ledger or wallet history is unavailable",
            ))
        };
        let view = Box::pin(self.allowance_inner(record)).await?;
        let consent = Box::pin(self.consent_state(record)).await?;
        let standing = standing(self, &view, consent);
        if standing == Standing::Confirm {
            // Asked to confirm only where confirming can lift the hold: a restore behind
            // this executor's own ledger refuses for good, as the confirmation would
            // ([`crate::HeldForUserReason::AllowanceNotResumedAfterRestore`]).
            Box::pin(self.paying_base(record, LedgerRead::Inventory)).await?;
        }
        if let Some(refusal) = standing.refusal(&view.hold) {
            return Err(refusal.into());
        }
        if view.counterparty != *payee {
            return Err(Refusal::Usage(
                "the request's payee isn't this Allowance's counterparty".into(),
            )
            .into());
        }
        if self
            .executor_replies_pending(record, payee, &view.allowance_id, false)
            .await?
            || self
                .executor_reply_stored(payee, &view.allowance_id, false)
                .await?
        {
            // A reply's mark can outlive its delivery: shown, not waited on.
            return Err(execution_held("a reply to the Allowance waits to be written").into());
        }
        let ledger = self
            .app
            .record_key(&ledger_target(payee, &view.allowance_id))?;
        let pauses = Box::pin(self.pauses_at(&[*record, ledger])).await?;
        if pauses.into_iter().any(Pause::blocks_automatic) {
            return Err(Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic).into());
        }
        let checked = Box::pin(self.paying_base(record, LedgerRead::Inventory))
            .await?
            .ok_or_else(stopped)?;
        Ok(AllowanceReservation {
            key: *record,
            id: view.allowance_id,
            checked,
        })
    }

    /// Whether a confirmed resume counted `entry`'s attempt, or another attempt of its
    /// obligation, spent: such an attempt is never handed off automatically again, by any
    /// kind of handoff, first, staged or repeated, and whatever the payment method declares
    /// (Paykit spec 8.3, Resuming on confirmation). Read from the app's own store, for every
    /// judgment of an automatic handoff ([`Paykit::judge_handoff`]); a user's own payment by
    /// hand isn't held by it.
    pub(crate) async fn counted_by_a_resume(&self, entry: &JournalEntry) -> Result<bool> {
        let Some(under) = &entry.allowance else {
            return Ok(false);
        };
        if entry.user_started {
            return Ok(false);
        }
        let id = under.id()?;
        let key = self.app.record_key(&allowance_target(&entry.payee, &id))?;
        let Some(history) = self
            .local_get::<ExecutorHistory>(&key::executor_checkpoint(&key))
            .await?
        else {
            return Ok(false);
        };
        for copy in &history.0 {
            let Some(resumed) = &copy.resumed else {
                continue;
            };
            let spent = resumed.attempts().ok_or_else(crate::PaykitError::corrupt)?;
            if spent.iter().any(|(attempt, obligation)| {
                attempt.to_text() == entry.attempt_id || *obligation == entry.obligation
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The keys of the records of the Allowance `entry` was reserved under, and of its ledger:
    /// none for a payment under no Allowance.
    pub(crate) fn allowance_records(&self, entry: &JournalEntry) -> Result<Vec<[u8; 32]>> {
        let Some(under) = &entry.allowance else {
            return Ok(Vec::new());
        };
        let id = under.id()?;
        Ok(vec![
            self.app.record_key(&allowance_target(&entry.payee, &id))?,
            self.app.record_key(&ledger_target(&entry.payee, &id))?,
        ])
    }

    /// The record of the Allowance `entry` was reserved under, for a handoff of `kind` that
    /// reads it beside the other records it goes by. `None` where [`Paykit::judge_allowance_read`]
    /// reads what it needs itself, a first handoff that ends a wait, or needs nothing.
    pub(crate) fn allowance_to_read(
        &self,
        entry: &JournalEntry,
        kind: Handoff,
    ) -> Result<Option<RecordTarget>> {
        let renewed = matches!(
            kind,
            Handoff::First {
                renewed: Some(_),
                ..
            }
        );
        match &entry.allowance {
            Some(under) if !renewed && self.holds("paykit_allowance_execute") => {
                Ok(Some(allowance_target(&entry.payee, &under.id()?)))
            }
            _ => Ok(None),
        }
    }

    /// Whether the handoff of `entry` is held by `read`, the one read of the Allowance it was
    /// reserved under ([`Paykit::allowance_to_read`]; Paykit spec 8.3, "Executor"; 14, "Payment
    /// checks"): a record that can't be read or doesn't read pays nothing. Without a `read`, as
    /// for a first handoff that ends a wait, the record is read here with the ledger and the
    /// payment method's account inventory ([`Paykit::paying_base`]), which are judged here alone.
    /// What the record then allows is [`Paykit::allowance_withholds`]'s to judge.
    ///
    /// # Errors
    ///
    /// As [`Paykit::allowance_withholds`], and [`Refusal::AlreadyPaid`] or
    /// [`Refusal::NotAutomatic`] for an inventory that ends the wait; a wallet-wide stop.
    pub(crate) async fn judge_allowance_read(
        &mut self,
        entry: &JournalEntry,
        kind: Handoff,
        read: Option<Result<RecordRead>>,
    ) -> Result<bool> {
        let Some(under) = &entry.allowance else {
            return Ok(false);
        };
        if !self.holds("paykit_allowance_execute") {
            return Ok(true);
        }
        let id = under.id()?;
        let target = allowance_target(&entry.payee, &id);
        let key = self.app.record_key(&target)?;
        // Without a read, only a handoff that ends a wait comes here: an entry under no Allowance,
        // and an app that doesn't execute any, returned above.
        let renewed = read.is_none();
        // A first handoff that ends a wait reads the account inventory as the attempt's
        // opening did, through the same reservation: an earlier attempt of the obligation it
        // shows paid ends the wait, one it shows still pending holds it, whatever a lookup of
        // that attempt answered, and an inventory that can't be read holds it (Paykit spec
        // 7.1, No new attempt once paid; 7.2, "a payment reported failed may still complete").
        let read = match read {
            None => Box::pin(self.paying_base(&key, LedgerRead::Inventory)).await,
            Some(Ok(read)) => {
                let shown = self.executor_record_shown(&target, read).await;
                shown.map(|_| None)
            }
            Some(Err(error)) => Err(error),
        };
        let inventory = match read {
            Ok(inventory) => inventory,
            Err(error) => {
                crate::pay::unless_stop(error)?;
                if !renewed {
                    return Ok(true);
                }
                None
            }
        };
        let repeat = matches!(kind, Handoff::Repeat { .. });
        if repeat && Box::pin(self.approved_opening(&key)).await?.is_none() {
            return Ok(true);
        }
        // Judged first: an Allowance the read shows ended or conflicted ends the wait, and
        // gives no inventory.
        if renewed && Box::pin(self.allowance_withholds(entry, kind)).await? {
            return Ok(true);
        }
        // Only a receive or a retry changes the entries stored, and none runs before the call.
        if self
            .executor_reply_stored(&entry.payee, &id, repeat)
            .await?
        {
            return Ok(true);
        }
        let Some(checked) = inventory else {
            return Ok(renewed);
        };
        let reservation = AllowanceReservation { key, id, checked };
        match reservation.refuse_seen_paid(self, &entry.obligation).await {
            Ok(()) => {}
            Err(error @ crate::PaykitError::Refused(Refusal::AlreadyPaid)) => return Err(error),
            Err(error) => {
                crate::pay::unless_stop(error)?;
                return Ok(true);
            }
        }
        let own = entry.attempt()?;
        if reservation
            .refuse_pending_at_method(&entry.obligation, Some(&own))
            .is_err()
        {
            return Ok(true);
        }
        match reservation.limits_hold_own(&own) {
            Ok(()) => Ok(false),
            // A limit no outcome or window frees ends the wait (Paykit spec 8.3).
            Err(error @ crate::PaykitError::Refused(Refusal::NotAutomatic(_))) => Err(error),
            Err(error) => {
                crate::pay::unless_stop(error)?;
                Ok(true)
            }
        }
    }

    /// Whether the Allowance `entry` was reserved under withholds its handoff, judged with no
    /// read on the record [`Paykit::judge_allowance_read`] left held and on what this
    /// app keeps of it (Paykit spec 8.3, "Executor").
    ///
    /// # Errors
    ///
    /// [`Refusal::AllowanceConflicted`] or [`Refusal::AllowanceEnded`] for a first handoff
    /// that ends a wait, on a record that shows it; a store failure.
    pub(crate) async fn allowance_withholds(
        &self,
        entry: &JournalEntry,
        kind: Handoff,
    ) -> Result<bool> {
        let Some(under) = &entry.allowance else {
            return Ok(false);
        };
        if !self.holds("paykit_allowance_execute") {
            return Ok(true);
        }
        let id = under.id()?;
        let target = allowance_target(&entry.payee, &id);
        let key = self.app.record_key(&target)?;
        let ledger_key = self.app.record_key(&ledger_target(&entry.payee, &id))?;
        let Some(checked) = self.executor_record_as_read(&target).await? else {
            return Ok(true);
        };
        let repeat = matches!(kind, Handoff::Repeat { .. });
        if repeat {
            let Some(record) = bind_at(&checked.value, &self.identity(), &entry.payee, &id) else {
                return Ok(true);
            };
            let Some(history) = self
                .local_get::<ExecutorHistory>(&key::executor_checkpoint(&key))
                .await?
            else {
                return Ok(true);
            };
            let Some(opening) = Box::pin(self.approved_opening_held(&key)).await? else {
                return Ok(true);
            };
            let Some(original) = history
                .selected(&self.app, &key, &opening)
                .and_then(|c| c.accepted(&self.app, &key, &opening))
            else {
                return Ok(true);
            };
            let consent = self.local_get::<ConsentEntry>(&key::consent(&key)).await?;
            if original.grant.revision != under.revision()
                // The record moves on only to a later write: a later generation of the same
                // history continues the sequence (Pubky Dispatch spec, Section 12.5).
                || checked.revision.generation < under.revision().generation
                || (checked.revision != under.revision()
                    && checked.revision.seq <= under.revision().seq)
                || original.record.check_later_write(&record).is_err()
                || record.end.is_some()
                || !matches!(
                    record.response.as_ref().map(|m| m.body().kind()),
                    Some(Kind::AllowanceAcceptance)
                )
                || self.consents_unconfirmed().await?
                || !matches!(
                    consent.map(|e| e.consent),
                    Some(
                        Consent::Held {
                            confirm_again: false
                        } | Consent::Removed {
                            reason: ConsentEnd::HandedOff | ConsentEnd::Conflicted
                        }
                    )
                )
                || self.allowance_stopped(&key).await?
            {
                return Ok(true);
            }
        } else if checked.revision != under.revision() || !self.consents(&key).await? {
            // A first handoff that ends a wait goes on no Allowance the fresh read shows
            // conflicted or ended, such as by another own app, and the wait ends with it
            // (Paykit spec 7.2 step 1, 8.3).
            let renewed = matches!(
                kind,
                Handoff::First {
                    renewed: Some(_),
                    ..
                }
            );
            if let Some(record) =
                bind_at(&checked.value, &self.identity(), &entry.payee, &id).filter(|_| renewed)
            {
                if record.conflicted.is_some() {
                    return Err(Refusal::AllowanceConflicted.into());
                }
                if record.end.is_some() {
                    return Err(Refusal::AllowanceEnded.into());
                }
            }
            return Ok(true);
        }
        Ok(self.pause_seen(&key).await?.blocks_automatic()
            || self.pause_seen(&ledger_key).await?.blocks_automatic()
            || self
                .executor_replies_pending(&key, &entry.payee, &id, repeat)
                .await?)
    }

    /// Whether this app keeps a reply of `peer`'s to the Allowance `id` at `record` it hasn't
    /// taken yet, which holds an executor; for a `repeat`, only one that ends it.
    async fn executor_replies_pending(
        &self,
        record: &[u8; 32],
        peer: &[u8; 32],
        id: &AllowanceId,
        repeat: bool,
    ) -> Result<bool> {
        if self
            .local_get::<DropMark>(&MarkFamily::Replies.key(peer))
            .await?
            .is_some()
        {
            return Ok(true);
        }
        for (_, value) in self
            .local_scan::<KeptMessage>(&key::kept_reply(peer, record, ""))
            .await?
        {
            if holds_executor(value.stored(&self.identity())?.body().kind(), repeat) {
                return Ok(true);
            }
        }
        let notes = key::stored_notes_of(peer);
        for (_, BoundNote { note, message }) in self.local_scan(&notes).await? {
            if !note.placed
                && named_allowance(message.body()) == Some(id)
                && holds_executor(message.body().kind(), repeat)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// [`Paykit::executor_replies_pending`] for the entries the client stored and hasn't
    /// admitted: one of `peer`'s whose Allowance or kind can't be told holds too.
    ///
    /// Every caller asks [`Paykit::unjudged_message`] first, which holds for a message of
    /// `peer` whose sender couldn't be checked or that doesn't read (Paykit spec 8.1,
    /// "Messages not judged yet").
    async fn executor_reply_stored(
        &mut self,
        peer: &[u8; 32],
        id: &AllowanceId,
        repeat: bool,
    ) -> Result<bool> {
        let own = self.identity();
        for info in self.app.parked_entries().await? {
            // One of `peer`'s that doesn't read holds in `unjudged_message` already.
            if !info.readable {
                continue;
            }
            let Some(parked) = self.app.parked_entry(info.stored_id).await? else {
                continue;
            };
            if parked.sender != *peer {
                continue;
            }
            let waits = match parked_message(&parked, &own) {
                Some(message) => {
                    named_allowance(message.body()) == Some(id)
                        && holds_executor(message.body().kind(), repeat)
                }
                // Which Allowance it names can't be told: any may be the one.
                None => parked.message.as_ref().is_none_or(|m| {
                    [
                        Kind::AllowanceProposal,
                        Kind::AllowanceAcceptance,
                        Kind::AllowanceRejection,
                        Kind::AllowanceEnd,
                    ]
                    .into_iter()
                    .any(|kind| m.kind == kind.as_str() && holds_executor(kind, repeat))
                }),
            };
            if waits {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Whether a reply of `kind` not taken yet holds an executor's handoff: any reply to its
/// Allowance, or, for a `repeat`, only one that ends it.
fn holds_executor(kind: Kind, repeat: bool) -> bool {
    !repeat || matches!(kind, Kind::AllowanceEnd | Kind::AllowanceRejection)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transition proof of the write of the ledger `app` holds, as the answer of its batch
    /// gave it.
    async fn ledger_proof(
        app: &Paykit,
        ledger: &[u8; 32],
    ) -> pubky_dispatch_core::chain::TransitionProof {
        use pubky_dispatch_core::chain::TransitionProof;
        let held = app.app().shared_record(ledger).await.unwrap().unwrap();
        let name = pubky_dispatch_core::enc::b64(ledger);
        let own = app.app().own_identity();
        let service = own.service_key_of(held.version.generation).unwrap();
        let evidence = app.app().shared_evidence().await.unwrap();
        let proofs = evidence.ops.iter().filter_map(|kept| kept.proof.as_ref());
        proofs
            .filter_map(|proof| TransitionProof::verify(proof, &service, &app.identity()).ok())
            .find(|proof| {
                proof.body().object == name
                    && proof
                        .record_revision()
                        .is_ok_and(|revision| revision.seq == held.version.version)
            })
            .expect("the ledger's write is kept with its proof")
    }

    #[tokio::test]
    async fn test_spend_keeps_only_the_exact_ledger_its_own_batch_wrote() {
        // The reservation's batch proves the ledger the app holds: it is kept with no request.
        // Then another installation reserves for a payment of its own, and this app reads and
        // accepts that ledger: the copy held is later than the batch's write, valid in itself, and
        // still never taken for it.
        use std::sync::Arc;

        use crate::rail::{Behaviour, FakeRail};
        use crate::testkit::Dispatches;
        use crate::{AppScopes, UserConfirmed};

        let w = Dispatches::new();
        let scopes = AppScopes::new().allowance_execute().build().unwrap();
        let mut payer = Box::pin(w.join(&w.alice, "wallet", scopes)).await;
        let rail = Arc::new(FakeRail::with_clock(w.clock.clone()));
        rail.set_history_payer(payer.identity());
        payer.rail = rail.clone();
        let scopes = AppScopes::new().allowance().request().build().unwrap();
        let mut shop = Box::pin(w.join(&w.bob, "shop", scopes)).await;
        payer.app_mut().invite(&shop.identity()).await.unwrap();
        shop.app_mut().invite(&payer.identity()).await.unwrap();
        let terms = paykit_lib::allowances::AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "100", "period_limits": [],
            "per_payment_amount": null, "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }))
        .unwrap();
        let confirmed = UserConfirmed::new();
        Box::pin(payer.propose_executable_allowance(shop.identity(), terms, confirmed))
            .await
            .unwrap();
        Box::pin(shop.receive(None)).await.unwrap();
        let offer = shop.allowances().await.unwrap().entries.pop().unwrap();
        Box::pin(shop.accept_allowance(&offer.record))
            .await
            .unwrap();
        Box::pin(payer.receive(None)).await.unwrap();
        let allowance = payer.allowances().await.unwrap().entries.pop().unwrap();
        Box::pin(payer.resume_allowance_executor(&allowance.record))
            .await
            .unwrap();
        let mut requests = Vec::new();
        for (value, reference) in [("7", "order-1"), ("3", "order-2")] {
            let endpoint = paykit_lib::PaymentEndpointIdentifier::new("btc-lightning-bolt11");
            let payload = paykit_lib::PaymentEndpointPayload::new("lnbc1invoice");
            let draft = crate::requests::RequestDraft::new(
                paykit_lib::PaymentAmount {
                    value: paykit_lib::Decimal::new(value).unwrap(),
                    asset: paykit_lib::Asset::new("btc").unwrap(),
                },
                paykit_lib::PaymentReference::new(reference).unwrap(),
                paykit_lib::bodies::RequestDestination::Endpoints(
                    [(endpoint.unwrap(), payload.unwrap())].into(),
                ),
            );
            let sent = Box::pin(shop.send_request(payer.identity(), draft)).await;
            requests.push(sent.unwrap().request.unwrap());
        }
        Box::pin(payer.receive(None)).await.unwrap();
        rail.next(Behaviour::Hang);
        let paid = Box::pin(payer.pay_under_allowance(&requests[0], &allowance.record)).await;
        let attempt = paid.outcome.unwrap().attempt_id();

        let entry = payer.journal_entry(&attempt).await.unwrap().unwrap();
        let id = entry.allowance.as_ref().unwrap().id().unwrap();
        let target = ledger_target(&entry.payee, &id);
        let ledger = payer.app().record_key(&target).unwrap();
        let written = ledger_proof(&payer, &ledger).await;
        let sent = w.log().len();
        let proofs = std::slice::from_ref(&written);
        assert!(Box::pin(payer.keep_executor_reply(&entry, proofs))
            .await
            .unwrap());
        assert_eq!(w.log().len(), sent);

        let mut other = Box::pin(w.restored(&w.alice, &mut payer)).await;
        for _ in 0..8 {
            Box::pin(other.receive(None)).await.unwrap();
            // Refused while the restored wallet still lists its records.
            let _ = Box::pin(other.reconcile()).await;
            if Box::pin(other.finish_reconcile()).await.unwrap() != crate::ReconcileFinish::Later {
                break;
            }
        }
        Box::pin(other.resume_allowance_executor(&allowance.record))
            .await
            .unwrap();
        let hold = other.allowance(&allowance.record).await.unwrap().hold;
        Box::pin(other.confirm_allowance_executor(&hold, UserConfirmed::new()))
            .await
            .unwrap();
        // As the devices of one app share their receive keys, so neither pauses.
        let keys = other.app().device_keys();
        payer.app_mut().take_device_keys(keys).await.unwrap();
        w.clock.advance_ms(60_001);
        Box::pin(other.receive(None)).await.unwrap();
        if let Some(held) = other.request(&requests[1]).await.unwrap().held {
            Box::pin(other.confirm_possibly_cancelled(&requests[1], &held, UserConfirmed::new()))
                .await
                .unwrap();
        }
        rail.next(Behaviour::Hang);
        let theirs = Box::pin(other.pay_under_allowance(&requests[1], &allowance.record)).await;
        assert!(theirs.outcome.is_ok(), "{theirs:?}");
        let usage = Box::pin(payer.reconcile_allowance(&allowance.record)).await;
        assert_eq!(usage.unwrap().unwrap().lifetime().as_str(), "10");
        let later = ledger_proof(&payer, &ledger).await;
        assert!(later.record_revision().unwrap().seq > written.record_revision().unwrap().seq);
        assert!(!Box::pin(payer.keep_executor_reply(&entry, proofs))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn test_spend_handoff_without_the_executor_scope_is_withheld_with_no_read() {
        // A payment reserved under an Allowance, in an app that holds `paykit_pay` alone by now:
        // its handoff is withheld, one that ends a wait too, and nothing is asked for.
        use crate::pay::Answered;
        use crate::testkit::Dispatches;
        use crate::AppScopes;

        let w = Dispatches::new();
        let mut entry = crate::journal::tests::paying([2; 32], [3; 32]);
        let revision = ApplicationRef {
            generation: 1,
            seq: 1,
            item_hash: [4; 32],
        };
        let id = AllowanceId::parse("123e4567-e89b-42d3-a456-426614174000").unwrap();
        entry.allowance = Some(JournalAllowance::new(&id, revision));
        let at = web_time::Instant::now();
        let first = |renewed| Handoff::First {
            answered: Answered {
                opened_at_ms: 0,
                wall_ms: 0,
                at,
            },
            blocked_confirmed: false,
            renewed,
            confirmed_for: None,
            handoff_before_ms: None,
        };
        let pay = AppScopes::new().pay().build().unwrap();
        let mut wallet = Box::pin(w.join(&w.alice, "wallet", pay)).await;
        for kind in [first(None), first(Some((60, (0, at))))] {
            let sent = w.log().len();
            assert!(wallet.allowance_to_read(&entry, kind).unwrap().is_none());
            let held = wallet.judge_allowance_read(&entry, kind, None).await;
            assert!(held.unwrap(), "{kind:?}");
            assert_eq!(w.log().len(), sent, "{kind:?}");
        }
        // The executor reads the record beside the others, and by itself only to end a wait.
        let execute = AppScopes::new().allowance_execute().build().unwrap();
        let executor = Box::pin(w.join(&w.alice, "executor", execute)).await;
        let read = |kind| executor.allowance_to_read(&entry, kind).unwrap();
        assert!(read(first(None)).is_some());
        assert!(read(first(Some((60, (0, at))))).is_none());
    }

    #[test]
    fn test_spend_seen_paid_for_its_obligation_and_refuses_another() {
        use crate::journal::{PaidSeen, PaidSource};
        let obligation = [1; 32];
        let seen = |obligation| PaidSeen {
            source: PaidSource::PaidHistory,
            obligation,
            first_seen_ms: 5,
        };
        let attempt = paykit_lib::AttemptId::from_bytes([7; 16]);
        let none = std::collections::BTreeMap::new();
        assert!(!seen_paid_for(&obligation, &none).unwrap());
        let mine = std::collections::BTreeMap::from([(attempt, seen(obligation))]);
        assert!(seen_paid_for(&obligation, &mine).unwrap());
        // A sighting kept for another obligation is a corrupt store, not this one paid.
        let other = std::collections::BTreeMap::from([(attempt, seen([2; 32]))]);
        assert!(matches!(
            seen_paid_for(&obligation, &other),
            Err(crate::PaykitError::Client(
                pubky_dispatch_client::app::AppError::Store(
                    pubky_dispatch_client::store::StoreError::Corrupt
                )
            ))
        ));
    }

    #[test]
    fn test_spend_limit_refusal_waits_while_room_can_come_back_whatever_limit_fails_first() {
        let refusal =
            |limit, period_never, room| limit_refusal(limit, period_never, room).refusal().cloned();
        // A period that rolls, or a reserved entry whose outcome comes back failed, gives the
        // room back with no one acting: the payment waits, whichever limit fails first.
        for (limit, name) in [
            (LimitKind::PeriodAmount, "period_amount"),
            (LimitKind::PeriodCount, "period_count"),
            (LimitKind::Lifetime, "lifetime"),
        ] {
            assert_eq!(
                refusal(limit, None, LifetimeRoom::Automatic),
                Some(Refusal::NotNow(crate::NotNowReason::AllowanceLimit {
                    limit: name.into()
                })),
                "{limit:?}"
            );
            // Nothing reserved could come back: no wait mends it, and the lifetime limit is
            // what makes it final, whichever limit fails first.
            assert_eq!(
                refusal(limit, None, LifetimeRoom::Never),
                Some(Refusal::NotAutomatic(
                    "the lifetime limit has no room".into()
                )),
                "{limit:?}"
            );
        }
        // A period no payment of this size ever fits is final too.
        assert_eq!(
            refusal(
                LimitKind::PeriodAmount,
                Some(LimitKind::PeriodAmount),
                LifetimeRoom::Automatic
            ),
            Some(Refusal::NotAutomatic(
                "the period_amount limit has no room".into()
            ))
        );
    }

    #[test]
    fn test_spend_limit_refusal_names_a_period_limit_that_never_fits() {
        let refusal =
            |limit, period_never, room| limit_refusal(limit, period_never, room).refusal().cloned();
        // The count limit fails first and rolls with its window; the amount limit the payment
        // never fits makes the refusal final.
        assert_eq!(
            refusal(
                LimitKind::PeriodCount,
                Some(LimitKind::PeriodAmount),
                LifetimeRoom::Automatic
            ),
            Some(Refusal::NotAutomatic(
                "the period_amount limit has no room".into()
            ))
        );
        // A period limit that never fits is named before the lifetime limit, the earlier
        // one in Paykit wire 5.5 order.
        assert_eq!(
            refusal(
                LimitKind::PeriodAmount,
                Some(LimitKind::PeriodCount),
                LifetimeRoom::Never
            ),
            Some(Refusal::NotAutomatic(
                "the period_count limit has no room".into()
            ))
        );
        // Nothing final: the payment waits, naming the first limit failing.
        assert_eq!(
            refusal(LimitKind::PeriodCount, None, LifetimeRoom::Automatic),
            Some(Refusal::NotNow(crate::NotNowReason::AllowanceLimit {
                limit: "period_count".into()
            }))
        );
    }

    #[test]
    fn test_spend_period_never_fits_names_the_limit_or_none() {
        use paykit_lib::allowances::AllowanceTerms;
        use paykit_lib::Decimal;
        let never_fits = |period_limits: serde_json::Value, value: &str| {
            let terms = AllowanceTerms::from_json(&serde_json::json!({
                "asset": "btc", "lifetime_amount_limit": "1000", "period_limits": period_limits,
                "per_payment_amount": null, "active_from": null, "expires_at": null,
                "allowed_payment_endpoint_identifiers": null
            }))
            .unwrap();
            period_never_fits(&terms, &Decimal::parse(value).unwrap())
        };
        let day = serde_json::json!({ "kind": "rolling", "every": 1, "unit": "day" });
        let capped = serde_json::json!([
            { "amount_limit": "10", "payment_count_limit": 3, "period": day }
        ]);
        // At or below every amount cap, with room for a payment: nothing is final.
        assert_eq!(never_fits(capped.clone(), "10"), None);
        // Above a period's amount cap.
        assert_eq!(never_fits(capped, "11"), Some(LimitKind::PeriodAmount));
        // A period that admits no payment.
        let none_admitted = serde_json::json!([
            { "amount_limit": null, "payment_count_limit": 0, "period": day }
        ]);
        assert_eq!(never_fits(none_admitted, "1"), Some(LimitKind::PeriodCount));
        // A first period with only a count limit, and a second whose cap is below the value.
        let week = serde_json::json!({ "kind": "rolling", "every": 1, "unit": "week" });
        let two = serde_json::json!([
            { "amount_limit": null, "payment_count_limit": 2, "period": day },
            { "amount_limit": "5", "payment_count_limit": null, "period": week }
        ]);
        assert_eq!(never_fits(two, "6"), Some(LimitKind::PeriodAmount));
        // One period failing both ways names its amount limit, taken before its count.
        let both = serde_json::json!([
            { "amount_limit": "5", "payment_count_limit": 0, "period": day }
        ]);
        assert_eq!(never_fits(both, "6"), Some(LimitKind::PeriodAmount));
        // Two periods that each never fit: the first one is named.
        let first_wins = serde_json::json!([
            { "amount_limit": null, "payment_count_limit": 0, "period": day },
            { "amount_limit": "5", "payment_count_limit": null, "period": week }
        ]);
        assert_eq!(never_fits(first_wins, "6"), Some(LimitKind::PeriodCount));
    }

    /// A payment over both a rolling count limit and the lifetime limit, with nothing
    /// reserved that could come back, is refused for good because of the lifetime limit, so
    /// its reason names that limit (Paykit spec 8.3).
    #[test]
    fn test_spend_final_limit_refusal_names_the_limit_that_makes_it_final() {
        use paykit_lib::allowances::{usage, AllowanceTerms, EntryOutcome, Ledger, LedgerEntry};
        use paykit_lib::{AttemptId, Decimal};
        // 1 to 1000 per payment, at most 2 payments per rolling 2 minutes, lifetime 300.
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "300",
            "per_payment_amount": { "minimum": "1", "maximum": "1000" },
            "period_limits": [{ "amount_limit": null, "payment_count_limit": 2,
                "period": { "kind": "rolling", "every": 2, "unit": "minute" } }],
            "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }))
        .unwrap();
        let t0 = 1_000_000u64;
        let entry = |id: u8| LedgerEntry {
            obligation: [id; 32],
            attempt_id: AttemptId::from_bytes([id; 16]),
            value: Decimal::parse("100").unwrap(),
            asset: paykit_lib::Asset::parse("btc").unwrap(),
            at: t0,
            outcome: Some(EntryOutcome::Done),
        };
        // Two payments of 100 done: count 2 of 2, lifetime 200 of 300.
        let ledger = Ledger {
            entries: vec![entry(1), entry(2)],
            ..Ledger::empty(
                [5; 32],
                AllowanceId::parse("d0efffb7-191b-4709-b6c7-e343af5500b4").unwrap(),
                [9; 32],
            )
        };
        // The same check `check_amount_limits` and `reserve` make.
        let decide = |at: u64, value: &str| {
            let used = usage(&terms, &ledger, &Default::default(), at).unwrap();
            check_spend_limits(&terms, &used, &Decimal::parse(value).unwrap())
                .err()
                .map(|refused| refused.refusal().cloned().unwrap())
        };
        let now = t0 + 1_000;
        let later = t0 + 200_000;
        let lifetime_final = Some(Refusal::NotAutomatic(
            "the lifetime limit has no room".into(),
        ));
        // 100 now is over the count limit only: it waits for the window to roll.
        assert_eq!(
            decide(now, "100"),
            Some(Refusal::NotNow(crate::NotNowReason::AllowanceLimit {
                limit: "period_count".into()
            }))
        );
        // Once the window has rolled, 100 fits and 200 is over the lifetime limit only.
        assert_eq!(decide(later, "100"), None);
        assert_eq!(decide(later, "200"), lifetime_final);
        // 200 now is over both: the count limit fails first, but the lifetime limit is the
        // one that makes the refusal final, so the reason names it.
        assert_eq!(
            decide(now, "200"),
            lifetime_final,
            "a final refusal names the limit that makes it final"
        );
    }

    /// A payment over a used-up count limit in one period and over another period's amount
    /// limit on its own is refused for good because of the amount limit, so its reason names
    /// that limit, though the count limit fails first in Paykit wire 5.5 order (Paykit spec
    /// 8.3).
    #[test]
    fn test_spend_final_limit_refusal_names_a_later_period_limit_that_never_fits() {
        use paykit_lib::allowances::{usage, AllowanceTerms, EntryOutcome, Ledger, LedgerEntry};
        use paykit_lib::{AttemptId, Decimal};
        // At most 1 payment per rolling 2 minutes, at most 5 per rolling week, lifetime 1000.
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "1000", "per_payment_amount": null,
            "period_limits": [
                { "amount_limit": null, "payment_count_limit": 1,
                    "period": { "kind": "rolling", "every": 2, "unit": "minute" } },
                { "amount_limit": "5", "payment_count_limit": null,
                    "period": { "kind": "rolling", "every": 1, "unit": "week" } }
            ],
            "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }))
        .unwrap();
        let t0 = 1_000_000u64;
        // One payment of 1 done: count 1 of 1 in the first period, 1 of 5 in the second.
        let ledger = Ledger {
            entries: vec![LedgerEntry {
                obligation: [1; 32],
                attempt_id: AttemptId::from_bytes([1; 16]),
                value: Decimal::parse("1").unwrap(),
                asset: paykit_lib::Asset::parse("btc").unwrap(),
                at: t0,
                outcome: Some(EntryOutcome::Done),
            }],
            ..Ledger::empty(
                [5; 32],
                AllowanceId::parse("d0efffb7-191b-4709-b6c7-e343af5500b4").unwrap(),
                [9; 32],
            )
        };
        // The same check `check_amount_limits` and `reserve` make.
        let decide = |at: u64, value: &str| {
            let used = usage(&terms, &ledger, &Default::default(), at).unwrap();
            check_spend_limits(&terms, &used, &Decimal::parse(value).unwrap())
                .err()
                .map(|refused| refused.refusal().cloned().unwrap())
        };
        let now = t0 + 1_000;
        let later = t0 + 200_000;
        // 6 now: the first period's count limit fails first, but 6 never fits the second
        // period's amount limit of 5, which makes the refusal final, so the reason names it.
        assert_eq!(
            decide(now, "6"),
            Some(Refusal::NotAutomatic(
                "the period_amount limit has no room".into()
            ))
        );
        // 4 now is under the second cap: it waits for the first window, naming its count limit.
        assert_eq!(
            decide(now, "4"),
            Some(Refusal::NotNow(crate::NotNowReason::AllowanceLimit {
                limit: "period_count".into()
            }))
        );
        // Once the first window has rolled, 4 fits.
        assert_eq!(decide(later, "4"), None);
    }

    #[test]
    fn test_spend_lifetime_room_frees_only_what_is_still_reserved() {
        use paykit_lib::allowances::{
            usage, AllowanceTerms, AttemptEvidence, ClaimState, EntryOutcome, Ledger, LedgerEntry,
        };
        use paykit_lib::{AttemptId, Decimal};
        let terms = AllowanceTerms::from_json(&serde_json::json!({
            "asset": "btc", "lifetime_amount_limit": "100", "period_limits": [],
            "per_payment_amount": null, "active_from": null, "expires_at": null,
            "allowed_payment_endpoint_identifiers": null
        }))
        .unwrap();
        let entry = |id: u8, value: &str, outcome| LedgerEntry {
            obligation: [id; 32],
            attempt_id: AttemptId::from_bytes([id; 16]),
            value: Decimal::parse(value).unwrap(),
            asset: paykit_lib::Asset::parse("btc").unwrap(),
            at: 1_000,
            outcome,
        };
        let evidence = |claim, paid| AttemptEvidence {
            claim: Some(claim),
            paid,
            method_pending: false,
        };
        let room = |entries: &[LedgerEntry], facts: &[(u8, AttemptEvidence)], value: &str| {
            let ledger = Ledger {
                entries: entries.to_vec(),
                ..Ledger::empty(
                    [5; 32],
                    AllowanceId::parse("d0efffb7-191b-4709-b6c7-e343af5500b4").unwrap(),
                    [9; 32],
                )
            };
            let facts: std::collections::HashMap<_, _> = facts
                .iter()
                .map(|(id, fact)| (AttemptId::from_bytes([*id; 16]), *fact))
                .collect();
            let used = usage(&terms, &ledger, &facts, 2_000).unwrap();
            lifetime_room(&terms, &used, &Decimal::parse(value).unwrap())
        };
        use LifetimeRoom::{Automatic, Never, Now};
        // 70 failed by another app, released, and 10 reserved: 40 fits now; 95 fits once
        // the 10 come back.
        let entries = [entry(1, "70", None), entry(2, "10", None)];
        let facts = [
            (1, evidence(ClaimState::Failed { by_owner: false }, false)),
            (2, evidence(ClaimState::Open, false)),
        ];
        assert_eq!(room(&entries, &facts, "40"), Now);
        assert_eq!(room(&entries, &facts, "95"), Automatic);
        assert_eq!(room(&entries, &facts, "101"), Never);
        // 70 the method's history shows paid while its claim is still open, and 10 reserved:
        // the 70 are spent, and 25 waits for the 10; 40 never fits.
        let paid_by_history = [
            (1, evidence(ClaimState::Open, true)),
            (2, evidence(ClaimState::Open, false)),
        ];
        assert_eq!(room(&entries, &paid_by_history, "25"), Automatic);
        assert_eq!(room(&entries, &paid_by_history, "40"), Never);
        // 70 at the method, which reported a failure the claim doesn't show yet: still
        // reserved, and its room may come back, so 50 waits. Whether the method was called
        // makes no difference: a failure there releases too (Paykit spec 8.3, `failed`
        // releases), so a reservation past the call is no longer judged spent.
        let failed_unwritten = [(1, evidence(ClaimState::Open, false))];
        assert_eq!(room(&entries[..1], &failed_unwritten, "50"), Automatic);
        // 80 paid, 50 released and 10 reserved: the released 50 frees nothing more, so 25
        // never fits, and 15 fits once the 10 come back.
        let entries = [
            entry(1, "80", Some(EntryOutcome::Done)),
            entry(2, "50", None),
            entry(3, "10", None),
        ];
        let facts = [
            (2, evidence(ClaimState::Failed { by_owner: false }, false)),
            (3, evidence(ClaimState::Open, false)),
        ];
        assert_eq!(room(&entries, &facts, "25"), Never);
        assert_eq!(room(&entries, &facts, "15"), Automatic);
        // 60 paid, 25 in flight and 10 failed by another app, released: 40 and 30 fit once
        // the 25 come back; 50 never fits.
        let entries = [
            entry(1, "60", Some(EntryOutcome::Done)),
            entry(2, "25", None),
            entry(3, "10", None),
        ];
        let facts = [
            (2, evidence(ClaimState::Open, false)),
            (3, evidence(ClaimState::Failed { by_owner: false }, false)),
        ];
        assert_eq!(room(&entries, &facts, "15"), Now);
        assert_eq!(room(&entries, &facts, "40"), Automatic);
        assert_eq!(room(&entries, &facts, "30"), Automatic);
        assert_eq!(room(&entries, &facts, "50"), Never);
    }

    #[test]
    fn test_spend_pending_conflict_check_waits_and_stops_stay_final() {
        use crate::allowances::shown_status;
        // An accepted Allowance whose record could still establish a conflict waits for
        // the check, with its own reason, not as one not accepted yet.
        assert_eq!(
            status_standing(shown_status(AllowanceStatus::Accepted, true), true),
            Some(Standing::Temporary(execution_held(CONFLICT_CHECK)))
        );
        assert_eq!(
            status_standing(shown_status(AllowanceStatus::Accepted, false), true),
            None
        );
        // An ended, rejected or conflicted record stays final with conflict evidence still
        // unresolved (Paykit spec 8.3).
        for (status, refusal) in [
            (AllowanceStatus::Ended, Refusal::AllowanceEnded),
            (AllowanceStatus::Rejected, Refusal::Rejected),
            (AllowanceStatus::Conflicted, Refusal::AllowanceConflicted),
        ] {
            assert_eq!(
                status_standing(shown_status(status, true), true),
                Some(Standing::Final(refusal))
            );
        }
    }

    #[test]
    fn test_spend_removed_consent_refuses_as_its_end() {
        // A removal refuses as the status path refuses the same end (Paykit spec 8.3).
        assert_eq!(removed_refusal(ConsentEnd::Ended), Refusal::AllowanceEnded);
        assert_eq!(
            removed_refusal(ConsentEnd::Conflicted),
            Refusal::AllowanceConflicted
        );
        assert_eq!(removed_refusal(ConsentEnd::Rejected), Refusal::Rejected);
        assert!(matches!(
            removed_refusal(ConsentEnd::HandedOff),
            Refusal::Usage(_)
        ));
    }
}
