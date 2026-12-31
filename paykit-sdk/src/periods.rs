//! Recurring requests' Billing Periods (Paykit spec 8.2; Paykit wire 4.4, 4.9, 5.3): the
//! payee's period details, the period records of both sides, and the views of a
//! subscription's periods.
//!
//! - **Period details** are sent by a payee app that holds the request's record, once the
//!   payer has accepted the subscription, as v0.1's quotes were: the app writes them into its
//!   `payee_activity` period record in the batch that queues them, conditioned on the version
//!   it read, so its other own apps can credit a proof that names them, and it sends none
//!   the record has no room for ([`Paykit::send_period_details`]).
//! - **A period record** keeps every details of its period, none replacing another; the
//!   proof of the period and its receipt go there too, never into the request record
//!   (Paykit wire 5.3 "Binding"). The payer stores details only for a subscription it
//!   accepted and that runs, and only for a period not shown paid that is the next to
//!   start, or one started whose payment deadline hasn't passed, or, without one, one of the
//!   16 latest to have started ([`stores_details`]); the payee sends them only for such a
//!   period.
//! - **Views:** a request's view lists the period records the app holds for it
//!   ([`PeriodView`]), each with its details, latest first.

use std::collections::HashMap;
use std::future::Future;

use paykit_lib::bodies::{period_details_order, PaymentRequest, PeriodDetails, RequestDestination};
use paykit_lib::derive::natural_key;
use paykit_lib::history::billing_period_date;
use paykit_lib::kinds::Kind;
use paykit_lib::periods::{automatic_window_end, BillingPeriod, PeriodRef};
use paykit_lib::records::{
    ActivityRecord, ActivitySide, RecordBinding, StoredMessage, MAX_ATTEMPTED_PERIODS,
};
use paykit_lib::{AttemptId, Body, PaymentEndpointIdentifier, Rate};
use pubky_dispatch_client::app::{
    Initiator, KeptReason, PeerIdentity, RecordContent, RecordRead, SharedRecord,
};
use pubky_dispatch_core::claims::{ClaimStatus, ClaimView, Outcome};
use pubky_dispatch_core::http::ErrorCode;
use pubky_dispatch_core::ops::{Condition, OpKind};

use crate::activity::{ActivityTarget, Role};
use crate::app_records::PublicAppFailure;
use crate::destination::Clocks;
use crate::divergent::Pause;
use crate::error::{PaykitError, Refusal, Result};
use crate::executor::AllowanceReservation;
use crate::heap::on_heap;
use crate::history::{note_decides, read_deleted, request_decides, Absent};
use crate::journal::{JournalEntry, KeptAmount, KeptPeriod, Stage};
use crate::pay::{
    request_ended, BlockedPayment, Chosen, CommitOutcome, ExecutionMode, ExecutorAuthorizer,
    ExecutorContext, ExecutorDecision, Found, Named, PayOptions, PayResult, Plan, Planned, Pricing,
    Reads, StagedAttempt, StagedCommit,
};
use crate::paykit::Paykit;
use crate::rail::ShownProof;
use crate::receipts::{period_request_target, received_receipt, ReceivedReceipt};
use crate::records::{conflict, KeptMessage, WrittenWith};
use crate::requests::{
    accepted, cancelled, expiry_deadline, payment_ended, read_failure, refuse_blocked_acceptance,
    rejected, request_of, says_nothing_now, MessageDelivery, RequestRef, SentMessage,
};

/// How many times a payee's write of period details is built again after its record changed
/// meanwhile.
const WRITE_TRIES: usize = 3;

/// Period details as the views show them (Paykit wire 4.9): no endpoint payload.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PeriodDetailsView {
    /// The message ID.
    pub msg_id: String,
    /// The payee app that sent them, which owns their endpoints.
    pub app_id: [u8; 16],
    /// Their signed `created_at`; their rates apply from it, cut to whole seconds.
    pub created_at_ms: u64,
    /// Until when they are valid.
    pub expires_at_ms: u64,
    /// The identifiers of the period's destination, empty for details with rates only.
    pub endpoint_ids: Vec<PaymentEndpointIdentifier>,
    /// The period's conversion rates, empty for details with a destination only.
    pub rates: Vec<Rate>,
}

/// What the host authorizes for this own-policy Billing Period (Paykit spec 7.2, 8.2).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PeriodPrice<'a> {
    /// Pay an eligible endpoint in the requested asset at the requested amount.
    /// A destination priced by a signed rate still needs its own authorization.
    RequestedAmount,
    /// Return the signed rate quote for this endpoint, or a refusal. This choice
    /// never opens an attempt, pays a plain endpoint or asks for a Private Payment List.
    QuoteFor(PaymentEndpointIdentifier),
    /// Pay only this exact quote, authorized by the user or their bounded policy.
    AtRate(&'a crate::PricedPayment),
}

/// One Billing Period of a recurring request, from the period record the app holds (Paykit
/// wire 5.3), or, on the payer's side, one attempted with no record the app can read that is
/// or may be paid. Also, on both sides, one the request's record notes as paid whose own record
/// isn't here ([`PeriodView::record_unread`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PeriodView {
    /// The record key of the period record, also where none is written yet.
    pub record: [u8; 32],
    /// The Billing Period.
    pub billing_period: PeriodRef,
    /// Every period details the record holds that is valid against its request, latest
    /// first (Paykit wire 4.9, 5.3): the latest is the payer's default, and each stays valid
    /// until its own expiry. Details invalid against the request aren't shown.
    pub details: Vec<PeriodDetailsView>,
    /// The record holds a proof of the period's payment, credited or not. The payer's also
    /// where the period's claim is SETTLED or this app keeps that it was paid, as a one-time
    /// request shows with [`crate::RequestStatus::Paid`] (Paykit spec 7.1). On both sides also
    /// where the request's record notes that it was paid (Paykit spec 6.1, "Paid periods").
    pub paid: bool,
    /// The period is shown paid, on the payee's side credited, by the note in its request's
    /// record alone: its own record moved to the user's Homeserver, and what that held can't be
    /// read now (Paykit spec 6.1, "Paid periods"). What `details`, `receipt` and `allowance` lack
    /// then says nothing: show the period as paid and its details as not readable now, never a
    /// receipt as still to come. There is nothing to do for it.
    pub record_unread: bool,
    /// The payer's: the period isn't shown paid, but a payment of it may have been made or
    /// may still be: an own app's attempt is open, or its outcome isn't known, as a one-time
    /// request shows with [`crate::RequestStatus::MayBePaid`] (Paykit spec 7.2, 7.3). Or its
    /// record, or its request's, may have been moved to the Homeserver with that in it (Paykit
    /// spec 6.1, "Not here"). It stays set after a cancellation until the attempt's outcome
    /// (Paykit spec 8.2, "Ending"), and for a `failed` attempt of another own app, whose own
    /// payment method alone answers for it (Paykit spec 7.1). Never set on the payee's side.
    pub may_be_paid: bool,
    /// The payer's: this app is paying the period now, as a one-time request shows with
    /// [`crate::RequestStatus::BeingPaidHere`]: its own attempt is open, and no restore left it
    /// in doubt (Paykit spec 7.2). [`PeriodView::may_be_paid`] is set then too. Never set on
    /// the payee's side.
    pub being_paid_here: bool,
    /// The payee issued a receipt for this period. The payee shows the credit
    /// once it holds the signed proof the receipt confirms, or once a history file or
    /// the settlement's mark shows the credit of a record that moved (Paykit spec 6.1).
    /// The payer can see the payee's receipt before it holds the proof (Paykit wire 4.11).
    /// The payee's also where the request's record notes the period.
    pub credited: bool,
    /// The receipt shown for the credit. `None` where only a file or a mark shows that.
    pub receipt: Option<ReceivedReceipt>,
    /// The payer's: the record key of the Allowance the period was paid under
    /// ([`crate::AllowanceView::record`]), as the proof the record holds names it, as
    /// [`crate::RequestView::allowance`] is for a one-time request. Never set on the payee's
    /// side.
    pub allowance: Option<[u8; 32]>,
    /// The payer's: the proof the payment method gave of the payment, as
    /// [`crate::RequestView::proof`] is for a one-time request. Never set on the payee's side,
    /// where [`crate::Rail`] checks it.
    pub proof: Option<ShownProof>,
}

impl PeriodView {
    /// A period with no record, whose key is `record`.
    pub(crate) fn unrecorded(record: [u8; 32], billing_period: PeriodRef) -> Self {
        Self {
            record,
            billing_period,
            details: Vec::new(),
            paid: false,
            record_unread: false,
            may_be_paid: false,
            being_paid_here: false,
            credited: false,
            receipt: None,
            allowance: None,
            proof: None,
        }
    }

    /// Show the period as its request's record notes it, on `side`: paid, for a payee credited,
    /// whatever the record this app holds of it lacks.
    fn note(&mut self, side: ActivitySide) {
        let shown = match side {
            ActivitySide::Payer => self.paid,
            ActivitySide::Payee => self.credited,
        };
        self.record_unread = !shown;
        self.paid = true;
        self.credited |= side == ActivitySide::Payee;
    }
}

/// The period details `record` holds that are valid against `request`, the request of its
/// Billing Period (Paykit wire 4.9, 5.3). A reader of a period record ignores the others, for
/// any reason of wire 4.9, such as rates under a request without `per_period` conversion
/// terms, or a sender the request's label doesn't let send them (Paykit spec 3.4): nothing
/// shows them or pays by them.
pub(crate) fn valid_details<'a>(
    record: &'a ActivityRecord,
    request: &PaymentRequest,
) -> Vec<&'a StoredMessage> {
    record
        .details()
        .into_iter()
        .filter(|stored| match stored.body() {
            Body::PaymentPeriodDetails(details) => {
                details.check_against(request).is_ok() && stored.check_payee_sender(request).is_ok()
            }
            _ => false,
        })
        .collect()
}

/// A request's endpoints apply to every occurrence or just the first (Paykit spec 8.2).
pub(crate) fn needs_period_destination(
    request: &PaymentRequest,
    period: PeriodRef,
) -> Result<bool> {
    let first = request
        .recurrence
        .as_ref()
        .ok_or_else(PaykitError::corrupt)?
        .first()?;
    Ok(request.per_period_endpoints && period != PeriodRef::from(first))
}

/// A later destination must be supplied by the app named in the original request.
pub(crate) fn destination_app_permitted(request: &PaymentRequest, app: [u8; 16]) -> bool {
    !matches!(&request.destination, RequestDestination::RequiredApp(required) if *required != app)
}

/// `error`, the refusal of a period's last destination, with the note, when
/// `device_clock_behind`, that eligible period details expired only by the service's time,
/// so their destination wasn't tried (Paykit spec 7.2).
fn with_clock_note(error: PaykitError, device_clock_behind: bool) -> PaykitError {
    const NOTE: &str = "; details expired by the service's time: the device clock is behind it";
    match error.refusal() {
        Some(Refusal::NoDestination(why)) if device_clock_behind => {
            Refusal::NoDestination(format!("{why}{NOTE}")).into()
        }
        Some(Refusal::UnsupportedEndpoint(why)) if device_clock_behind => {
            Refusal::UnsupportedEndpoint(format!("{why}{NOTE}")).into()
        }
        _ => error,
    }
}

/// The refusal of a period with its own destination that no signed details give it.
fn no_period_destination() -> PaykitError {
    Refusal::NoDestination(
        "Paykit spec 8.2: no current signed details carry an eligible period destination".into(),
    )
    .into()
}

/// What the destination of a Billing Period's payment is taken from (Paykit spec 8.2).
struct PeriodPayment<'a> {
    request: RequestRef,
    period: PeriodRef,
    stored: &'a StoredMessage,
    body: &'a PaymentRequest,
    /// The period's valid signed details.
    details: Vec<&'a StoredMessage>,
    /// Whether the period is paid to the endpoints of its own signed details
    /// ([`needs_period_destination`]).
    own_destination: bool,
    /// Whether the subscription isn't accepted yet: only a preview goes on without.
    unanswered: bool,
    by: Initiator,
}

impl<'a> PeriodPayment<'a> {
    /// The messages whose destination the payment tries, in order: the request, or for a
    /// period with its own destination the signed details eligible for it, latest first; and
    /// whether some expired only by the service's time, when the user is told the device
    /// clock is behind it. A period details' destination is used while neither clock is at
    /// its expiry (Paykit spec 7.2).
    fn candidates(&self, clocks: Clocks, options: &PayOptions) -> (Vec<&'a StoredMessage>, bool) {
        if !self.own_destination {
            return (vec![self.stored], false);
        }
        let named = options.selected_period_rate();
        // Eligible as this period's destination, expired or not, by expiry.
        let eligible = |signed: &'a StoredMessage| match signed.body() {
            Body::PaymentPeriodDetails(detail)
                if detail.payment_endpoints.is_some()
                    && destination_app_permitted(self.body, signed.cert().app_id())
                    && named.is_none_or(|id| id == signed.message().msg_id) =>
            {
                Some((signed, detail.expires_at))
            }
            _ => None,
        };
        let mut current = Vec::new();
        let mut device_clock_behind = false;
        for (signed, expires_at) in self.details.iter().copied().filter_map(eligible) {
            if !clocks.past(expires_at) {
                current.push(signed);
            } else if expires_at > clocks.device {
                device_clock_behind = true;
            }
        }
        current.sort_by(|a, b| period_details_order(b.message(), a.message()));
        (current, device_clock_behind)
    }

    /// Whether `error` says one signed details give the payment no destination it can use, so
    /// the earlier ones are tried.
    fn tries_earlier(&self, error: &PaykitError) -> bool {
        self.own_destination
            && matches!(
                error.refusal(),
                Some(Refusal::NoDestination(_) | Refusal::UnsupportedEndpoint(_))
            )
    }
}

/// The signed rate interval of period details (Paykit wire 4.9), without a payer or
/// payee time policy. Callers first validate the details against their request and use
/// the interval only when the selected payment is priced by these rates.
pub(crate) fn rate_window(details: &StoredMessage) -> Option<(u64, u64)> {
    let Body::PaymentPeriodDetails(body) = details.body() else {
        return None;
    };
    Some((
        paykit_lib::periods::rates_start(details.message().created_at_ms),
        body.expires_at,
    ))
}

/// Whether both payer clocks are inside the signed rate interval (Paykit wire 4.9).
pub(crate) fn rates_current(details: &StoredMessage, device: u64, service: Option<u64>) -> bool {
    rate_window(details).is_some_and(|(start, end)| {
        service
            .is_some_and(|time| paykit_lib::periods::payer_may_use_rates(start, end, device, time))
    })
}

/// A requested payment must belong to the signed request and its payer. A bound
/// activity already requires all its signed messages to name the same occurrence;
/// the record key alone identifies only the start of a Billing Period (Paykit wire 4.4, 5.3).
pub(crate) fn request_for_payment<'a>(
    parent: &'a ActivityRecord,
    record: &ActivityRecord,
    binding: &RecordBinding,
) -> Option<(&'a StoredMessage, &'a PaymentRequest)> {
    let (signed, request) = request_of(parent)?;
    let hash = match binding {
        RecordBinding::Request { request_hash } if !request.is_recurring() => request_hash,
        RecordBinding::Period {
            request_hash,
            billing_period,
        } => {
            request.named_period(billing_period).ok()?;
            request_hash
        }
        _ => return None,
    };
    (parent.counterparty == record.counterparty && signed.hash() == *hash)
        .then_some((signed, request))
}

