//! Route planning (`plan`), single-route confirmed execution (`execute`), Stage A/B hard
//! eligibility gates, and provider adapter seams (`specs/solver/solver-modes.md` Sections 3-6;
//! `specs/v0.2/capabilities-and-routing.md` Sections 3.1-3.3).
//!
//! Like the rest of `paykit-solver`, this module does no I/O and reads no wall clock: hosts
//! supply their own [`QuoteAdapter`], [`RouteExecutor`], and clock callback `now_ms`.

use std::collections::{HashMap, HashSet};
use std::fmt;

use paykit_lib::{
    amount_for_endpoint, AttemptId, EndpointAmount, PaymentAmount, PaymentEndpointIdentifier, Rate,
};

use crate::identifiers::{IdentifierFacts, IdentifierTable};
use crate::math::mul_div;
use crate::rank::{
    comparable_spend, fits_deadline, logged_route_id, rank, Atomicity, Candidate, Group, Mode,
    Policy, SolverError,
};

/// Minimum seconds a binding quote's `valid_until_unix` must lie ahead of `now_ms` (Gate 8;
/// `specs/solver/solver-modes.md` Section 5).
pub const DEFAULT_MIN_QUOTE_FRESHNESS_S: u64 = 5;

/// Deadlines governing a plan and its confirmed execution (`specs/solver/solver-modes.md`
/// Section 3 item 3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanDeadlines {
    /// When the payment must have settled, in Unix milliseconds (`None` when none).
    pub payment_deadline_ms: Option<u64>,
    /// Expiry of the Period details' conversion rates that price a route, in Unix milliseconds
    /// (Paykit spec 8.2; applies only to routes where `uses_period_rates` is `true`).
    pub rates_expire_at_ms: Option<u64>,
}

impl PlanDeadlines {
    /// Deadlines with `payment_deadline_ms` and `rates_expire_at_ms`.
    pub const fn new(payment_deadline_ms: Option<u64>, rates_expire_at_ms: Option<u64>) -> Self {
        Self {
            payment_deadline_ms,
            rates_expire_at_ms,
        }
    }

    /// The effective deadline that applies to a route (`specs/solver/solver-modes.md` Section 3
    /// item 3): `payment_deadline_ms`, tightened to `rates_expire_at_ms` when the route pays at
    /// Period details' rates.
    pub fn effective_for(&self, uses_period_rates: bool) -> Option<u64> {
        let rate_deadline = if uses_period_rates {
            self.rates_expire_at_ms
        } else {
            None
        };
        match (self.payment_deadline_ms, rate_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether `now_ms` alone has already missed an applicable deadline or expired the Period
    /// details' rates (`specs/solver/solver-modes.md` Section 3 item 3).
    pub fn expired_at(&self, now_ms: u64, uses_period_rates: bool) -> bool {
        if self.payment_deadline_ms.is_some_and(|d| now_ms >= d) {
            return true;
        }
        uses_period_rates && self.rates_expire_at_ms.is_some_and(|exp| now_ms >= exp)
    }
}

/// Hard-gate and ranking policy for [`plan`] (`specs/solver/solver-modes.md` Sections 4-5;
/// `specs/v0.2/capabilities-and-routing.md` Section 3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanPolicy {
    /// Ranking thresholds (`mode_premium_bps` and `fanout_budget`).
    pub rank: Policy,
    /// Weakest permitted atomicity class (Gate 3): candidates with `atomicity > atomicity_min`
    /// are excluded (smaller enum variants are stronger).
    pub atomicity_min: Atomicity,
    /// Maximum total fee over the requested amount in basis points (Gates 5 & 8); `None`
    /// disables the solver-level fee cap.
    pub max_fee_bps: Option<u16>,
    /// Minimum remaining quote validity in seconds (Gate 8; default 5 s).
    pub min_quote_freshness_s: u64,
    /// When `true` (`BackgroundWake`), excludes routes requiring interactive foreground user
    /// steps (Gate 4).
    pub allow_background_only: bool,
    /// Whether the host can wake in the background to complete reverse HTLC claims (Gate 4).
    pub push_wake_available: bool,
    /// When `true` (`AllowanceAutoPay`), excludes `provider_trusted` and `fiat_attested` legs
    /// (`specs/solver/solver-modes.md` Section 4.5; Gate 6).
    pub allowance_auto_pay: bool,
}

impl Default for PlanPolicy {
    fn default() -> Self {
        Self {
            rank: Policy::default(),
            atomicity_min: Atomicity::FiatAttested,
            max_fee_bps: None,
            min_quote_freshness_s: DEFAULT_MIN_QUOTE_FRESHNESS_S,
            allow_background_only: false,
            push_wake_available: true,
            allowance_auto_pay: false,
        }
    }
}

impl PlanPolicy {
    /// Set the weakest permitted atomicity class (Gate 3).
    #[must_use]
    pub const fn with_atomicity_min(mut self, atomicity_min: Atomicity) -> Self {
        self.atomicity_min = atomicity_min;
        self
    }

    /// Set the maximum fee cap in basis points of the requested amount (Gates 5 & 8).
    #[must_use]
    pub const fn with_max_fee_bps(mut self, max_fee_bps: u16) -> Self {
        self.max_fee_bps = Some(max_fee_bps);
        self
    }

    /// Configure this policy for unattended Allowance automatic execution (Gates 4 & 6;
    /// `specs/solver/solver-modes.md` Section 4.5).
    #[must_use]
    pub const fn with_allowance_auto_pay(mut self, allowance_auto_pay: bool) -> Self {
        self.allowance_auto_pay = allowance_auto_pay;
        if allowance_auto_pay {
            self.allow_background_only = true;
        }
        self
    }

    /// Configure background-only liveness (Gate 4).
    #[must_use]
    pub const fn with_background_only(mut self, allow_background_only: bool) -> Self {
        self.allow_background_only = allow_background_only;
        self
    }

    /// Configure whether push wake-ups are available for reverse claims (Gate 4).
    #[must_use]
    pub const fn with_push_wake_available(mut self, push_wake_available: bool) -> Self {
        self.push_wake_available = push_wake_available;
        self
    }

    /// Set the ranking thresholds (`mode_premium_bps` and `fanout_budget`).
    #[must_use]
    pub const fn with_rank_policy(mut self, rank: Policy) -> Self {
        self.rank = rank;
        self
    }
}

/// Pre-quote route candidate supplied by a wallet's direct or provider adapter (Stage A).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndicativeRoute {
    /// Candidate facts used for Stage A filtering and pre-ranking.
    pub candidate: Candidate,
    /// Destination Payment Endpoint Identifier (validated against the normative identifier
    /// facts table, Gate 2).
    pub destination_id: PaymentEndpointIdentifier,
    /// Optional source Payment Endpoint Identifier when drawing from a named rail (also
    /// validated against the normative identifier facts table, Gate 2).
    pub source_id: Option<PaymentEndpointIdentifier>,
    /// Expected settlement network (for example `"bitcoin"` or `"regtest"`), checked against
    /// [`IdentifierFacts::network`] when present.
    pub expected_network: Option<String>,
    /// Whether pricing this candidate sends an RFQ carrying the payment's amount or
    /// destination to a provider (`specs/solver/solver-modes.md` Section 4.4).
    pub needs_rfq: bool,
    /// Whether execution requires interactive foreground user confirmation (Gate 4).
    pub requires_foreground: bool,
    /// Whether execution requires background push wake-ups, such as reverse HTLC claim
    /// delivery (Gate 4).
    pub requires_push_wake: bool,
    /// Whether this route pays at Period details' conversion rates (`rates_expire_at_ms`
    /// applies to its deadline; `specs/solver/solver-modes.md` Section 3 item 3).
    pub uses_period_rates: bool,
}

