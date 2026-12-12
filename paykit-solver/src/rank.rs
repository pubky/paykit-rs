//! Ranking in the preference modes (`specs/solver/solver-modes.md`).

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;

use paykit_lib::amount::SCALE;
use paykit_lib::{PaymentAmount, Rate};
use thiserror::Error;

use crate::math::mul_div;

/// The user's preference mode (solver-modes Section 4). The default is [`Mode::Cheapest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Lowest cost first (Section 4.1).
    #[default]
    Cheapest,
    /// Fastest first, within a premium over the cheapest (Section 4.2).
    Fastest,
    /// Least exposure first, asking one provider at a time (Section 4.3).
    MostPrivate,
}

/// A route's atomicity class, strongest first (capabilities-and-routing Gate 3). A smaller
/// value is stronger: `Atomicity::Direct < Atomicity::Hash`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Atomicity {
    /// `direct`
    Direct,
    /// `point`
    Point,
    /// `hash`
    Hash,
    /// `escrow`
    Escrow,
    /// `attested`
    Attested,
    /// `operator`
    Operator,
    /// `credit_bounded`
    CreditBounded,
    /// `provider_trusted`
    ProviderTrusted,
    /// `fiat_attested`
    FiatAttested,
}

impl Atomicity {
    /// The class of its Gate 3 spelling; `None` for an unknown class, which Gate 3 rejects.
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "direct" => Self::Direct,
            "point" => Self::Point,
            "hash" => Self::Hash,
            "escrow" => Self::Escrow,
            "attested" => Self::Attested,
            "operator" => Self::Operator,
            "credit_bounded" => Self::CreditBounded,
            "provider_trusted" => Self::ProviderTrusted,
            "fiat_attested" => Self::FiatAttested,
            _ => return None,
        })
    }

    /// Its Gate 3 spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Point => "point",
            Self::Hash => "hash",
            Self::Escrow => "escrow",
            Self::Attested => "attested",
            Self::Operator => "operator",
            Self::CreditBounded => "credit_bounded",
            Self::ProviderTrusted => "provider_trusted",
            Self::FiatAttested => "fiat_attested",
        }
    }
}

/// Whether a candidate pays from the wallet's own balance (solver-modes Section 3). Both groups
/// rank together by the mode's keys, unless [`Policy::direct_first`] is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    /// A balance the wallet holds pays the Payee's endpoint over that endpoint's own rail.
    Direct,
    /// Anything else: a provider or a service leg is in between.
    Routed,
}

/// An expected time, in the buckets modes compare (solver-modes Section 2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EtaBucket {
    /// At most 30 s.
    Instant,
    /// 31 s to 15 min.
    Minutes,
    /// 15 min to 2 h.
    Hour,
    /// Above 2 h, or unknown.
    Slow,
}

impl EtaBucket {
    /// The bucket of an expected time in seconds; `None` (unknown) is [`EtaBucket::Slow`].
    pub fn of(eta_s: Option<u64>) -> Self {
        match eta_s {
            Some(0..=30) => Self::Instant,
            Some(31..=900) => Self::Minutes,
            Some(901..=7_200) => Self::Hour,
            _ => Self::Slow,
        }
    }
}

/// A route the wallet can pay by, with the facts the modes compare (solver-modes Section 2).
/// The adapter that found the route supplies them. Its `Debug` leaves out the destination's
/// digest in `route_id`, which identifies an address anyone can hash.
#[derive(Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Unique within one plan and known before quoting; build it with [`route_id`]. The final
    /// tie-break.
    pub route_id: String,
    /// Direct or routed.
    pub group: Group,
    /// What the wallet must have available for this route, one amount per asset spent, gross:
    /// the delivered amount plus every fee and reserve the wallet commits, with nothing
    /// subtracted for what may come back. Empty when it has no price yet, such as a provider
    /// without indicative pricing before it is quoted.
    pub spend: Vec<PaymentAmount>,
    /// Expected seconds from the start of `execute`, once the user confirms, to the Payee's
    /// settlement evidence, the provider commit included; `None` when unknown.
    pub eta_s: Option<u64>,
    /// The route's class: its weakest leg's.
    pub atomicity: Atomicity,
    /// What the adapter says: whether someone other than the payer and Payee can hold the funds
    /// mid-route with no exit the payer can take alone. [`Candidate::is_custodial`] applies the
    /// solver's bounds to it.
    pub custodial: bool,
    /// Whether a third party on the route is neither one of the payer's Contacts nor a service
    /// the wallet holds a balance with.
    pub new_party: bool,
    /// On-chain transactions the route publishes that spend the payer's coins or pay the
    /// Payee's endpoint.
    pub onchain_txs: u32,
    /// `false` when the Payee gave the endpoint for one payment: a Private Payment List entry
    /// with `single_use: true`, a one-time Payment Request's endpoint, or a recurring Request's
    /// per-period endpoint (`per_period_endpoints: true`). `true` otherwise, including a reusable
    /// Private Payment List entry and a recurring Request's `payment_endpoints` without
    /// `per_period_endpoints`, which serve every period (solver-modes Section 2).
    pub reusable_endpoint: bool,
    /// The named trust assumptions of the route's legs beyond their atomicity class, as the
    /// provider's offer or the adapter names them; empty when none. Each must be in
    /// [`TrustPolicy::allowed_trust`] (solver-modes Section 3.1).
    pub trust_labels: Vec<String>,
    /// The external networks a provider uses inside a leg, such as a bridge or an intent
    /// network; empty when none. Each must be in [`TrustPolicy::allowed_via`].
    pub via: Vec<String>,
}

/// A `route_id` without the digest after the `/` in its destination, its last segment, so a log
/// never carries a hash that identifies the address paid.
pub(crate) fn logged_route_id(route_id: &str) -> String {
    let start = route_id.rfind(':').map_or(0, |colon| colon + 1);
    match route_id[start..].find('/') {
        Some(slash) => format!("{}/...", &route_id[..start + slash]),
        None => route_id.to_owned(),
    }
}

/// Prints a `route_id` as [`logged_route_id`] gives it.
pub(crate) struct LoggedRouteId<'a>(pub(crate) &'a str);

impl fmt::Debug for LoggedRouteId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", logged_route_id(self.0))
    }
}

impl fmt::Debug for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Candidate")
            .field("route_id", &LoggedRouteId(&self.route_id))
            .field("group", &self.group)
            .field("spend", &self.spend)
            .field("eta_s", &self.eta_s)
            .field("atomicity", &self.atomicity)
            .field("custodial", &self.custodial)
            .field("new_party", &self.new_party)
            .field("onchain_txs", &self.onchain_txs)
            .field("reusable_endpoint", &self.reusable_endpoint)
            .field("trust_labels", &self.trust_labels)
            .field("via", &self.via)
            .finish()
    }
}

impl Candidate {
    /// Whether the route is custodial (solver-modes Section 2): a `hash` or stronger route never
    /// is, a `provider_trusted` or `fiat_attested` one always is, whatever the adapter says;
    /// anything between is as the adapter says (an Arkade offboard is `operator` but has a
    /// unilateral exit).
    pub fn is_custodial(&self) -> bool {
        match self.atomicity {
            a if a <= Atomicity::Hash => false,
            Atomicity::ProviderTrusted | Atomicity::FiatAttested => true,
            _ => self.custodial,
        }
    }
}