/// The view of a period record, `record` held at `key`, of a Billing Period of `request`;
/// `None` for a record of another kind. It shows only the details valid against `request`
/// ([`valid_details`]).
fn period_view(
    key: [u8; 32],
    record: &ActivityRecord,
    request: &PaymentRequest,
) -> Option<PeriodView> {
    let Ok(RecordBinding::Period { billing_period, .. }) = record.binding() else {
        return None;
    };
    let mut held = valid_details(record, request);
    held.sort_by(|a, b| period_details_order(b.message(), a.message()));
    let details = held
        .into_iter()
        .filter_map(|stored| {
            let Body::PaymentPeriodDetails(body) = stored.body() else {
                return None;
            };
            Some(PeriodDetailsView {
                msg_id: stored.message().msg_id.clone(),
                app_id: stored.message().from.app_id,
                created_at_ms: stored.message().created_at_ms,
                expires_at_ms: body.expires_at,
                endpoint_ids: body
                    .payment_endpoints
                    .iter()
                    .flat_map(|e| e.keys().cloned())
                    .collect(),
                rates: body.rates.clone().unwrap_or_default(),
            })
        })
        .collect();
    // The request's reference stays on the request's view.
    let receipt = received_receipt(key, record, Some(request)).map(|receipt| ReceivedReceipt {
        payment_reference: None,
        ..receipt
    });
    Some(PeriodView {
        record: key,
        billing_period,
        details,
        paid: record.shows_paid(),
        record_unread: false,
        may_be_paid: false,
        being_paid_here: false,
        credited: receipt.is_some(),
        receipt,
        allowance: None,
        proof: None,
    })
}

/// The period records that belong to the signed request in `parent`, in period order.
pub(crate) fn period_views(
    held: &[([u8; 32], ActivityRecord)],
    parent: &ActivityRecord,
) -> Vec<PeriodView> {
    let mut views: Vec<PeriodView> = held
        .iter()
        .filter_map(|(key, record)| {
            let (_, request) = request_for_payment(parent, record, &record.binding().ok()?)?;
            period_view(*key, record, request)
        })
        .collect();
    views.sort_by_key(|v| v.billing_period.starts_at);
    views
}

/// The most noted periods a view lists, the latest ones: more than a subscription paid every day
/// has after 25 years. It bounds what a range an own app wrote wrong can cost.
const NOTED_PERIODS_SHOWN: usize = 10_000;

/// Show in `views`, those of the periods whose records the app holds, every period that the
/// request's record `parent` notes as paid (Paykit spec 6.1, "Paid periods"). `key` gives the
/// key of the record of one that has none here.
pub(crate) fn show_noted(
    views: &mut Vec<PeriodView>,
    parent: &ActivityRecord,
    key: impl Fn(&PeriodRef) -> Result<[u8; 32]>,
) -> Result<()> {
    let recurrence = request_of(parent).and_then(|(_, request)| request.recurrence.as_ref());
    let Some(recurrence) = recurrence.filter(|_| !parent.paid_periods.is_empty()) else {
        return Ok(());
    };
    let held = views.iter().enumerate();
    let held: HashMap<u64, usize> = held
        .map(|(at, view)| (view.billing_period.start_secs(), at))
        .collect();
    for period in parent.paid_periods.periods(recurrence, NOTED_PERIODS_SHOWN) {
        let at = held.get(&period.start_secs()).copied();
        if let Some(view) = at.and_then(|at| views.get_mut(at)) {
            view.note(parent.side);
            continue;
        }
        let period = period.into();
        let mut view = PeriodView::unrecorded(key(&period)?, period);
        view.note(parent.side);
        views.push(view);
    }
    views.sort_by_key(|view| view.billing_period.starts_at);
    Ok(())
}

/// The Billing Period a proof names, when `request` is recurring and the period is one of its
/// own (Paykit wire 4.4): `Ok(None)` for a proof that names none.
///
/// # Errors
///
/// A period that isn't one of the request's, or one named for a one-time request.
pub(crate) fn named_period(
    request: &PaymentRequest,
    stored: &StoredMessage,
) -> std::result::Result<Option<PeriodRef>, paykit_lib::Error> {
    match stored.body().billing_period() {
        None if request.is_recurring() && matches!(stored.body(), Body::PaymentProof(_)) => {
            Err(paykit_lib::Error::Invalid(
                "Paykit wire 4.10: a proof of a recurring request names its Billing Period".into(),
            ))
        }
        None => Ok(None),
        Some(named) => Ok(Some(request.named_period(named)?.into())),
    }
}

/// How many of the latest Billing Periods to have started take period details on a request
/// without a payment deadline (Paykit spec 8.2): a payer that fell behind can still pay an
/// earlier one.
pub(crate) const STARTED_PERIODS_WITH_DETAILS: i64 = 16;

/// Whether a Billing Period takes period details now ([`takes_details`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Window {
    /// It does: the payee sends them, and the payer stores them.
    Takes,
    /// It doesn't: the payee refuses them, and the payer takes them with no effect.
    Closed,
    /// No service time is verified yet, so which periods have started can't be told: the
    /// payee refuses them for now, and the payer holds them until a time is verified, never
    /// taking them with no effect on a time it hasn't verified.
    NoTime,
}

/// Whether the payer stores the period details `stored` for the request `record` holds
/// (Paykit spec 8.2), `period` the payer's period record of the period they name, if it
/// reads and binds: the one rule every path that stores them follows: at receive, once a
/// request record comes for details kept before it, and when a write the Dispatch refused is
/// made later.
///
/// - **A subscription running:** only for a request the payer accepted, as v0.1 holds
///   details before acceptance invalid, and that neither side rejected or cancelled, nor
///   is `stopped` by a cancellation the app keeps and hasn't placed yet
///   ([`crate::Paykit::kept_stop`]): a subscription that runs no more has no periods to pay.
/// - **A period not paid**, by its record or by the note in the request's (Paykit spec 6.1).
/// - **A period that takes details** on `t`, the highest service time verified
///   ([`takes_details`]). So a payee can make the payer hold period records only for
///   periods it may still pay.
///
/// # Errors
///
/// As [`takes_details`].
pub(crate) fn stores_details(
    record: &ActivityRecord,
    period: Option<&ActivityRecord>,
    stored: &StoredMessage,
    t: Option<u64>,
    stopped: bool,
) -> std::result::Result<Window, paykit_lib::Error> {
    if record.response.is_none() || rejected(record) || cancelled(record) || stopped {
        return Ok(Window::Closed);
    }
    let Some((_, request)) = request_of(record) else {
        return Ok(Window::Closed);
    };
    let Some(Ok(named)) = stored
        .body()
        .billing_period()
        .map(|named| request.named_period(named))
    else {
        return Ok(Window::Closed);
    };
    let noted = record.paid_periods.notes(named.start_secs());
    let paid = noted || period.is_some_and(ActivityRecord::shows_paid);
    takes_details(request, &named, paid, t)
}

/// Whether `period` of the recurring `request` takes period details on `t`, the highest
/// service time verified (Paykit spec 8.2): a period not shown `paid` that is the next to
/// start, or one that has started and, with a payment deadline, whose deadline hasn't
/// passed, or, without one, is one of the [`STARTED_PERIODS_WITH_DETAILS`] latest to have
/// started. The deadline is the last instant an attempt on the period is taken: the
/// attempt's `deadline` is the millisecond after it ([`PaymentRequest::attempt_deadline`],
/// Paykit spec 7.1), so its own millisecond takes details. The payee sends details only for
/// such a period, and the payer stores them only for one, by this same rule. With no time
/// verified yet, which periods have started can't be told, as for every time the SDK judges
/// on the service's clock, never on the device's: [`Window::NoTime`], for a period not
/// shown paid.
///
/// # Errors
///
/// [`paykit_lib::Error::Invalid`] for a payment deadline past 64 bits, which only a
/// caller's own value holds ([`PaymentRequest::attempt_deadline`]).
pub(crate) fn takes_details(
    request: &PaymentRequest,
    period: &BillingPeriod,
    paid: bool,
    t: Option<u64>,
) -> std::result::Result<Window, paykit_lib::Error> {
    let Some(recurrence) = request.recurrence.as_ref() else {
        return Ok(Window::Closed);
    };
    let Ok(first) = recurrence.first() else {
        return Ok(Window::Closed);
    };
    if paid {
        return Ok(Window::Closed);
    }
    let Some(t) = t else {
        return Ok(Window::NoTime);
    };
    let open = |takes: bool| {
        if takes {
            Window::Takes
        } else {
            Window::Closed
        }
    };
    if t < first.starts_at {
        return Ok(open(period.index == first.index));
    }
    // The latest period to have started, the request's last once it has ended. When `t`
    // overflows the recurrence horizon, clamp to the finite last period or fail closed.
    let last = recurrence.last().ok().flatten().map(|last| last.index);
    let k = match recurrence.rule().index_at(t) {
        Ok(k) => last.map_or(k, |last| k.min(last)),
        Err(_) => match last {
            Some(last) => last,
            None => return Ok(Window::Closed),
        },
    };
    if k < first.index {
        return Ok(open(period.index == first.index));
    }
    if Some(period.index) == k.checked_add(1) {
        return Ok(Window::Takes);
    }
    if period.index > k {
        return Ok(Window::Closed);
    }
    Ok(open(match request.attempt_deadline(Some(period))? {
        Some(deadline) => t < deadline,
        None => k.saturating_sub(period.index) < STARTED_PERIODS_WITH_DETAILS,
    }))
}

/// The natural key of the period record of `request_hash`'s Billing Period `period`, the
/// request `payee`'s (Paykit wire 5.3).
pub(crate) fn period_key(payee: &[u8; 32], request_hash: &[u8; 32], period: &PeriodRef) -> Vec<u8> {
    natural_key::period_record(payee, request_hash, period.start_secs())
}

/// The refusal of period details for an old Billing Period whose record isn't here and may
/// have been moved: it may show the period paid (Paykit spec 6.1, "Not here").
fn period_record_moved() -> PaykitError {
    Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(
        "Paykit spec 6.1: the period's record may have been moved",
    ))
    .into()
}

/// The refusal of a write over a period record held as a value the app can't read: never
/// written over, it waits to be rewritten or recovered (Paykit spec 8.1; Paykit wire 5.3).
fn period_record_unread() -> PaykitError {
    Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(
        "Paykit wire 5.3: the period record held doesn't read",
    ))
    .into()
}

/// [`Paykit::request_record_not_open`] for the request record's content as held.
fn not_open_refusal(held: Option<&RecordContent>) -> Refusal {
    if held.is_some_and(crate::hold::awaits_key) {
        Refusal::NotNow(crate::NotNowReason::ValueAwaitsKey)
    } else {
        Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(
            "Paykit wire 5.3: the period's request record is held but not open",
        ))
    }
}

/// `read`, the record a read of a period's or its request's shows now, or the refusal of what
/// needs it where the read shows nothing of it.
fn shown_now(
    read: std::result::Result<Option<ActivityRecord>, KeptReason>,
) -> Result<Option<ActivityRecord>> {
    read.map_err(|reason| match reason {
        KeptReason::DispatchRefused { .. } => period_record_unread(),
        reason => read_failure(&reason).unwrap_or_else(period_record_unread),
    })
}

/// Period records with their keys, by the key of the request record they belong to.
pub(crate) type PeriodsByRequest = HashMap<[u8; 32], Vec<([u8; 32], ActivityRecord)>>;