impl IndicativeRoute {
    /// Build an indicative route for `candidate` paying `destination_id`.
    pub fn new(
        candidate: Candidate,
        destination_id: PaymentEndpointIdentifier,
        needs_rfq: bool,
    ) -> Self {
        Self {
            candidate,
            destination_id,
            source_id: None,
            expected_network: None,
            needs_rfq,
            requires_foreground: false,
            requires_push_wake: false,
            uses_period_rates: false,
        }
    }

    /// Attach a source Payment Endpoint Identifier checked against the normative table.
    #[must_use]
    pub fn with_source_id(mut self, source_id: PaymentEndpointIdentifier) -> Self {
        self.source_id = Some(source_id);
        self
    }

    /// Pin the expected settlement network (for example `"bitcoin"` or `"testnet"`).
    #[must_use]
    pub fn with_expected_network(mut self, network: impl Into<String>) -> Self {
        self.expected_network = Some(network.into());
        self
    }

    /// Mark whether this route requires foreground interaction (Gate 4).
    #[must_use]
    pub const fn with_requires_foreground(mut self, requires_foreground: bool) -> Self {
        self.requires_foreground = requires_foreground;
        self
    }

    /// Mark whether this route requires background push wake-ups (Gate 4).
    #[must_use]
    pub const fn with_requires_push_wake(mut self, requires_push_wake: bool) -> Self {
        self.requires_push_wake = requires_push_wake;
        self
    }

    /// Mark whether this route is priced by Period details' expiring rates.
    #[must_use]
    pub const fn with_uses_period_rates(mut self, uses_period_rates: bool) -> Self {
        self.uses_period_rates = uses_period_rates;
        self
    }
}

impl fmt::Debug for IndicativeRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndicativeRoute")
            .field("candidate", &self.candidate)
            .field("destination_id", &self.destination_id)
            .field("source_id", &self.source_id)
            .field("expected_network", &self.expected_network)
            .field("needs_rfq", &self.needs_rfq)
            .field("requires_foreground", &self.requires_foreground)
            .field("requires_push_wake", &self.requires_push_wake)
            .field("uses_period_rates", &self.uses_period_rates)
            .finish()
    }
}

/// Binding quote returned by a [`QuoteAdapter`] for one [`IndicativeRoute`] (Stage B).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct QuotedRoute {
    /// Binding candidate facts (`route_id` must match the quoted [`IndicativeRoute`]).
    pub candidate: Candidate,
    /// Exact amount delivered to the Payee's endpoint, net of all fees (Gate 7).
    pub delivered: PaymentAmount,
    /// When the binding quote stops holding, in Unix seconds (`None` only for direct/local
    /// routes or non-expiring schedules; Gate 8).
    pub valid_until_unix: Option<u64>,
    /// Recommended Paykit `attempt` `orphan_after` horizon in seconds for this route
    /// (for example multi-day reverse swap or VHTLC timeout plus margin).
    pub orphan_after_s: Option<u64>,
    /// Whether the wallet's source balances cover `debit + max_fee` for every asset this route
    /// draws on (Gate 8).
    pub balance_sufficient: bool,
}

impl QuotedRoute {
    /// Build a binding quote carrying `candidate` and `delivered`.
    pub fn new(candidate: Candidate, delivered: PaymentAmount) -> Self {
        Self {
            candidate,
            delivered,
            valid_until_unix: None,
            orphan_after_s: None,
            balance_sufficient: true,
        }
    }

    /// Set the quote's expiry in Unix seconds (Gate 8).
    #[must_use]
    pub const fn with_valid_until_unix(mut self, valid_until_unix: u64) -> Self {
        self.valid_until_unix = Some(valid_until_unix);
        self
    }

    /// Set the recommended Paykit `attempt` `orphan_after` horizon in seconds.
    #[must_use]
    pub const fn with_orphan_after_s(mut self, orphan_after_s: u64) -> Self {
        self.orphan_after_s = Some(orphan_after_s);
        self
    }

    /// Set whether source balances cover `debit + max_fee` across all spent assets (Gate 8).
    #[must_use]
    pub const fn with_balance_sufficient(mut self, balance_sufficient: bool) -> Self {
        self.balance_sufficient = balance_sufficient;
        self
    }
}

impl fmt::Debug for QuotedRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuotedRoute")
            .field("candidate", &self.candidate)
            .field("delivered", &self.delivered)
            .field("valid_until_unix", &self.valid_until_unix)
            .field("orphan_after_s", &self.orphan_after_s)
            .field("balance_sufficient", &self.balance_sufficient)
            .finish()
    }
}

/// Host-supplied quoting seam called by [`plan`] for locally quoted routes and RFQ routes.
///
/// Implementations own any network transport, `rfq_timeout_s` enforcement, and protocol state
/// outside `paykit-solver`. Returning `None` indicates refusal, timeout, or an unquotable route.
pub trait QuoteAdapter {
    /// Price or request a binding quote for `route` at `now_ms`.
    fn quote(&self, route: &IndicativeRoute, now_ms: u64) -> Option<QuotedRoute>;
}

/// A Stage-B-verified, ranked route ready for user review or Allowance confirmation.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlannedRoute {
    /// Binding candidate facts.
    pub candidate: Candidate,
    /// Destination Payment Endpoint Identifier.
    pub destination_id: PaymentEndpointIdentifier,
    /// Exact amount delivered to the Payee's endpoint.
    pub delivered: PaymentAmount,
    /// Quote validity deadline in Unix seconds, if any.
    pub valid_until_unix: Option<u64>,
    /// Recommended Paykit `attempt` `orphan_after` horizon in seconds.
    pub orphan_after_s: Option<u64>,
    /// Whether this route is priced by Period details' expiring rates.
    pub uses_period_rates: bool,
}

impl fmt::Debug for PlannedRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlannedRoute")
            .field("candidate", &self.candidate)
            .field("destination_id", &self.destination_id)
            .field("delivered", &self.delivered)
            .field("valid_until_unix", &self.valid_until_unix)
            .field("orphan_after_s", &self.orphan_after_s)
            .field("uses_period_rates", &self.uses_period_rates)
            .finish()
    }
}

/// Result of [`plan`] (`specs/solver/solver-modes.md` Section 6).
///
/// `routes[0]` is the winning route for the review screen; the rest are still-valid ranked
/// backup quotes. Nothing is committed or funded during `plan`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RoutePlan {
    /// Ranked routes that passed Stage A, Stage B, and the Section 6 post-quote time re-check.
    pub routes: Vec<PlannedRoute>,
    /// Number of external RFQs sent during this plan (`0` when direct-first short-circuited).
    pub rfqs_sent: usize,
}

impl RoutePlan {
    /// The highest-ranked route, if any passed all gates.
    pub fn winner(&self) -> Option<&PlannedRoute> {
        self.routes.first()
    }
}

