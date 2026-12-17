//! Route planning (`plan`), single-route confirmed execution (`execute`), Stage A/B hard
//! eligibility gates, and provider adapter seams (`specs/router/router-modes.md` Sections 3-6;
//! `specs/v0.2/capabilities-and-routing.md` Sections 3.1-3.3).
//!
//! Like the rest of `paykit-router`, this module does no I/O and reads no wall clock: hosts
//! supply their own [`QuoteAdapter`], [`RouteExecutor`], and clock callback `now_ms`.

use std::collections::{HashMap, HashSet};
use std::fmt;

use paykit_lib::{
    amount_for_endpoint, AttemptId, EndpointAmount, PaymentAmount, PaymentEndpointIdentifier, Rate,
};

use crate::identifiers::{IdentifierFacts, IdentifierTable};
use crate::math::mul_div;
use crate::rank::{
    comparable_spend, ends_discovery, fits_deadline, logged_route_id, rank, Atomicity, Candidate,
    Group, LoggedRouteId, Mode, Policy, RouterError, TrustPolicy,
};

/// Minimum seconds a binding quote's `valid_until_unix` must lie ahead of `now_ms` (Gate 8;
/// `specs/router/router-modes.md` Section 5).
pub const DEFAULT_MIN_QUOTE_FRESHNESS_S: u64 = 5;

/// Deadlines governing a plan and its confirmed execution (`specs/router/router-modes.md`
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

    /// The effective deadline that applies to a route (`specs/router/router-modes.md` Section 3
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
    /// details' rates (`specs/router/router-modes.md` Section 3 item 3).
    ///
    /// `payment_deadline_ms` is inclusive (`now_ms <= payment_deadline_ms` fits an `eta_s == 0`
    /// route), while `rates_expire_at_ms` is strictly exclusive (`now_ms < rates_expire_at_ms`;
    /// Paykit spec 8.2).
    pub fn expired_at(&self, now_ms: u64, uses_period_rates: bool) -> bool {
        if self.payment_deadline_ms.is_some_and(|d| now_ms > d) {
            return true;
        }
        uses_period_rates && self.rates_expire_at_ms.is_some_and(|exp| now_ms >= exp)
    }
}

/// Hard-gate and ranking policy for [`plan`] (`specs/router/router-modes.md` Sections 3.1, 4-5;
/// `specs/v0.2/capabilities-and-routing.md` Section 3.2).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanPolicy {
    /// Ranking and discovery thresholds (`mode_premium_bps`, `fanout_budget`, `direct_first`,
    /// `rfq_timeout_s`, `private_wait_s`).
    pub rank: Policy,
    /// Gate 3 atomicity floor, per-asset amount floors, and `trust`/`via` allowlists
    /// (`specs/router/router-modes.md` Section 3.1; default `atomicity_min` is
    /// [`Atomicity::ProviderTrusted`]).
    pub trust: TrustPolicy,
    /// Maximum total fee over the requested amount in basis points (Gates 5 & 8); `None`
    /// disables the router-level fee cap.
    ///
    /// When set, any priced candidate whose `spend` cannot be converted to the requested asset
    /// using `reference_rates` fails closed.
    pub max_fee_bps: Option<u16>,
    /// Minimum remaining quote validity in seconds (Gate 8; default 5 s).
    pub min_quote_freshness_s: u64,
    /// When `true` (`BackgroundWake`), excludes routes requiring interactive foreground user
    /// steps (Gate 4).
    pub allow_background_only: bool,
    /// Whether the host can wake in the background to complete reverse HTLC claims (Gate 4).
    pub push_wake_available: bool,
    /// When `true` (`AllowanceAutoPay`), excludes `provider_trusted` and `fiat_attested` legs
    /// (`specs/router/router-modes.md` Section 4.5; Gate 6).
    pub allowance_auto_pay: bool,
}

impl Default for PlanPolicy {
    fn default() -> Self {
        Self {
            rank: Policy::default(),
            trust: TrustPolicy::default(),
            max_fee_bps: None,
            min_quote_freshness_s: DEFAULT_MIN_QUOTE_FRESHNESS_S,
            allow_background_only: false,
            push_wake_available: true,
            allowance_auto_pay: false,
        }
    }
}

impl PlanPolicy {
    /// Set the weakest permitted atomicity class on [`PlanPolicy::trust`] (Gate 3).
    #[must_use]
    pub fn with_atomicity_min(mut self, atomicity_min: Atomicity) -> Self {
        self.trust.atomicity_min = atomicity_min;
        self
    }

    /// Replace the Gate 3 trust policy (`atomicity_min`, `atomicity_floors`, `allowed_trust`,
    /// `allowed_via`).
    #[must_use]
    pub fn with_trust_policy(mut self, trust: TrustPolicy) -> Self {
        self.trust = trust;
        self
    }

    /// Set the maximum fee cap in basis points of the requested amount (Gates 5 & 8).
    ///
    /// Fails closed when a priced candidate's `spend` includes an asset without a reference rate
    /// to the requested asset.
    #[must_use]
    pub fn with_max_fee_bps(mut self, max_fee_bps: u16) -> Self {
        self.max_fee_bps = Some(max_fee_bps);
        self
    }

    /// Set the minimum remaining quote validity in seconds (Gate 8).
    #[must_use]
    pub fn with_min_quote_freshness_s(mut self, min_quote_freshness_s: u64) -> Self {
        self.min_quote_freshness_s = min_quote_freshness_s;
        self
    }

    /// Configure this policy for unattended Allowance automatic execution (Gates 4 & 6;
    /// `specs/router/router-modes.md` Section 4.5).
    #[must_use]
    pub fn with_allowance_auto_pay(mut self, allowance_auto_pay: bool) -> Self {
        self.allowance_auto_pay = allowance_auto_pay;
        if allowance_auto_pay {
            self.allow_background_only = true;
        }
        self
    }

    /// Configure background-only liveness (Gate 4).
    #[must_use]
    pub fn with_background_only(mut self, allow_background_only: bool) -> Self {
        self.allow_background_only = allow_background_only;
        self
    }

    /// Configure whether push wake-ups are available for reverse claims (Gate 4).
    #[must_use]
    pub fn with_push_wake_available(mut self, push_wake_available: bool) -> Self {
        self.push_wake_available = push_wake_available;
        self
    }

    /// Set the ranking and discovery thresholds ([`Policy`]).
    #[must_use]
    pub fn with_rank_policy(mut self, rank: Policy) -> Self {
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
    /// Whether pricing this candidate sends an RFQ carrying the payment's amount or
    /// destination to a provider (`specs/router/router-modes.md` Section 4.4).
    pub needs_rfq: bool,
    /// Whether execution requires interactive foreground user confirmation (Gate 4).
    pub requires_foreground: bool,
    /// Whether execution requires background push wake-ups, such as reverse HTLC claim
    /// delivery (Gate 4).
    pub requires_push_wake: bool,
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
            needs_rfq,
            requires_foreground: false,
            requires_push_wake: false,
        }
    }

    /// Attach a source Payment Endpoint Identifier checked against the normative table.
    #[must_use]
    pub fn with_source_id(mut self, source_id: PaymentEndpointIdentifier) -> Self {
        self.source_id = Some(source_id);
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
}

impl fmt::Debug for IndicativeRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndicativeRoute")
            .field("candidate", &self.candidate)
            .field("destination_id", &self.destination_id)
            .field("source_id", &self.source_id)
            .field("needs_rfq", &self.needs_rfq)
            .field("requires_foreground", &self.requires_foreground)
            .field("requires_push_wake", &self.requires_push_wake)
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
/// outside `paykit-router`. Returning `None` indicates refusal, timeout, or an unquotable route.
pub trait QuoteAdapter {
    /// Price or request a binding quote for `route` at `now_ms`, waiting at most `timeout_s`
    /// seconds for an external RFQ answer (`specs/router/router-modes.md` Section 4.4).
    fn quote(&self, route: &IndicativeRoute, now_ms: u64, timeout_s: u64) -> Option<QuotedRoute>;