impl Paykit {
    /// Open against the held write, or check the service before creating a period at zero.
    /// With [`Reads::Only`] a record not held is none: nothing is read.
    async fn period_payment_base(
        &mut self,
        target: &ActivityTarget,
        reads: Reads,
    ) -> Result<Option<ActivityRecord>> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        if let Some(held) = held.filter(|held| held.content != RecordContent::Deleted) {
            return self.checked_period_activity(target, &held).map(Some);
        }
        if reads == Reads::Only {
            return Ok(None);
        }
        Box::pin(self.current_period_activity(target, None)).await
    }

    /// Recheck the parent's and period's payment restrictions before calling the method.
    /// A newer service view cannot clear an unconfirmed divergence the app already saw.
    pub(crate) async fn current_period_activity(
        &mut self,
        target: &ActivityTarget,
        crossing_payee: Option<[u8; 32]>,
    ) -> Result<Option<ActivityRecord>> {
        shown_now(self.read_period_activity(target, crossing_payee).await?)
    }

    /// The parent's or period's record at `target` as the Dispatch holds it now, whatever the
    /// copy held shows. `None` where the Dispatch holds none.
    pub(crate) async fn activity_now(
        &mut self,
        target: &ActivityTarget,
    ) -> Result<Option<ActivityRecord>> {
        shown_now(self.read_activity_now(target).await?)
    }

    /// Whether the copy the app holds of the parent's or period's record at `target` is the
    /// Dispatch's and can be judged ([`Paykit::judge_handoff`]), after `read`, the one read of it
    /// for a handoff of a Billing Period (Paykit spec 8.2; 14, "Payment checks"): not for a
    /// record that isn't there, was deleted or doesn't read.
    ///
    /// # Errors
    ///
    /// The read's failure, which shows nothing of the record, and the store's.
    pub(crate) fn period_shown_for_handoff(
        &self,
        target: &ActivityTarget,
        read: Result<RecordRead>,
    ) -> Result<bool> {
        match read.and_then(|read| self.activity_shown(target, read)) {
            Ok(Ok(record)) => Ok(record.is_some()),
            Ok(Err(reason)) => Err(read_failure(&reason).unwrap_or_else(period_record_unread)),
            Err(PaykitError::Refused(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The record at `target` as the app holds it, judged as one read now is. `None` for one
    /// the app holds no copy of, found gone or read a delete of.
    pub(crate) async fn held_period_activity(
        &self,
        target: &ActivityTarget,
    ) -> Result<Option<ActivityRecord>> {
        let key = self.activity_key(target)?;
        let held = self.app.shared_record(&key).await?;
        let Some(held) = held.filter(|held| !crate::history::read_deleted(held)) else {
            return Ok(None);
        };
        if self.record_gone(&key).await? {
            return Ok(None);
        }
        self.checked_period_activity(target, &held).map(Some)
    }

    /// [`Paykit::current_period_activity`], with the reason of a read that shows nothing of
    /// the record now.
    async fn read_period_activity(
        &mut self,
        target: &ActivityTarget,
        crossing_payee: Option<[u8; 32]>,
    ) -> Result<std::result::Result<Option<ActivityRecord>, KeptReason>> {
        if let Some(record) = self.period_ended_as_held(target, crossing_payee).await? {
            return Ok(Ok(Some(record)));
        }
        self.read_activity_now(target).await
    }

    /// The record at `target` as the app holds it, when that copy alone shows the payment ended,
    /// so that nothing has to be read. `None` for a record to read.
    ///
    /// # Errors
    ///
    /// A copy held that can't be judged, or that pauses the payment.
    pub(crate) async fn period_ended_as_held(
        &mut self,
        target: &ActivityTarget,
        crossing_payee: Option<[u8; 32]>,
    ) -> Result<Option<ActivityRecord>> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        let Some(held) = held.filter(|held| held.content != RecordContent::Deleted) else {
            return Ok(None);
        };
        let record = self.checked_period_activity(target, &held)?;
        self.pause_of(&held).await?;
        Ok(payment_ended(&record, crossing_payee).then_some(record))
    }

    async fn read_activity_now(
        &mut self,
        target: &ActivityTarget,
    ) -> Result<std::result::Result<Option<ActivityRecord>, KeptReason>> {
        let read = Box::pin(self.app.read_record_fresh(&target.record_target())).await?;
        self.activity_shown(target, read)
    }

    /// What `read`, a fresh read of the record at `target`, shows of it, or the reason of one
    /// that shows nothing now.
    fn activity_shown(
        &self,
        target: &ActivityTarget,
        read: RecordRead,
    ) -> Result<std::result::Result<Option<ActivityRecord>, KeptReason>> {
        if let RecordRead::Kept { reason, .. } = &read {
            if let Some(stop) = crate::pay::kept_read_stop(reason) {
                return Err(stop);
            }
        }
        let held = match read {
            // Not here: what that says of a payment is judged where one is planned
            // ([`Paykit::absent`]).
            read if crate::history::shows_none(&read) => return Ok(Ok(None)),
            RecordRead::Fresh(held) => held,
            RecordRead::Kept {
                reason:
                    reason @ (KeptReason::Unreachable(_)
                    | KeptReason::Inconclusive
                    | KeptReason::DispatchRefused { .. }),
                ..
            } => return Ok(Err(reason)),
            _ => return Err(period_record_unread()),
        };
        self.checked_period_activity(target, &held)
            .map(|record| Ok(Some(record)))
    }

    /// The period or request record `held` at `target`, a write the app took and that reads.
    fn checked_period_activity(
        &self,
        target: &ActivityTarget,
        held: &SharedRecord,
    ) -> Result<ActivityRecord> {
        if crate::hold::awaits_key(&held.content) {
            return Err(crate::hold::value_awaits_key());
        }
        let not_taken = held.not_taken && !crate::history::is_over_a_delete(held);
        if held.flagged || not_taken || held.different_write_at_held_version {
            return Err(period_record_unread());
        }
        let record = self
            .read_activity(target, Some(held))
            .ok_or_else(period_record_unread)?;
        Ok(record)
    }

    /// The payer's period records as the app shows them, with their keys, by the request they
    /// belong to; [`period_views`] shows them.
    pub(crate) async fn payer_periods(&self) -> Result<PeriodsByRequest> {
        let filed = self.filed_records(ActivitySide::Payer).await?;
        let bound = self.read_payer_records(filed).await?.bound;
        self.group_periods(bound.iter().map(|one| (one.key, None, &one.record)))
    }

    /// The period records among `bound`, records each bound at its key under the label its
    /// policy gives it, by the request record they belong to ([`Paykit::payer_periods`]).
    pub(crate) fn group_periods<'a>(
        &self,
        bound: impl Iterator<Item = ([u8; 32], Option<&'a paykit_lib::Label>, &'a ActivityRecord)>,
    ) -> Result<PeriodsByRequest> {
        let own = self.identity();
        let mut out = PeriodsByRequest::new();
        for (key, label, record) in bound {
            if let Some(parent) = period_request_target(record, &own, label) {
                out.entry(self.activity_key(&parent)?)
                    .or_default()
                    .push((key, record.clone()));
            }
        }
        Ok(out)
    }

    /// The parent of a billed period, using the request hash in its signed messages.
    pub(crate) fn payee_period_parent(
        &self,
        target: &ActivityTarget,
        bound: &ActivityRecord,
    ) -> Option<ActivityTarget> {
        period_request_target(bound, &self.identity(), target.label().as_ref())
    }

    /// The payee's request record a record at `target`, `bound`, belongs to: itself for a
    /// request record, the one of its request, under the same label, for a period record.
    pub(crate) async fn payee_request_record(
        &self,
        target: &ActivityTarget,
        bound: &ActivityRecord,
    ) -> Result<Option<ActivityRecord>> {
        if bound.request.is_some() {
            return Ok(Some(bound.clone()));
        }
        let Some(request) = self.payee_period_parent(target, bound) else {
            return Ok(None);
        };
        let held = self.credit_input(&self.activity_key(&request)?).await?;
        Ok(self.read_activity(&request, held.as_ref()))
    }

    /// Whether `bound`, the payee record at `target`, holds a verified credit: a receipt that
    /// binds to its proof and, for a request or a Billing Period, to the signed request of
    /// the request record it belongs to (Paykit spec 6, "Verified receipts"). The one test
    /// of a credit every judgement of a settlement makes.
    ///
    /// # Errors
    ///
    /// A store failure reading the request record.
    pub(crate) async fn verified_credit(
        &self,
        target: &ActivityTarget,
        bound: &ActivityRecord,
    ) -> Result<crate::receipts::ReceiptBinding> {
        if bound.receipt.is_none() {
            return Ok(crate::receipts::ReceiptBinding::Invalid);
        }
        let parent = self.payee_request_record(target, bound).await?;
        Ok(crate::receipts::receipt_binding(bound, parent.as_ref()))
    }

    /// The refusal of a credit whose period record's request record, held, doesn't open or
    /// bind (Paykit wire 5.3): a wait while its value is sealed under a scope key the app
    /// doesn't hold yet ([`crate::hold::awaits_key`]), a hold on that record while it doesn't
    /// read.
    pub(crate) async fn request_record_not_open(
        &self,
        target: &ActivityTarget,
        bound: &ActivityRecord,
    ) -> Result<Refusal> {
        let held = match self.payee_period_parent(target, bound) {
            Some(request) => self
                .app
                .shared_record(&self.activity_key(&request)?)
                .await?
                .map(|held| held.content),
            None => None,
        };
        Ok(not_open_refusal(held.as_ref()))
    }

    /// Whether the app holds, though it may not open or bind it, the payee's request record
    /// a period record `bound` at `target` belongs to: any content but a delete.
    pub(crate) async fn request_record_held(
        &self,
        target: &ActivityTarget,
        bound: &ActivityRecord,
    ) -> Result<bool> {
        let Some(request) = self.payee_period_parent(target, bound) else {
            return Ok(false);
        };
        Ok(self
            .app
            .shared_record(&self.activity_key(&request)?)
            .await?
            .is_some_and(|held| held.content != RecordContent::Deleted))
    }

    /// The payee sends the payer period details for one Billing Period of the recurring
    /// request whose `payee_activity` record is `record` (Paykit spec 8.2, Paykit wire 4.9):
    /// the period's destination, its conversion rates, or both, valid until
    /// `details.expires_at`. They are written into the payee's period record in the batch
    /// that queues them, conditioned on the version read, and sent once it is applied; a
    /// record that changed meanwhile is read again and the write built again. The request
    /// record and the period record are read again first, so the window is judged on the
    /// service's time now and nothing is written over a write the app hasn't read. Each details
    /// stays valid until its own expiry: a later one replaces none. They are sent only for
    /// a period that takes details, the periods the payer stores them for
    /// (Paykit spec 8.2): one not shown paid that is the next to start, or one started
    /// whose payment deadline hasn't passed, or, for a request without one, one of the 16
    /// latest to have started, on the highest service time verified. Nothing is signed,
    /// written or queued while sends to the payer are held: at an app holding `paykit_contacts`,
    /// while the copy of the deny list holds the payer, or while that copy isn't known, which
    /// a read of the lists is tried for first (Paykit spec 8.1, "Blocked counterparties"), as
    /// a new request is held. An app without `paykit_contacts` reads no lists, and holds nothing.
    ///
    /// # Errors
    ///
    /// [`Refusal::ScopeMissing`] without `paykit_request` or a label; [`Refusal::NotFound`] for a
    /// record this app doesn't hold, or a period record; [`Refusal::HeldForUser`] while the
    /// deny list holds the payer, and [`Refusal::NotNow`] while its copy isn't known, before
    /// anything else is judged, with nothing written or queued;
    /// [`Refusal::Usage`] for a one-time
    /// request, or a period whose record has no room for further details;
    /// [`Refusal::NotSubscribed`] before the payer's acceptance; [`Refusal::Rejected`] or
    /// [`Refusal::Cancelled`];
    /// [`Refusal::AlreadyPaid`] for a period its record, or the note in the request's, shows paid;
    /// [`crate::PaykitError::Lib`] with `Validation` for details that break Paykit wire 4.9
    /// against the request, such as a period that isn't one of its own, one that doesn't
    /// take details now, or details expired on the highest service time verified;
    /// [`Refusal::NotNow`] while the period record's value waits for its scope key, and while
    /// no service time is verified to judge the period by; [`Refusal::HeldForUser`] while
    /// it is held as a value that doesn't read, or the Dispatch holds a newer write of it this
    /// app refused;
    /// [`Refusal::DispatchUnavailable`] when the records can't be read again now;
    /// [`crate::PaykitError::Conflict`] when the record kept changing; the client's errors.
    /// A failure that leaves the batch kept (the network, `429`, `503`) is no error: the
    /// details are reported sent, [`MessageDelivery::Kept`], so the host doesn't send them
    /// again.
    pub async fn send_period_details(
        &mut self,
        record: &[u8; 32],
        details: PeriodDetails,
    ) -> Result<SentMessage> {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        // The call's future goes on the heap, as `receive`'s does: it nests deep.
        Box::pin(self.send_period_details_inner(record, details)).await
    }

    async fn send_period_details_inner(
        &mut self,
        record: &[u8; 32],
        details: PeriodDetails,
    ) -> Result<SentMessage> {
        self.refresh_own()?;
        Box::pin(self.first_read_before_writing()).await?;
        self.refresh_own()?;
        self.records_known().await?;
        self.require_payee()?;
        // Period details go to no payer whose sends are held (Paykit spec 8.1, "Blocked
        // counterparties"), refused before anything is signed, written or queued: they are
        // sent once the payer is unblocked or the lists are read.
        let (target, held) = self.payee_record(record).await?;
        self.refuse_while_sends_held(&held.counterparty).await?;
        let mut tries = 0;
        let msg_id = loop {
            // Judged on what the Dispatch holds now: the request record read again shows a
            // rejection or a cancellation another own app recorded meanwhile, and it and the
            // period record read again below verify the service's time now, which the
            // period-details window is judged on (Paykit spec 8.2): a time verified a while
            // ago can show a period's deadline not passed yet.
            self.app.read_record(&target.record_target()).await?;
            let judged = self.app.record_condition(record).await?;
            let (target, bound) = self.payee_record(record).await?;
            let (stored, request) = request_of(&bound).ok_or(Refusal::NotFound)?;
            if !request.is_recurring() {
                return Err(Refusal::Usage(
                    "Paykit spec 8.2: only a recurring request has period details".into(),
                )
                .into());
            }
            if rejected(&bound) {
                return Err(Refusal::Rejected.into());
            }
            if cancelled(&bound) {
                return Err(Refusal::Cancelled.into());
            }
            if bound.response.is_none() {
                return Err(Refusal::NotSubscribed.into());
            }
            let body = details.to_body_for(request)?;
            let period = request.named_period(&details.billing_period)?;
            // Credited, wherever its record is (Paykit spec 6.1, "Paid periods").
            if bound.paid_periods.notes(period.start_secs()) {
                return Err(Refusal::AlreadyPaid.into());
            }
            let request_hash = stored.hash();
            let into = ActivityTarget::payee(
                period_key(&self.identity(), &request_hash, &details.billing_period),
                target.label().as_ref(),
            );
            // The period record, read again, is never written over while its value isn't
            // open, or is held as a value that doesn't read or bind, nor while the Dispatch
            // holds a newer write this app refused: either may hold what another own app
            // wrote (Paykit spec 8.1).
            // Nor while the Dispatch shows another write at the version held, as recovery
            // uploads can leave: the client builds the next write on that one, which this
            // app hasn't read, and may hold a receipt (Dispatch spec 12.6 step 3).
            match self.app.read_record_fresh(&into.record_target()).await? {
                read if crate::history::shows_none(&read) => {}
                RecordRead::Fresh(_)
                | RecordRead::Kept {
                    reason: KeptReason::NotFound | KeptReason::Older(_),
                    ..
                } => {}
                RecordRead::Kept {
                    reason:
                        reason @ (KeptReason::Unreachable(_)
                        | KeptReason::DispatchRefused { .. }
                        | KeptReason::Inconclusive
                        | KeptReason::Overtaken { .. }),
                    ..
                } => return Err(says_nothing_now(&reason)),
                _ => return Err(period_record_unread()),
            }
            let held = self.app.shared_record(&self.activity_key(&into)?).await?;
            if crate::records::activity_base_changed(held.as_ref()) {
                return Err(period_record_unread());
            }
            // Another own app may have credited the period since the copy was written: the
            // request's record read after the delete notes it then.
            if held.as_ref().is_some_and(read_deleted) {
                let named = details.billing_period;
                let read = Box::pin(self.read_note_after_delete(&target, &into, named)).await?;
                let noted = |now: ActivityRecord| now.paid_periods.notes(period.start_secs());
                return Err(match read.is_some_and(noted) {
                    true => Refusal::AlreadyPaid.into(),
                    false => period_record_moved(),
                });
            }
            let mut conditions = Vec::new();
            let held = match held.map(|held| held.content) {
                None => {
                    let parent = self.app.shared_record(record).await?;
                    let by_note = note_decides(stored, parent.as_ref(), None);
                    let date = billing_period_date(request, &details.billing_period)?;
                    let target = into.record_target();
                    self.read_history_again(&target, date, by_note).await?;
                    if matches!(
                        self.absent(&target, None, date, by_note).await?,
                        Absent::MayBeMoved | Absent::Untold | Absent::Deleted { .. }
                    ) {
                        return Err(period_record_moved());
                    }
                    // The period's record opens only over the request's judged here: one written
                    // since may note the period.
                    conditions.push(judged);
                    None
                }
                Some(RecordContent::Deleted) => return Err(period_record_moved()),
                Some(content) if crate::hold::awaits_key(&content) => {
                    return Err(crate::hold::value_awaits_key());
                }
                Some(RecordContent::Value(_)) => match self.held_activity(&into).await? {
                    Some(held) => Some(held),
                    None => return Err(period_record_unread()),
                },
                Some(RecordContent::Unreadable(_)) => return Err(period_record_unread()),
            };
            let paid = held.as_ref().is_some_and(ActivityRecord::shows_paid);
            if paid {
                return Err(Refusal::AlreadyPaid.into());
            }
            // Only for a period that takes details, the periods the payer stores them for,
            // on the highest service time verified (Paykit spec 8.2).
            match takes_details(request, &period, paid, self.service_time())? {
                Window::Takes => {}
                Window::Closed => {
                    return Err(paykit_lib::Error::Validation(
                        "Paykit spec 8.2: period details only for the next period to start, or one started whose payment deadline hasn't passed, or, without one, one of the 16 latest to have started"
                            .into(),
                    )
                    .into());
                }
                Window::NoTime => {
                    return Err(Refusal::NotNow(crate::NotNowReason::NoServiceTime(
                        "Paykit spec 8.2: no service time verified yet to judge the period by",
                    ))
                    .into());
                }
            }
            // Expired on the highest service time verified, as every time the SDK judges:
            // details are valid until their `expires_at`, that millisecond included (Paykit
            // wire 4.9).
            if self.service_time().is_some_and(|t| details.expires_at < t) {
                return Err(paykit_lib::Error::Validation(
                    "Paykit wire 4.9: period details that expired".into(),
                )
                .into());
            }
            // Period details are an own write of another kind than a stop: over a request
            // record or period record paused as divergent, or whose kept messages wait, they
            // wait for the user's confirmation, nothing signed, written or queued (Paykit spec
            // 6): the upload may hold the payer's cancellation, or the period's credit.
            let period_record = self.activity_key(&into)?;
            Box::pin(self.refuse_while_paused(&[*record, period_record])).await?;
            let signed = self.sign_for_sale(
                &target,
                bound.counterparty,
                Kind::PaymentPeriodDetails,
                vec![request_hash],
                body,
            )?;
            // Each details stays in the record, so further ones go only while it keeps room for
            // the period's proof and receipt (Paykit wire 5.3 "Room for period details").
            let copy = self.own_copy(&signed)?;
            if held.is_some_and(|r| !r.has_room_for_details(&copy)) {
                return Err(Refusal::Usage(
                    "Paykit wire 5.3: the period's record has no room for further period details"
                        .into(),
                )
                .into());
            }
            let msg_id = signed.msg_id().to_owned();
            // What ends its outbox copy past its 30 days, in the commit that queues it
            // (Paykit spec 8.1).
            let kept = crate::state::local_put(
                &crate::state::key::queued_stop(&msg_id),
                &crate::send_holds::QueuedStop::signed(
                    &signed,
                    crate::send_holds::HeldKind::PeriodDetails,
                    Some(request_hash),
                    Some(&into),
                )?,
            )?;
            match self
                .send_with_record(
                    signed,
                    &into,
                    Role::PeriodDetails,
                    WrittenWith {
                        conditions,
                        local: vec![kept],
                        ..WrittenWith::default()
                    },
                )
                .await
            {
                Ok(_) => break msg_id,
                // Kept to go at the next write or read: sent, as far as the caller goes, so a
                // retry doesn't make second details, which take room in the record.
                Err(error) if error.kept_batch().is_some() => {
                    let batch_id = error.kept_batch().ok_or_else(PaykitError::corrupt)?;
                    return Ok(SentMessage {
                        msg_id,
                        delivery: MessageDelivery::Kept { batch_id },
                    });
                }
                Err(error) if error.code() == Some(ErrorCode::Conflict) => {
                    tries += 1;
                    if tries >= WRITE_TRIES {
                        return Err(conflict(error));
                    }
                }
                Err(error) => return Err(error),
            }
        };
        Ok(SentMessage {
            delivery: self.delivered(&msg_id, Initiator::Automatic).await,
            msg_id,
        })
    }
}

/// `attempted_periods` with `start` added (Paykit spec 8.2, "Attempted periods"): the listed
/// periods in `finished`, whose claims have no open attempt, dropped, the list ascending,
/// each start once. `None` when 16 would stay listed besides it: no attempt on another
/// period then.
pub(crate) fn attempted_with(listed: &[u64], start: u64, finished: &[u64]) -> Option<Vec<u64>> {
    let mut list: Vec<u64> = listed
        .iter()
        .copied()
        .filter(|period| !finished.contains(period))
        .collect();
    list.push(start);
    list.sort_unstable();
    list.dedup();
    (list.len() <= MAX_ATTEMPTED_PERIODS).then_some(list)
}

/// The step of a listed period's claim, `view`, when it has no open attempt, at which a
/// write that drops the period from `attempted_periods`, or a payer's cancellation, is
/// conditioned (Paykit spec 8.2): 0 for no claim. `None` while an attempt is open or its
/// outcome `unknown`, which counts as open: it may have paid, and stays so until its owner
/// reports it or another own app writes it `failed` (Dispatch spec 10.2 row 5). The period
/// stays listed.
pub(crate) fn finished_step(view: Option<&ClaimView>) -> Option<u64> {
    match view {
        None => Some(0),
        Some(view)
            if view.status == ClaimStatus::Attempting
                || view
                    .attempts
                    .iter()
                    .any(|a| matches!(a.outcome, Outcome::Open | Outcome::Unknown)) =>
        {
            None
        }
        Some(view) => Some(view.step),
    }
}

/// The payer's period record of `period` of `request` holding no message, only the members
/// that name it (Paykit wire 5.3): the record an attempt by hand creates, holding its mark,
/// for a period that has none yet.
fn bare_period_record(request: &RequestRef, period: &PeriodRef) -> ActivityRecord {
    let mut record = crate::activity::empty(ActivitySide::Payer, request.payee);
    record.request_hash = Some(request.request_hash);
    record.billing_period = Some(*period);
    record
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeriodPayer {
    User,
    Policy,
    Executor,
}

fn automatic_period_held(
    record: &ActivityRecord,
    period: &PeriodRef,
    funding: Option<&paykit_lib::AllowanceId>,
) -> bool {
    record.manual_only
        || if record.billing_period.is_some() {
            record.allowance_id.is_some()
        } else {
            record.allowance_for(period.start_secs()) != funding
        }
}

pub(crate) fn automatic_window_ended(
    period: &PeriodRef,
    deadline: Option<u64>,
    time: Option<u64>,
) -> bool {
    time.is_none_or(|now| now >= automatic_window_end(period, deadline))
}

impl Paykit {
    /// Whether the record at `target`, the subscription's when `parent` or else that of
    /// `period`, withholds an automatic payment of `period` as this app holds it, with no read
    /// (Paykit spec 8.2, 8.3). Only `crossing_payee`'s cancellation doesn't stop it.
    pub(crate) async fn automatic_period_withheld(
        &self,
        target: &ActivityTarget,
        period: PeriodRef,
        parent: bool,
        funding: Option<&paykit_lib::AllowanceId>,
        crossing_payee: Option<[u8; 32]>,
    ) -> Result<bool> {
        let held = self.app.shared_record(&self.activity_key(target)?).await?;
        let Some(held) = held.filter(|held| !crate::history::read_deleted(held)) else {
            return Ok(true);
        };
        if held.doubtful || self.pause_seen_held(&held).await?.blocks_automatic() {
            return Ok(true);
        }
        let Ok(record) = self.checked_period_activity(target, &held) else {
            return Ok(true);
        };
        if record.billing_period != (!parent).then_some(period)
            || record.paid_periods.notes(period.start_secs())
            || automatic_period_held(&record, &period, funding)
            || payment_ended(&record, crossing_payee)
        {
            return Ok(true);
        }
        Ok(parent
            && (request_of(&record).is_none_or(|(_, request)| !request.is_recurring())
                || !accepted(&record)
                || !held.authenticated
                || held.written_at_ms.is_none()
                || self.user_stopped(target, Some(&record)).await?
                || self
                    .kept_stop_message(target)
                    .await?
                    .is_some_and(|stop| Some(stop.sender()) != crossing_payee)
                || self
                    .held_across_payee_stop(&held.key, &record, crossing_payee)
                    .await?))
    }

    /// Pay one Billing Period, `period`, of the subscription `request` by hand, to the
    /// request's own destination (Paykit spec 7.2, 8.2): the paying order of every payment,
    /// on the period's obligation, its proof naming the period and going into the payer's
    /// period record. Accepting a subscription pays nothing: the host calls this for each
    /// period its user confirms paying, with the confirmations of [`Paykit::pay_request`] in
    /// `options`. A payment priced by this period's signed details shows its rate and exact
    /// rounded amount for confirmation. The proof names the details used. The device and
    /// verified service clocks must still be inside their validity at handoff.
    ///
    /// - The attempt carries `server_time_in(s, null)`: `s` the period's start, or, for a
    ///   period that hasn't started on the latest service time verified, that time, once the
    ///   user has confirmed paying it early ([`PayOptions::with_early_payment_confirmed`];
    ///   Paykit spec 8.2, "Not before its start").
    /// - An attempt on a period the request record doesn't list in `attempted_periods` writes
    ///   that record in its batch, adding the period and dropping the listed ones whose
    ///   claims have no open or `unknown` attempt, each conditioned on its claim's step
    ///   (Paykit spec 8.2, "Attempted periods").
    /// - Its batch marks the period `manual_only` on its period record, at the version read,
    ///   creating the record holding the mark and no message when the period has none
    ///   (Paykit spec 8.3, "Manual only"): no app pays that period automatically after it,
    ///   whatever the attempt's outcome. A record holding the mark already is only
    ///   conditioned on.
    /// - After payer-provider loss, a period of an earlier subscription may already have
    ///   been paid, early too, or cancelled by the payee since. It is refused
    ///   [`Refusal::MayBePaid`] until the user confirms that doubt
    ///   ([`PayOptions::with_may_be_paid_confirmed`]); confirming to pay it early doesn't. The
    ///   first period paid that way confirms the subscription after that loss: periods that
    ///   start after the loss's window are ordinary from then on, automatic payments
    ///   included, and one that started before its end keeps its own doubt (Paykit spec 7.3,
    ///   Going on with a subscription).
    /// - A payee's cancellation prevents opening a new attempt. If it arrives after the
    ///   attempt batch succeeds, that attempt finishes and sends its proof (Paykit spec 8.1).
    ///
    /// A payment approved on a [`Paykit::period_destination_preview`] names what was shown
    /// ([`PayOptions::expected_payload_hash`]) and is made only to it, as a one-time request's
    /// (Paykit spec 8.4).
    ///
    /// # Errors
    ///
    /// As [`Paykit::pay_request`], and: [`Refusal::Usage`] for a one-time request, or a
    /// period that isn't one of the request's; [`Refusal::NotSubscribed`] before the
    /// subscription is accepted; [`Refusal::Divergent`] while the request record or the
    /// period record is divergent or was seen so, until the user confirms it;
    /// [`Refusal::AlreadyPaid`] for a period whose record holds its proof, or that its request's
    /// record notes as paid (Paykit spec 6.1);
    /// [`Refusal::NoDestination`] for a later period of a request with
    /// `per_period_endpoints` until its signed details supply a usable destination;
    /// [`Refusal::PeriodNotStarted`]; [`Refusal::AttemptedPeriodsFull`];
    /// [`Refusal::NotNow`] while the period record's value waits for its scope key;
    /// [`Refusal::HeldForUser`] while it doesn't read.
    pub async fn pay_period(
        &mut self,
        request: &RequestRef,
        period: &PeriodRef,
        options: PayOptions,
    ) -> PayResult {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.pay_selected_period(request, period, PeriodPayer::User, options, None, None)
            .await
    }

    /// Pay one Billing Period with a staged provider commit between attempt verification and
    /// funding handoff (Paykit spec 7.2, 8.2).
    pub async fn pay_period_staged<F, Fut>(
        &mut self,
        request: &RequestRef,
        period: &PeriodRef,
        options: PayOptions,
        commit: F,
    ) -> PayResult
    where
        F: FnOnce(StagedAttempt) -> Fut + Send,
        Fut: Future<Output = CommitOutcome> + Send,
    {
        let _delivery = self.delivery_operation();
        let commit: StagedCommit<'_> = Box::new(move |staged| Box::pin(commit(staged)));
        self.pay_selected_period(
            request,
            period,
            PeriodPayer::User,
            options,
            None,
            Some(commit),
        )
        .await
    }

    /// Pay one Billing Period selected by the host's own recurring-payment policy (Paykit
    /// spec 8.2, "Paying periods"). The host supplies the accepted subscription and the
    /// period its policy authorizes. For a rate-priced period, return the exact quote
    /// from [`Refusal::PricedByRate`] once the user or their bounded policy approves it.
    /// Accepting a subscription schedules no payment.
    ///
    /// The request and period must be open, eligible for automatic payment, and free of
    /// Allowance funding. The SDK checks the automatic window before opening the attempt
    /// and again immediately before its first handoff. The proof names only this period
    /// and attempt. Each new payment during a restore or missed-item hold requires the
    /// ordinary reconciliation or confirmation that clears that hold.
    ///
    /// # Errors
    ///
    /// As [`Paykit::pay_period`]. [`Refusal::ManualOnly`] holds a marked or
    /// Allowance-funded request or period. [`Refusal::NotAutomatic`] is a stop for this
    /// period: the verified subscription acceptance came after the period ended, or its
    /// automatic window has ended. [`Refusal::NotNow`] holds a period whose acceptance time
    /// can't be verified yet: a later read can date it, so try again. It holds every period
    /// too while a message of the payee waits to be judged, until a receive judges it (Paykit
    /// spec 8.1).
    pub async fn pay_period_automatically(
        &mut self,
        request: &RequestRef,
        period: &PeriodRef,
        price: PeriodPrice<'_>,
    ) -> PayResult {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        let options = match price {
            PeriodPrice::RequestedAmount => PayOptions::default(),
            PeriodPrice::QuoteFor(endpoint) => PayOptions {
                endpoint: Some(endpoint),
                quote_only: true,
                ..PayOptions::default()
            },
            PeriodPrice::AtRate(quote) => PayOptions::default().with_rate_authorized(quote.clone()),
        };
        self.pay_selected_period(request, period, PeriodPayer::Policy, options, None, None)
            .await
    }

    /// Pay one Billing Period under the Allowance named by the accepted subscription
    /// for this occurrence. Its executor reserves the amount and opens the period's
    /// claim in the same batch (Paykit spec 8.2, 8.3). A payment requiring currency
    /// conversion is ineligible. For a later occurrence that needs its own destination, the
    /// wallet uses eligible signed period details. Missing details return [`Refusal::NoDestination`].
    ///
    /// # Errors
    ///
    /// As [`Paykit::pay_period_automatically`] and [`Paykit::pay_under_allowance`], whose
    /// refusals tell a final stop from one the user or a later read lifts.
    /// An unfunded subscription, an ineligible period or an unverified grant cannot spend.
    pub async fn pay_period_under_allowance(
        &mut self,
        request: &RequestRef,
        period: &PeriodRef,
    ) -> PayResult {
        // A delivery operation for the whole call (Paykit spec 8.1).
        let _delivery = self.delivery_operation();
        self.pay_selected_period(
            request,
            period,
            PeriodPayer::Executor,
            PayOptions::default(),
            None,
            None,
        )
        .await
    }

    /// Pay one Billing Period under the subscription's Allowance after consulting
    /// `authorize` with the verified [`ExecutorContext`] (Paykit spec 8.2, 8.3).
    pub async fn pay_period_under_allowance_with<A, AFut>(
        &mut self,
        request: &RequestRef,
        period: &PeriodRef,
        authorize: A,
    ) -> PayResult
    where
        A: FnOnce(ExecutorContext) -> AFut + Send,
        AFut: Future<Output = ExecutorDecision> + Send,
    {
        let _delivery = self.delivery_operation();
        let authorize: ExecutorAuthorizer<'_> = Box::new(move |ctx| Box::pin(authorize(ctx)));
        self.pay_selected_period(
            request,
            period,
            PeriodPayer::Executor,
            PayOptions::default(),
            Some(authorize),
            None,
        )
        .await
    }

    /// Pay one Billing Period under the subscription's Allowance with both an Executor
    /// pre-execution authorization hook and a staged provider commit callback (Paykit spec
    /// 7.2, 8.2, 8.3).
    pub async fn pay_period_under_allowance_staged<A, AFut, F, Fut>(
        &mut self,
        request: &RequestRef,
        period: &PeriodRef,
        authorize: A,
        commit: F,
    ) -> PayResult
    where
        A: FnOnce(ExecutorContext) -> AFut + Send,
        AFut: Future<Output = ExecutorDecision> + Send,
        F: FnOnce(StagedAttempt) -> Fut + Send,
        Fut: Future<Output = CommitOutcome> + Send,
    {
        let _delivery = self.delivery_operation();
        let authorize: ExecutorAuthorizer<'_> = Box::new(move |ctx| Box::pin(authorize(ctx)));
        let commit: StagedCommit<'_> = Box::new(move |staged| Box::pin(commit(staged)));
        self.pay_selected_period(
            request,
            period,
            PeriodPayer::Executor,
            PayOptions::default(),
            Some(authorize),
            Some(commit),
        )
        .await
    }

    async fn pay_selected_period(
        &mut self,
        request: &RequestRef,
        period: &PeriodRef,
        payer: PeriodPayer,
        options: PayOptions,
        mut authorize: Option<ExecutorAuthorizer<'_>>,
        commit: Option<StagedCommit<'_>>,
    ) -> PayResult {
        // The host can end only a payment made by hand in one call ([`Paykit::pay_period`]).
        let by_hand = payer == PeriodPayer::User && commit.is_none();
        let reads = by_hand.then(|| self.begin_reads());
        let mut public_failures = Vec::new();
        // Lives as long as the payment, which then doesn't look the payee up twice.
        let mut _judging = None;
        let plan = loop {
            let planned = on_heap(|| {
                self.plan_period_payment(
                    request,
                    period,
                    payer,
                    options.clone(),
                    authorize.take(),
                    Reads::Writing,
                    &mut public_failures,
                )
            })
            .await;
            match planned {
                Ok(Planned::Pay(plan)) => break Ok(plan),
                Ok(Planned::JudgeFirst(judging)) => {
                    _judging = Some(judging);
                    if let Err(error) = on_heap(|| self.judge_before_payment()).await {
                        break Err(error);
                    }
                }
                Ok(Planned::Shown(_)) => break Err(PaykitError::corrupt()),
                Err(error) => break Err(error),
            }
        };
        let outcome = match plan {
            Ok(plan) => on_heap(|| self.execute_with_commit(*plan, commit)).await,
            Err(error) => Err(error),
        };
        let outcome = match reads {
            Some(reads) => reads.told(outcome),
            None => outcome,
        };
        self.finish_pay_result(outcome, public_failures).await
    }

    /// Plan the payment of one Billing Period, or with [`Reads::Only`] list the destinations it
    /// can be made to and stop there, having written nothing (Paykit spec 8.1, "Showing the
    /// destination"; 8.2). Both judge them in the same code.
    // Each input is a separate part of the plan, and the failures are this call's sink.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn plan_period_payment(
        &mut self,
        request: &RequestRef,
        period: &PeriodRef,
        payer: PeriodPayer,
        mut options: PayOptions,
        authorize: Option<ExecutorAuthorizer<'_>>,
        reads: Reads,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<Planned> {
        options.previewing = reads == Reads::Only;
        let automatic = payer != PeriodPayer::User;
        let by = if automatic {
            Initiator::Automatic
        } else {
            Initiator::User
        };
        // Up to the claim, a quote makes none of the reads that write either.
        let first_reads = if options.quote_only {
            Reads::Only
        } else {
            reads
        };
        self.payment_gates(first_reads, by).await?;
        let parent = ActivityTarget::payer(natural_key::request_record(
            &request.payee,
            &request.request_hash,
        ));
        self.period_payment_base(&parent, reads).await?;
        let (target, mut record) = if first_reads == Reads::Only {
            self.read_payer_request(request).await?
        } else {
            self.payer_request(request).await?
        };
        let mut judged = self.judged_record(&target).await?;
        let (stored, body) = request_of(&record).ok_or(Refusal::NotFound)?;
        let (stored, body) = (stored.clone(), body.clone());
        if !body.is_recurring() {
            return Err(Refusal::Usage(
                "Paykit spec 8.1: a one-time request is paid with pay_request".into(),
            )
            .into());
        }
        let billing = body.named_period(period).map_err(|_| {
            Refusal::Usage("Paykit wire 4.4: not a Billing Period of the request".into())
        })?;
        let period = PeriodRef::from(billing);
        // The payload and amount the user was shown, compared with the destination chosen
        // (Paykit spec 8.4).
        let own_destination = needs_period_destination(&body, period)?;
        let own_endpoints =
            own_destination || matches!(body.destination, RequestDestination::Endpoints(_));
        let shown_amount = Named::take(&mut options, own_endpoints)?;
        if rejected(&record) {
            return Err(Refusal::Rejected.into());
        }
        // A cancellation either side recorded, or one the app keeps, stops every period
        // (Paykit spec 8.2, "Ending").
        if cancelled(&record) || self.kept_stop(&target).await? {
            return Err(Refusal::Cancelled.into());
        }
        // Only a subscription the request record shows accepted is paid (Paykit spec 8.2). A
        // preview also shows what the payment could use once the user accepts, unless accepting
        // would be refused, or the destination comes from period details, which the payee sends
        // only after the acceptance (Paykit spec 8.1, "Showing the destination").
        let unanswered = record.response.is_none();
        if unanswered {
            if reads == Reads::Only && self.deadline_passed(expiry_deadline(&record, &body)) {
                return Err(Refusal::DeadlinePassed.into());
            }
            if reads == Reads::Writing || own_destination {
                return Err(Refusal::NotSubscribed.into());
            }
        }
        let period_target =
            ActivityTarget::payer(period_key(&request.payee, &request.request_hash, &period));
        let record_key = self.activity_key(&target)?;
        let period_record_key = self.activity_key(&period_target)?;
        // Paid, wherever its record is (Paykit spec 6.1, "Paid periods").
        if record.paid_periods.notes(period.start_secs()) {
            return Err(Refusal::AlreadyPaid.into());
        }
        // The period record held shows it paid (Paykit spec 7.2).
        let mut held_period = self
            .period_payment_base(&period_target, Reads::Only)
            .await?;
        if held_period.as_ref().is_some_and(ActivityRecord::shows_paid) {
            return Err(Refusal::AlreadyPaid.into());
        }
        self.refuse_by_files(&stored, Some(period))?;
        // A payment of the period's obligation seen made: paid, whatever the claim shows now
        // or whether it is still there, and read before any warning a user could confirm
        // (Paykit spec 7.1, No new attempt once paid).
        let obligation =
            self.obligation(&request.payee, &request.request_hash, period.start_secs());
        if self.obligation_seen_paid(&obligation).await? {
            return Err(Refusal::AlreadyPaid.into());
        }
        let deadline = body.attempt_deadline(Some(&billing))?;
        // Past the payment deadline by the clocks the last check before the handoff takes
        // (Paykit spec 7.2 step 1), judged once, as for a one-time request.
        let late = self.payment_deadline_passed(body.period_payment_deadline(&period)?, self.now());
        // Held by the app's own state alone, so nobody is asked for it.
        if automatic {
            if let Some(refusal) = self.unjudged_message(&request.payee).await? {
                return Err(refusal.into());
            }
        }
        if !late && !self.deadline_passed(deadline) {
            if !automatic && first_reads == Reads::Writing {
                let judging = Box::pin(self.judges_first(
                    &request.payee,
                    own_endpoints,
                    Some(&body.destination),
                    &options,
                ))
                .await?;
                if let Some(judging) = judging {
                    return Ok(Planned::JudgeFirst(judging));
                }
            }
            Box::pin(self.look_ahead_payment(
                &request.payee,
                own_endpoints,
                Some(&body.destination),
                &options,
                by,
            ))
            .await?;
        }
        let funding_id = record
            .allowance_for(period.start_secs())
            .filter(|_| payer == PeriodPayer::Executor)
            .cloned();
        // Refused by the request's record alone, unless the period's shows it paid.
        let left_by_request = automatic
            && (payer == PeriodPayer::Executor && funding_id.is_none()
                || automatic_period_held(&record, &period, funding_id.as_ref()));
        // The user's rejection, not recorded, over an acceptance under an Allowance: the
        // subscription's periods are paid by hand (Paykit spec 8.1, "An answer not recorded
        // yet").
        let stopped_by_user = automatic && self.user_stopped(&target, Some(&record)).await?;
        // A record not held is read only now, so that a turn that stops for the payee leaves
        // that read to the next one. The claim and the own `identity.json` are read at the same
        // time (Paykit spec 14) and judged where a payment that holds the record reads them, but
        // for an alarm. They aren't asked for a payment that the app's own state refuses already
        // unless the record shows the period paid, nor for a quote.
        let mut claim_asked = None;
        if held_period.is_none() {
            let beside = reads == Reads::Writing
                && !options.quote_only
                && !left_by_request
                && !stopped_by_user
                // Held after a restore until the user confirms it, which is refused where the hold
                // is passed (Paykit spec 7.2, "What a restore loses").
                && !(automatic && self.held(&record_key, &record).await?);
            let shown = if beside {
                let at = period_target.record_target();
                let (read, claim) = Box::pin(self.record_beside_claim(&at, &obligation)).await?;
                claim_asked = Some(claim);
                read.and_then(|read| self.activity_shown(&period_target, read))
                    .and_then(shown_now)
            } else {
                self.period_payment_base(&period_target, reads).await
            };
            if matches!(&shown, Ok(Some(held)) if held.shows_paid()) {
                return Err(Refusal::AlreadyPaid.into());
            }
            if let Some(claim) = claim_asked.take() {
                claim_asked = Some(self.unless_alarm(claim, shown.is_ok()).await?);
            }
            held_period = shown?;
        }
        if left_by_request
            || automatic
                && held_period
                    .as_ref()
                    .is_some_and(|held| automatic_period_held(held, &period, funding_id.as_ref()))
        {
            return Err(Refusal::ManualOnly.into());
        }
        if stopped_by_user {
            return Err(Refusal::HeldForUser(crate::HeldForUserReason::HeldFromAutomatic).into());
        }
        if automatic
            && held_period
                .as_ref()
                .is_some_and(|held| held.billing_period != Some(period))
        {
            return Err(period_record_unread());
        }
        // Divergent after a provider loss, or seen so: the request record pauses every period
        // of the request, its upload maybe holding a cancellation, and the period record its
        // own period. Paid by hand only once the user has seen that the payee may have
        // cancelled it (Paykit spec 6); a period that can't be paid anyway is refused for what
        // stops it instead, as a one-time request is: one past its deadline goes on to the
        // checks below, and one whose destination's app is no longer current, or that
        // requires an app the payee removed, is refused for that.
        // What the client holds of both, for the pauses and for a moved record: that of the
        // request decides for the period too.
        let mut records = [
            (record_key, self.app.shared_record(&record_key).await?),
            (
                period_record_key,
                self.app.shared_record(&period_record_key).await?,
            ),
        ];
        // Over a delete of the period's record the user is asked whether to pay again only once
        // the request's record, read after the delete, still doesn't note the period (Paykit spec
        // 6.1, "Not here"). An automatic payment is refused for the delete either way.
        let deleted = records[1].1.as_ref().is_some_and(read_deleted);
        if deleted && !automatic && reads == Reads::Writing {
            let read = self.read_note_after_delete(&target, &period_target, period);
            if let Some(now) = Box::pin(read).await? {
                if now.paid_periods.notes(period.start_secs()) {
                    return Err(Refusal::AlreadyPaid.into());
                }
                if let Some(ended) = request_ended(&now) {
                    return Err(ended.into());
                }
                judged = self.judged_record(&target).await?;
                record = now;
                records[0].1 = self.app.shared_record(&record_key).await?;
            }
        }
        let [(_, parent), (_, own)] = &records;
        let own_mark = held_period.as_ref().map(|held| held.manual_only);
        let mark = Some(record.manual_only);
        let by_note = request_decides(&record, parent.as_ref(), own.as_ref());
        let may_be_moved = self
            .record_moved_for_payment(&stored, None, parent.as_ref(), mark, by, None)
            .await?
            || self
                .record_moved_for_payment(
                    &stored,
                    Some(period),
                    own.as_ref(),
                    own_mark,
                    by,
                    by_note,
                )
                .await?;
        if automatic {
            let pauses = Box::pin(self.pauses_held(&records)).await?;
            if let Some(at) = pauses.into_iter().position(Pause::blocks_automatic) {
                return Err(self.divergent_refusal(records[at].0).await?);
            }
        } else {
            // Both are judged also past a deadline: what is seen divergent now stays paused.
            let pauses = Box::pin(self.pauses_held(&records)).await?;
            let paused = pauses.into_iter().any(Pause::blocks_by_hand);
            if paused && !late && !self.deadline_passed(deadline) {
                Box::pin(self.refuse_unpayable_request(
                    &request.payee,
                    &stored,
                    &body.destination,
                    &options,
                ))
                .await?;
                Box::pin(self.refuse_while_paused(&[record_key, period_record_key])).await?;
            }
        }
        // Held after a restore: paid only once the user has seen the payee may have
        // cancelled it, which ends the hold (Paykit spec 7.2, "What a restore loses").
        let end_hold = self
            .pass_hold(
                &record_key,
                &record,
                options.possibly_cancelled_confirmed.as_ref(),
            )
            .await?;
        // A blocked payee's period is paid only once the user confirms it (Paykit spec 8.1).
        let blocked = if options.quote_only {
            // Acting on a fresh deny-list read can publish an unblock floor. Leave it to
            // the real handoff; a quote never authorizes that write.
            if self.floor_write_is_kept().await? {
                return Err(crate::floor::unreadable_floor());
            }
            if self.denied_as_last_read(&request.payee).await? {
                // A block only from a copy that decides it; one due for a read, or an
                // own change settled since, waits for that read.
                return Err(match self.deny_decides(&request.payee).await? {
                    Some(true) => Refusal::HeldForUser(
                        crate::HeldForUserReason::CounterpartyBlocked("the payee is blocked"),
                    ),
                    _ => Refusal::NotNow(crate::NotNowReason::ReadAgain(
                        "the deny list must be read again",
                    )),
                }
                .into());
            }
            false
        } else {
            // An automatic payment reads the list again before its handoff.
            self.denied_reading(&request.payee, reads).await?
        };
        if unanswered {
            refuse_blocked_acceptance(blocked, request, &body, None)?;
        }
        let earlier = self.earlier_attempts(&obligation).await?;
        let (claim, doubt_confirmed) = self
            .claim_reading(
                &obligation,
                held_period.as_ref(),
                &stored,
                Some(period),
                may_be_moved,
                deadline,
                earlier,
                &options,
                by,
                reads,
                claim_asked,
            )
            .await?;
        let step = claim.as_ref().map_or(0, |c| c.step);
        if late || self.deadline_passed(deadline) {
            return Err(match reads {
                Reads::Only => Refusal::DeadlinePassed.into(),
                Reads::Writing => self.past_deadline(&target, None).await?,
            });
        }
        if automatic {
            let held = self.app.shared_record(&record_key).await?;
            let accepted_at = held
                .filter(|r| r.authenticated && !r.doubtful)
                .and_then(|r| r.written_at_ms)
                // No proof may ever date it: not automatically, though the user may pay by
                // hand.
                .ok_or(Refusal::NotAutomatic(
                    "no proof dates the accepted subscription's write".into(),
                ))?;
            if accepted_at >= period.ends_at {
                return Err(Refusal::NotAutomatic(
                    "the Billing Period ended before the verified subscription acceptance".into(),
                )
                .into());
            }
            let verified = self.service_time().map(|time| time.max(accepted_at));
            if automatic_window_ended(&period, deadline, verified) {
                return Err(Refusal::NotAutomatic(
                    "the Billing Period's automatic window has ended".into(),
                )
                .into());
            }
        }
        // A payment read the claim just before: the service time it verified is current.
        let mut conditions = vec![self.not_before(&period, &options)?];
        let (funding_key, funding) = if let Some(id) = &funding_id {
            let key = self
                .app
                .record_key(&crate::allowances::allowance_target(&request.payee, id))?;
            let reservation = Box::pin(self.allowance_reservation(&key, &request.payee)).await?;
            reservation.refuse_seen_paid(self, &obligation).await?;
            reservation.refuse_pending_at_method(&obligation, None)?;
            reservation.request(&record, claim.as_ref(), Some(period.start_secs()))?;
            (Some(key), Some(reservation))
        } else {
            (None, None)
        };
        let allowance_endpoints = funding.as_ref().and_then(|under| under.endpoints());
        let paid = PeriodPayment {
            request: *request,
            period,
            stored: &stored,
            body: &body,
            // None counts before the acceptance: the payee sends them only after it.
            details: held_period
                .as_ref()
                .filter(|_| !unanswered)
                .map_or_else(Vec::new, |held| valid_details(held, &body)),
            own_destination,
            unanswered,
            by,
        };
        let mut payee_identity = None;
        if let (Some(hook), Some(key), Some(reservation)) =
            (authorize, funding_key, funding.as_ref())
        {
            let accepted_endpoints = match (
                body.accepted_payment_endpoint_identifiers.as_deref(),
                allowance_endpoints,
            ) {
                (Some(req_ids), Some(term_ids)) => Some(
                    req_ids
                        .iter()
                        .filter(|id| term_ids.contains(id))
                        .cloned()
                        .collect::<Vec<_>>(),
                ),
                (req_ids, term_ids) => req_ids.or(term_ids).map(<[_]>::to_vec),
            };
            if accepted_endpoints.as_ref().is_some_and(Vec::is_empty) {
                return Err(Refusal::Destination(
                    "the request and Allowance share no permitted endpoint".into(),
                )
                .into());
            }
            reservation.check_window_and_asset(&body.amount)?;
            let (candidates, device_clock_behind) = paid.candidates(self.clocks(), &options);
            let mut unavailable = no_period_destination();
            let mut eligible = false;
            for candidate in candidates {
                let pricing = self
                    .period_pricing(&paid, candidate, &options)?
                    .under_allowance();
                match Box::pin(self.check_request_allowance_eligible(
                    &request.payee,
                    candidate,
                    &body,
                    &options,
                    allowance_endpoints,
                    &pricing,
                    reservation,
                    &mut payee_identity,
                    public_failures,
                ))
                .await
                {
                    Ok(()) => {
                        eligible = true;
                        break;
                    }
                    Err(error) if paid.tries_earlier(&error) => unavailable = error,
                    Err(error) => return Err(error),
                }
            }
            if !eligible {
                return Err(with_clock_note(unavailable, device_clock_behind));
            }
            let ctx = ExecutorContext {
                request: *request,
                period: Some(period),
                allowance_id: reservation.id.clone(),
                allowance_record_key: key,
                amount: body.amount.clone(),
                payment_reference: body.payment_reference.as_str().to_owned(),
                metadata: body.metadata.clone(),
                accepted_endpoints,
                deadline_ms: deadline,
                mode: ExecutionMode::BillingPeriodAllowance,
            };
            match hook(ctx).await {
                ExecutorDecision::Allow(overrides) => {
                    if let Some(endpoint) = overrides.endpoint {
                        options.endpoint = Some(endpoint);
                    }
                    if let Some(orphan_after_s) = overrides.orphan_after_s {
                        options.orphan_after_s = Some(orphan_after_s);
                    }
                }
                ExecutorDecision::Refuse(why) => {
                    return Err(Refusal::NotAutomatic(why).into());
                }
            }
        }
        // A list_app the request's required app rules out is refused on every period, also
        // one with no current details yet (Paykit spec 8.1).
        crate::pay::selected_app(&body.destination, &options)?;
        let chosen = on_heap(|| {
            self.find_period_destination(
                &paid,
                &options,
                funding.as_ref(),
                &mut payee_identity,
                public_failures,
            )
        })
        .await;
        // Before the journal entry, the attempt and any record write (Paykit spec 8.4).
        let mut found = match Named::judge(&options, shown_amount.as_ref(), chosen)? {
            Ok(found) => found,
            Err(gone) => {
                // Read again for every app: the failures told are that read's.
                public_failures.clear();
                let current = on_heap(|| {
                    self.find_period_destination(
                        &paid,
                        &gone.unnamed,
                        funding.as_ref(),
                        &mut payee_identity,
                        public_failures,
                    )
                })
                .await;
                return Err(gone.refusal(current));
            }
        };
        if blocked {
            found.hold_blocked(reads, options.blocked_confirmed.as_ref(), |amount| {
                BlockedPayment {
                    payee: request.payee,
                    request: Some(*request),
                    period: Some(period),
                    amount,
                }
            })?;
        }
        if reads == Reads::Only {
            let shown = on_heap(|| {
                self.shown_destinations(
                    &request.payee,
                    Some(&request.request_hash),
                    found,
                    &options,
                )
            })
            .await?;
            return Ok(Planned::Shown(shown));
        }
        let Chosen {
            destination,
            carrier,
            reserve,
            bound,
            payment_amount,
            price,
            ..
        } = found.first;
        let mut record_writes = Vec::new();
        if let Some(write) = self
            .attempted_write(&target, &record, request, period.start_secs())
            .await?
        {
            record_writes.push(write);
        }
        // In the attempt's batch, at the version read, so no attempt by hand exists without
        // its mark, and a batch refused or in conflict writes neither (Paykit spec 8.3,
        // "Manual only").
        match self
            .period_attempt_write(&period_target, held_period.as_ref(), request, &period, by)
            .await?
        {
            Some(write) => record_writes.push(write),
            None => conditions.push(self.app.record_condition(&period_record_key).await?),
        }
        let entry = JournalEntry {
            user_started: by == Initiator::User,
            allowance: None,
            attempt_id: AttemptId::generate()?.to_text(),
            obligation,
            payee: request.payee,
            request_hash: Some(pubky_dispatch_core::enc::b64(&request.request_hash)),
            natural_key: period_target.natural_key.clone(),
            amount: KeptAmount::of(&body.amount),
            payment_amount: KeptAmount::of(&payment_amount),
            destination,
            deadline,
            stage: Stage::Recorded,
            step: None,
            label: body.label.as_ref().map(|l| l.as_str().to_owned()),
            payment_reference: Some(body.payment_reference.as_str().to_owned()),
            // A subscription is accepted before its periods are paid (Paykit spec 8.2).
            acceptance_owed: false,
            acceptance_msg_id: None,
            acceptance_plaintext: None,
            acceptance_cert: None,
            acceptance_released: false,
            acceptance_withdrawn: false,
            rail_proof: None,
            paid_at_ms: None,
            offline: None,
            commit_pending: false,
            staged_blocked_confirmed: false,
            staged_unconfirmed_identity: None,
            staged_doubt_confirmed: Vec::new(),
            ended_unfunded: false,
            history_vouched: false,
            proof_msg_id: None,
            restored: false,
            journaled_at_ms: self.now(),
            allowance_expires_at_ms: None,
            carrier: None,
            carrier_record: None,
            read_limits: None,
            attempt_proof: None,
            failed_by_method: false,
            ask_method: false,
            never_dispatched: false,
            user_paid: false,
            request: Some(KeptMessage::of(&stored)),
            record_held: false,
            record_not_here: false,
            transfer_bound: Some(bound),
            price,
            failed_on_claim: false,
            failed_before_call: false,
            user_resolved: None,
            billing_period: Some(KeptPeriod::of(&period)),
        };
        // A payment by hand made over a provider loss's doubt goes on with the subscription
        // (Paykit spec 7.3).
        // Not while the history is unverified: no loss decides the doubt then, so none is
        // confirmed (Paykit spec 6, "Continuous history"). Nor by a doubt passed for a period
        // the loss doesn't leave in doubt, or no longer does.
        let subscription_confirmed = by == Initiator::User
            && options
                .may_be_paid_confirmed
                .is_some_and(|doubt| doubt.before_loss.is_some() && !doubt.unverified_history)
            && self
                .loss_doubt(&obligation, Some(&stored), Some(period), by)
                .await?
                .is_doubtful();
        Ok(Planned::Pay(Box::new(Plan {
            entry,
            record: target,
            carrier,
            step,
            reserve,
            create: None,
            on_record: Some(judged),
            allowance: funding,
            by,
            unconfirmed: options.unconfirmed_identity_confirmed,
            blocked_confirmed: options.blocked_confirmed,
            doubt_confirmed,
            end_hold,
            subscription_confirmed,
            conditions,
            record_writes,
            orphan_after_s: options.orphan_after_s,
        })))
    }

    /// The destination `paid` is made to, or for a preview every one it can be made to: the
    /// request's, or for a period with its own, those of its latest signed details the payment
    /// can use (Paykit spec 8.2). A later message replaces none, so the earlier details still
    /// valid serve where the later ones offer nothing it can pay, a destination it names
    /// included.
    async fn find_period_destination(
        &mut self,
        paid: &PeriodPayment<'_>,
        options: &PayOptions,
        funding: Option<&AllowanceReservation>,
        identity: &mut Option<PeerIdentity>,
        public_failures: &mut Vec<PublicAppFailure>,
    ) -> Result<Found> {
        let (candidates, device_clock_behind) = paid.candidates(self.clocks(), options);
        let mut unavailable = no_period_destination();
        for candidate in candidates {
            let pricing = self.period_pricing(paid, candidate, options)?;
            let pricing = if funding.is_some() {
                pricing.under_allowance()
            } else {
                pricing
            };
            match self
                .request_destination(
                    &paid.request.payee,
                    candidate,
                    paid.body,
                    options,
                    funding.and_then(|under| under.endpoints()),
                    &pricing,
                    identity,
                    public_failures,
                )
                .await
            {
                Err(error) if paid.tries_earlier(&error) => unavailable = error,
                answered => return answered,
            }
        }
        Err(with_clock_note(unavailable, device_clock_behind))
    }

    /// Select the eligible signed rate sources from this occurrence's bounded period record,
    /// for a destination `candidate` carries: for a period with its own destination the same
    /// signed details must supply any per-period rate. The destination's endpoint then picks
    /// the newest of them that actually prices it.
    fn period_pricing<'a>(
        &self,
        paid: &PeriodPayment<'a>,
        candidate: &'a StoredMessage,
        options: &PayOptions,
    ) -> Result<Pricing<'a>> {
        let body = paid.body;
        let (mut details, named) = if paid.own_destination {
            (vec![candidate], None)
        } else {
            (paid.details.clone(), options.selected_period_rate())
        };
        let pricing = Pricing::of_request(body, paid.request, Some(paid.period), paid.by)
            .unanswered(paid.unanswered);
        if !matches!(
            body.conversion,
            Some(paykit_lib::bodies::Conversion::PerPeriod)
        ) {
            return if named.is_none() {
                Ok(pricing)
            } else {
                Err(
                    Refusal::Usage("Paykit spec 8.2: this request has no per-period rates".into())
                        .into(),
                )
            };
        }
        let service = self.service_time();
        let device = self.now();
        // A quote held by this occurrence can still be used until its signed expiry.
        details.retain(|signed| {
            matches!(signed.body(), Body::PaymentPeriodDetails(details) if details.rates.is_some())
                && named.is_none_or(|id| signed.message().msg_id == id)
                && rates_current(signed, device, service)
        });
        if named.is_some() && details.is_empty() {
            return Err(Refusal::NoDestination("Paykit spec 8.2: the selected period rates are unavailable or outside their validity".into()).into());
        }
        details.sort_by(|a, b| period_details_order(b.message(), a.message()));
        Ok(pricing.with_period_rates(details))
    }

    /// The attempt's `server_time_in(s, null)` on a Billing Period (Paykit spec 8.2, "Not
    /// before its start"): `s` the period's start once the latest service time verified is
    /// at or past it; before it, the period is paid only by the user who confirmed paying
    /// it early, and `s` is that latest service time, so the service never applies the
    /// attempt before the user agreed.
    fn not_before(&self, period: &PeriodRef, options: &PayOptions) -> Result<Condition> {
        let start = match self.service_time() {
            Some(t) if t >= period.starts_at => period.starts_at,
            Some(t) if options.early_payment_confirmed.is_some() => t,
            _ => return Err(Refusal::PeriodNotStarted.into()),
        };
        Ok(Condition::ServerTimeIn {
            start: Some(start),
            end: None,
        })
    }

    /// Write the period at the version the attempt judged (Paykit spec 8.2, 8.3).
    /// An attempt by hand sets the manual-only mark. When it is already marked the
    /// exact current write can be conditioned on directly.
    ///
    /// # Errors
    ///
    /// [`Refusal::HeldForUser`] for a period record held whose value doesn't read, never
    /// written over; the client's errors.
    async fn period_attempt_write(
        &mut self,
        target: &ActivityTarget,
        held: Option<&ActivityRecord>,
        request: &RequestRef,
        period: &PeriodRef,
        by: Initiator,
    ) -> Result<Option<(Vec<Condition>, OpKind)>> {
        let mut next = match held {
            Some(record)
                if record.manual_only
                    && by == Initiator::User
                    && !self.kept_over_a_delete(target).await? =>
            {
                return Ok(None)
            }
            Some(record) => record.clone(),
            None => {
                let content = self
                    .app
                    .shared_record(&self.activity_key(target)?)
                    .await?
                    .map(|held| held.content);
                if content.is_some_and(|content| content != RecordContent::Deleted) {
                    return Err(period_record_unread());
                }
                bare_period_record(request, period)
            }
        };
        if by == Initiator::User {
            next.manual_only = true;
        } else if !next.stored().is_empty() {
            next.status = Some("paying".into());
        }
        Ok(Some(
            self.app
                .record_op(&target.record_target(), Some(&next.to_json()?), Vec::new())
                .await?,
        ))
    }

    /// The request record's write in the batch of an attempt on the Billing Period starting
    /// at `start`, when `record`, at `target`, doesn't list it in `attempted_periods`
    /// (Paykit spec 8.2): the period added at the record's next version, and every listed
    /// period whose claim, read now, has no open attempt dropped, each with a `claim_step`
    /// condition at the step read, so an attempt on it meanwhile fails the batch. `None` for
    /// a period listed already, whose attempt writes no record, unless the app keeps only its
    /// copy over the record's delete: it writes that back (Paykit spec 6.1).
    ///
    /// # Errors
    ///
    /// [`Refusal::AttemptedPeriodsFull`] with 16 listed and none finished; the client's
    /// errors.
    async fn attempted_write(
        &mut self,
        target: &ActivityTarget,
        record: &ActivityRecord,
        request: &RequestRef,
        start: u64,
    ) -> Result<Option<(Vec<Condition>, OpKind)>> {
        if record.attempted_periods.contains(&start) && !self.kept_over_a_delete(target).await? {
            return Ok(None);
        }
        let (finished, conditions) = self.finished_periods(record, request, false).await?;
        let list = attempted_with(&record.attempted_periods, start, &finished)
            .ok_or(Refusal::AttemptedPeriodsFull)?;
        let mut next = record.clone();
        next.attempted_periods = list;
        Ok(Some(
            self.app
                .record_op(&target.record_target(), Some(&next.to_json()?), conditions)
                .await?,
        ))
    }

    /// The periods `record` lists in `attempted_periods` whose claims, read now, have no
    /// open attempt, with the `claim_step` condition of each at the step read (Paykit spec
    /// 8.2, "Attempted periods"). For a cancellation (`stops`), a claim the Dispatch doesn't
    /// answer about now leaves its period and those after it listed: the user's stop doesn't
    /// wait for that.
    pub(crate) async fn finished_periods(
        &mut self,
        record: &ActivityRecord,
        request: &RequestRef,
        stops: bool,
    ) -> Result<(Vec<u64>, Vec<Condition>)> {
        let mut finished = Vec::new();
        let mut conditions = Vec::new();
        for listed in &record.attempted_periods {
            let claim_key = self.obligation(&request.payee, &request.request_hash, *listed);
            let view = match self.read_claim(&claim_key).await {
                Ok(read) => read.map(|read| read.view),
                Err(error) if stops && crate::hold::unanswered(&error) => break,
                Err(error) => return Err(error),
            };
            if let Some(step) = finished_step(view.as_ref()) {
                finished.push(*listed);
                conditions.push(Condition::ClaimStep { claim_key, step });
            }
        }
        Ok((finished, conditions))
    }
}