/// Inputs for [`plan`] (`specs/solver/solver-modes.md` Sections 3-6).
pub struct PlanRequest<'a> {
    /// User's preference mode (`Cheapest`, `Fastest`, or `MostPrivate`).
    pub mode: Mode,
    /// Requested Payment Amount (must be positive).
    pub requested: &'a PaymentAmount,
    /// Optional Request or Period details conversion rates (used by Gate 7 to compute exact
    /// delivered amount per destination endpoint; never used to compare cross-asset spends).
    pub conversion_rates: Option<&'a [Rate]>,
    /// Host's reference rates for comparing spends in other assets (`solver-modes.md` Section 2.1).
    pub reference_rates: &'a [Rate],
    /// Payment and Period-rate deadlines (`solver-modes.md` Section 3 item 3).
    pub deadlines: PlanDeadlines,
    /// `route_id`s whose attempts already failed for this payment (`solver-modes.md` Section 3
    /// item 4), excluded before Stage A.
    pub excluded_routes: &'a [String],
    /// Normative Payment Endpoint Identifier facts table (Gate 2).
    pub identifier_table: &'a IdentifierTable,
    /// Hard-gate and ranking policy.
    pub policy: &'a PlanPolicy,
    /// Candidate routes discovered by the wallet's direct and provider adapters.
    pub indicative: Vec<IndicativeRoute>,
}

fn quote_is_fresh(valid_until_unix: Option<u64>, now_ms: u64, min_freshness_s: u64) -> bool {
    let Some(valid_until_s) = valid_until_unix else {
        return true;
    };
    let Some(valid_until_ms) = valid_until_s.checked_mul(1_000) else {
        return false;
    };
    let Some(min_ms) = min_freshness_s.checked_mul(1_000) else {
        return false;
    };
    now_ms
        .checked_add(min_ms)
        .is_some_and(|needed| valid_until_ms >= needed)
}

fn fits_fee_cap(
    spend: &[PaymentAmount],
    requested: &PaymentAmount,
    reference_rates: &[Rate],
    max_fee_bps: Option<u16>,
) -> bool {
    let Some(cap_bps) = max_fee_bps else {
        return true;
    };
    let Some(spent) = comparable_spend(spend, requested, reference_rates) else {
        // Without a price, Stage B rejects unpriced quotes when a fee cap is configured,
        // while Stage A only calls this helper when indicative spend is non-empty.
        return false;
    };
    let Some(max_fee) = mul_div(requested.value.scaled(), u128::from(cap_bps), 10_000, false)
    else {
        return false;
    };
    requested
        .value
        .scaled()
        .checked_add(max_fee)
        .is_some_and(|ceiling| spent <= ceiling)
}

fn expected_delivery(
    requested: &PaymentAmount,
    conversion_rates: Option<&[Rate]>,
    destination_id: &PaymentEndpointIdentifier,
    facts: &IdentifierFacts,
) -> Option<PaymentAmount> {
    match amount_for_endpoint(requested, conversion_rates, destination_id, facts.unit).ok()? {
        EndpointAmount::RequestedAsset(amount) | EndpointAmount::ByRate { amount, .. } => {
            Some(amount)
        }
        _ => None,
    }
}

fn passes_stage_a(
    route: &IndicativeRoute,
    requested: &PaymentAmount,
    reference_rates: &[Rate],
    deadlines: PlanDeadlines,
    table: &IdentifierTable,
    policy: &PlanPolicy,
    now_ms: u64,
) -> Option<&'static IdentifierFacts> {
    // Gate 2: normative identifier facts table lookup & network check.
    let dest_facts = table.lookup(&route.destination_id)?;
    if let Some(expected_net) = route.expected_network.as_deref() {
        if let Some(id_net) = dest_facts.network {
            if id_net != expected_net {
                return None;
            }
        }
    }
    if let Some(source_id) = &route.source_id {
        let source_facts = table.lookup(source_id)?;
        if let Some(expected_net) = route.expected_network.as_deref() {
            if let Some(src_net) = source_facts.network {
                if src_net != expected_net {
                    return None;
                }
            }
        }
    }
    // Gate 3: atomicity floor (smaller enum value = stronger atomicity).
    if route.candidate.atomicity > policy.atomicity_min {
        return None;
    }
    // Gate 6 / solver-modes Section 4.5: AllowanceAutoPay excludes provider_trusted / fiat_attested.
    if policy.allowance_auto_pay
        && matches!(
            route.candidate.atomicity,
            Atomicity::ProviderTrusted | Atomicity::FiatAttested
        )
    {
        return None;
    }
    // Gate 4: liveness and indicative deadline fit.
    if policy.allow_background_only && route.requires_foreground {
        return None;
    }
    if !policy.push_wake_available && route.requires_push_wake {
        return None;
    }
    if deadlines.expired_at(now_ms, route.uses_period_rates) {
        return None;
    }
    let effective_deadline = deadlines.effective_for(route.uses_period_rates);
    if let Some(eta_s) = route.candidate.eta_s {
        if !fits_deadline(now_ms, Some(eta_s), effective_deadline) {
            return None;
        }
    }
    // Gate 5: indicative fee cap when the provider advertises an indicative spend; providers
    // omitting indicative pricing proceed to quoting.
    if !route.candidate.spend.is_empty()
        && !fits_fee_cap(
            &route.candidate.spend,
            requested,
            reference_rates,
            policy.max_fee_bps,
        )
    {
        return None;
    }
    Some(dest_facts)
}

#[allow(clippy::too_many_arguments)]
fn passes_stage_b(
    route: &IndicativeRoute,
    facts: &IdentifierFacts,
    quote: QuotedRoute,
    requested: &PaymentAmount,
    conversion_rates: Option<&[Rate]>,
    reference_rates: &[Rate],
    deadlines: PlanDeadlines,
    policy: &PlanPolicy,
    now_ms: u64,
) -> Option<PlannedRoute> {
    if quote.candidate.route_id != route.candidate.route_id {
        return None;
    }
    if quote.candidate.group != route.candidate.group {
        return None;
    }
    if quote.candidate.atomicity > policy.atomicity_min {
        return None;
    }
    if policy.allowance_auto_pay
        && matches!(
            quote.candidate.atomicity,
            Atomicity::ProviderTrusted | Atomicity::FiatAttested
        )
    {
        return None;
    }
    // Gate 7: exact Payee delivery at the destination identifier's normative unit.
    let expected = expected_delivery(requested, conversion_rates, &route.destination_id, facts)?;
    if quote.delivered.asset != expected.asset
        || quote.delivered.value.scaled() != expected.value.scaled()
    {
        return None;
    }
    // Gate 8: balance sufficiency, quoted fee cap, freshness, and deadline fit.
    if !quote.balance_sufficient {
        return None;
    }
    if !fits_fee_cap(
        &quote.candidate.spend,
        requested,
        reference_rates,
        policy.max_fee_bps,
    ) {
        return None;
    }
    if !quote_is_fresh(quote.valid_until_unix, now_ms, policy.min_quote_freshness_s) {
        return None;
    }
    if deadlines.expired_at(now_ms, route.uses_period_rates) {
        return None;
    }
    let effective_deadline = deadlines.effective_for(route.uses_period_rates);
    if !fits_deadline(now_ms, quote.candidate.eta_s, effective_deadline) {
        return None;
    }
    Some(PlannedRoute {
        candidate: quote.candidate,
        destination_id: route.destination_id.clone(),
        delivered: quote.delivered,
        valid_until_unix: quote.valid_until_unix,
        orphan_after_s: quote.orphan_after_s,
        uses_period_rates: route.uses_period_rates,
    })
}