    /// Request binding quotes for `routes` in parallel at `now_ms`, waiting at most `timeout_s`
    /// seconds per RFQ (`specs/router/router-modes.md` Section 4.4).
    ///
    /// Used by `cheapest` and `fastest` to dispatch up to `Policy::concurrency(mode)` RFQs in
    /// parallel (`fanout_budget` per kind). The returned vector must align element-for-element
    /// with `routes`. The default implementation falls back to sequential [`QuoteAdapter::quote`]
    /// calls.
    fn quote_many(
        &self,
        routes: &[&IndicativeRoute],
        now_ms: u64,
        timeout_s: u64,
    ) -> Vec<Option<QuotedRoute>> {
        routes
            .iter()
            .map(|route| self.quote(route, now_ms, timeout_s))
            .collect()
    }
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
    /// Whether this route is priced by Period details' expiring rates (derived by the router from
    /// `amount_for_endpoint` and `PlanDeadlines::rates_expire_at_ms`).
    pub uses_period_rates: bool,
    /// Whether this route was quoted via an external RFQ and therefore requires a
    /// `valid_until_unix` expiry (Gate 8).
    pub requires_expiry: bool,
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
            .field("requires_expiry", &self.requires_expiry)
            .finish()
    }
}

/// Result of [`plan`] (`specs/router/router-modes.md` Section 6).
///
/// `routes[0]` is the winning route for the review screen; the rest are still-valid ranked
/// backup quotes. Nothing is committed or funded during `plan`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RoutePlan {
    /// Ranked routes that passed Stage A, Stage B, and the Section 6 post-quote time re-check.
    pub routes: Vec<PlannedRoute>,
    /// Number of external RFQs sent during this plan (`0` when discovery ended without RFQs).
    pub rfqs_sent: usize,
}

impl RoutePlan {
    /// The highest-ranked route, if any passed all gates.
    pub fn winner(&self) -> Option<&PlannedRoute> {
        self.routes.first()
    }
}

/// Inputs for [`plan`] (`specs/router/router-modes.md` Sections 3-6).
pub struct PlanRequest<'a> {
    /// User's preference mode (`Cheapest`, `Fastest`, or `MostPrivate`).
    pub mode: Mode,
    /// Wallet settlement network (for example `"bitcoin"`, `"testnet"`, `"signet"`, or
    /// `"regtest"`), enforced at Gate 2 against [`IdentifierFacts::network`] for both
    /// `destination_id` and `source_id` when present.
    pub network: &'a str,
    /// Requested Payment Amount (must be positive).
    pub requested: &'a PaymentAmount,
    /// Optional Request or Period details conversion rates (used by Gate 7 to compute exact
    /// delivered amount per destination endpoint; never used to compare cross-asset spends).
    pub conversion_rates: Option<&'a [Rate]>,
    /// Host's reference rates for comparing spends in other assets (`router-modes.md` Section 2.1).
    pub reference_rates: &'a [Rate],
    /// Payment and Period-rate deadlines (`router-modes.md` Section 3 item 3).
    pub deadlines: PlanDeadlines,
    /// `route_id`s whose attempts already failed for this payment (`router-modes.md` Section 3
    /// item 4), excluded before Stage A.
    pub excluded_routes: &'a [String],
    /// Normative Payment Endpoint Identifier facts table (Gate 2).
    pub identifier_table: &'a IdentifierTable,
    /// Hard-gate and ranking policy.
    pub policy: &'a PlanPolicy,
    /// Candidate routes discovered by the wallet's direct and provider adapters.
    pub indicative: Vec<IndicativeRoute>,
}

struct StageARoute {
    route: IndicativeRoute,
    expected: PaymentAmount,
    uses_period_rates: bool,
}