#[cfg(test)]
mod not_open_tests {
    use super::*;
    use pubky_dispatch_client::app::Unopened;

    #[test]
    fn test_periods_request_record_waiting_for_its_key_waits() {
        let sealed = RecordContent::Unreadable(Unopened::KeyNotHeld { data_epoch: 2 });
        assert_eq!(
            not_open_refusal(Some(&sealed)),
            Refusal::NotNow(crate::NotNowReason::ValueAwaitsKey)
        );
    }

    #[test]
    fn test_periods_request_record_that_does_not_read_is_held_for_the_user() {
        for held in [
            Some(RecordContent::Value(b"{".to_vec())),
            Some(RecordContent::Unreadable(Unopened::DoesNotOpen)),
            None,
        ] {
            assert!(matches!(
                not_open_refusal(held.as_ref()),
                Refusal::HeldForUser(crate::HeldForUserReason::RecordUnreadable(_))
            ));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use paykit_lib::Label;

    use super::*;
    use crate::activity::{empty, place};
    use crate::testkit::{object, Party};

    fn details(bob: &Party, alice: &Party, request: [u8; 32], expires: &str) -> StoredMessage {
        bob.message(
            alice,
            "paykit.payment_period_details",
            vec![request],
            object(json!({
                "billing_period": {
                    "starts_at": "2026-02-28T00:00:00.000Z",
                    "ends_at": "2026-03-31T00:00:00.000Z"
                },
                "expires_at": expires,
                "payment_endpoints": { "btc-lightning-bolt11": "lnbc1period" }
            })),
        )
    }

    /// A monthly usd request from 2026-01-31, with `conversion` as its conversion terms.
    pub(crate) fn monthly(conversion: Option<serde_json::Value>) -> PaymentRequest {
        let mut body = json!({
            "amount": { "asset": "usd", "value": "10" },
            "payment_reference": "plan-1",
            "proposal_expires_at": null,
            "payment_deadline": { "type": "period_start", "seconds": 86400 },
            "recurrence": {
                "anchor": "2026-01-31T00:00:00.000Z", "ends_at": null, "every": 1,
                "starts_at": "2026-01-31T00:00:00.000Z", "unit": "month"
            }
        });
        if let Some(conversion) = conversion {
            body["conversion"] = conversion;
        }
        PaymentRequest::from_body(&object(body)).unwrap()
    }

    fn parties() -> (Party, Party) {
        (
            Party::new("alice", "wallet", &["paykit_pay", "paykit_contacts"]),
            Party::new(
                "bob",
                "shop",
                &["paykit_request", "paykit_settlements", "paykit_contacts"],
            ),
        )
    }

    #[test]
    fn test_periods_details_latest_held_first_none_replaced() {
        let (alice, bob) = parties();
        let mut record = empty(ActivitySide::Payer, bob.id());
        let first = details(&bob, &alice, [7; 32], "2026-03-01T00:00:00.000Z");
        let second = details(&bob, &alice, [7; 32], "2026-03-02T00:00:00.000Z");
        let (earlier, later) = if period_details_order(first.message(), second.message())
            == std::cmp::Ordering::Less
        {
            (first, second)
        } else {
            (second, first)
        };
        assert!(place(&mut record, Role::PeriodDetails, later.clone()));
        assert!(place(&mut record, Role::PeriodDetails, earlier.clone()));
        assert_eq!(record.period_details.as_ref().unwrap().hash(), later.hash());
        assert_eq!(record.earlier_details.len(), 1);
        assert_eq!(record.earlier_details[0].hash(), earlier.hash());
        assert_eq!(record.request_hash, Some([7; 32]));
        let json = record.to_json().unwrap();
        let read = ActivityRecord::read(&json, &alice.id(), ActivitySide::Payer).unwrap();
        assert_eq!(read.request_hash, Some([7; 32]));
        let view = period_view([1; 32], &read, &monthly(None)).unwrap();
        assert_eq!(view.details[0].msg_id, later.message().msg_id);
        assert_eq!(view.details.len(), 2);
        // The same details again change nothing.
        assert!(!place(&mut record, Role::PeriodDetails, later));
    }

    #[test]
    fn test_periods_details_invalid_against_the_request_left_out_of_the_valid_details() {
        let (alice, bob) = parties();
        let mut record = empty(ActivitySide::Payer, bob.id());
        let with_rates = bob.message(
            &alice,
            "paykit.payment_period_details",
            vec![[7; 32]],
            object(json!({
                "billing_period": {
                    "starts_at": "2026-02-28T00:00:00.000Z",
                    "ends_at": "2026-03-31T00:00:00.000Z"
                },
                "expires_at": "2026-03-01T00:00:00.000Z",
                "payment_endpoints": { "btc-lightning-bolt11": "lnbc1period" },
                "rates": [{ "asset": "btc", "value": "0.00001234" }]
            })),
        );
        assert!(place(&mut record, Role::PeriodDetails, with_rates.clone()));
        let per_period = monthly(Some(json!({ "type": "per_period" })));
        let view = period_view([1; 32], &record, &per_period).unwrap();
        assert_eq!(view.details.len(), 1);
        assert_eq!(view.details[0].rates.len(), 1);
        assert_eq!(valid_details(&record, &per_period).len(), 1);
        // Rates under fixed conversion terms, or none, make the details invalid against the
        // request: the record still binds, and neither shows them nor counts them valid.
        let fixed = monthly(Some(json!({ "type": "fixed",
            "rates": [{ "asset": "btc", "value": "0.00001234" }] })));
        for request in [fixed, monthly(None)] {
            let view = period_view([1; 32], &record, &request).unwrap();
            assert!(view.details.is_empty());
            assert!(valid_details(&record, &request).is_empty());
        }
        // Details with a destination only stay, beside them.
        let endpoints_only = details(&bob, &alice, [7; 32], "2026-03-02T00:00:00.000Z");
        assert!(place(
            &mut record,
            Role::PeriodDetails,
            endpoints_only.clone()
        ));
        let shown = valid_details(&record, &monthly(None));
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].hash(), endpoints_only.hash());
        let view = period_view([1; 32], &record, &monthly(None)).unwrap();
        assert_eq!(view.details.len(), 1);
        assert_eq!(view.details[0].msg_id, endpoints_only.message().msg_id);
    }