fn passes_section_6_time_checks(
    route: &PlannedRoute,
    deadlines: PlanDeadlines,
    min_freshness_s: u64,
    now_ms: u64,
) -> bool {
    if !quote_is_fresh(route.valid_until_unix, now_ms, min_freshness_s) {
        return false;
    }
    if deadlines.expired_at(now_ms, route.uses_period_rates) {
        return false;
    }
    let effective_deadline = deadlines.effective_for(route.uses_period_rates);
    fits_deadline(now_ms, route.candidate.eta_s, effective_deadline)
}

fn finalize_order(
    mode: Mode,
    requested: &PaymentAmount,
    reference_rates: &[Rate],
    policy: &PlanPolicy,
    deadlines: PlanDeadlines,
    routes: Vec<PlannedRoute>,
    now_ms: u64,
) -> Result<Vec<PlannedRoute>, SolverError> {
    let mut by_id: HashMap<String, PlannedRoute> = HashMap::new();
    let mut candidates = Vec::new();
    for route in routes {
        if !passes_section_6_time_checks(&route, deadlines, policy.min_quote_freshness_s, now_ms) {
            continue;
        }
        candidates.push(route.candidate.clone());
        by_id.insert(route.candidate.route_id.clone(), route);
    }
    let ordered = rank(mode, requested, reference_rates, &policy.rank, candidates)?;
    let mut result = Vec::with_capacity(ordered.len());
    for candidate in ordered {
        if let Some(route) = by_id.remove(&candidate.route_id) {
            result.push(route);
        }
    }
    Ok(result)
}

/// Plan a payment across direct and routed candidates (`specs/solver/solver-modes.md`
/// Sections 3-6; `specs/v0.2/capabilities-and-routing.md` Sections 3.1-3.3).
///
/// Nothing commits or pays during `plan`. Direct candidates are evaluated first and short-circuit
/// with zero RFQs when at least one passes Stage B and Section 6 time checks.
///
/// # Errors
///
/// - [`SolverError::ZeroAmount`] when `request.requested` is zero.
/// - [`SolverError::DuplicateRouteId`] when two indicative routes share a `route_id`.
pub fn plan(
    request: PlanRequest<'_>,
    quoter: &dyn QuoteAdapter,
    now_ms: &dyn Fn() -> u64,
) -> Result<RoutePlan, SolverError> {
    if request.requested.value.scaled() == 0 {
        return Err(SolverError::ZeroAmount);
    }

    // Check route_id uniqueness across all supplied candidates before filtering.
    let mut seen_ids = HashSet::new();
    for route in &request.indicative {
        if !seen_ids.insert(route.candidate.route_id.as_str()) {
            return Err(SolverError::DuplicateRouteId(logged_route_id(
                &route.candidate.route_id,
            )));
        }
    }

    // Excluded routes are removed before Stage A (solver-modes Section 3 item 4).
    let excluded: HashSet<&str> = request.excluded_routes.iter().map(String::as_str).collect();
    let stage_a_now = now_ms();
    let mut direct = Vec::new();
    let mut routed = Vec::new();
    for route in request.indicative {
        if excluded.contains(route.candidate.route_id.as_str()) {
            continue;
        }
        let Some(facts) = passes_stage_a(
            &route,
            request.requested,
            request.reference_rates,
            request.deadlines,
            request.identifier_table,
            request.policy,
            stage_a_now,
        ) else {
            continue;
        };
        match route.candidate.group {
            Group::Direct => direct.push((route, facts)),
            Group::Routed => routed.push((route, facts)),
        }
    }

    // Direct-first short-circuit: apply Stage B to direct candidates before any RFQ
    // (solver-modes Section 3 item 2).
    if !direct.is_empty() {
        let mut direct_survivors = Vec::new();
        for (route, facts) in direct {
            let quote_now = now_ms();
            if let Some(quote) = quoter.quote(&route, quote_now) {
                if let Some(planned) = passes_stage_b(
                    &route,
                    facts,
                    quote,
                    request.requested,
                    request.conversion_rates,
                    request.reference_rates,
                    request.deadlines,
                    request.policy,
                    now_ms(),
                ) {
                    direct_survivors.push(planned);
                }
            }
        }
        let ordered = finalize_order(
            request.mode,
            request.requested,
            request.reference_rates,
            request.policy,
            request.deadlines,
            direct_survivors,
            now_ms(),
        )?;
        if !ordered.is_empty() {
            return Ok(RoutePlan {
                routes: ordered,
                rfqs_sent: 0,
            });
        }
    }

    // Pre-rank Stage-A routed survivors on indicative values (solver-modes Sections 4.3, 4.4).
    let mut routed_map: HashMap<String, (IndicativeRoute, &'static IdentifierFacts)> =
        HashMap::new();
    let mut pre_candidates = Vec::with_capacity(routed.len());
    for (route, facts) in routed {
        pre_candidates.push(route.candidate.clone());
        routed_map.insert(route.candidate.route_id.clone(), (route, facts));
    }
    let pre_ranked = rank(
        request.mode,
        request.requested,
        request.reference_rates,
        &request.policy.rank,
        pre_candidates,
    )?;

    let mut rfqs_known: usize = 0;
    let mut rfqs_new_party: usize = 0;
    let mut rfqs_sent: usize = 0;
    let mut survivors = Vec::new();
    let mut private_walk_stopped = false;
    let budget = request.policy.rank.fanout_budget;

    for pre in pre_ranked {
        let Some((route, facts)) = routed_map.remove(&pre.route_id) else {
            continue;
        };
        if !route.needs_rfq {
            // Locally quoted candidates send no RFQ and always go through Stage B
            // (solver-modes Sections 4.3, 4.4).
            let quote_now = now_ms();
            if let Some(quote) = quoter.quote(&route, quote_now) {
                if let Some(planned) = passes_stage_b(
                    &route,
                    facts,
                    quote,
                    request.requested,
                    request.conversion_rates,
                    request.reference_rates,
                    request.deadlines,
                    request.policy,
                    now_ms(),
                ) {
                    survivors.push(planned);
                }
            }
            continue;
        }

        if request.mode == Mode::MostPrivate && private_walk_stopped {
            continue;
        }

        // Enforce separate fanout_budget caps for non-new-party vs new-party providers
        // (solver-modes Section 4.4).
        let counter = if route.candidate.new_party {
            &mut rfqs_new_party
        } else {
            &mut rfqs_known
        };
        if *counter >= budget {
            continue;
        }

        // Re-check Stage A deadline fit at current now_ms before sending the RFQ
        // (solver-modes Section 3 item 3).
        let rfq_now = now_ms();
        if request
            .deadlines
            .expired_at(rfq_now, route.uses_period_rates)
        {
            continue;
        }
        if let Some(eta_s) = route.candidate.eta_s {
            if !fits_deadline(
                rfq_now,
                Some(eta_s),
                request.deadlines.effective_for(route.uses_period_rates),
            ) {
                continue;
            }
        }

        *counter += 1;
        rfqs_sent += 1;
        if let Some(quote) = quoter.quote(&route, rfq_now) {
            let post_now = now_ms();
            if let Some(planned) = passes_stage_b(
                &route,
                facts,
                quote,
                request.requested,
                request.conversion_rates,
                request.reference_rates,
                request.deadlines,
                request.policy,
                post_now,
            ) {
                let stops_walk = request.mode == Mode::MostPrivate
                    && passes_section_6_time_checks(
                        &planned,
                        request.deadlines,
                        request.policy.min_quote_freshness_s,
                        now_ms(),
                    );
                survivors.push(planned);
                if stops_walk {
                    private_walk_stopped = true;
                }
            }
        }
    }

    let ordered = finalize_order(
        request.mode,
        request.requested,
        request.reference_rates,
        request.policy,
        request.deadlines,
        survivors,
        now_ms(),
    )?;

    Ok(RoutePlan {
        routes: ordered,
        rfqs_sent,
    })
}

/// Result of the provider commit stage inside [`execute`] (`capabilities-and-routing.md`
/// Section 3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderCommitOutcome {
    /// Provider accepted the commit and returned contract terms; funding may proceed.
    Proceed,
    /// Provider explicitly refused the commit with proof that no swap or order exists
    /// (`liquidity_unavailable`, `rate_limited`, `access_denied`, `busy`).
    Refused(String),
    /// Commit outcome is ambiguous (`pending`, `internal_error`, or lost answer): keep the
    /// attempt open without releasing acceptance or committing another quote.
    Pending,
}