fn quote_is_fresh(
    valid_until_unix: Option<u64>,
    requires_expiry: bool,
    now_ms: u64,
    min_freshness_s: u64,
) -> bool {
    let Some(valid_until_s) = valid_until_unix else {
        return !requires_expiry;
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
        // Explicit fee caps fail closed when spend cannot be converted to the requested asset
        // using reference_rates.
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
) -> Option<(PaymentAmount, bool)> {
    match amount_for_endpoint(requested, conversion_rates, destination_id, facts.unit).ok()? {
        EndpointAmount::RequestedAsset(amount) => Some((amount, false)),
        EndpointAmount::ByRate { amount, .. } => Some((amount, true)),
        _ => None,
    }
}

fn passes_stage_a_deadline(entry: &StageARoute, deadlines: PlanDeadlines, now_ms: u64) -> bool {
    if deadlines.expired_at(now_ms, entry.uses_period_rates) {
        return false;
    }
    let effective_deadline = deadlines.effective_for(entry.uses_period_rates);
    if let Some(eta_s) = entry.route.candidate.eta_s {
        if !fits_deadline(now_ms, Some(eta_s), effective_deadline) {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn passes_stage_a(
    route: IndicativeRoute,
    wallet_network: &str,
    requested: &PaymentAmount,
    conversion_rates: Option<&[Rate]>,
    reference_rates: &[Rate],
    deadlines: PlanDeadlines,
    table: &IdentifierTable,
    policy: &PlanPolicy,
    now_ms: u64,
) -> Option<StageARoute> {
    // Direct routes pay from the wallet's own balance without an external RFQ.
    if route.candidate.group == Group::Direct && route.needs_rfq {
        return None;
    }
    // Gate 2: normative identifier facts table lookup & wallet network check.
    let dest_facts = table.lookup(&route.destination_id)?;
    if let Some(id_net) = dest_facts.network {
        if id_net != wallet_network {
            return None;
        }
    }
    if let Some(source_id) = &route.source_id {
        let source_facts = table.lookup(source_id)?;
        if let Some(src_net) = source_facts.network {
            if src_net != wallet_network {
                return None;
            }
        }
    }
    // Gate 7 / Section 3 item 3: resolve expected delivery and whether this route pays at
    // Period details' expiring rates.
    let (expected, by_rate) = expected_delivery(
        requested,
        conversion_rates,
        &route.destination_id,
        dest_facts,
    )?;
    let uses_period_rates = by_rate && deadlines.rates_expire_at_ms.is_some();

    // Gate 3: atomicity floor, amount floors, direct invariant, and trust/via allowlists.
    if !policy.trust.admits(&route.candidate, requested) {
        return None;
    }
    // Gate 6 / router-modes Section 4.5: AllowanceAutoPay excludes provider_trusted / fiat_attested.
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
    let entry = StageARoute {
        route,
        expected,
        uses_period_rates,
    };
    if !passes_stage_a_deadline(&entry, deadlines, now_ms) {
        return None;
    }
    // Gate 5: indicative fee cap when the provider advertises an indicative spend; providers
    // omitting indicative pricing proceed to quoting.
    if !entry.route.candidate.spend.is_empty()
        && !fits_fee_cap(
            &entry.route.candidate.spend,
            requested,
            reference_rates,
            policy.max_fee_bps,
        )
    {
        return None;
    }
    Some(entry)
}

#[allow(clippy::too_many_arguments)]
fn passes_stage_b(
    entry: &StageARoute,
    quote: QuotedRoute,
    requested: &PaymentAmount,
    reference_rates: &[Rate],
    deadlines: PlanDeadlines,
    policy: &PlanPolicy,
    now_ms: u64,
) -> Option<PlannedRoute> {
    let route = &entry.route;
    if quote.candidate.route_id != route.candidate.route_id {
        return None;
    }
    if quote.candidate.group != route.candidate.group {
        return None;
    }
    // Re-check Gate 3 trust policy (atomicity, amount floors, trust/via labels) on the binding quote.
    if !policy.trust.admits(&quote.candidate, requested) {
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
    if quote.delivered.asset != entry.expected.asset
        || quote.delivered.value.scaled() != entry.expected.value.scaled()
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
    if !quote_is_fresh(
        quote.valid_until_unix,
        route.needs_rfq,
        now_ms,
        policy.min_quote_freshness_s,
    ) {
        return None;
    }
    if deadlines.expired_at(now_ms, entry.uses_period_rates) {
        return None;
    }
    let effective_deadline = deadlines.effective_for(entry.uses_period_rates);
    if !fits_deadline(now_ms, quote.candidate.eta_s, effective_deadline) {
        return None;
    }
    Some(PlannedRoute {
        candidate: quote.candidate,
        destination_id: route.destination_id.clone(),
        delivered: quote.delivered,
        valid_until_unix: quote.valid_until_unix,
        orphan_after_s: quote.orphan_after_s,
        uses_period_rates: entry.uses_period_rates,
        requires_expiry: route.needs_rfq,
    })
}

fn passes_section_6_time_checks(
    route: &PlannedRoute,
    deadlines: PlanDeadlines,
    min_freshness_s: u64,
    now_ms: u64,
) -> bool {
    if !quote_is_fresh(
        route.valid_until_unix,
        route.requires_expiry,
        now_ms,
        min_freshness_s,
    ) {
        return false;
    }
    if deadlines.expired_at(now_ms, route.uses_period_rates) {
        return false;
    }
    let effective_deadline = deadlines.effective_for(route.uses_period_rates);
    fits_deadline(now_ms, route.candidate.eta_s, effective_deadline)
}

fn rank_planned(
    mode: Mode,
    requested: &PaymentAmount,
    reference_rates: &[Rate],
    policy: &PlanPolicy,
    routes: Vec<PlannedRoute>,
) -> Result<Vec<PlannedRoute>, RouterError> {
    let mut by_id: HashMap<String, PlannedRoute> = HashMap::with_capacity(routes.len());
    let mut candidates = Vec::with_capacity(routes.len());
    for route in routes {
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

fn finalize_order(
    mode: Mode,
    requested: &PaymentAmount,
    reference_rates: &[Rate],
    policy: &PlanPolicy,
    deadlines: PlanDeadlines,
    routes: Vec<PlannedRoute>,
    now_ms: u64,
) -> Result<Vec<PlannedRoute>, RouterError> {
    let live: Vec<PlannedRoute> = routes
        .into_iter()
        .filter(|route| {
            passes_section_6_time_checks(route, deadlines, policy.min_quote_freshness_s, now_ms)
        })
        .collect();
    rank_planned(mode, requested, reference_rates, policy, live)
}

fn privacy_and_atomicity(candidate: &Candidate) -> (bool, bool, u32, bool, Atomicity) {
    (
        candidate.is_custodial(),
        candidate.new_party,
        candidate.onchain_txs,
        candidate.reusable_endpoint,
        candidate.atomicity,
    )
}

/// Plan a payment across direct and routed candidates (`specs/router/router-modes.md`
/// Sections 3-6; `specs/v0.2/capabilities-and-routing.md` Sections 3.1-3.3).
///
/// Nothing commits or pays during `plan`. Direct and locally quoted candidates run through
/// Stage B first; if the highest-ranked survivor satisfies [`ends_discovery`] (after Section 6
/// time checks), `plan` returns immediately with zero RFQs. Otherwise `cheapest` and `fastest`
/// dispatch RFQs in parallel via [`QuoteAdapter::quote_many`] up to `fanout_budget` per kind,
/// while `most_private` walks pre-ranked RFQ candidates one at a time under `private_wait_s`
/// and stops as soon as the best candidate in hand is no worse on privacy facts and atomicity.
///
/// # Errors
///
/// - [`RouterError::ZeroAmount`] when `request.requested` is zero.
/// - [`RouterError::DuplicateRouteId`] when two indicative routes share a `route_id`.
pub fn plan(
    request: PlanRequest<'_>,
    quoter: &dyn QuoteAdapter,
    now_ms: &dyn Fn() -> u64,
) -> Result<RoutePlan, RouterError> {
    if request.requested.value.scaled() == 0 {
        return Err(RouterError::ZeroAmount);
    }

    // Check route_id uniqueness across all supplied candidates before filtering.
    let mut seen_ids = HashSet::new();
    for route in &request.indicative {
        if !seen_ids.insert(route.candidate.route_id.as_str()) {
            return Err(RouterError::DuplicateRouteId(logged_route_id(
                &route.candidate.route_id,
            )));
        }
    }

    // Excluded routes are removed before Stage A (router-modes Section 3 item 4).
    let excluded: HashSet<&str> = request.excluded_routes.iter().map(String::as_str).collect();
    let stage_a_now = now_ms();
    let mut local = Vec::new();
    let mut rfq_needed = Vec::new();
    for route in request.indicative {
        if excluded.contains(route.candidate.route_id.as_str()) {
            continue;
        }
        let Some(entry) = passes_stage_a(
            route,
            request.network,
            request.requested,
            request.conversion_rates,
            request.reference_rates,
            request.deadlines,
            request.identifier_table,
            request.policy,
            stage_a_now,
        ) else {
            continue;
        };
        if entry.route.needs_rfq {
            rfq_needed.push(entry);
        } else {
            local.push(entry);
        }
    }

    let timeout_s = request.policy.rank.rfq_timeout_s;

    // Evaluate all direct and locally quoted candidates through Stage B before sending any RFQ
    // (router-modes Section 3 item 2).
    let mut in_hand = Vec::new();
    for entry in &local {
        let quote_now = now_ms();
        if let Some(quote) = quoter.quote(&entry.route, quote_now, timeout_s) {
            if let Some(planned) = passes_stage_b(
                entry,
                quote,
                request.requested,
                request.reference_rates,
                request.deadlines,
                request.policy,
                now_ms(),
            ) {
                in_hand.push(planned);
            }
        }
    }

    if !in_hand.is_empty() {
        in_hand = finalize_order(
            request.mode,
            request.requested,
            request.reference_rates,
            request.policy,
            request.deadlines,
            in_hand,
            now_ms(),
        )?;
        if let Some(first) = in_hand.first() {
            if ends_discovery(
                request.mode,
                request.requested,
                request.reference_rates,
                &request.policy.rank,
                &first.candidate,
            ) {
                return Ok(RoutePlan {
                    routes: in_hand,
                    rfqs_sent: 0,
                });
            }
        }
    }

    if rfq_needed.is_empty() {
        return Ok(RoutePlan {
            routes: in_hand,
            rfqs_sent: 0,
        });
    }

    // Pre-rank Stage-A routed candidates that need an RFQ on indicative values
    // (router-modes Sections 4.3, 4.4).
    let mut rfq_map: HashMap<String, StageARoute> = HashMap::with_capacity(rfq_needed.len());
    let mut pre_candidates = Vec::with_capacity(rfq_needed.len());
    for entry in rfq_needed {
        pre_candidates.push(entry.route.candidate.clone());
        rfq_map.insert(entry.route.candidate.route_id.clone(), entry);
    }
    let pre_ranked = rank(
        request.mode,
        request.requested,
        request.reference_rates,
        &request.policy.rank,
        pre_candidates,
    )?;
    let ordered_rfqs: Vec<StageARoute> = pre_ranked
        .into_iter()
        .filter_map(|candidate| rfq_map.remove(&candidate.route_id))
        .collect();

    let budget = request.policy.rank.fanout_budget;
    let mut rfqs_sent: usize = 0;

    if request.mode == Mode::MostPrivate {
        // Section 4.3 items 1-6: walk one at a time, bound against the best candidate in hand
        // on (privacy facts, atomicity), enforce per-kind fanout_budget and private_wait_s,
        // and resume if Section 6 drops the candidate that stopped the walk.
        let mut cursor: usize = 0;
        let mut rfqs_known: usize = 0;
        let mut rfqs_new_party: usize = 0;
        let mut first_rfq_ms: Option<u64> = None;
        let private_wait_ms = request.policy.rank.private_wait_s.saturating_mul(1_000);

        let ordered = loop {
            let mut stopped_by_bound = false;
            while cursor < ordered_rfqs.len() {
                let entry = &ordered_rfqs[cursor];

                // Section 4.3 item 2: end walk if best candidate in hand is no worse on
                // privacy facts and atomicity.
                let best_in_hand = in_hand
                    .iter()
                    .map(|r| privacy_and_atomicity(&r.candidate))
                    .min();
                if best_in_hand
                    .is_some_and(|best| best <= privacy_and_atomicity(&entry.route.candidate))
                {
                    stopped_by_bound = true;
                    break;
                }

                // Section 4.3 item 4: per-kind fanout_budget caps.
                let counter = if entry.route.candidate.new_party {
                    &mut rfqs_new_party
                } else {
                    &mut rfqs_known
                };
                if *counter >= budget {
                    cursor += 1;
                    continue;
                }

                let rfq_now = now_ms();

                // Section 4.3 item 6: stop sending RFQs once private_wait_s has passed since
                // the first RFQ.
                if let Some(first_ms) = first_rfq_ms {
                    if rfq_now.saturating_sub(first_ms) >= private_wait_ms {
                        break;
                    }
                }

                // Section 3 item 3: re-check Stage A deadline fit at current now_ms.
                if !passes_stage_a_deadline(entry, request.deadlines, rfq_now) {
                    cursor += 1;
                    continue;
                }

                if first_rfq_ms.is_none() {
                    first_rfq_ms = Some(rfq_now);
                }
                *counter += 1;
                rfqs_sent += 1;
                cursor += 1;

                if let Some(quote) = quoter.quote(&entry.route, rfq_now, timeout_s) {
                    let post_now = now_ms();
                    if let Some(planned) = passes_stage_b(
                        entry,
                        quote,
                        request.requested,
                        request.reference_rates,
                        request.deadlines,
                        request.policy,
                        post_now,
                    ) {
                        in_hand.push(planned);
                    }
                }
            }

            // Section 6: drop quotes that expired or missed deadlines before ranking.
            let check_now = now_ms();
            in_hand.retain(|route| {
                passes_section_6_time_checks(
                    route,
                    request.deadlines,
                    request.policy.min_quote_freshness_s,
                    check_now,
                )
            });

            // Section 4.3 item 5: if Section 6 dropped the candidate that ended the walk,
            // resume from `cursor` against the best candidate still in hand unless
            // private_wait_s has already elapsed.
            if stopped_by_bound && cursor < ordered_rfqs.len() {
                let still_bounded = in_hand
                    .iter()
                    .map(|r| privacy_and_atomicity(&r.candidate))
                    .min()
                    .is_some_and(|best| {
                        best <= privacy_and_atomicity(&ordered_rfqs[cursor].route.candidate)
                    });
                let wait_elapsed = first_rfq_ms
                    .is_some_and(|first_ms| check_now.saturating_sub(first_ms) >= private_wait_ms);
                if !still_bounded && !wait_elapsed {
                    continue;
                }
            }

            break rank_planned(
                request.mode,
                request.requested,
                request.reference_rates,
                request.policy,
                in_hand,
            )?;
        };

        return Ok(RoutePlan {
            routes: ordered,
            rfqs_sent,
        });
    }

    // Mode::Cheapest and Mode::Fastest (router-modes Section 4.4): select up to fanout_budget
    // candidates of each kind (non-new-party and new-party) that still pass Stage A deadline
    // checks, and dispatch them in parallel via `quote_many` in batches up to `concurrency(mode)`.
    let mut rfqs_known: usize = 0;
    let mut rfqs_new_party: usize = 0;
    let batch_now = now_ms();
    let mut selected = Vec::new();
    for entry in ordered_rfqs {
        let counter = if entry.route.candidate.new_party {
            &mut rfqs_new_party
        } else {
            &mut rfqs_known
        };
        if *counter >= budget {
            continue;
        }
        if !passes_stage_a_deadline(&entry, request.deadlines, batch_now) {
            continue;
        }
        *counter += 1;
        selected.push(entry);
    }

    let max_batch = request.policy.rank.concurrency(request.mode).max(1);
    for (chunk_idx, chunk) in selected.chunks(max_batch).enumerate() {
        let chunk_now = if chunk_idx == 0 { batch_now } else { now_ms() };
        let refs: Vec<&IndicativeRoute> = chunk.iter().map(|entry| &entry.route).collect();
        rfqs_sent += refs.len();
        let quotes = quoter.quote_many(&refs, chunk_now, timeout_s);
        let post_now = now_ms();
        for (entry, maybe_quote) in chunk.iter().zip(quotes) {
            if let Some(quote) = maybe_quote {
                if let Some(planned) = passes_stage_b(
                    entry,
                    quote,
                    request.requested,
                    request.reference_rates,
                    request.deadlines,
                    request.policy,
                    post_now,
                ) {
                    in_hand.push(planned);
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
        in_hand,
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

    /// Close an un-funded attempt as `failed` after [`ProviderCommitOutcome::Refused`] or a
    /// pre-funding deadline miss, without releasing Payee acceptance.
    fn fail_attempt(&mut self, attempt_id: AttemptId, reason: &str) -> Result<(), Self::Error>;

    /// Optional remaining settlement ETA in seconds right before funding handoff (Step 3).
    ///
    /// Hosts whose provider commit returns a tighter post-commit settlement ETA may override
    /// this; the default conservatively re-checks `route.candidate.eta_s`.
    fn remaining_eta_s(&self, _attempt_id: AttemptId, route: &PlannedRoute) -> Option<u64> {
        route.candidate.eta_s
    }

    /// Optional cancellation hook invoked for `Group::Routed` routes if Step 3 aborts after
    /// [`ProviderCommitOutcome::Proceed`] because elapsed time pushed the remaining ETA past
    /// the deadline or Period-rate expiry, before [`RouteExecutor::fail_attempt`] runs.
    ///
    /// Hosts that hold a provider-side reservation or contract after commit should cancel or
    /// release it here; returning `Err` aborts without marking the attempt `failed`. The
    /// default implementation is a no-op (appropriate for unfunded swap invoices that simply
    /// expire when left unpaid).
    fn cancel_commit(
        &mut self,
        _attempt_id: AttemptId,
        _route: &PlannedRoute,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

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
///
/// Its `Debug` implementation redacts the destination digest after `/` in `route_id`, matching
/// [`Candidate`].
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecuteOutcome {
    /// Step 0 rejected the route before writing any attempt or committing with any provider
    /// because its deadline no longer fits or its quote expired; the host should plan again.
    DeadlineMissed,
    /// Step 3 rejected the route right before funding handoff because elapsed time during
    /// attempt verification or provider commit pushed the remaining ETA past the payment
    /// deadline or period rate expiry; for routed legs [`RouteExecutor::cancel_commit`] ran,
    /// the un-funded attempt was closed as `failed`, and no funds moved.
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

impl fmt::Debug for ExecuteOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeadlineMissed => f.write_str("DeadlineMissed"),
            Self::DeadlineMissedBeforeFunding { attempt_id } => f
                .debug_struct("DeadlineMissedBeforeFunding")
                .field("attempt_id", attempt_id)
                .finish(),
            Self::Paid {
                attempt_id,
                proof_msg_id,
            } => f
                .debug_struct("Paid")
                .field("attempt_id", attempt_id)
                .field("proof_msg_id", proof_msg_id)
                .finish(),
            Self::CommitRefused {
                attempt_id,
                route_id,
                reason,
            } => f
                .debug_struct("CommitRefused")
                .field("attempt_id", attempt_id)
                .field("route_id", &LoggedRouteId(route_id))
                .field("reason", reason)
                .finish(),
            Self::CommitPending {
                attempt_id,
                route_id,
            } => f
                .debug_struct("CommitPending")
                .field("attempt_id", attempt_id)
                .field("route_id", &LoggedRouteId(route_id))
                .finish(),
            Self::FundingPending { attempt_id } => f
                .debug_struct("FundingPending")
                .field("attempt_id", attempt_id)
                .finish(),
        }
    }
}

fn passes_pre_funding_time_checks(
    route: &PlannedRoute,
    remaining_eta_s: Option<u64>,
    deadlines: PlanDeadlines,
    now_ms: u64,
) -> bool {
    if deadlines.expired_at(now_ms, route.uses_period_rates) {
        return false;
    }
    let effective_deadline = deadlines.effective_for(route.uses_period_rates);
    fits_deadline(now_ms, remaining_eta_s, effective_deadline)
}

/// Execute ONLY the single confirmed route `route` in strict Paykit paying order
/// (`capabilities-and-routing.md` Sections 3.1 & 3.3; `specs/router/router-modes.md` Section 3
/// item 3):
///
/// 0. Re-check quote freshness and deadline fit with the route's whole `eta_s` at `now_ms()`; if
///    it no longer fits, run nothing and return [`ExecuteOutcome::DeadlineMissed`].
/// 1. Write and verify the Paykit `attempt` first ([`RouteExecutor::write_attempt`]).
/// 2. For `Group::Routed`, commit with the provider ([`RouteExecutor::commit_provider`]):
///    - on `Refused`, close the attempt `failed` and return [`ExecuteOutcome::CommitRefused`]
///      (never committing another quote under the same attempt);
///    - on `Pending`, leave the attempt open and return [`ExecuteOutcome::CommitPending`].
/// 3. Re-check deadline and period-rate fit with [`RouteExecutor::remaining_eta_s`] (which
///    defaults conservatively to `route.candidate.eta_s`) at `now_ms()` right before funding
///    handoff: if it no longer fits, call [`RouteExecutor::cancel_commit`] for routed legs, close
///    the un-funded attempt `failed`, and return [`ExecuteOutcome::DeadlineMissedBeforeFunding`];
///    otherwise fund the committed leg ([`RouteExecutor::fund`]).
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

    // Step 3: re-check deadline and period-rate fit with remaining ETA right before funding
    // handoff; if missed, cancel any routed commit and close the un-funded attempt as failed.
    let remaining_eta = executor.remaining_eta_s(attempt_id, route);
    if !passes_pre_funding_time_checks(route, remaining_eta, deadlines, now_ms()) {
        if route.candidate.group == Group::Routed {
            executor.cancel_commit(attempt_id, route)?;
        }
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
    use crate::rank::{route_id, AtomicityFloor};

    fn btc(value: &str) -> PaymentAmount {
        PaymentAmount {
            value: Decimal::new(value).unwrap(),
            asset: Asset::new("btc").unwrap(),
        }
    }

    fn usd(value: &str) -> PaymentAmount {
        PaymentAmount {
            value: Decimal::new(value).unwrap(),
            asset: Asset::new("usd").unwrap(),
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
            trust_labels: Vec::new(),
            via: Vec::new(),
        }
    }

    struct MapQuoter {
        quotes: HashMap<String, Option<QuotedRoute>>,
        asked: RefCell<Vec<String>>,
        batches: RefCell<Vec<Vec<String>>>,
        timeouts: RefCell<Vec<u64>>,
    }

    impl MapQuoter {
        fn new(quotes: HashMap<String, Option<QuotedRoute>>) -> Self {
            Self {
                quotes,
                asked: RefCell::new(Vec::new()),
                batches: RefCell::new(Vec::new()),
                timeouts: RefCell::new(Vec::new()),
            }
        }
    }

    impl QuoteAdapter for MapQuoter {
        fn quote(
            &self,
            route: &IndicativeRoute,
            _now_ms: u64,
            timeout_s: u64,
        ) -> Option<QuotedRoute> {
            self.asked
                .borrow_mut()
                .push(route.candidate.route_id.clone());
            self.timeouts.borrow_mut().push(timeout_s);
            self.quotes
                .get(&route.candidate.route_id)
                .cloned()
                .flatten()
        }

        fn quote_many(
            &self,
            routes: &[&IndicativeRoute],
            now_ms: u64,
            timeout_s: u64,
        ) -> Vec<Option<QuotedRoute>> {
            self.batches.borrow_mut().push(
                routes
                    .iter()
                    .map(|r| r.candidate.route_id.clone())
                    .collect(),
            );
            routes
                .iter()
                .map(|route| self.quote(route, now_ms, timeout_s))
                .collect()
        }
    }

    #[test]
    fn test_plan_cheapest_asks_rfq_over_direct_unless_direct_first() {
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
        let table = IdentifierTable::current();

        // Default cheapest does NOT short-circuit on direct: swap is cheaper and wins.
        let quoter = MapQuoter::new(quotes.clone());
        let policy = PlanPolicy::default();
        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(direct_c.clone(), id("btc-lightning-bolt11"), false),
                    IndicativeRoute::new(swap_c.clone(), id("btc-lightning-bolt11"), true),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        assert_eq!(result.rfqs_sent, 1);
        assert_eq!(result.routes.len(), 2);
        assert_eq!(result.winner().unwrap().candidate.route_id, swap_id);

        // With Policy::direct_first = true, direct short-circuits with zero RFQs in every mode.
        let quoter_df = MapQuoter::new(quotes);
        let policy_df = PlanPolicy::default().with_rank_policy(Policy {
            direct_first: true,
            ..Policy::default()
        });
        let result_df = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy_df,
                indicative: vec![
                    IndicativeRoute::new(direct_c, id("btc-lightning-bolt11"), false),
                    IndicativeRoute::new(swap_c, id("btc-lightning-bolt11"), true),
                ],
            },
            &quoter_df,
            &|| 1_000_000,
        )
        .unwrap();

        assert_eq!(result_df.rfqs_sent, 0);
        assert_eq!(result_df.routes.len(), 1);
        assert_eq!(result_df.winner().unwrap().candidate.route_id, direct_id);
        assert_eq!(quoter_df.asked.borrow().as_slice(), &[direct_id]);
    }

    #[test]
    fn test_plan_fastest_and_most_private_ends_discovery_rules() {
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
            Some(5), // Instant, all privacy facts false/0
            Atomicity::Direct,
            false,
        );
        let swap_c = cand(
            &swap_id,
            Group::Routed,
            vec![btc("0.0005005")],
            Some(5),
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
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        for mode in [Mode::Fastest, Mode::MostPrivate] {
            let quoter = MapQuoter::new(quotes.clone());
            let result = plan(
                PlanRequest {
                    mode,
                    network: "bitcoin",
                    requested: &requested,
                    conversion_rates: None,
                    reference_rates: &[],
                    deadlines: PlanDeadlines::default(),
                    excluded_routes: &[],
                    identifier_table: &table,
                    policy: &policy,
                    indicative: vec![
                        IndicativeRoute::new(direct_c.clone(), id("btc-lightning-bolt11"), false),
                        IndicativeRoute::new(swap_c.clone(), id("btc-lightning-bolt11"), true),
                    ],
                },
                &quoter,
                &|| 1_000_000,
            )
            .unwrap();
            assert_eq!(result.rfqs_sent, 0);
            assert_eq!(result.winner().unwrap().candidate.route_id, direct_id);
        }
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
                network: "bitcoin",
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
    fn test_plan_enforces_wallet_network_on_destination_and_source() {
        let requested = btc("0.001");
        let testnet_dest_id = "direct:onchain:::app1:btc-testnet-p2wpkh/aa";
        let regtest_src_id = "swap:onchain:p1:o1:app1:btc-bitcoin-p2wpkh/bb";
        let mainnet_id = "direct:onchain:::app1:btc-bitcoin-p2wpkh/cc";

        let testnet_c = cand(
            testnet_dest_id,
            Group::Direct,
            vec![btc("0.00101")],
            Some(600),
            Atomicity::Direct,
            false,
        );
        let regtest_src_c = cand(
            regtest_src_id,
            Group::Routed,
            vec![btc("0.00101")],
            Some(600),
            Atomicity::Hash,
            false,
        );
        let mainnet_c = cand(
            mainnet_id,
            Group::Direct,
            vec![btc("0.00102")],
            Some(600),
            Atomicity::Direct,
            false,
        );

        let mut quotes = HashMap::new();
        quotes.insert(
            testnet_dest_id.into(),
            Some(QuotedRoute::new(testnet_c.clone(), requested.clone())),
        );
        quotes.insert(
            regtest_src_id.into(),
            Some(
                QuotedRoute::new(regtest_src_c.clone(), requested.clone())
                    .with_valid_until_unix(2_000),
            ),
        );
        quotes.insert(
            mainnet_id.into(),
            Some(QuotedRoute::new(mainnet_c.clone(), requested.clone())),
        );

        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(testnet_c, id("btc-testnet-p2wpkh"), false),
                    IndicativeRoute::new(regtest_src_c, id("btc-bitcoin-p2wpkh"), true)
                        .with_source_id(id("btc-regtest-p2wpkh")),
                    IndicativeRoute::new(mainnet_c, id("btc-bitcoin-p2wpkh"), false),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        assert_eq!(result.routes.len(), 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, mainnet_id);
        assert_eq!(quoter.asked.borrow().as_slice(), &[mainnet_id.to_string()]);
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
                network: "bitcoin",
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

        // local_id is Operator (weaker atomicity than contact_id's Hash), so contact_id is asked;
        // once contact_id passes Stage B, public_id (new_party = true) is bounded and never asked.
        assert_eq!(result.rfqs_sent, 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, contact_id);
        assert_eq!(result.routes.len(), 2);
        assert!(!quoter.asked.borrow().contains(&public_id.to_string()));
        assert!(quoter.batches.borrow().is_empty());
    }

    #[test]
    fn test_plan_most_private_direct_in_hand_bounds_walk_example_7_1() {
        let requested = btc("0.0005");
        let direct_id = "direct:onchain:::app1:btc-bitcoin-p2wpkh/aa";
        let swap_id = "swap:onchain:public:o1:app1:btc-lightning-bolt11/bb";

        let mut direct_c = cand(
            direct_id,
            Group::Direct,
            vec![btc("0.000514")],
            Some(600),
            Atomicity::Direct,
            false,
        );
        direct_c.onchain_txs = 1;
        let swap_c = cand(
            swap_id,
            Group::Routed,
            vec![btc("0.000511")],
            Some(1_800),
            Atomicity::Hash,
            true,
        );

        let mut quotes = HashMap::new();
        quotes.insert(
            direct_id.into(),
            Some(QuotedRoute::new(direct_c.clone(), requested.clone())),
        );
        quotes.insert(
            swap_id.into(),
            Some(QuotedRoute::new(swap_c.clone(), requested.clone()).with_valid_until_unix(2_000)),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        let result = plan(
            PlanRequest {
                mode: Mode::MostPrivate,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(direct_c, id("btc-bitcoin-p2wpkh"), false),
                    IndicativeRoute::new(swap_c, id("btc-lightning-bolt11"), true),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        // Direct route has onchain_txs = 1 so ends_discovery is false, yet its (privacy, atomicity)
        // still bounds the new_party swap so the walk ends with zero RFQs.
        assert_eq!(result.rfqs_sent, 0);
        assert_eq!(result.winner().unwrap().candidate.route_id, direct_id);
        assert!(!quoter.asked.borrow().contains(&swap_id.to_string()));
    }

    #[test]
    fn test_plan_most_private_continues_after_downgraded_quote() {
        let requested = btc("0.0005");
        let contact_id = "swap:ln:contact:o1:app1:btc-bitcoin-p2tr/11";
        let public_id = "swap:ln:public:o2:app1:btc-bitcoin-p2tr/11";

        let contact_ind = cand(
            contact_id,
            Group::Routed,
            vec![btc("0.000507")],
            Some(600),
            Atomicity::Hash,
            false,
        );
        // Binding quote downgrades contact_id from Hash to ProviderTrusted (custodial = true).
        let contact_quoted = cand(
            contact_id,
            Group::Routed,
            vec![btc("0.000507")],
            Some(600),
            Atomicity::ProviderTrusted,
            false,
        );
        let public_c = cand(
            public_id,
            Group::Routed,
            vec![btc("0.000508")],
            Some(600),
            Atomicity::Hash,
            true,
        );

        let mut quotes = HashMap::new();
        quotes.insert(
            contact_id.into(),
            Some(QuotedRoute::new(contact_quoted, requested.clone()).with_valid_until_unix(2_000)),
        );
        quotes.insert(
            public_id.into(),
            Some(
                QuotedRoute::new(public_c.clone(), requested.clone()).with_valid_until_unix(2_000),
            ),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        let result = plan(
            PlanRequest {
                mode: Mode::MostPrivate,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(contact_ind, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(public_c, id("btc-bitcoin-p2tr"), true),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        // Downgraded quote is custodial, so public_id (non-custodial Hash) is still asked and wins.
        assert_eq!(result.rfqs_sent, 2);
        assert_eq!(result.winner().unwrap().candidate.route_id, public_id);
        assert_eq!(result.routes.len(), 2);
    }

    #[test]
    fn test_plan_most_private_resumes_walk_when_section_6_drops_stopper() {
        let requested = btc("0.0005");
        let contact_id = "swap:ln:contact:o1:app1:btc-bitcoin-p2tr/11";
        let public_id = "swap:ln:public:o2:app1:btc-bitcoin-p2tr/11";

        let contact_c = cand(
            contact_id,
            Group::Routed,
            vec![btc("0.000507")],
            Some(600),
            Atomicity::Hash,
            false,
        );
        let public_c = cand(
            public_id,
            Group::Routed,
            vec![btc("0.000508")],
            Some(600),
            Atomicity::Hash,
            true,
        );

        let mut quotes = HashMap::new();
        // contact_id is fresh at t = 1_000 s (valid_until = 1_006 s) but stale at t = 1_003 s.
        quotes.insert(
            contact_id.into(),
            Some(
                QuotedRoute::new(contact_c.clone(), requested.clone()).with_valid_until_unix(1_006),
            ),
        );
        quotes.insert(
            public_id.into(),
            Some(
                QuotedRoute::new(public_c.clone(), requested.clone()).with_valid_until_unix(2_000),
            ),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        // Clock ticks to 1_003 s right when Section 6 runs after contact_id stopped the walk.
        let calls = Cell::new(0u64);
        let now = || {
            let n = calls.get();
            calls.set(n + 1);
            // 0: stage_a_now, 1: rfq_now(contact), 2: post_now(contact), 3: section 6 check -> 1_003s
            if n < 3 {
                1_000_000
            } else {
                1_003_000
            }
        };

        let result = plan(
            PlanRequest {
                mode: Mode::MostPrivate,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(contact_c, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(public_c, id("btc-bitcoin-p2tr"), true),
                ],
            },
            &quoter,
            &now,
        )
        .unwrap();

        // Section 6 dropped contact_id -> walk resumed and asked public_id.
        assert_eq!(result.rfqs_sent, 2);
        assert_eq!(result.routes.len(), 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, public_id);
    }

    #[test]
    fn test_plan_most_private_enforces_private_wait_s() {
        let requested = btc("0.0005");
        let p1_id = "swap:ln:p1:o1:app1:btc-bitcoin-p2tr/11";
        let p2_id = "swap:ln:p2:o2:app1:btc-bitcoin-p2tr/11";
        let p3_id = "swap:ln:p3:o3:app1:btc-bitcoin-p2tr/11";

        let p1 = cand(
            p1_id,
            Group::Routed,
            vec![btc("0.000501")],
            Some(600),
            Atomicity::Hash,
            false,
        );
        let p2 = cand(
            p2_id,
            Group::Routed,
            vec![btc("0.000502")],
            Some(600),
            Atomicity::Hash,
            false,
        );
        let p3 = cand(
            p3_id,
            Group::Routed,
            vec![btc("0.000503")],
            Some(600),
            Atomicity::Hash,
            false,
        );

        let clock = Cell::new(1_000_000u64);
        struct AdvancingSilentQuoter<'a> {
            clock: &'a Cell<u64>,
            asked: RefCell<Vec<String>>,
        }
        impl QuoteAdapter for AdvancingSilentQuoter<'_> {
            fn quote(
                &self,
                route: &IndicativeRoute,
                _now_ms: u64,
                timeout_s: u64,
            ) -> Option<QuotedRoute> {
                self.asked
                    .borrow_mut()
                    .push(route.candidate.route_id.clone());
                self.clock.set(self.clock.get() + timeout_s * 1_000);
                None
            }
        }
        let quoter = AdvancingSilentQuoter {
            clock: &clock,
            asked: RefCell::new(Vec::new()),
        };
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default().with_rank_policy(Policy {
            rfq_timeout_s: 15,
            private_wait_s: 30,
            ..Policy::default()
        });

        let result = plan(
            PlanRequest {
                mode: Mode::MostPrivate,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(p1, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(p2, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(p3, id("btc-bitcoin-p2tr"), true),
                ],
            },
            &quoter,
            &|| clock.get(),
        )
        .unwrap();

        // p1 at t=1000s -> times out at t=1015s; p2 at t=1015s -> times out at t=1030s;
        // before p3, elapsed == 30s >= private_wait_s so p3 is never sent.
        assert_eq!(result.rfqs_sent, 2);
        assert_eq!(
            quoter.asked.borrow().as_slice(),
            &[p1_id.to_string(), p2_id.to_string()]
        );
    }

    #[test]
    fn test_plan_cheapest_batches_rfqs_via_quote_many_with_timeout() {
        let requested = btc("0.0005");
        let k1 = "swap:ln:k1:o1:app1:btc-bitcoin-p2tr/11";
        let k2 = "swap:ln:k2:o2:app1:btc-bitcoin-p2tr/11";
        let n1 = "swap:ln:n1:o3:app1:btc-bitcoin-p2tr/11";
        let n2 = "swap:ln:n2:o4:app1:btc-bitcoin-p2tr/11";

        let c_k1 = cand(
            k1,
            Group::Routed,
            vec![btc("0.000501")],
            Some(60),
            Atomicity::Hash,
            false,
        );
        let c_k2 = cand(
            k2,
            Group::Routed,
            vec![btc("0.000502")],
            Some(60),
            Atomicity::Hash,
            false,
        );
        let c_n1 = cand(
            n1,
            Group::Routed,
            vec![btc("0.000503")],
            Some(60),
            Atomicity::Hash,
            true,
        );
        let c_n2 = cand(
            n2,
            Group::Routed,
            vec![btc("0.000504")],
            Some(60),
            Atomicity::Hash,
            true,
        );

        let mut quotes = HashMap::new();
        for c in [&c_k1, &c_k2, &c_n1, &c_n2] {
            quotes.insert(
                c.route_id.clone(),
                Some(QuotedRoute::new(c.clone(), requested.clone()).with_valid_until_unix(2_000)),
            );
        }
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default().with_rank_policy(Policy {
            fanout_budget: 1,
            rfq_timeout_s: 7,
            ..Policy::default()
        });

        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(c_k1, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(c_k2, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(c_n1, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(c_n2, id("btc-bitcoin-p2tr"), true),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        // fanout_budget = 1 -> 1 non-new-party (k1) + 1 new-party (n1) in a single quote_many batch.
        assert_eq!(result.rfqs_sent, 2);
        assert_eq!(quoter.batches.borrow().len(), 1);
        assert_eq!(
            quoter.batches.borrow()[0],
            vec![k1.to_string(), n1.to_string()]
        );
        assert_eq!(quoter.timeouts.borrow().as_slice(), &[7, 7]);
    }

    #[test]
    fn test_plan_enforces_trust_policy_defaults_floors_and_labels() {
        let requested = btc("0.002"); // 200,000 sats
        let fiat_id = "fiat:bank:p1:o1:app1:btc-bitcoin-p2wpkh/11";
        let trusted_id = "orch:ln:p2:o2:app1:btc-bitcoin-p2wpkh/11";
        let labeled_id = "swap:ln:p3:o3:app1:btc-bitcoin-p2wpkh/11";
        let quote_labeled_id = "swap:ln:p4:o4:app1:btc-bitcoin-p2wpkh/11";
        let fake_direct_id = "swap:ln:p5:o5:app1:btc-bitcoin-p2wpkh/11";
        let good_id = "swap:ln:p6:o6:app1:btc-bitcoin-p2wpkh/11";

        let fiat_c = cand(
            fiat_id,
            Group::Routed,
            vec![btc("0.00201")],
            Some(60),
            Atomicity::FiatAttested,
            false,
        );
        let trusted_c = cand(
            trusted_id,
            Group::Routed,
            vec![btc("0.00201")],
            Some(60),
            Atomicity::ProviderTrusted,
            false,
        );
        let mut labeled_c = cand(
            labeled_id,
            Group::Routed,
            vec![btc("0.00201")],
            Some(60),
            Atomicity::Hash,
            false,
        );
        labeled_c.trust_labels = vec!["unlisted_trust".into()];
        let quote_labeled_ind = cand(
            quote_labeled_id,
            Group::Routed,
            vec![btc("0.00201")],
            Some(60),
            Atomicity::Hash,
            false,
        );
        let mut quote_labeled_q = quote_labeled_ind.clone();
        quote_labeled_q.via = vec!["unlisted_bridge".into()];
        let fake_direct_c = cand(
            fake_direct_id,
            Group::Routed,
            vec![btc("0.00201")],
            Some(60),
            Atomicity::Direct,
            false,
        );
        let good_c = cand(
            good_id,
            Group::Routed,
            vec![btc("0.00202")],
            Some(60),
            Atomicity::Hash,
            false,
        );

        let mut quotes = HashMap::new();
        quotes.insert(
            quote_labeled_id.into(),
            Some(QuotedRoute::new(quote_labeled_q, requested.clone()).with_valid_until_unix(2_000)),
        );
        quotes.insert(
            good_id.into(),
            Some(QuotedRoute::new(good_c.clone(), requested.clone()).with_valid_until_unix(2_000)),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();

        // Default atomicity_min is ProviderTrusted (rejects FiatAttested); amount floor above
        // 0.001 btc requires Hash (rejects ProviderTrusted); unlisted trust/via fail closed.
        let policy = PlanPolicy::default().with_trust_policy(TrustPolicy {
            atomicity_floors: vec![AtomicityFloor {
                above: btc("0.001"),
                atomicity_min: Atomicity::Hash,
            }],
            ..TrustPolicy::default()
        });

        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(fiat_c, id("btc-bitcoin-p2wpkh"), true),
                    IndicativeRoute::new(trusted_c, id("btc-bitcoin-p2wpkh"), true),
                    IndicativeRoute::new(labeled_c, id("btc-bitcoin-p2wpkh"), true),
                    IndicativeRoute::new(quote_labeled_ind, id("btc-bitcoin-p2wpkh"), true),
                    IndicativeRoute::new(fake_direct_c, id("btc-bitcoin-p2wpkh"), true),
                    IndicativeRoute::new(good_c, id("btc-bitcoin-p2wpkh"), true),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        assert_eq!(result.routes.len(), 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, good_id);
        // Only quote_labeled_id and good_id survived Stage A; quote_labeled_id was caught in Stage B.
        assert_eq!(result.rfqs_sent, 2);
    }

    #[test]
    fn test_plan_rejects_rfq_quote_without_valid_until_unix() {
        let requested = btc("0.0005");
        let no_expiry_rfq = "swap:ln:p1:o1:app1:btc-bitcoin-p2tr/11";
        let local_no_expiry = "direct:ln:::app1:btc-lightning-bolt11/11";

        let rfq_c = cand(
            no_expiry_rfq,
            Group::Routed,
            vec![btc("0.000501")],
            Some(60),
            Atomicity::Hash,
            false,
        );
        let local_c = cand(
            local_no_expiry,
            Group::Direct,
            vec![btc("0.000502")],
            Some(60),
            Atomicity::Direct,
            false,
        );

        let mut quotes = HashMap::new();
        // RFQ quote omits valid_until_unix -> must be rejected by Stage B!
        quotes.insert(
            no_expiry_rfq.into(),
            Some(QuotedRoute::new(rfq_c.clone(), requested.clone())),
        );
        // Local/direct quote omits valid_until_unix -> allowed!
        quotes.insert(
            local_no_expiry.into(),
            Some(QuotedRoute::new(local_c.clone(), requested.clone())),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::default(),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(rfq_c, id("btc-bitcoin-p2tr"), true),
                    IndicativeRoute::new(local_c, id("btc-lightning-bolt11"), false),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        assert_eq!(result.routes.len(), 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, local_no_expiry);
        assert!(!result.winner().unwrap().requires_expiry);
    }

    #[test]
    fn test_plan_derives_uses_period_rates_from_conversion_rate() {
        // Request is in USD, paying a BTC endpoint using a Period conversion rate.
        let requested = usd("100");
        let conversion_rates =
            [Rate::new(Asset::new("btc").unwrap(), Decimal::new("0.00001").unwrap()).unwrap()];
        let reference_rates =
            [Rate::new(Asset::new("btc").unwrap(), Decimal::new("0.00001").unwrap()).unwrap()];

        let slow_id = "direct:onchain:::app1:btc-bitcoin-p2wpkh/11";
        let fast_id = "direct:ln:::app1:btc-lightning-bolt11/11";
        let slow_c = cand(
            slow_id,
            Group::Direct,
            vec![btc("0.00101")],
            Some(120), // lands at 1_120 s > rates_expire_at_ms (1_060 s)
            Atomicity::Direct,
            false,
        );
        let fast_c = cand(
            fast_id,
            Group::Direct,
            vec![btc("0.00102")],
            Some(10), // lands at 1_010 s <= 1_060 s
            Atomicity::Direct,
            false,
        );

        let mut quotes = HashMap::new();
        quotes.insert(
            slow_id.into(),
            Some(QuotedRoute::new(slow_c.clone(), btc("0.001"))),
        );
        quotes.insert(
            fast_id.into(),
            Some(QuotedRoute::new(fast_c.clone(), btc("0.001"))),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        // IndicativeRoute carries no uses_period_rates flag: the router derives it from
        // EndpointAmount::ByRate + deadlines.rates_expire_at_ms.
        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: Some(&conversion_rates),
                reference_rates: &reference_rates,
                deadlines: PlanDeadlines::new(Some(2_000_000), Some(1_060_000)),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![
                    IndicativeRoute::new(slow_c, id("btc-bitcoin-p2wpkh"), false),
                    IndicativeRoute::new(fast_c, id("btc-lightning-bolt11"), false),
                ],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();

        assert_eq!(result.routes.len(), 1);
        assert_eq!(result.winner().unwrap().candidate.route_id, fast_id);
        assert!(result.winner().unwrap().uses_period_rates);
    }

    #[test]
    fn test_plan_deadlines_inclusive_payment_vs_exclusive_rates_expiry() {
        let deadlines = PlanDeadlines::new(Some(1_000_000), Some(1_000_000));
        // At exact payment_deadline_ms, an eta_s = 0 route paying requested asset still fits.
        assert!(!deadlines.expired_at(1_000_000, false));
        assert!(deadlines.expired_at(1_000_001, false));
        // At exact rates_expire_at_ms, Period rates are already unusable (now_ms < exp required).
        assert!(deadlines.expired_at(1_000_000, true));
        assert!(!deadlines.expired_at(999_999, true));

        // End-to-end check: eta_s = 0 at now_ms == payment_deadline_ms passes plan().
        let requested = btc("0.0005");
        let rid = "direct:ln:::app1:btc-lightning-bolt11/aa";
        let c = cand(
            rid,
            Group::Direct,
            vec![btc("0.0005")],
            Some(0),
            Atomicity::Direct,
            false,
        );
        let mut quotes = HashMap::new();
        quotes.insert(
            rid.into(),
            Some(QuotedRoute::new(c.clone(), requested.clone())),
        );
        let quoter = MapQuoter::new(quotes);
        let table = IdentifierTable::current();
        let policy = PlanPolicy::default();

        let result = plan(
            PlanRequest {
                mode: Mode::Cheapest,
                network: "bitcoin",
                requested: &requested,
                conversion_rates: None,
                reference_rates: &[],
                deadlines: PlanDeadlines::new(Some(1_000_000), None),
                excluded_routes: &[],
                identifier_table: &table,
                policy: &policy,
                indicative: vec![IndicativeRoute::new(c, id("btc-lightning-bolt11"), false)],
            },
            &quoter,
            &|| 1_000_000,
        )
        .unwrap();
        assert_eq!(result.routes.len(), 1);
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
                network: "bitcoin",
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
            fn quote(
                &self,
                route: &IndicativeRoute,
                now_ms: u64,
                timeout_s: u64,
            ) -> Option<QuotedRoute> {
                let q = self.inner.quote(route, now_ms, timeout_s);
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
                network: "bitcoin",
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
        remaining_eta: Option<Option<u64>>,
        calls: Vec<&'static str>,
    }

    impl MockExecutor {
        fn new(commit: ProviderCommitOutcome, funding: FundingOutcome) -> Self {
            Self {
                commit,
                funding,
                remaining_eta: None,
                calls: Vec::new(),
            }
        }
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

        fn remaining_eta_s(&self, _attempt_id: AttemptId, route: &PlannedRoute) -> Option<u64> {
            self.remaining_eta.unwrap_or(route.candidate.eta_s)
        }

        fn cancel_commit(
            &mut self,
            _attempt_id: AttemptId,
            _route: &PlannedRoute,
        ) -> Result<(), Self::Error> {
            self.calls.push("cancel_commit");
            Ok(())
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
                "swap:ln:p1:o1:app1:btc-bitcoin-p2tr/deadbeef1234",
                group,
                vec![btc("0.00101")],
                eta_s,
                if group == Group::Direct {
                    Atomicity::Direct
                } else {
                    Atomicity::Hash
                },
                false,
            ),
            destination_id: id("btc-bitcoin-p2tr"),
            delivered: btc("0.001"),
            valid_until_unix,
            orphan_after_s: Some(86_400),
            uses_period_rates: false,
            requires_expiry: group == Group::Routed,
        }
    }

    #[test]
    fn test_execute_outcome_debug_redacts_route_id_digest() {
        let refused = ExecuteOutcome::CommitRefused {
            attempt_id: AttemptId::from_bytes([7; 16]),
            route_id: "swap:ln:p1:o1:app1:btc-bitcoin-p2tr/secret_digest_123".into(),
            reason: "busy".into(),
        };
        let pending = ExecuteOutcome::CommitPending {
            attempt_id: AttemptId::from_bytes([7; 16]),
            route_id: "swap:ln:p1:o1:app1:btc-bitcoin-p2tr/secret_digest_456".into(),
        };
        let refused_dbg = format!("{refused:?}");
        let pending_dbg = format!("{pending:?}");
        assert!(!refused_dbg.contains("secret_digest_123"));
        assert!(refused_dbg.contains("btc-bitcoin-p2tr/..."));
        assert!(!pending_dbg.contains("secret_digest_456"));
        assert!(pending_dbg.contains("btc-bitcoin-p2tr/..."));
    }

    #[test]
    fn test_execute_enforces_step_0_deadline_and_required_expiry() {
        let route = planned_route(Group::Routed, Some(600), Some(2_000));
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Proceed,
            FundingOutcome::Paid { proof_msg_id: None },
        );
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

        // An RFQ route missing valid_until_unix is also rejected at Step 0.
        let mut no_expiry = planned_route(Group::Routed, Some(60), None);
        no_expiry.requires_expiry = true;
        let out_missing = execute(
            &no_expiry,
            PlanDeadlines::default(),
            5,
            &|| 1_000_000,
            &mut exec,
        )
        .unwrap();
        assert_eq!(out_missing, ExecuteOutcome::DeadlineMissed);
        assert!(exec.calls.is_empty());
    }

    #[test]
    fn test_execute_routed_happy_path_runs_attempt_commit_fund_in_order() {
        let route = planned_route(Group::Routed, Some(600), Some(2_000));
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Proceed,
            FundingOutcome::Paid {
                proof_msg_id: Some("proof-1".into()),
            },
        );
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
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Refused("liquidity_unavailable".into()),
            FundingOutcome::Paid { proof_msg_id: None },
        );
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
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Pending,
            FundingOutcome::Paid { proof_msg_id: None },
        );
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
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Refused("should not run".into()),
            FundingOutcome::Paid { proof_msg_id: None },
        );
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
    fn test_execute_routed_aborts_and_cancels_commit_when_deadline_missed_after_commit() {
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
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Proceed,
            FundingOutcome::Paid { proof_msg_id: None },
        );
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
            vec![
                "write_attempt",
                "commit_provider",
                "cancel_commit",
                "fail_attempt"
            ]
        );
    }

    #[test]
    fn test_execute_step_3_uses_remaining_eta_override_when_provided() {
        // Whole ETA is 600 s (fits 1_620 s at t = 1_000 s); 30 s elapse, but provider commit
        // reports tighter remaining_eta_s = 580 s (1_030 + 580 = 1_610 <= 1_620) -> funds!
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
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Proceed,
            FundingOutcome::Paid { proof_msg_id: None },
        );
        exec.remaining_eta = Some(Some(580));
        let out = execute(
            &route,
            PlanDeadlines::new(Some(1_620_000), None),
            5,
            &now,
            &mut exec,
        )
        .unwrap();
        assert!(matches!(out, ExecuteOutcome::Paid { .. }));
        assert_eq!(exec.calls, vec!["write_attempt", "commit_provider", "fund"]);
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
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Proceed,
            FundingOutcome::Paid { proof_msg_id: None },
        );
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
        // Direct route does NOT call cancel_commit.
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
        let mut exec = MockExecutor::new(
            ProviderCommitOutcome::Proceed,
            FundingOutcome::Paid { proof_msg_id: None },
        );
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
            vec![
                "write_attempt",
                "commit_provider",
                "cancel_commit",
                "fail_attempt"
            ]
        );
    }
}