    /// The payee app of `label`, of bob's identity, holding only that labelled selling scope.
    fn labelled(label: &str) -> Party {
        Party::new(
            "bob",
            label,
            &[
                &format!("paykit_request:{label}"),
                "paykit_settlements",
                "paykit_contacts",
            ],
        )
    }

    #[test]
    fn test_periods_details_from_another_label_left_out_of_the_valid_details() {
        let (alice, bob) = parties();
        let shop1 = labelled("shop1");
        let mut labelled_request = monthly(None);
        labelled_request.label = Some(Label::parse("shop1").unwrap());
        for (sender, label, valid) in [
            (&shop1, Some(&labelled_request), true),
            (&labelled("shop2"), Some(&labelled_request), false),
            (&bob, Some(&labelled_request), true),
            (&shop1, None, false),
        ] {
            let request = label.cloned().unwrap_or_else(|| monthly(None));
            let mut record = empty(ActivitySide::Payer, bob.id());
            let held = details(sender, &alice, [7; 32], "2026-03-01T00:00:00.000Z");
            assert!(place(&mut record, Role::PeriodDetails, held));
            // The record holds no request, so it binds whatever the sender; its reader
            // judges the details against the request record's request.
            record.to_json().unwrap();
            assert_eq!(valid_details(&record, &request).len(), usize::from(valid));
            let view = period_view([1; 32], &record, &request).unwrap();
            assert_eq!(view.details.len(), usize::from(valid));
        }
    }