/// Result of funding a committed route inside [`execute`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FundingOutcome {
    /// Funding completed and produced proof/settlement evidence.
    Paid {
        /// Optional message ID of the queued `payment_proof`.
        proof_msg_id: Option<String>,
    },
    /// Funding was submitted and is still in flight; the attempt stays open.
    Pending,
}

/// Host execution seam invoked by [`execute`] in strict Paykit paying order
/// (`capabilities-and-routing.md` Section 3.1; Paykit spec 7.2).
///
/// The host implements this over `paykit-sdk`'s staged execution methods and its rail/provider
/// adapters.
pub trait RouteExecutor {
    /// Error type returned by the host's Paykit or storage layer.
    type Error;

    /// Step 1: write and verify the Paykit `attempt` on Dispatch (using `route.orphan_after_s`)
    /// BEFORE any provider commit or funding call.
    fn write_attempt(&mut self, route: &PlannedRoute) -> Result<AttemptId, Self::Error>;

    /// Step 2 (routed routes only): commit with the provider without releasing Payee
    /// acceptance.
    fn commit_provider(
        &mut self,
        attempt_id: AttemptId,
        route: &PlannedRoute,
    ) -> ProviderCommitOutcome;

    /// Close an un-funded attempt as `failed` after [`ProviderCommitOutcome::Refused`],
    /// without releasing Payee acceptance.
    fn fail_attempt(&mut self, attempt_id: AttemptId, reason: &str) -> Result<(), Self::Error>;

    /// Step 3: run fresh pre-handoff checks (`final_payment_check`, `payment_fence`) and fund
    /// the committed leg.
    fn fund(
        &mut self,
        attempt_id: AttemptId,
        route: &PlannedRoute,
    ) -> Result<FundingOutcome, Self::Error>;
}

/// Outcome of single-route confirmed execution via [`execute`] (`capabilities-and-routing.md`
/// Sections 3.1 and 3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecuteOutcome {
    /// Step 0 rejected the route before writing any attempt or committing with any provider
    /// because its deadline no longer fits or its quote expired; the host should plan again.
    DeadlineMissed,
    /// Step 3 rejected the route right before funding handoff because elapsed time during
    /// attempt verification or provider commit pushed the remaining `eta_s` past the payment
    /// deadline or period rate expiry; the un-funded attempt was closed as `failed` and no
    /// funds moved.
    DeadlineMissedBeforeFunding {
        /// The failed Paykit attempt ID.
        attempt_id: AttemptId,
    },
    /// Payment completed and its proof was queued.
    Paid {
        /// The verified Paykit attempt ID.
        attempt_id: AttemptId,
        /// Optional message ID of the queued `payment_proof`.
        proof_msg_id: Option<String>,
    },
    /// The provider explicitly refused the commit before funding; the attempt was closed as
    /// `failed` and the caller may plan again excluding `route_id`.
    CommitRefused {
        /// The failed Paykit attempt ID.
        attempt_id: AttemptId,
        /// The refused `route_id`, to pass in `excluded_routes` on the next `plan`.
        route_id: String,
        /// Provider refusal reason.
        reason: String,
    },
    /// The provider commit returned an ambiguous result; the attempt remains open without
    /// releasing acceptance and without trying another quote.
    CommitPending {
        /// The open Paykit attempt ID.
        attempt_id: AttemptId,
        /// The pending `route_id`.
        route_id: String,
    },
    /// Funding was submitted and is still in flight; the attempt remains open.
    FundingPending {
        /// The open Paykit attempt ID.
        attempt_id: AttemptId,
    },
}

fn passes_pre_funding_time_checks(
    route: &PlannedRoute,
    deadlines: PlanDeadlines,
    now_ms: u64,
) -> bool {
    if deadlines.expired_at(now_ms, route.uses_period_rates) {
        return false;
    }
    let effective_deadline = deadlines.effective_for(route.uses_period_rates);
    fits_deadline(now_ms, route.candidate.eta_s, effective_deadline)
}