/// A `route_id` from its parts (solver-modes Section 2):
/// `<adapter>:<source>:<provider>:<offer>:<payee app>:<destination>`, each part with `%` and `:`
/// percent-encoded in uppercase hex. Leave `provider` and `offer` empty where they don't apply.
pub fn route_id(
    adapter: &str,
    source: &str,
    provider: &str,
    offer: &str,
    payee_app: &str,
    destination: &str,
) -> String {
    [adapter, source, provider, offer, payee_app, destination]
        .map(|part| part.replace('%', "%25").replace(':', "%3A"))
        .join(":")
}

/// Whether a route fits the plan's deadline (solver-modes Section 3 item 3): always without a
/// deadline; with one, only when `eta_s` is known and `now_ms + eta_s * 1000` does not pass it.
/// `now_ms` is the later of the device clock and the highest service time the wallet verified.
pub fn fits_deadline(now_ms: u64, eta_s: Option<u64>, deadline_ms: Option<u64>) -> bool {
    let Some(deadline_ms) = deadline_ms else {
        return true;
    };
    eta_s
        .and_then(|eta_s| eta_s.checked_mul(1_000))
        .and_then(|eta_ms| now_ms.checked_add(eta_ms))
        .is_some_and(|settled| settled <= deadline_ms)
}

/// The thresholds of solver-modes Section 5.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// How much more than the cheapest route `fastest` may cost, in basis points of the
    /// requested amount, or of the cheapest spend when every candidate spends one other asset
    /// (solver-modes Section 4.2).
    pub mode_premium_bps: u16,
    /// The most RFQs one plan sends to providers that are not new parties, and separately to
    /// new parties, in every mode.
    pub fanout_budget: usize,
    /// Rank every direct candidate before every routed one, and end discovery on any direct
    /// candidate that passes Stage B, in every mode (solver-modes Section 3 item 5). Off by
    /// default: direct and routed candidates compare by the mode's keys.
    pub direct_first: bool,
    /// How long `plan` waits for one RFQ's answer, in seconds; a provider silent that long has
    /// refused (solver-modes Section 4.4). The host's quote adapter enforces it.
    pub rfq_timeout_s: u64,
    /// How long the `most_private` walk keeps sending RFQs after its first, in seconds
    /// (solver-modes Section 4.3 item 6).
    pub private_wait_s: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode_premium_bps: 100,
            fanout_budget: 3,
            direct_first: false,
            rfq_timeout_s: 10,
            private_wait_s: 30,
        }
    }
}

impl Policy {
    /// How many providers `mode` asks for a quote at once (solver-modes Section 4.4): up to
    /// `fanout_budget` of each kind, those that are new parties and those that are not, in
    /// parallel, or one at a time in `most_private`.
    pub fn concurrency(&self, mode: Mode) -> usize {
        match mode {
            Mode::MostPrivate => self.fanout_budget.min(1),
            Mode::Cheapest | Mode::Fastest => self.fanout_budget.saturating_mul(2),
        }
    }
}

/// A stronger atomicity floor above an amount (solver-modes Section 3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtomicityFloor {
    /// The threshold: the floor applies to a requested amount in its asset above it.
    pub above: PaymentAmount,
    /// The weakest class a route may have there.
    pub atomicity_min: Atomicity,
}

/// The atomicity and label checks of Gate 3 (capabilities-and-routing Section 3.2,
/// solver-modes Section 3.1), run on indicative facts before quoting and again on the binding
/// quote. Labels fail closed: one not listed here makes the candidate ineligible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustPolicy {
    /// The weakest class a route may have. The default, `provider_trusted`, leaves out
    /// `fiat_attested`, whose evidence is a provider's postback and can be reversed.
    pub atomicity_min: Atomicity,
    /// Stronger floors above amount thresholds, set per asset its Requests come in. When none is
    /// in the requested amount's asset, the strongest of their classes applies.
    pub atomicity_floors: Vec<AtomicityFloor>,
    /// The `trust` labels the wallet accepts.
    pub allowed_trust: Vec<String>,
    /// The `via` labels the wallet accepts.
    pub allowed_via: Vec<String>,
}

impl Default for TrustPolicy {
    fn default() -> Self {
        Self {
            atomicity_min: Atomicity::ProviderTrusted,
            atomicity_floors: vec![],
            allowed_trust: vec![],
            allowed_via: vec![],
        }
    }
}

impl TrustPolicy {
    /// Whether `candidate` may pay `requested`: its atomicity is `direct` exactly when it is
    /// direct, so a routed leg can't claim the strongest class (solver-modes Section 3.1), meets
    /// `atomicity_min` and every floor that applies, and each of its `trust` and `via` labels is
    /// listed.
    pub fn admits(&self, candidate: &Candidate, requested: &PaymentAmount) -> bool {
        if (candidate.group == Group::Direct) != (candidate.atomicity == Atomicity::Direct) {
            return false;
        }
        let floors = &self.atomicity_floors;
        let own_asset = floors.iter().any(|f| f.above.asset == requested.asset);
        let floors = floors.iter().all(|floor| {
            let applies = if own_asset {
                floor.above.asset == requested.asset
                    && requested.value.scaled() > floor.above.value.scaled()
            } else {
                // Which side of a threshold in another asset the payment is can't be told.
                true
            };
            !applies || candidate.atomicity <= floor.atomicity_min
        });
        candidate.atomicity <= self.atomicity_min
            && floors
            && candidate
                .trust_labels
                .iter()
                .all(|label| self.allowed_trust.contains(label))
            && candidate
                .via
                .iter()
                .all(|label| self.allowed_via.contains(label))
    }
}

/// Whether `first` ends discovery in `mode`, so `plan` sends no RFQ (solver-modes Section 3 item
/// 2). Ask it of the first candidate as [`rank`] orders the direct and locally quoted ones that
/// passed Stage B, before any RFQ, with the `requested` amount and reference `rates` passed to
/// [`rank`]. Only a direct candidate ends it: always with [`Policy::direct_first`]; in `fastest`
/// when its bucket is `instant` and its `spend` converts to the requested asset with `rates`, so a
/// quote can't leave it unpriced; in `most_private` when its privacy facts are all `false` or
/// zero; and never in `cheapest` on its own, since a routed route may cost less. A locally quoted
/// routed candidate never ends it, since a cheaper quoted route could put it outside the premium.
pub fn ends_discovery(
    mode: Mode,
    requested: &PaymentAmount,
    rates: &[Rate],
    policy: &Policy,
    first: &Candidate,
) -> bool {
    let direct = first.group == Group::Direct && first.atomicity == Atomicity::Direct;
    if !direct {
        return false;
    }
    if policy.direct_first {
        return true;
    }
    match mode {
        Mode::Cheapest => false,
        Mode::Fastest => {
            EtaBucket::of(first.eta_s) == EtaBucket::Instant
                && comparable_spend(&first.spend, requested, rates).is_some()
        }
        Mode::MostPrivate => {
            !first.is_custodial()
                && !first.new_party
                && first.onchain_txs == 0
                && !first.reusable_endpoint
        }
    }
}