    #[test]
    fn test_periods_receipt_from_another_label_credits_no_period() {
        let (alice, _) = parties();
        let mut request = monthly(None);
        request.label = Some(Label::parse("shop1").unwrap());
        for (sender, credited) in [(labelled("shop1"), true), (labelled("shop2"), false)] {
            let receipt = sender.message(
                &alice,
                "paykit.payment_receipt",
                vec![[3; 32], [7; 32]],
                object(json!({
                    "attempt_id": "DgCVYQKL1eyDacZvG6YhZg",
                    "billing_period": {
                        "starts_at": "2026-02-28T00:00:00.000Z",
                        "ends_at": "2026-03-31T00:00:00.000Z"
                    }
                })),
            );
            let mut record = empty(ActivitySide::Payer, sender.id());
            assert!(place(&mut record, Role::Receipt, receipt));
            let view = period_view([1; 32], &record, &request).unwrap();
            assert_eq!(view.credited, credited);
            assert_eq!(view.receipt.is_some(), credited);
            assert_eq!(
                received_receipt([1; 32], &record, Some(&request)).is_some(),
                credited
            );
        }
    }

    #[test]
    fn test_periods_receive_places_nothing_from_another_label() {
        // Check each original signer against the request. The period receipt belongs
        // beside the payer's signed proof, with the recurring request as its parent.
        let (alice, _) = parties();
        let shop1 = labelled("shop1");
        let mut body = json!({
            "amount": { "asset": "usd", "value": "10" },
            "payment_reference": "plan-1",
            "proposal_expires_at": null,
            "payment_deadline": { "type": "period_start", "seconds": 86400 },
            "recurrence": {
                "anchor": "2026-01-31T00:00:00.000Z", "ends_at": null, "every": 1,
                "starts_at": "2026-01-31T00:00:00.000Z", "unit": "month"
            }
        });
        body["label"] = json!("shop1");
        let request = shop1.message(&alice, "paykit.payment_request", Vec::new(), object(body));
        let mut record = empty(ActivitySide::Payer, shop1.id());
        assert!(place(&mut record, Role::Request, request.clone()));
        let target = ActivityTarget::payer(vec![1]);
        let terms = details(&shop1, &alice, request.hash(), "2026-03-01T00:00:00.000Z");
        let billing_period = terms.body().billing_period().copied();
        let attempt_id = paykit_lib::AttemptId::from_bytes([9; 16]);
        let (_, parent) = request_of(&record).unwrap();
        let proof_body = paykit_lib::bodies::PaymentProof {
            attempt_id,
            billing_period,
            payment_endpoint_identifier: PaymentEndpointIdentifier::new("btc-lightning-bolt11")
                .unwrap(),
            payment_app_id: shop1.app_id(),
            list_version: None,
            amount: None,
            allowance_id: None,
            label: parent.label.clone(),
            payment_reference: Some(parent.payment_reference.clone()),
            proof: object(json!({ "preimage": "00" })),
        };
        let proof = alice.message(
            &shop1,
            "paykit.payment_proof",
            vec![request.hash(), terms.hash()],
            proof_body.to_body(2).unwrap(),
        );
        let proof_hash = proof.hash();
        let mut period = empty(ActivitySide::Payer, shop1.id());
        assert!(place(&mut period, Role::PeriodDetails, terms));
        assert!(place(&mut period, Role::Proof, proof));
        let receipt_body = paykit_lib::bodies::PaymentReceipt {
            attempt_id,
            billing_period,
            metadata: None,
            payment_reference: None,
        }
        .to_body(2)
        .unwrap();
        for (sender, taken) in [(shop1, true), (labelled("shop2"), false)] {
            let held = details(&sender, &alice, request.hash(), "2026-03-01T00:00:00.000Z");
            let into = crate::receive::period_or_request(
                &alice.id(),
                &target,
                &record,
                &held,
                &request.hash(),
            );
            assert_eq!(into.is_some(), taken);
            let receipt = sender.message(
                &alice,
                "paykit.payment_receipt",
                vec![proof_hash, request.hash()],
                receipt_body.clone(),
            );
            assert!(crate::receive::receipt_on_record(&record, &receipt).is_none());
            assert_eq!(
                matches!(
                    crate::receive::period_receipt(&receipt, &period, &record),
                    crate::receive::PeriodReceipt::Matched
                ),
                taken
            );
        }
    }