/// Execute ONLY the single confirmed route `route` in strict Paykit paying order
/// (`capabilities-and-routing.md` Sections 3.1 & 3.3; `specs/solver/solver-modes.md` Section 3
/// item 3):
///
/// 0. Re-check quote freshness and deadline fit with the route's whole `eta_s` at `now_ms()`; if
///    it no longer fits, run nothing and return [`ExecuteOutcome::DeadlineMissed`].
/// 1. Write and verify the Paykit `attempt` first ([`RouteExecutor::write_attempt`]).
/// 2. For `Group::Routed`, commit with the provider ([`RouteExecutor::commit_provider`]):
///    - on `Refused`, close the attempt `failed` and return [`ExecuteOutcome::CommitRefused`]
///      (never committing another quote under the same attempt);
///    - on `Pending`, leave the attempt open and return [`ExecuteOutcome::CommitPending`].
/// 3. Re-check deadline and period-rate fit with remaining `eta_s` at `now_ms()` right before
///    funding handoff: if it no longer fits, close the un-funded attempt `failed` and return
///    [`ExecuteOutcome::DeadlineMissedBeforeFunding`]; otherwise fund the committed leg
///    ([`RouteExecutor::fund`]).
pub fn execute<E: RouteExecutor>(
    route: &PlannedRoute,
    deadlines: PlanDeadlines,
    min_quote_freshness_s: u64,
    now_ms: &dyn Fn() -> u64,
    executor: &mut E,
) -> Result<ExecuteOutcome, E::Error> {
    // Step 0: check quote freshness and deadline fit before writing any attempt or committing.
    if !passes_section_6_time_checks(route, deadlines, min_quote_freshness_s, now_ms()) {
        return Ok(ExecuteOutcome::DeadlineMissed);
    }

    // Step 1: write and verify the Paykit attempt first.
    let attempt_id = executor.write_attempt(route)?;

    // Step 2: commit with the provider for routed legs without releasing acceptance.
    if route.candidate.group == Group::Routed {
        match executor.commit_provider(attempt_id, route) {
            ProviderCommitOutcome::Proceed => {}
            ProviderCommitOutcome::Refused(reason) => {
                executor.fail_attempt(attempt_id, &reason)?;
                return Ok(ExecuteOutcome::CommitRefused {
                    attempt_id,
                    route_id: route.candidate.route_id.clone(),
                    reason,
                });
            }
            ProviderCommitOutcome::Pending => {
                return Ok(ExecuteOutcome::CommitPending {
                    attempt_id,
                    route_id: route.candidate.route_id.clone(),
                });
            }
        }
    }

    // Step 3: re-check deadline and period-rate fit with remaining `eta_s` right before
    // funding handoff, then run fresh pre-handoff checks and fund the committed leg.
    if !passes_pre_funding_time_checks(route, deadlines, now_ms()) {
        executor.fail_attempt(attempt_id, "deadline_missed_before_funding")?;
        return Ok(ExecuteOutcome::DeadlineMissedBeforeFunding { attempt_id });
    }

    match executor.fund(attempt_id, route)? {
        FundingOutcome::Paid { proof_msg_id } => Ok(ExecuteOutcome::Paid {
            attempt_id,
            proof_msg_id,
        }),
        FundingOutcome::Pending => Ok(ExecuteOutcome::FundingPending { attempt_id }),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use paykit_lib::{Asset, Decimal};

    use super::*;
    use crate::rank::route_id;

    fn btc(value: &str) -> PaymentAmount {
        PaymentAmount {
            value: Decimal::new(value).unwrap(),
            asset: Asset::new("btc").unwrap(),
        }
    }

    fn id(text: &str) -> PaymentEndpointIdentifier {
        PaymentEndpointIdentifier::new(text).unwrap()
    }

    fn cand(
        rid: &str,
        group: Group,
        spend: Vec<PaymentAmount>,
        eta_s: Option<u64>,
        atomicity: Atomicity,
        new_party: bool,
    ) -> Candidate {
        Candidate {
            route_id: rid.into(),
            group,
            spend,
            eta_s,
            atomicity,
            custodial: matches!(atomicity, Atomicity::ProviderTrusted),
            new_party,
            onchain_txs: if group == Group::Direct { 0 } else { 1 },
            reusable_endpoint: false,
        }
    }

    struct MapQuoter {
        quotes: HashMap<String, Option<QuotedRoute>>,
        asked: RefCell<Vec<String>>,
    }

    impl MapQuoter {
        fn new(quotes: HashMap<String, Option<QuotedRoute>>) -> Self {
            Self {
                quotes,
                asked: RefCell::new(Vec::new()),
            }
        }
    }

    impl QuoteAdapter for MapQuoter {
        fn quote(&self, route: &IndicativeRoute, _now_ms: u64) -> Option<QuotedRoute> {
            self.asked
                .borrow_mut()
                .push(route.candidate.route_id.clone());
            self.quotes
                .get(&route.candidate.route_id)
                .cloned()
                .flatten()
        }
    }

    #[test]
    fn test_plan_direct_first_sends_zero_rfqs() {
        let requested = btc("0.0005");
        let direct_id = route_id("direct", "ln", "", "", "app1", "btc-lightning-bolt11/aa");
        let swap_id = route_id(
            "swap",
            "onchain",
            "p1",
            "o1",
            "app1",
            "btc-lightning-bolt11/aa",
        );

        let direct_c = cand(
            &direct_id,
            Group::Direct,
            vec![btc("0.000501")],
            Some(5),
            Atomicity::Direct,
            false,
        );
        let swap_c = cand(
            &swap_id,
            Group::Routed,
            vec![btc("0.0005005")],
            Some(600),
            Atomicity::Hash,
            true,
        );

        let mut quotes = HashMap::new();
        quotes.insert(
            direct_id.clone(),
            Some(QuotedRoute::new(direct_c.clone(), requested.clone())),
        );
        quotes.insert(
            swap_id.clone(),
            Some(QuotedRoute::new(swap_c.clone(), requested.clone()).with_valid_until_unix(2_000)),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(direct_c, id("btc-lightning-bolt11"), false),
                    IndicativeRoute::new(swap_c, id("btc-lightning-bolt11"), true),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        assert_eq!(result.rfqs_sent, 0);
        assert_eq!(result.routes.len(), 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, direct_id);
        assert_eq!(quoter.asked.borrow().as_slice(), &[direct_id]);
    }

    #[test]
    fn test_plan_rejects_missing_or_newer_identifier_table_entries() {
        let requested = btc("0.001");
        let rid = route_id("direct", "usdt", "", "", "app1", "usdt-arbitrum-address/aa");
        let c = cand(
            &rid,
            Group::Direct,
            vec![requested.clone()],
            Some(5),
            Atomicity::Direct,
            false,
        );

        let mut quotes = HashMap::new();
        quotes.insert(
            rid.clone(),
            Some(QuotedRoute::new(c.clone(), requested.clone())),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        // USDT is deferred from table version 1 -> ineligible for automatic routing.
        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![IndicativeRoute::new(c, id("usdt-arbitrum-address"), false)],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        assert!(result.routes.is_empty());
        assert!(quoter.asked.borrow().is_empty());
    }

    #[test]
    fn test_plan_most_private_walks_one_at_a_time_and_stops_on_first_valid_quote() {
        let requested = btc("0.0005");
        let contact_id = "swap:ln:contact:o1:app1:btc-bitcoin-p2tr/11";
        let public_id = "swap:ln:public:o2:app1:btc-bitcoin-p2tr/11";
        let local_id = "local:spark::o3:app1:btc-bitcoin-p2tr/11";

        let contact_c = cand(
            contact_id,
            Group::Routed,
            vec![btc("0.000507")],
            Some(2_400),
            Atomicity::Hash,
            false,
        );
        let public_c = cand(
            public_id,
            Group::Routed,
            vec![btc("0.000506")],
            Some(2_400),
            Atomicity::Hash,
            true,
        );
        let local_c = cand(
            local_id,
            Group::Routed,
            vec![btc("0.000509")],
            Some(1_200),
            Atomicity::Operator,
            false,
        );

        let mut quotes = HashMap::new();
        quotes.insert(
            contact_id.into(),
            Some(
                QuotedRoute::new(contact_c.clone(), requested.clone()).with_valid_until_unix(2_000),
            ),
        );
        quotes.insert(
            public_id.into(),
            Some(
                QuotedRoute::new(public_c.clone(), requested.clone()).with_valid_until_unix(2_000),
            ),
        );
        quotes.insert(
            local_id.into(),
            Some(QuotedRoute::new(local_c.clone(), requested.clone()).with_valid_until_unix(2_000)),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        let result = plan(
            PlanRequest {
                mode: Mode::MostPrivate,
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(public_c, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(contact_c, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(local_c, id("btc-bitcoin-p2tr"), false),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        // Only contact_id gets an RFQ; public_id is never asked; local_id is locally quoted.
        assert_eq!(result.rfqs_sent, 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, contact_id);
        assert_eq!(result.routes.len(), 2);
        assert!(!quoter.asked.borrow().contains(&public_id.to_string()));
    }

    #[test]
    fn test_plan_enforces_allowance_auto_pay_and_exact_delivery_and_fee_cap() {
        let requested = btc("0.000500001"); // 50,000.1 sats -> rounds up to 50,001 sats on-chain
        let trusted_id = "orch:ln:p1:o1:app1:btc-bitcoin-p2wpkh/11";
        let short_id = "swap:ln:p2:o2:app1:btc-bitcoin-p2wpkh/11";
        let pricey_id = "swap:ln:p3:o3:app1:btc-bitcoin-p2wpkh/11";
        let good_id = "swap:ln:p4:o4:app1:btc-bitcoin-p2wpkh/11";

        let trusted_c = cand(
            trusted_id,
            Group::Routed,
            vec![btc("0.000502")],
            Some(60),
            Atomicity::ProviderTrusted,
            false,
        );
        let short_c = cand(
            short_id,
            Group::Routed,
            vec![],
            Some(600),
            Atomicity::Hash,
            false,
        );
        let pricey_c = cand(
            pricey_id,
            Group::Routed,
            vec![],
            Some(600),
            Atomicity::Hash,
            false,
        );
        let good_c = cand(
            good_id,
            Group::Routed,
            vec![],
            Some(600),
            Atomicity::Hash,
            false,
        );

        let mut quotes = HashMap::new();
        // short_id delivers unrounded 50,000 sats instead of 50,001 sats -> fails Gate 7.
        quotes.insert(
            short_id.into(),
            Some(
                QuotedRoute::new(
                    cand(
                        short_id,
                        Group::Routed,
                        vec![btc("0.000502")],
                        Some(600),
                        Atomicity::Hash,
                        false,
                    ),
                    btc("0.00050000"),
                )
                .with_valid_until_unix(2_000),
            ),
        );
        // pricey_id exceeds 500 bps (5%) fee cap -> fails Gate 8.
        quotes.insert(
            pricey_id.into(),
            Some(
                QuotedRoute::new(
                    cand(
                        pricey_id,
                        Group::Routed,
                        vec![btc("0.00060000")],
                        Some(600),
                        Atomicity::Hash,
                        false,
                    ),
                    btc("0.00050001"),
                )
                .with_valid_until_unix(2_000),
            ),
        );
        // good_id delivers exact rounded 50,001 sats within 5% fee cap.
        quotes.insert(
            good_id.into(),
            Some(
                QuotedRoute::new(
                    cand(
                        good_id,
                        Group::Routed,
                        vec![btc("0.00050500")],
                        Some(600),
                        Atomicity::Hash,
                        false,
                    ),
                    btc("0.00050001"),
                )
                .with_valid_until_unix(2_000)
                .with_orphan_after_s(172_800),
            ),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default()
            .with_allowance_auto_pay(true)
            .with_max_fee_bps(500);

        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(trusted_c, id("btc-bitcoin-p2wpkh"), true),
                    IndicativeRoute::new(short_c, id("btc-bitcoin-p2wpkh"), true),
                    IndicativeRoute::new(pricey_c, id("btc-bitcoin-p2wpkh"), true),
                    IndicativeRoute::new(good_c, id("btc-bitcoin-p2wpkh"), true),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        assert_eq!(result.routes.len(), 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, good_id);
        assert_eq!(result.winner().unwrap().orphan_after_s, Some(172_800));
        // ProviderTrusted was filtered at Stage A and never quoted.
        assert!(!quoter.asked.borrow().contains(&trusted_id.to_string()));
    }

    #[test]
    fn test_plan_drops_quotes_that_expire_while_rfqs_are_in_flight() {
        let requested = btc("0.001");
        let local_id = "local:spark::o1:app1:btc-bitcoin-p2tr/11";
        let rfq_id = "swap:ln:p1:o2:app1:btc-bitcoin-p2tr/11";

        let local_c = cand(
            local_id,
            Group::Routed,
            vec![btc("0.00101")],
            Some(60),
            Atomicity::Operator,
            false,
        );
        let rfq_c = cand(
            rfq_id,
            Group::Routed,
            vec![btc("0.00102")],
            Some(60),
            Atomicity::Hash,
            true,
        );

        let mut quotes = HashMap::new();
        // local_id expires at t = 1_010 s.
        quotes.insert(
            local_id.into(),
            Some(QuotedRoute::new(local_c.clone(), requested.clone()).with_valid_until_unix(1_010)),
        );
        // rfq_id stays valid until t = 2_000 s.
        quotes.insert(
            rfq_id.into(),
            Some(QuotedRoute::new(rfq_c.clone(), requested.clone()).with_valid_until_unix(2_000)),
        );

        let clock = Cell::new(1_000_000u64);
        struct SlowRfqQuoter<'a> {
            inner: MapQuoter,
            clock: &'a Cell<u64>,
        }
        impl QuoteAdapter for SlowRfqQuoter<'_> {
            fn quote(&self, route: &IndicativeRoute, now_ms: u64) -> Option<QuotedRoute> {
                let q = self.inner.quote(route, now_ms);
                if route.needs_rfq {
                    // Simulate RFQ latency pushing clock to 1_008 s (only 2 s left on local_id < 5 s).
                    self.clock.set(1_008_000);
                }
                q
            }
        }
        let quoter = SlowRfqQuoter {
            inner: MapQuoter::new(quotes),
            clock: &clock,
        };
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(local_c, id("btc-bitcoin-p2tr"), false),
                    IndicativeRoute::new(rfq_c, id("btc-bitcoin-p2tr"), true),
                ],
            },
            &quoter,
            &|| clock.get(),
        )
        .unwrap();

        assert_eq!(result.routes.len(), 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, rfq_id);
    }

    struct MockExecutor {
        commit: ProviderCommitOutcome,
        funding: FundingOutcome,
        calls: Vec<&'static str>,
    }

    impl RouteExecutor for MockExecutor {
        type Error = &'static str;

        fn write_attempt(&mut self, _route: &PlannedRoute) -> Result<AttemptId, Self::Error> {
            self.calls.push("write_attempt");
            Ok(AttemptId::from_bytes([7; 16]))
        }

        fn commit_provider(
            &mut self,
            _attempt_id: AttemptId,
            _route: &PlannedRoute,
        ) -> ProviderCommitOutcome {
            self.calls.push("commit_provider");
            self.commit.clone()
        }

        fn fail_attempt(
            &mut self,
            _attempt_id: AttemptId,
            _reason: &str,
        ) -> Result<(), Self::Error> {
            self.calls.push("fail_attempt");
            Ok(())
        }

        fn fund(
            &mut self,
            _attempt_id: AttemptId,
            _route: &PlannedRoute,
        ) -> Result<FundingOutcome, Self::Error> {
            self.calls.push("fund");
            Ok(self.funding.clone())
        }
    }

    fn planned_route(
        group: Group,
        eta_s: Option<u64>,
        valid_until_unix: Option<u64>,
    ) -> PlannedRoute {
        PlannedRoute {
            candidate: cand(
                "swap:ln:p1:o1:app1:btc-bitcoin-p2tr/11",
                group,
                vec![btc("0.00101")],
                eta_s,
                Atomicity::Hash,
                false,
            ),
            destination_id: id("btc-bitcoin-p2tr"),
            delivered: btc("0.001"),
            valid_until_unix,
            orphan_after_s: Some(86_400),
            uses_period_rates: false,
        }
    }

    #[test]
    fn test_execute_enforces_step_0_deadline_before_writing_attempt() {
        let route = planned_route(Group::Routed, Some(600), Some(2_000));
        let mut exec = MockExecutor {
            commit: ProviderCommitOutcome::Proceed,
            funding: FundingOutcome::Paid { proof_msg_id: None },
            calls: Vec::new(),
        };
        let out = execute(
            &route,
            PlanDeadlines::new(Some(1_500_000), None),
            5,
            &|| 1_000_000, // 1_000 s + 600 s > 1_500 s deadline
            &mut exec,
        )
        .unwrap();
        assert_eq!(out, ExecuteOutcome::DeadlineMissed);
        assert!(exec.calls.is_empty());
    }

    #[test]
    fn test_execute_routed_happy_path_runs_attempt_commit_fund_in_order() {
        let route = planned_route(Group::Routed, Some(600), Some(2_000));
        let mut exec = MockExecutor {
            commit: ProviderCommitOutcome::Proceed,
            funding: FundingOutcome::Paid {
                proof_msg_id: Some("proof-1".into()),
            },
            calls: Vec::new(),
        };
        let out = execute(
            &route,
            PlanDeadlines::default(),
            5,
            &|| 1_000_000,
            &mut exec,
        )
        .unwrap();
        assert_eq!(
            out,
            ExecuteOutcome::Paid {
                attempt_id: AttemptId::from_bytes([7; 16]),
                proof_msg_id: Some("proof-1".into()),
            }
        );
        assert_eq!(exec.calls, vec!["write_attempt", "commit_provider", "fund"]);
    }

    #[test]
    fn test_execute_routed_refused_commit_fails_attempt_without_funding() {
        let route = planned_route(Group::Routed, Some(600), Some(2_000));
        let mut exec = MockExecutor {
            commit: ProviderCommitOutcome::Refused("liquidity_unavailable".into()),
            funding: FundingOutcome::Paid { proof_msg_id: None },
            calls: Vec::new(),
        };
        let out = execute(
            &route,
            PlanDeadlines::default(),
            5,
            &|| 1_000_000,
            &mut exec,
        )
        .unwrap();
        assert_eq!(
            out,
            ExecuteOutcome::CommitRefused {
                attempt_id: AttemptId::from_bytes([7; 16]),
                route_id: route.candidate.route_id.clone(),
                reason: "liquidity_unavailable".into(),
            }
        );
        assert_eq!(
            exec.calls,
            vec!["write_attempt", "commit_provider", "fail_attempt"]
        );
    }

    #[test]
    fn test_execute_routed_pending_commit_leaves_attempt_open_without_funding_or_failing() {
        let route = planned_route(Group::Routed, Some(600), Some(2_000));
        let mut exec = MockExecutor {
            commit: ProviderCommitOutcome::Pending,
            funding: FundingOutcome::Paid { proof_msg_id: None },
            calls: Vec::new(),
        };
        let out = execute(
            &route,
            PlanDeadlines::default(),
            5,
            &|| 1_000_000,
            &mut exec,
        )
        .unwrap();
        assert_eq!(
            out,
            ExecuteOutcome::CommitPending {
                attempt_id: AttemptId::from_bytes([7; 16]),
                route_id: route.candidate.route_id.clone(),
            }
        );
        assert_eq!(exec.calls, vec!["write_attempt", "commit_provider"]);
    }

    #[test]
    fn test_execute_direct_route_skips_provider_commit() {
        let route = planned_route(Group::Direct, Some(5), None);
        let mut exec = MockExecutor {
            commit: ProviderCommitOutcome::Refused("should not run".into()),
            funding: FundingOutcome::Paid { proof_msg_id: None },
            calls: Vec::new(),
        };
        let out = execute(
            &route,
            PlanDeadlines::default(),
            5,
            &|| 1_000_000,
            &mut exec,
        )
        .unwrap();
        assert!(matches!(out, ExecuteOutcome::Paid { .. }));
        assert_eq!(exec.calls, vec!["write_attempt", "fund"]);
    }

    #[test]
    fn test_execute_routed_aborts_before_funding_when_deadline_missed_after_commit() {
        // 600 s ETA fits a 1_620 s deadline at Step 0 (t = 1_000 s), then 30 s elapse during
        // attempt verification and provider commit so Step 3 (t = 1_030 s) fails before funding.
        let route = planned_route(Group::Routed, Some(600), Some(2_000));
        let clock_calls = Cell::new(0u64);
        let now = || {
            let n = clock_calls.get();
            clock_calls.set(n + 1);
            if n == 0 {
                1_000_000
            } else {
                1_030_000
            }
        };
        let mut exec = MockExecutor {
            commit: ProviderCommitOutcome::Proceed,
            funding: FundingOutcome::Paid { proof_msg_id: None },
            calls: Vec::new(),
        };
        let out = execute(
            &route,
            PlanDeadlines::new(Some(1_620_000), None),
            5,
            &now,
            &mut exec,
        )
        .unwrap();
        assert_eq!(
            out,
            ExecuteOutcome::DeadlineMissedBeforeFunding {
                attempt_id: AttemptId::from_bytes([7; 16]),
            }
        );
        assert_eq!(
            exec.calls,
            vec!["write_attempt", "commit_provider", "fail_attempt"]
        );
    }

    #[test]
    fn test_execute_direct_aborts_before_funding_when_deadline_missed_after_attempt() {
        let route = planned_route(Group::Direct, Some(600), None);
        let clock_calls = Cell::new(0u64);
        let now = || {
            let n = clock_calls.get();
            clock_calls.set(n + 1);
            if n == 0 {
                1_000_000
            } else {
                1_030_000
            }
        };
        let mut exec = MockExecutor {
            commit: ProviderCommitOutcome::Proceed,
            funding: FundingOutcome::Paid { proof_msg_id: None },
            calls: Vec::new(),
        };
        let out = execute(
            &route,
            PlanDeadlines::new(Some(1_620_000), None),
            5,
            &now,
            &mut exec,
        )
        .unwrap();
        assert_eq!(
            out,
            ExecuteOutcome::DeadlineMissedBeforeFunding {
                attempt_id: AttemptId::from_bytes([7; 16]),
            }
        );
        assert_eq!(exec.calls, vec!["write_attempt", "fail_attempt"]);
    }

    #[test]
    fn test_execute_aborts_before_funding_when_period_rates_expire_after_commit() {
        let mut route = planned_route(Group::Routed, Some(60), Some(2_000));
        route.uses_period_rates = true;
        let clock_calls = Cell::new(0u64);
        let now = || {
            let n = clock_calls.get();
            clock_calls.set(n + 1);
            if n == 0 {
                1_000_000
            } else {
                1_025_000
            }
        };
        let mut exec = MockExecutor {
            commit: ProviderCommitOutcome::Proceed,
            funding: FundingOutcome::Paid { proof_msg_id: None },
            calls: Vec::new(),
        };
        // Payment deadline is generous (2_000 s), but period rates expire at 1_080 s:
        // fits at t = 1_000 s (1_060 <= 1_080), misses at t = 1_025 s (1_085 > 1_080).
        let out = execute(
            &route,
            PlanDeadlines::new(Some(2_000_000), Some(1_080_000)),
            5,
            &now,
            &mut exec,
        )
        .unwrap();
        assert_eq!(
            out,
            ExecuteOutcome::DeadlineMissedBeforeFunding {
                attempt_id: AttemptId::from_bytes([7; 16]),
            }
        );
        assert_eq!(
            exec.calls,
            vec!["write_attempt", "commit_provider", "fail_attempt"]
        );
    }
}