/// Why candidates can't be ranked.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum SolverError {
    /// Two candidates share a `route_id`, so the final tie-break would not decide. It holds the
    /// `route_id` without the digest in its destination.
    #[error("two candidates share the route_id {0}")]
    DuplicateRouteId(String),
    /// The amount to pay is zero.
    #[error("the amount must be positive")]
    ZeroAmount,
    /// A `btc` amount was given to the token adapter; the Bitcoin adapter routes it.
    #[error("a btc amount is routed by the bitcoin adapter")]
    BitcoinAmount,
}

/// A candidate with what its ranking needs, computed once.
struct Keyed {
    candidate: Candidate,
    /// The spend in the comparison asset (solver-modes Section 2.1), scaled by 10^18; `None` when
    /// unpriced.
    spend: Option<u128>,
    bucket: EtaBucket,
    /// Within `fastest`'s premium.
    within: bool,
}

impl Keyed {
    fn cost(&self) -> (bool, u128) {
        (self.spend.is_none(), self.spend.unwrap_or(0))
    }

    fn privacy(&self) -> (bool, bool, u32, bool) {
        let c = &self.candidate;
        (
            c.is_custodial(),
            c.new_party,
            c.onchain_txs,
            c.reusable_endpoint,
        )
    }

    fn eta(&self) -> (bool, u64) {
        let eta = self.candidate.eta_s;
        (eta.is_none(), eta.unwrap_or(0))
    }

    fn atomicity(&self) -> Atomicity {
        self.candidate.atomicity
    }

    fn route_id(&self) -> &[u8] {
        self.candidate.route_id.as_bytes()
    }
}

/// The candidate's spend in the requested asset, scaled by 10^18 (solver-modes Section 2.1):
/// each part as is in the requested asset, else divided by the reference rate for its asset,
/// rounded up, then summed; `None` when it has no parts, no rate converts a part, or the sum
/// overflows. Only asset-wide rates convert: a rail-qualified one (`btc-lightning`) is ignored,
/// even when a part's asset is spelled the same.
pub(crate) fn comparable_spend(
    spend: &[PaymentAmount],
    requested: &PaymentAmount,
    rates: &[Rate],
) -> Option<u128> {
    if spend.is_empty() {
        return None;
    }
    spend.iter().try_fold(0u128, |total, part| {
        let value = if part.asset == requested.asset {
            part.value.scaled()
        } else {
            let rate = rates
                .iter()
                .find(|r| !r.asset().as_str().contains('-') && *r.asset() == part.asset)?;
            mul_div(part.value.scaled(), SCALE, rate.value().scaled(), true)?
        };
        total.checked_add(value)
    })
}

/// The one asset every priced candidate spends, when there is one (solver-modes Section 2.1): each
/// candidate with a spend has exactly one part, all in the same asset. Spends then compare in it
/// with no rate, whatever the requested asset.
fn one_spend_asset<'a>(
    candidates: impl Iterator<Item = &'a Candidate>,
) -> Option<&'a paykit_lib::Asset> {
    let mut common = None;
    for candidate in candidates.filter(|c| !c.spend.is_empty()) {
        let [part] = candidate.spend.as_slice() else {
            return None;
        };
        match common {
            None => common = Some(&part.asset),
            Some(asset) if *asset == part.asset => {}
            Some(_) => return None,
        }
    }
    common
}

fn cheapest_order(a: &Keyed, b: &Keyed) -> Ordering {
    a.cost()
        .cmp(&b.cost())
        .then(a.atomicity().cmp(&b.atomicity()))
        .then(a.bucket.cmp(&b.bucket))
        .then(a.privacy().cmp(&b.privacy()))
        .then(a.route_id().cmp(b.route_id()))
}

fn fastest_order(a: &Keyed, b: &Keyed) -> Ordering {
    match (a.within, b.within) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => cheapest_order(a, b),
        (true, true) => a
            .bucket
            .cmp(&b.bucket)
            .then(a.cost().cmp(&b.cost()))
            .then(a.atomicity().cmp(&b.atomicity()))
            .then(a.eta().cmp(&b.eta()))
            .then(a.route_id().cmp(b.route_id())),
    }
}

fn most_private_order(a: &Keyed, b: &Keyed) -> Ordering {
    a.privacy()
        .cmp(&b.privacy())
        .then(a.atomicity().cmp(&b.atomicity()))
        .then(a.cost().cmp(&b.cost()))
        .then(a.bucket.cmp(&b.bucket))
        .then(a.route_id().cmp(b.route_id()))
}