    #[test]
    fn test_periods_request_record_refuses_another_labels_receipt_and_cancellation() {
        let (alice, _) = parties();
        let shop1 = labelled("shop1");
        let body = json!({
            "amount": { "asset": "usd", "value": "10" },
            "payment_reference": "order-1",
            "proposal_expires_at": null,
            "label": "shop1"
        });
        let request = shop1.message(&alice, "paykit.payment_request", Vec::new(), object(body));
        for (sender, passes) in [(&shop1, true), (&labelled("shop2"), false)] {
            for (kind, refs, body, role) in [
                (
                    "paykit.payment_receipt",
                    vec![[3; 32], request.hash()],
                    json!({ "attempt_id": "DgCVYQKL1eyDacZvG6YhZg" }),
                    Role::Receipt,
                ),
                (
                    "paykit.payment_request_cancellation",
                    vec![request.hash()],
                    json!({ "reason": null }),
                    Role::Cancellation,
                ),
            ] {
                let mut record = empty(ActivitySide::Payer, shop1.id());
                assert!(place(&mut record, Role::Request, request.clone()));
                let message = sender.message(&alice, kind, refs, object(body));
                assert!(place(&mut record, role, message));
                assert_eq!(record.to_json().is_ok(), passes, "{kind}");
            }
        }
    }