/// Order `candidates` for paying `requested` in `mode` (solver-modes Sections 3 and 4): direct and
/// routed candidates together in the mode's order, a direct one winning where the keys before
/// atomicity tie; with [`Policy::direct_first`], every direct candidate before every routed one,
/// each group in the mode's order.
///
/// When every candidate with a spend spends one and the same asset, spends compare in it with no
/// rate (solver-modes Section 2.1). Otherwise `rates` convert them: the plan's reference rates,
/// the host's current rates for the assets it can spend, each in units of that asset per unit of
/// the requested asset (Paykit wire 4.4). They only compare spends in other assets, never the
/// Request's own rates; the first asset-wide rate for an asset is used, and a rail-qualified rate
/// (`btc-lightning`) is ignored.
///
/// Rank the candidates that passed the gates to choose a route; rank indicative candidates to
/// choose whom to ask for a quote ([`Policy::concurrency`]). Ranking admits nothing: the gates
/// stay the caller's.
///
/// # Errors
///
/// [`SolverError::DuplicateRouteId`] when two candidates share a `route_id`.
pub fn rank(
    mode: Mode,
    requested: &PaymentAmount,
    rates: &[Rate],
    policy: &Policy,
    candidates: Vec<Candidate>,
) -> Result<Vec<Candidate>, SolverError> {
    let mut seen = HashSet::new();
    for candidate in &candidates {
        if !seen.insert(candidate.route_id.as_str()) {
            return Err(SolverError::DuplicateRouteId(logged_route_id(
                &candidate.route_id,
            )));
        }
    }
    // Whether the candidates a mode compares with those of `group` (all of them, or that group
    // alone with `direct_first`) spend one asset other than the requested one. Their spends then
    // compare in it, and the premium is a share of the cheapest, as no rate relates it to the
    // requested amount (solver-modes Sections 2.1 and 4.2).
    let other_asset_in = |group: Group| {
        let compared = candidates
            .iter()
            .filter(|c| !policy.direct_first || c.group == group);
        one_spend_asset(compared).is_some_and(|asset| *asset != requested.asset)
    };
    let other_direct = other_asset_in(Group::Direct);
    let other_routed = other_asset_in(Group::Routed);
    let other_asset = |group: Group| match group {
        Group::Direct => other_direct,
        Group::Routed => other_routed,
    };
    let mut keyed: Vec<Keyed> = candidates
        .into_iter()
        .map(|candidate| Keyed {
            spend: if other_asset(candidate.group) {
                candidate.spend.first().map(|part| part.value.scaled())
            } else {
                comparable_spend(&candidate.spend, requested, rates)
            },
            bucket: EtaBucket::of(candidate.eta_s),
            within: false,
            candidate,
        })
        .collect();
    // The candidates a mode compares: all of them, or each group apart with `direct_first`.
    let compared = |k: &Keyed, group: Group| !policy.direct_first || k.candidate.group == group;
    if mode == Mode::Fastest {
        let groups: &[Group] = if policy.direct_first {
            &[Group::Direct, Group::Routed]
        } else {
            &[Group::Direct]
        };
        for &group in groups {
            let cheapest = keyed
                .iter()
                .filter(|k| compared(k, group))
                .filter_map(|k| k.spend)
                .min();
            // Rounded down, so the extra spend stays within the stated bound; an overflow means
            // no candidate can exceed it.
            let premium = |base: u128| {
                mul_div(base, u128::from(policy.mode_premium_bps), 10_000, false)
                    .unwrap_or(u128::MAX)
            };
            // With nothing priced there is no cost to bound: every candidate is within.
            let ceiling = cheapest.map(|cheapest| {
                let base = if other_asset(group) {
                    cheapest
                } else {
                    requested.value.scaled()
                };
                cheapest.saturating_add(premium(base))
            });
            for k in keyed.iter_mut().filter(|k| compared(k, group)) {
                k.within = match ceiling {
                    Some(ceiling) => k.spend.is_some_and(|d| d <= ceiling),
                    None => true,
                };
            }
        }
    }
    let order = match mode {
        Mode::Cheapest => cheapest_order,
        Mode::Fastest => fastest_order,
        Mode::MostPrivate => most_private_order,
    };
    keyed.sort_by(|a, b| {
        let group = if policy.direct_first {
            a.candidate.group.cmp(&b.candidate.group)
        } else {
            Ordering::Equal
        };
        group.then_with(|| order(a, b))
    });
    Ok(keyed.into_iter().map(|k| k.candidate).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use paykit_lib::{Asset, Decimal};
    use proptest::prelude::*;

    /// `sats` as a `btc` amount.
    fn btc(sats: u64) -> PaymentAmount {
        amount(
            &format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000),
            "btc",
        )
    }

    fn amount(value: &str, asset: &str) -> PaymentAmount {
        PaymentAmount {
            value: Decimal::new(value).unwrap(),
            asset: Asset::new(asset).unwrap(),
        }
    }

    const REQUESTED: u64 = 50_000;

    fn routed(id: &str, cost: u64, eta_s: u64, atomicity: Atomicity, new_party: bool) -> Candidate {
        Candidate {
            route_id: id.into(),
            group: Group::Routed,
            spend: vec![btc(REQUESTED + cost)],
            eta_s: Some(eta_s),
            atomicity,
            custodial: atomicity > Atomicity::Hash,
            new_party,
            onchain_txs: 1,
            reusable_endpoint: true,
            trust_labels: vec![],
            via: vec![],
        }
    }

    fn ids(ranked: &[Candidate]) -> Vec<&str> {
        ranked.iter().map(|c| c.route_id.as_str()).collect()
    }

    fn ends(mode: Mode, policy: &Policy, first: &Candidate) -> bool {
        ends_discovery(mode, &btc(REQUESTED), &[], policy, first)
    }

    fn ranked(mode: Mode, policy: Policy, candidates: Vec<Candidate>) -> Vec<String> {
        rank(mode, &btc(REQUESTED), &[], &policy, candidates)
            .unwrap()
            .iter()
            .map(|c| c.route_id.clone())
            .collect()
    }

    /// solver-modes Section 7.2.
    fn example_7_2() -> Vec<Candidate> {
        vec![
            routed("r1", 900, 1_200, Atomicity::Operator, false),
            routed("r2", 700, 2_400, Atomicity::Hash, false),
            routed("r3", 650, 2_400, Atomicity::Hash, true),
            routed("r4", 1_000, 60, Atomicity::ProviderTrusted, true),
        ]
    }

    #[test]
    fn test_concurrency_stays_within_the_fanout_budget() {
        let policy = Policy::default();
        assert_eq!((policy.rfq_timeout_s, policy.private_wait_s), (10, 30));
        // Three RFQs to known providers and three to new parties, at once.
        assert_eq!(policy.concurrency(Mode::Cheapest), 6);
        assert_eq!(policy.concurrency(Mode::Fastest), 6);
        assert_eq!(policy.concurrency(Mode::MostPrivate), 1);
        let huge = Policy {
            fanout_budget: usize::MAX,
            ..policy
        };
        assert_eq!(huge.concurrency(Mode::Cheapest), usize::MAX);
        let none = Policy {
            fanout_budget: 0,
            ..policy
        };
        for mode in [Mode::Cheapest, Mode::Fastest, Mode::MostPrivate] {
            assert_eq!(none.concurrency(mode), 0, "{mode:?}");
        }
    }

    fn direct(id: &str, cost: u64, eta_s: u64, onchain_txs: u32, reusable: bool) -> Candidate {
        Candidate {
            route_id: id.into(),
            group: Group::Direct,
            spend: vec![btc(REQUESTED + cost)],
            eta_s: Some(eta_s),
            atomicity: Atomicity::Direct,
            custodial: false,
            new_party: false,
            onchain_txs,
            reusable_endpoint: reusable,
            trust_labels: vec![],
            via: vec![],
        }
    }

    const DIRECT_FIRST: Policy = Policy {
        mode_premium_bps: 100,
        fanout_budget: 3,
        direct_first: true,
        rfq_timeout_s: 10,
        private_wait_s: 30,
    };

    #[test]
    fn test_rank_direct_competes_with_a_cheaper_swap() {
        // solver-modes Section 7.1.
        let onchain = direct("onchain", 1_400, 600, 1, true);
        let swap = routed("swap", 1_100, 1_800, Atomicity::Hash, true);
        let both = vec![swap.clone(), onchain.clone()];
        let policy = Policy::default();
        assert_eq!(
            ranked(Mode::Cheapest, policy, both.clone()),
            ["swap", "onchain"]
        );
        assert_eq!(
            ranked(Mode::Fastest, policy, both.clone()),
            ["onchain", "swap"]
        );
        assert_eq!(
            ranked(Mode::MostPrivate, policy, both.clone()),
            ["onchain", "swap"]
        );
        for mode in [Mode::Cheapest, Mode::Fastest, Mode::MostPrivate] {
            assert!(!ends(mode, &policy, &onchain), "{mode:?}");
            assert!(ends(mode, &DIRECT_FIRST, &onchain), "{mode:?}");
            assert!(!ends(mode, &DIRECT_FIRST, &swap), "{mode:?}");
            assert_eq!(
                ranked(mode, DIRECT_FIRST, both.clone()),
                ["onchain", "swap"],
                "{mode:?}"
            );
        }
    }

    #[test]
    fn test_rank_cheapest_compares_direct_and_routed_on_cost() {
        // solver-modes Section 7.4: a fee spike on chain against a hash swap.
        let spike = direct("a-onchain", 15_000, 600, 1, true);
        let swap = routed("b-swap", 700, 1_800, Atomicity::Hash, false);
        let policy = Policy::default();
        assert_eq!(
            ranked(Mode::Cheapest, policy, vec![spike, swap.clone()]),
            ["b-swap", "a-onchain"]
        );
        // At equal cost the direct route wins on atomicity, whatever its route ID.
        let tie = direct("z-onchain", 700, 600, 1, true);
        assert_eq!(
            ranked(Mode::Cheapest, policy, vec![swap, tie.clone()]),
            ["z-onchain", "b-swap"]
        );
        assert!(!ends(Mode::Cheapest, &policy, &tie));
    }

    #[test]
    fn test_rank_fastest_takes_an_instant_route_over_a_slow_direct_one() {
        // solver-modes Section 7.4: the premium bound is 51,000 sats.
        let slow = direct("a-onchain", 500, 1_800, 1, true);
        let quick = routed("b-routed", 700, 5, Atomicity::Hash, false);
        let policy = Policy::default();
        assert_eq!(
            ranked(Mode::Fastest, policy, vec![slow.clone(), quick.clone()]),
            ["b-routed", "a-onchain"]
        );
        assert!(!ends(Mode::Fastest, &policy, &slow));
        // Past the premium the direct route wins on cost.
        let dear = routed("b-routed", 1_001, 5, Atomicity::Hash, false);
        assert_eq!(
            ranked(Mode::Fastest, policy, vec![slow, dear]),
            ["a-onchain", "b-routed"]
        );
        // An instant direct route ends discovery.
        assert!(ends(Mode::Fastest, &policy, &direct("ln", 500, 5, 0, true)));
        // A locally quoted instant route doesn't: a cheaper quoted one could put it outside the
        // premium.
        assert!(!ends(Mode::Fastest, &policy, &quick));
        // Nor does a direct one with no price.
        let mut unpriced = direct("ln", 500, 5, 0, true);
        unpriced.spend = vec![];
        assert!(!ends(Mode::Fastest, &policy, &unpriced));
    }

    #[test]
    fn test_ends_discovery_fastest_needs_a_spend_priced_in_the_requested_asset() {
        // A usdt Request paid from btc and eth, direct and instant.
        let requested = amount("20", "usdt");
        let mut from_btc = direct("a-btc", 0, 5, 0, false);
        from_btc.spend = vec![amount("0.0002", "btc")];
        let mut from_eth = direct("b-eth", 0, 600, 0, false);
        from_eth.spend = vec![amount("0.005", "eth")];
        let policy = Policy::default();
        // With no rates both are unpriced; the btc route ranks first and keeps discovery open,
        // alone or beside the eth one, since a quote in usdt would rank before it.
        let ranked = rank(
            Mode::Fastest,
            &requested,
            &[],
            &policy,
            vec![from_btc.clone(), from_eth],
        )
        .unwrap();
        assert_eq!(ranked[0].route_id, "a-btc");
        assert!(!ends_discovery(
            Mode::Fastest,
            &requested,
            &[],
            &policy,
            &ranked[0]
        ));
        // A btc rate prices it, and it ends discovery.
        let btc_rate = Rate::new(Asset::new("btc").unwrap(), Decimal::new("0.00001").unwrap());
        let rates = [btc_rate.unwrap()];
        assert!(ends_discovery(
            Mode::Fastest,
            &requested,
            &rates,
            &policy,
            &from_btc
        ));
        // A usdt spend with eth gas ends it once eth has a rate, and not before.
        let mut with_gas = direct("c-usdt", 0, 5, 0, false);
        with_gas.spend = vec![amount("20", "usdt"), amount("0.0001", "eth")];
        assert!(!ends_discovery(
            Mode::Fastest,
            &requested,
            &rates,
            &policy,
            &with_gas
        ));
        let eth_rate = Rate::new(Asset::new("eth").unwrap(), Decimal::new("0.0003").unwrap());
        assert!(ends_discovery(
            Mode::Fastest,
            &requested,
            &[eth_rate.unwrap()],
            &policy,
            &with_gas
        ));
    }

    #[test]
    fn test_rank_most_private_takes_a_single_use_route_over_a_public_direct_one() {
        // solver-modes Section 7.4.
        let public = direct("a-onchain", 500, 600, 1, true);
        let mut contact = routed("b-contact", 900, 60, Atomicity::Hash, false);
        contact.onchain_txs = 0;
        contact.reusable_endpoint = false;
        let policy = Policy::default();
        assert_eq!(
            ranked(
                Mode::MostPrivate,
                policy,
                vec![public.clone(), contact.clone()]
            ),
            ["b-contact", "a-onchain"]
        );
        // A routed route with no privacy fact still lets the walk ask others: only a direct one
        // ends discovery here.
        assert!(!ends(Mode::MostPrivate, &policy, &contact));
        assert!(!ends(Mode::MostPrivate, &policy, &public));
        let single_use = direct("ln", 500, 5, 0, false);
        assert!(ends(Mode::MostPrivate, &policy, &single_use));
        // A direct candidate that isn't `direct` never ends discovery.
        let mut weaker = single_use.clone();
        weaker.atomicity = Atomicity::Hash;
        assert!(!ends(Mode::MostPrivate, &policy, &weaker));
        assert!(!ends(Mode::Fastest, &DIRECT_FIRST, &weaker));
        assert!(!ends(Mode::Cheapest, &policy, &single_use));
        // Each fact alone keeps discovery open: a single-use address paid on chain, a reusable
        // invoice, a new party, a custodial route.
        let mut exposed = [
            single_use.clone(),
            single_use.clone(),
            single_use.clone(),
            single_use,
        ];
        exposed[0].onchain_txs = 1;
        exposed[1].reusable_endpoint = true;
        exposed[2].new_party = true;
        exposed[3].custodial = true;
        exposed[3].atomicity = Atomicity::Operator;
        for candidate in &exposed {
            assert!(
                !ends(Mode::MostPrivate, &policy, candidate),
                "{candidate:?}"
            );
        }
    }

    #[test]
    fn test_rank_compares_one_spend_asset_without_a_rate() {
        // solver-modes Section 7.5: a usdt Request paid from btc, with no rates.
        let requested = amount("5", "usdt");
        let leg = |id: &str, spend: &str, eta_s: u64| Candidate {
            route_id: id.into(),
            group: Group::Routed,
            spend: vec![amount(spend, "btc")],
            eta_s: Some(eta_s),
            atomicity: Atomicity::Operator,
            custodial: true,
            new_party: false,
            onchain_txs: 1,
            reusable_endpoint: true,
            trust_labels: vec![],
            via: vec![],
        };
        let policy = Policy::default();
        let order = |mode, candidates| {
            ids(&rank(mode, &requested, &[], &policy, candidates).unwrap())
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let dear_first = vec![leg("a-dear", "0.00009", 60), leg("b-cheap", "0.00006", 60)];
        assert_eq!(order(Mode::Cheapest, dear_first), ["b-cheap", "a-dear"]);
        // The premium is 1% of the cheapest spend: 0.000101 btc at most.
        let slow_first = vec![
            leg("a-slow", "0.0001", 1_200),
            leg("b-fast", "0.000105", 10),
        ];
        assert_eq!(order(Mode::Fastest, slow_first), ["a-slow", "b-fast"]);
        let within = vec![
            leg("a-slow", "0.0001", 1_200),
            leg("b-fast", "0.000101", 10),
        ];
        assert_eq!(order(Mode::Fastest, within), ["b-fast", "a-slow"]);
        // A usd Request paid from btc directly: Lightning wins on spend, not on route ID.
        let usd = amount("20", "usd");
        let pays = |id: &str, spend: &str, eta_s: u64| Candidate {
            route_id: id.into(),
            group: Group::Direct,
            spend: vec![amount(spend, "btc")],
            eta_s: Some(eta_s),
            atomicity: Atomicity::Direct,
            custodial: false,
            new_party: false,
            onchain_txs: 0,
            reusable_endpoint: true,
            trust_labels: vec![],
            via: vec![],
        };
        let both = vec![
            pays("direct:onchain", "0.000215", 600),
            pays("direct:z-ln", "0.0002001", 5),
        ];
        let ranked = rank(Mode::Cheapest, &usd, &[], &policy, both).unwrap();
        assert_eq!(ids(&ranked), ["direct:z-ln", "direct:onchain"]);
        // With direct_first each group finds its own comparison asset: a usdt leg beside them
        // leaves the direct btc spends comparable.
        let mut usdt_leg = leg("0-usdt", "9", 60);
        usdt_leg.spend = vec![amount("9", "usdt")];
        let mut grouped = vec![
            pays("direct:onchain", "0.000215", 600),
            pays("direct:z-ln", "0.0002001", 5),
        ];
        grouped.push(usdt_leg);
        let direct_first = Policy {
            direct_first: true,
            ..policy
        };
        let ranked = rank(Mode::Cheapest, &usd, &[], &direct_first, grouped).unwrap();
        assert_eq!(ids(&ranked), ["direct:z-ln", "direct:onchain", "0-usdt"]);
        // An unpriced candidate doesn't break the common asset, ranks last and is not within
        // the premium.
        let mut unpriced = leg("0-unpriced", "0.0001", 5);
        unpriced.spend.clear();
        let with_unpriced = vec![
            unpriced.clone(),
            leg("a-dear", "0.00009", 600),
            leg("b-cheap", "0.00006", 600),
        ];
        assert_eq!(
            order(Mode::Cheapest, with_unpriced.clone()),
            ["b-cheap", "a-dear", "0-unpriced"]
        );
        assert_eq!(
            order(Mode::Fastest, with_unpriced),
            ["b-cheap", "a-dear", "0-unpriced"]
        );
        // A spend in two assets breaks it: without rates the btc spends are unpriced, and the
        // route IDs decide.
        let mut gas = leg("c-gas", "0.00001", 600);
        gas.spend.push(amount("0.0001", "eth"));
        let mixed = vec![
            leg("a-dear", "0.00009", 600),
            leg("b-cheap", "0.00006", 600),
            gas,
        ];
        assert_eq!(order(Mode::Cheapest, mixed), ["a-dear", "b-cheap", "c-gas"]);
    }

    #[test]
    fn test_rank_three_modes_three_answers() {
        let policy = Policy::default();
        assert_eq!(
            ranked(Mode::Cheapest, policy, example_7_2()),
            ["r3", "r2", "r1", "r4"]
        );
        assert_eq!(
            ranked(Mode::Fastest, policy, example_7_2()),
            ["r4", "r3", "r2", "r1"]
        );
        assert_eq!(
            ranked(Mode::MostPrivate, policy, example_7_2()),
            ["r2", "r3", "r1", "r4"]
        );
        let no_premium = Policy {
            mode_premium_bps: 0,
            ..policy
        };
        assert_eq!(
            ranked(Mode::Fastest, no_premium, example_7_2()),
            ["r3", "r2", "r1", "r4"]
        );
    }

    #[test]
    fn test_rank_hash_floor_leaves_two() {
        // solver-modes Section 7.2, with r1 and r4 removed at Stage A.
        let hash_only: Vec<_> = example_7_2()
            .into_iter()
            .filter(|c| c.atomicity <= Atomicity::Hash)
            .collect();
        let winner = |mode| ranked(mode, Policy::default(), hash_only.clone())[0].clone();
        assert_eq!(winner(Mode::Cheapest), "r3");
        assert_eq!(winner(Mode::Fastest), "r3");
        assert_eq!(winner(Mode::MostPrivate), "r2");
    }

    #[test]
    fn test_rank_converts_spends_in_other_assets() {
        // solver-modes Section 7.3.
        let requested = amount("20", "usdt");
        let candidate = |id: &str, spend: PaymentAmount| Candidate {
            route_id: id.into(),
            group: Group::Routed,
            spend: vec![spend],
            eta_s: None,
            atomicity: Atomicity::ProviderTrusted,
            custodial: true,
            new_party: true,
            onchain_txs: 1,
            reusable_endpoint: true,
            trust_labels: vec![],
            via: vec![],
        };
        // The swap sorts first by route_id; only the conversion can put the bridge first.
        let both = vec![
            candidate("a-swap", amount("0.00021", "btc")),
            candidate("b-bridge", amount("20.04", "usdt")),
        ];
        let rates =
            [Rate::new(Asset::new("btc").unwrap(), Decimal::new("0.00001").unwrap()).unwrap()];
        let policy = Policy::default();
        let with_rate = rank(Mode::Cheapest, &requested, &rates, &policy, both.clone()).unwrap();
        assert_eq!(ids(&with_rate), ["b-bridge", "a-swap"]);
        // A rate that makes the swap cheaper: 0.00021 / 0.0000106 = 19.81... usdt.
        let cheap_btc = [Rate::new(
            Asset::new("btc").unwrap(),
            Decimal::new("0.0000106").unwrap(),
        )
        .unwrap()];
        let swap_wins = rank(
            Mode::Cheapest,
            &requested,
            &cheap_btc,
            &policy,
            both.clone(),
        )
        .unwrap();
        assert_eq!(ids(&swap_wins), ["a-swap", "b-bridge"]);
        // Without a rate the swap is unpriced and ranks after the bridge.
        let unpriced = rank(Mode::Cheapest, &requested, &[], &policy, both).unwrap();
        assert_eq!(ids(&unpriced), ["b-bridge", "a-swap"]);
        // A rail-qualified rate prices nothing, even for an asset spelled like its selector.
        let rail_asset = vec![
            candidate("a-swap", amount("0.00021", "btc-lightning")),
            candidate("b-bridge", amount("20.04", "usdt")),
        ];
        let rail_rate = [Rate::new(
            Asset::new("btc-lightning").unwrap(),
            Decimal::new("0.0000106").unwrap(),
        )
        .unwrap()];
        let ignored = rank(Mode::Cheapest, &requested, &rail_rate, &policy, rail_asset).unwrap();
        assert_eq!(ids(&ignored), ["b-bridge", "a-swap"]);
    }

    #[test]
    fn test_rank_sums_a_spend_across_assets() {
        // 20.01 usdt plus 0.0001 eth of gas at 0.0005 eth per usdt: 20.01 + 0.2 = 20.21 usdt,
        // above a route that spends 20.1 usdt alone.
        let requested = amount("20", "usdt");
        let candidate = |id: &str, spend: Vec<PaymentAmount>| Candidate {
            route_id: id.into(),
            group: Group::Routed,
            spend,
            eta_s: None,
            atomicity: Atomicity::ProviderTrusted,
            custodial: true,
            new_party: true,
            onchain_txs: 1,
            reusable_endpoint: true,
            trust_labels: vec![],
            via: vec![],
        };
        let both = vec![
            candidate(
                "a-gas",
                vec![amount("20.01", "usdt"), amount("0.0001", "eth")],
            ),
            candidate("b-plain", vec![amount("20.1", "usdt")]),
        ];
        let eth = [Rate::new(Asset::new("eth").unwrap(), Decimal::new("0.0005").unwrap()).unwrap()];
        let ranked = rank(
            Mode::Cheapest,
            &requested,
            &eth,
            &Policy::default(),
            both.clone(),
        )
        .unwrap();
        assert_eq!(ids(&ranked), ["b-plain", "a-gas"]);
        // Without an eth rate the gas can't be priced, so the route is unpriced.
        let ranked = rank(Mode::Cheapest, &requested, &[], &Policy::default(), both).unwrap();
        assert_eq!(ids(&ranked), ["b-plain", "a-gas"]);
    }

    #[test]
    fn test_rank_unpriced_after_priced_and_unknown_eta_slow() {
        let mut unpriced = routed("a", 0, 10, Atomicity::Hash, false);
        unpriced.spend = vec![];
        let priced = routed("b", 5_000, 10, Atomicity::Hash, false);
        assert_eq!(
            ranked(Mode::Cheapest, Policy::default(), vec![unpriced, priced]),
            ["b", "a"]
        );
        assert_eq!(EtaBucket::of(None), EtaBucket::Slow);
        assert_eq!(EtaBucket::of(Some(30)), EtaBucket::Instant);
        assert_eq!(EtaBucket::of(Some(31)), EtaBucket::Minutes);
        assert_eq!(EtaBucket::of(Some(7_201)), EtaBucket::Slow);
    }

    #[test]
    fn test_fastest_with_nothing_priced_ranks_by_time() {
        let mut slow = routed("a-slow", 0, 2_400, Atomicity::Hash, false);
        let mut quick = routed("b-quick", 0, 60, Atomicity::ProviderTrusted, true);
        slow.spend = vec![];
        quick.spend = vec![];
        assert_eq!(
            ranked(Mode::Fastest, Policy::default(), vec![slow, quick]),
            ["b-quick", "a-slow"]
        );
    }

    #[test]
    fn test_rank_refuses_duplicate_route_ids() {
        let same = "direct:onchain:::paykit:btc-bitcoin-p2tr/ab12";
        let twice = vec![
            routed(same, 1, 1, Atomicity::Hash, false),
            routed(same, 2, 1, Atomicity::Hash, false),
        ];
        assert_eq!(
            rank(
                Mode::Cheapest,
                &btc(REQUESTED),
                &[],
                &Policy::default(),
                twice
            ),
            Err(SolverError::DuplicateRouteId(
                "direct:onchain:::paykit:btc-bitcoin-p2tr/...".into()
            ))
        );
    }

    #[test]
    fn test_trust_policy_admits_direct_atomicity_only_on_a_direct_route() {
        let requested = btc(REQUESTED);
        let floor = TrustPolicy {
            atomicity_min: Atomicity::Direct,
            ..TrustPolicy::default()
        };
        let ln = direct("ln", 0, 5, 0, false);
        assert!(floor.admits(&ln, &requested));
        assert!(TrustPolicy::default().admits(&ln, &requested));
        // A routed leg that claims direct is left out, under any floor.
        let claimed = routed("r", 0, 5, Atomicity::Direct, false);
        assert!(!floor.admits(&claimed, &requested));
        assert!(!TrustPolicy::default().admits(&claimed, &requested));
        // So is a direct candidate that isn't direct.
        let mut weaker = ln;
        weaker.atomicity = Atomicity::Hash;
        assert!(!TrustPolicy::default().admits(&weaker, &requested));
    }

    #[test]
    fn test_trust_policy_fails_closed_on_unlisted_labels() {
        let requested = btc(REQUESTED);
        let policy = TrustPolicy::default();
        let plain = routed("r", 0, 0, Atomicity::Hash, false);
        assert!(policy.admits(&plain, &requested));
        let mut bridged = plain.clone();
        bridged.via = vec!["unknown-bridge".into()];
        assert!(!policy.admits(&bridged, &requested));
        let mut assumed = plain.clone();
        assumed.trust_labels = vec!["custom-assumption".into()];
        assert!(!policy.admits(&assumed, &requested));
        let listed = TrustPolicy {
            allowed_trust: vec!["custom-assumption".into()],
            allowed_via: vec!["unknown-bridge".into()],
            ..TrustPolicy::default()
        };
        assert!(listed.admits(&bridged, &requested));
        assert!(listed.admits(&assumed, &requested));
        // A label of one kind doesn't admit the other.
        let trust_only = TrustPolicy {
            allowed_trust: vec!["unknown-bridge".into()],
            ..TrustPolicy::default()
        };
        assert!(!trust_only.admits(&bridged, &requested));
    }

    #[test]
    fn test_trust_policy_applies_floors_above_their_amount() {
        let policy = TrustPolicy {
            atomicity_floors: vec![AtomicityFloor {
                above: btc(100_000),
                atomicity_min: Atomicity::Hash,
            }],
            ..TrustPolicy::default()
        };
        let trusted = routed("r", 0, 0, Atomicity::ProviderTrusted, true);
        assert!(policy.admits(&trusted, &btc(50_000)));
        assert!(policy.admits(&trusted, &btc(100_000)));
        assert!(!policy.admits(&trusted, &btc(200_000)));
        let hash = routed("r", 0, 0, Atomicity::Hash, false);
        assert!(policy.admits(&hash, &btc(200_000)));
        // A floor in another asset doesn't apply beside one in the requested asset, and applies
        // when none is in it.
        let two = TrustPolicy {
            atomicity_floors: vec![
                AtomicityFloor {
                    above: amount("10", "usdt"),
                    atomicity_min: Atomicity::Hash,
                },
                AtomicityFloor {
                    above: btc(100_000),
                    atomicity_min: Atomicity::Operator,
                },
            ],
            ..TrustPolicy::default()
        };
        assert!(two.admits(&trusted, &btc(50_000)));
        assert!(!two.admits(&trusted, &amount("20", "usdt")));
        assert!(two.admits(&trusted, &amount("5", "usdt")));
        let operator = routed("r", 0, 0, Atomicity::Operator, false);
        assert!(!two.admits(&operator, &amount("1", "usd")));
        assert!(two.admits(&hash, &amount("1", "usd")));
        // The default floor leaves out fiat_attested.
        let fiat = routed("r", 0, 0, Atomicity::FiatAttested, true);
        assert!(!TrustPolicy::default().admits(&fiat, &btc(1)));
        let lowered = TrustPolicy {
            atomicity_min: Atomicity::FiatAttested,
            ..TrustPolicy::default()
        };
        assert!(lowered.admits(&fiat, &btc(1)));
    }

    #[test]
    fn test_atomicity_spellings_round_trip() {
        for text in [
            "direct",
            "point",
            "hash",
            "escrow",
            "attested",
            "operator",
            "credit_bounded",
            "provider_trusted",
            "fiat_attested",
        ] {
            assert_eq!(Atomicity::parse(text).unwrap().as_str(), text);
        }
        assert_eq!(Atomicity::parse("trusted"), None);
    }

    #[test]
    fn test_custody_bounds_override_the_adapter() {
        let mut leg = routed("r", 0, 0, Atomicity::Operator, false);
        leg.custodial = false;
        assert!(!leg.is_custodial(), "a unilateral exit is not custodial");
        leg.custodial = true;
        assert!(leg.is_custodial());
        leg.atomicity = Atomicity::Hash;
        assert!(!leg.is_custodial());
        leg.custodial = false;
        leg.atomicity = Atomicity::ProviderTrusted;
        assert!(leg.is_custodial());
    }

    #[test]
    fn test_route_id_escapes_separators() {
        assert_eq!(
            route_id(
                "swap",
                "lightning",
                "pk:1/app",
                "",
                "paykit",
                "btc-bitcoin-p2wpkh"
            ),
            "swap:lightning:pk%3A1/app::paykit:btc-bitcoin-p2wpkh"
        );
        assert_eq!(route_id("a", "50%", "", "", "", ""), "a:50%25::::");
        assert_eq!(
            logged_route_id("swap:lightning:pk%3A1/app::paykit:btc-bitcoin-p2wpkh"),
            "swap:lightning:pk%3A1/app::paykit:btc-bitcoin-p2wpkh"
        );
        assert_eq!(
            logged_route_id("direct:onchain:::paykit:btc-bitcoin-p2tr/ab12"),
            "direct:onchain:::paykit:btc-bitcoin-p2tr/..."
        );
    }

    #[test]
    fn test_fits_deadline() {
        assert!(fits_deadline(1_000, None, None));
        assert!(!fits_deadline(1_000, None, Some(10_000)));
        assert!(fits_deadline(1_000, Some(9), Some(10_000)));
        assert!(!fits_deadline(1_000, Some(10), Some(10_000)));
        assert!(!fits_deadline(u64::MAX - 1, Some(1), Some(u64::MAX)));
        assert!(!fits_deadline(0, Some(u64::MAX), Some(u64::MAX)));
    }

    fn arb_candidate() -> impl Strategy<Value = Candidate> {
        (
            any::<bool>(),
            proptest::option::of(0u64..1_000_000),
            proptest::option::of(0u64..20_000),
            0usize..9,
            any::<bool>(),
            0u32..3,
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(direct, cost, eta_s, class, new_party, onchain_txs, reusable, custodial)| {
                    let atomicity = [
                        Atomicity::Direct,
                        Atomicity::Point,
                        Atomicity::Hash,
                        Atomicity::Escrow,
                        Atomicity::Attested,
                        Atomicity::Operator,
                        Atomicity::CreditBounded,
                        Atomicity::ProviderTrusted,
                        Atomicity::FiatAttested,
                    ][class];
                    Candidate {
                        route_id: String::new(),
                        group: if direct { Group::Direct } else { Group::Routed },
                        spend: cost.map(|c| btc(REQUESTED + c)).into_iter().collect(),
                        eta_s,
                        atomicity,
                        custodial,
                        new_party,
                        onchain_txs,
                        reusable_endpoint: reusable,
                        trust_labels: vec![],
                        via: vec![],
                    }
                },
            )
    }

    fn arb_candidates() -> impl Strategy<Value = Vec<Candidate>> {
        proptest::collection::vec(arb_candidate(), 0..8).prop_map(|mut all| {
            for (i, c) in all.iter_mut().enumerate() {
                c.route_id = format!("r{i}");
            }
            all
        })
    }

    fn arb_mode() -> impl Strategy<Value = Mode> {
        prop_oneof![
            Just(Mode::Cheapest),
            Just(Mode::Fastest),
            Just(Mode::MostPrivate)
        ]
    }

    proptest! {
        /// The same candidates in any order rank the same, every candidate kept once, and with
        /// `direct_first` direct ones first.
        #[test]
        fn test_rank_is_a_deterministic_permutation(
            mode in arb_mode(),
            candidates in arb_candidates(),
            premium in 0u16..1_000,
            direct_first in any::<bool>(),
        ) {
            let policy = Policy { mode_premium_bps: premium, direct_first, ..Policy::default() };
            let forward = rank(mode, &btc(REQUESTED), &[], &policy, candidates.clone()).unwrap();
            let mut reversed = candidates.clone();
            reversed.reverse();
            let backward = rank(mode, &btc(REQUESTED), &[], &policy, reversed).unwrap();
            prop_assert_eq!(&forward, &backward);
            prop_assert_eq!(forward.len(), candidates.len());
            let first_routed = forward.iter().position(|c| c.group == Group::Routed);
            if let (true, Some(i)) = (direct_first, first_routed) {
                prop_assert!(forward[i..].iter().all(|c| c.group == Group::Routed));
            }
        }

        /// `cheapest` never puts a priced candidate after a costlier one it compares with.
        #[test]
        fn test_cheapest_orders_by_cost(
            candidates in arb_candidates(),
            direct_first in any::<bool>(),
        ) {
            let policy = Policy { direct_first, ..Policy::default() };
            let ranked = rank(Mode::Cheapest, &btc(REQUESTED), &[], &policy, candidates).unwrap();
            for pair in ranked.windows(2) {
                if !direct_first || pair[0].group == pair[1].group {
                    if let (Some(a), Some(b)) = (pair[0].spend.first(), pair[1].spend.first()) {
                        prop_assert!(a.value <= b.value);
                    } else {
                        prop_assert!(!pair[0].spend.is_empty() || pair[1].spend.is_empty());
                    }
                }
            }
        }

        /// `fastest`'s winner never costs more than the cheapest priced route it compares with
        /// plus the premium.
        #[test]
        fn test_fastest_stays_within_the_premium(
            candidates in arb_candidates(),
            premium in 0u16..1_000,
            direct_first in any::<bool>(),
        ) {
            let policy = Policy { mode_premium_bps: premium, direct_first, ..Policy::default() };
            let ranked = rank(Mode::Fastest, &btc(REQUESTED), &[], &policy, candidates).unwrap();
            let Some(winner) = ranked.first() else { return Ok(()); };
            let cheapest = ranked
                .iter()
                .filter(|c| !direct_first || c.group == winner.group)
                .filter_map(|c| c.spend.first().map(|d| d.value.scaled()))
                .min();
            if let Some(cheapest) = cheapest {
                let bound = cheapest
                    + u128::from(REQUESTED) * 10_000_000_000 * u128::from(premium) / 10_000;
                let spend = winner.spend.first().map(|d| d.value.scaled());
                prop_assert!(spend.is_some_and(|d| d <= bound));
            }
        }
    }
}