    #[test]
    fn test_periods_details_without_room_stored_no_more() {
        let (alice, bob) = parties();
        let mut record = empty(ActivitySide::Payer, bob.id());
        let next = || {
            let mut body = details(&bob, &alice, [7; 32], "2026-03-01T00:00:00.000Z")
                .message()
                .body
                .clone();
            body.insert("padding".into(), json!("x".repeat(15_000)));
            bob.message(&alice, "paykit.payment_period_details", vec![[7; 32]], body)
        };
        let mut last = next();
        while record.has_room_for_details(&last) {
            let held = record.details().len();
            assert!(place(&mut record, Role::PeriodDetails, last.clone()));
            assert_eq!(record.details().len(), held + 1);
            last = next();
        }
        let held = record.details().len();
        assert!(held >= 8, "{held}");
        assert!(place(&mut record, Role::PeriodDetails, last.clone()));
        assert_eq!(record.details().len(), held);
        assert!(record.details().iter().all(|d| d.hash() != last.hash()));
        // Processed, not stored: only reflected.
        assert!(record.reflects(&last.message().msg_id));
        record.to_json().unwrap();
    }

    #[test]
    fn test_periods_details_as_late_with_another_hash_leave_the_held_ones() {
        // Two details with one `created_at` and `msg_id` but other bodies: an equivocation,
        // the held ones staying (Paykit wire 4.9).
        let (alice, bob) = parties();
        let held = details(&bob, &alice, [7; 32], "2026-03-01T00:00:00.000Z");
        let mut body = held.message().body.clone();
        body.insert(
            "expires_at".into(),
            serde_json::Value::String("2026-03-09T00:00:00.000Z".into()),
        );
        let msg_id = held.message().msg_id.clone();
        let other = bob
            .try_message_with(
                &alice,
                "paykit.payment_period_details",
                vec![[7; 32]],
                body,
                |message| message.msg_id = msg_id,
            )
            .unwrap();
        assert_ne!(other.hash(), held.hash());
        let mut record = empty(ActivitySide::Payer, bob.id());
        assert!(place(&mut record, Role::PeriodDetails, held.clone()));
        place(&mut record, Role::PeriodDetails, other);
        assert_eq!(record.details().len(), 1);
        assert_eq!(record.period_details.as_ref().unwrap().hash(), held.hash());
        record.to_json().unwrap();
    }

    #[test]
    fn test_periods_proof_awaits_the_details_it_names_on_every_path() {
        // The one check of the receive step and both later writes: a proof naming details
        // its period record doesn't hold, absent or held without them, waits for them. Beside
        // a proof the record holds it isn't stored, and waits for nothing.
        let (alice, bob) = parties();
        let held = details(&bob, &alice, [7; 32], "2026-03-01T00:00:00.000Z");
        let body = paykit_lib::bodies::PaymentProof {
            attempt_id: paykit_lib::AttemptId::from_bytes([9; 16]),
            billing_period: Some(PeriodRef {
                starts_at: 1_772_236_800_000,
                ends_at: 1_774_915_200_000,
            }),
            payment_endpoint_identifier: PaymentEndpointIdentifier::new("btc-lightning-bolt11")
                .unwrap(),
            payment_app_id: [0; 16],
            list_version: None,
            amount: None,
            allowance_id: None,
            label: None,
            payment_reference: None,
            proof: object(json!({ "preimage": "00" })),
        }
        .to_body(2)
        .unwrap();
        let first = alice.message(&bob, "paykit.payment_proof", vec![[7; 32]], body.clone());
        let proof = alice.message(
            &bob,
            "paykit.payment_proof",
            vec![[7; 32], held.hash()],
            body,
        );
        let awaits = crate::receive::awaits_named_details;
        assert!(awaits(None, ActivitySide::Payee, &proof));
        let mut record = empty(ActivitySide::Payee, alice.id());
        assert!(awaits(Some(&record), ActivitySide::Payee, &proof));
        let mut paid = record.clone();
        assert!(place(&mut paid, Role::Proof, first));
        assert!(!awaits(Some(&paid), ActivitySide::Payee, &proof));
        assert!(place(&mut record, Role::PeriodDetails, held));
        assert!(!awaits(Some(&record), ActivitySide::Payee, &proof));
    }

    #[test]
    fn test_periods_named_period_of_the_request_only() {
        let request = PaymentRequest::from_body(&object(json!({
            "amount": { "asset": "btc", "value": "1" },
            "payment_reference": "plan-1",
            "proposal_expires_at": null,
            "recurrence": {
                "anchor": "2026-01-31T00:00:00.000Z", "ends_at": null, "every": 1,
                "starts_at": "2026-01-31T00:00:00.000Z", "unit": "month"
            }
        })))
        .unwrap();
        let (alice, bob) = parties();
        let good = details(&bob, &alice, [7; 32], "2026-03-01T00:00:00.000Z");
        assert_eq!(
            named_period(&request, &good).unwrap().unwrap().start_secs(),
            1_772_236_800
        );
        let other = bob.message(
            &alice,
            "paykit.payment_period_details",
            vec![[7; 32]],
            object(json!({
                "billing_period": {
                    "starts_at": "2026-02-27T00:00:00.000Z",
                    "ends_at": "2026-03-31T00:00:00.000Z"
                },
                "expires_at": "2026-03-01T00:00:00.000Z",
                "payment_endpoints": { "btc-lightning-bolt11": "lnbc1period" }
            })),
        );
        assert!(named_period(&request, &other).is_err());
    }

    #[test]
    fn test_periods_stores_details_with_no_verified_time_waits_for_one() {
        // A monthly request from 2026-01-31, each period due 1 s after its start.
        let (alice, bob) = parties();
        let request = bob.message(
            &alice,
            "paykit.payment_request",
            Vec::new(),
            object(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "plan-1",
                "proposal_expires_at": null,
                "payment_deadline": { "type": "period_start", "seconds": 1 },
                "recurrence": {
                    "anchor": "2026-01-31T00:00:00.000Z", "ends_at": null, "every": 1,
                    "starts_at": "2026-01-31T00:00:00.000Z", "unit": "month"
                }
            })),
        );
        let mut record = empty(ActivitySide::Payer, bob.id());
        record.request = Some(request.clone());
        record.response = Some(alice.message(
            &bob,
            "paykit.payment_request_acceptance",
            vec![request.hash()],
            object(json!({})),
        ));
        let first = bob.message(
            &alice,
            "paykit.payment_period_details",
            vec![request.hash()],
            object(json!({
                "billing_period": {
                    "starts_at": "2026-01-31T00:00:00.000Z",
                    "ends_at": "2026-02-28T00:00:00.000Z"
                },
                "expires_at": "2026-03-01T00:00:00.000Z",
                "payment_endpoints": { "btc-lightning-bolt11": "lnbc1period" }
            })),
        );
        let second = details(&bob, &alice, request.hash(), "2026-03-01T00:00:00.000Z");
        // No time verified: which periods have started can't be told, so the details wait
        // for a verified time, the first period's as any other's.
        let window = |details: &StoredMessage, t: Option<u64>| {
            stores_details(&record, None, details, t, false).unwrap()
        };
        assert_eq!(window(&first, None), Window::NoTime);
        assert_eq!(window(&second, None), Window::NoTime);
        // A verified time decides. 2 s into the first period its payment deadline, 1 s after
        // its start, has passed: it takes no details, and the next to start does.
        let jan_31 = 1_769_817_600_000;
        let t = Some(jan_31 + 2_000);
        assert_eq!(window(&first, t), Window::Closed);
        assert_eq!(window(&second, t), Window::Takes);
        // Within its deadline, the first period takes them.
        assert_eq!(window(&first, Some(jan_31 + 500)), Window::Takes);
        // The deadline's own millisecond is within it: an attempt is still taken then, the
        // attempt's `deadline` being the millisecond after it.
        assert_eq!(window(&first, Some(jan_31 + 1_000)), Window::Takes);
        assert_eq!(window(&first, Some(jan_31 + 1_001)), Window::Closed);
    }

    #[test]
    fn test_periods_stores_details_not_for_a_period_shown_paid() {
        let (alice, bob) = parties();
        let request = bob.message(
            &alice,
            "paykit.payment_request",
            Vec::new(),
            object(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "plan-1",
                "proposal_expires_at": null,
                "recurrence": {
                    "anchor": "2026-01-31T00:00:00.000Z", "ends_at": null, "every": 1,
                    "starts_at": "2026-01-31T00:00:00.000Z", "unit": "month"
                }
            })),
        );
        let mut record = empty(ActivitySide::Payer, bob.id());
        record.request = Some(request.clone());
        record.response = Some(alice.message(
            &bob,
            "paykit.payment_request_acceptance",
            vec![request.hash()],
            object(json!({})),
        ));
        let second = details(&bob, &alice, request.hash(), "2026-03-01T00:00:00.000Z");
        let t = Some(1_772_236_800_000);
        let period = empty(ActivitySide::Payer, bob.id());
        assert_eq!(
            stores_details(&record, Some(&period), &second, t, false).unwrap(),
            Window::Takes
        );
        // The period record's paid state decides, whatever the time.
        let (_, body) = request_of(&record).unwrap();
        let named = body
            .named_period(second.body().billing_period().unwrap())
            .unwrap();
        assert_eq!(
            takes_details(body, &named, false, t).unwrap(),
            Window::Takes
        );
        assert_eq!(
            takes_details(body, &named, true, t).unwrap(),
            Window::Closed
        );
        // Shown paid, it takes none with no time verified too.
        assert_eq!(
            takes_details(body, &named, true, None).unwrap(),
            Window::Closed
        );
    }

    #[test]
    fn test_periods_stores_details_only_while_the_subscription_runs() {
        let (alice, bob) = parties();
        let request = bob.message(
            &alice,
            "paykit.payment_request",
            Vec::new(),
            object(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "plan-1",
                "proposal_expires_at": null,
                "recurrence": {
                    "anchor": "2026-01-31T00:00:00.000Z", "ends_at": null, "every": 1,
                    "starts_at": "2026-01-31T00:00:00.000Z", "unit": "month"
                }
            })),
        );
        let second = details(&bob, &alice, request.hash(), "2026-03-01T00:00:00.000Z");
        let t = Some(1_772_236_800_000);
        let mut record = empty(ActivitySide::Payer, bob.id());
        record.request = Some(request.clone());
        // Not accepted: none stored.
        assert_eq!(
            stores_details(&record, None, &second, t, false).unwrap(),
            Window::Closed
        );
        let reply = |kind: &str| alice.message(&bob, kind, vec![request.hash()], object(json!({})));
        record.response = Some(reply("paykit.payment_request_rejection"));
        assert_eq!(
            stores_details(&record, None, &second, t, false).unwrap(),
            Window::Closed
        );
        record.response = Some(reply("paykit.payment_request_acceptance"));
        assert_eq!(
            stores_details(&record, None, &second, t, false).unwrap(),
            Window::Takes
        );
        // A payee's cancellation kept and not placed yet stops it, as one the record holds.
        assert_eq!(
            stores_details(&record, None, &second, t, true).unwrap(),
            Window::Closed
        );
        record.cancellation = Some(reply("paykit.payment_request_cancellation"));
        assert_eq!(
            stores_details(&record, None, &second, t, false).unwrap(),
            Window::Closed
        );
    }

    #[test]
    fn test_periods_attempted_with_keeps_existing_start_at_cap() {
        let listed: Vec<u64> = (1..=MAX_ATTEMPTED_PERIODS as u64)
            .map(|i| i * 1000)
            .collect();
        // Re-attempting a period already listed at the 16-period cap must stay allowed.
        let kept =
            attempted_with(&listed, 5_000, &[]).expect("existing start at cap stays allowed");
        assert_eq!(kept, listed);
        // Adding a 17th distinct period when none finished is still refused.
        assert!(attempted_with(&listed, 99_000, &[]).is_none());
        // Dropping a finished period makes room for a new one.
        let replaced = attempted_with(&listed, 99_000, &[5_000]).expect("room after finished drop");
        assert_eq!(replaced.len(), MAX_ATTEMPTED_PERIODS);
        assert!(replaced.contains(&99_000));
        assert!(!replaced.contains(&5_000));
    }

    #[test]
    fn test_periods_takes_details_overflow_clamps_or_closes() {
        let (alice, bob) = parties();
        let unbounded = bob.message(
            &alice,
            "paykit.payment_request",
            Vec::new(),
            object(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "plan-unbounded",
                "proposal_expires_at": null,
                "recurrence": {
                    "anchor": "2026-01-31T00:00:00.000Z", "ends_at": null, "every": 1,
                    "starts_at": "2026-01-31T00:00:00.000Z", "unit": "month"
                }
            })),
        );
        let Body::PaymentRequest(unbounded_req) = unbounded.body() else {
            panic!("payment request");
        };
        let first = unbounded_req.recurrence.as_ref().unwrap().first().unwrap();
        // Before the first period starts, first still takes details.
        assert_eq!(
            takes_details(unbounded_req, &first, false, Some(first.starts_at - 1)).unwrap(),
            Window::Takes
        );
        // When `t` overflows `index_at`, an unbounded recurrence must fail closed instead of
        // reopening the first period.
        assert_eq!(
            takes_details(unbounded_req, &first, false, Some(u64::MAX)).unwrap(),
            Window::Closed
        );

        let bounded = bob.message(
            &alice,
            "paykit.payment_request",
            Vec::new(),
            object(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "plan-bounded",
                "proposal_expires_at": null,
                "recurrence": {
                    "anchor": "2026-01-01T00:00:00.000Z",
                    "ends_at": "2028-01-01T00:00:00.000Z",
                    "every": 1,
                    "starts_at": "2026-01-01T00:00:00.000Z",
                    "unit": "month"
                }
            })),
        );
        let Body::PaymentRequest(bounded_req) = bounded.body() else {
            panic!("payment request");
        };
        let bounded_first = bounded_req.recurrence.as_ref().unwrap().first().unwrap();
        let bounded_last = bounded_req
            .recurrence
            .as_ref()
            .unwrap()
            .last()
            .unwrap()
            .unwrap();
        // Overflow on a bounded recurrence clamps to `last`: old `first` stays closed, while
        // `last` remains within the started window.
        assert_eq!(
            takes_details(bounded_req, &bounded_first, false, Some(u64::MAX)).unwrap(),
            Window::Closed
        );
        assert_eq!(
            takes_details(bounded_req, &bounded_last, false, Some(u64::MAX)).unwrap(),
            Window::Takes
        );
    }
}
