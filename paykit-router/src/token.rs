//! Token rail candidates: paying a Payee's endpoint for an asset other than `btc`, such as a
//! `usdt-arbitrum-address` endpoint, as bitkit-core's `paykit_route` module pays it.
//!
//! [`candidates`] turns what a wallet can spend into ranked-ready [`Candidate`]s for a mode: for
//! each balance of the requested asset, its cheapest endpoint on the balance's rail and, in
//! `MostPrivate` where it is dearer, its cheapest single-use one (direct), and one per service
//! leg that delivers exactly the requested amount to a published endpoint of that asset, such as
//! a withdrawal that debits sats and delivers USDT. [`route_payment`] ranks them and returns the
//! route the review screen shows.
//!
//! A leg's debit in another asset than the requested one compares with no rate when every
//! candidate spends that one asset, such as sats for USDT (router-modes Section 2.1). Otherwise
//! the host's reference rates price it: without a rate for it, the leg is unpriced, and ranks by
//! its other facts. Bitcoin amounts and Lightning endpoints are [`crate::bitcoin`]'s: an invoice
//! needs its checks, and on-chain amounts round to whole satoshis.
//!
//! Each source pays the requested amount rounded up once to its endpoint's smallest unit (Paykit
//! spec 7.2 step 1, capabilities-and-routing Gate 7), so a Payee who publishes one asset on rails
//! of different precision is paid the right amount on each. An identifier's asset and smallest
//! unit come from the normative identifier facts table ([`crate::identifiers`]) where it lists the
//! identifier; table version 1 lists no token identifier, so until one does they come from the
//! identifier's asset segment and the host's [`Request::units`]
//! (`specs/payment-endpoint-identifier.md` Section 7.3). The adapter validates no payload: the
//! host leaves out an endpoint whose payload its rail can't pay, as it does a balance it can't
//! spend.

use std::fmt;

use paykit_lib::{
    amount_for_endpoint, EndpointAmount, PaymentAmount, PaymentEndpointIdentifier, Rate,
};

use crate::bitcoin::{Endpoint, QUOTE_FRESHNESS_S};
use crate::destination::destination;
use crate::identifiers::IdentifierTable;
use crate::rank::{
    fits_deadline, rank, route_id, Atomicity, Candidate, Group, LoggedRouteId, Mode, Policy,
    RouterError, TrustPolicy,
};

/// A balance the wallet pays a token rail from directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectBalance {
    /// The rail segment of the Payment Endpoint Identifiers it pays, such as `arbitrum`. A
    /// request holds at most one balance per asset and rail: a later one is ignored.
    pub rail: String,
    /// The format segments of the identifiers it pays on that rail, such as `address`.
    pub formats: Vec<String>,
    /// What the wallet can pay, net of the fees a payment of the amount costs.
    pub spendable: PaymentAmount,
    /// The fees a payment of the amount costs from this balance, one amount per asset, such as
    /// gas in `eth`; empty when it costs none. A fee in the requested asset is already out of
    /// `spendable`.
    pub fees: Vec<PaymentAmount>,
    /// What the wallet can spend on the rail in each fee asset other than the requested one,
    /// such as its `eth` for gas. Each such fee must fit its asset's balance here
    /// (capabilities-and-routing Gate 8), or the balance pays nothing.
    pub fee_balances: Vec<PaymentAmount>,
    /// Expected seconds to the Payee's settlement evidence.
    pub eta_s: Option<u64>,
}

/// The smallest unit of the requested asset at one Payment Endpoint Identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointUnit {
    /// The identifier, such as `usdt-arbitrum-address`. A request holds one unit per
    /// identifier: a later one is ignored.
    pub identifier: PaymentEndpointIdentifier,
    /// The number of fraction digits of the smallest unit, such as 6 for USDT on Arbitrum; at
    /// most 18.
    pub fraction_digits: u32,
}

/// A one-leg route through a service the wallet holds a balance on, delivering the requested
/// asset to the Payee's endpoint. As with [`crate::bitcoin::ServiceLeg`], quote it only when the
/// first candidate without it, as [`crate::rank`] orders them, does not end discovery
/// ([`crate::ends_discovery`], router-modes Section 3 item 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceLeg {
    /// The service, such as `spark`.
    pub service: String,
    /// The service's name for the quoted offer, so two quotes from one service to one endpoint
    /// get their own `route_id`s.
    pub offer: String,
    /// The Payee endpoint the service delivers to. It must be one the Payee published.
    pub endpoint: Endpoint,
    /// What the Payee receives: the request's amount rounded up once to the endpoint's
    /// smallest unit: the identifier facts table's, or [`Request::units`]' for an identifier it
    /// does not list.
    pub delivered: PaymentAmount,
    /// What funds the delivery from the wallet's balance on the service, one amount per asset,
    /// which may be other assets than the delivered one (sats for USDT, say). Its parts in the
    /// delivered asset, if any, hold at least the delivered amount.
    pub debit: Vec<PaymentAmount>,
    /// The fees the service charges on top of `debit`, one amount per asset, such as a USDT fee
    /// on a sats-funded withdrawal; empty when it charges none.
    pub fees: Vec<PaymentAmount>,
    /// Who the wallet trusts to complete the leg.
    pub atomicity: Atomicity,
    /// Whether the service holds the funds mid-route with no exit the wallet can take alone.
    pub custodial: bool,
    /// When the quote stops holding, in seconds since the Unix epoch; `None` only when the
    /// service says the quote does not expire.
    pub valid_until_unix: Option<u64>,
    /// Expected seconds from the confirmed payment to the Payee's settlement evidence.
    pub eta_s: Option<u64>,
    /// Whether the service is a new party: neither one of the payer's Contacts nor a service the
    /// wallet already holds a balance with (router-modes Section 2).
    pub new_party: bool,
    /// The leg's named trust assumptions beyond its atomicity class; each must be in
    /// [`TrustPolicy::allowed_trust`].
    pub trust_labels: Vec<String>,
    /// The external networks the service uses inside the leg; each must be in
    /// [`TrustPolicy::allowed_via`].
    pub via: Vec<String>,
}

/// What the wallet knows when it pays a Payee's token endpoints. Its `Debug` leaves out the
/// destination's digest in each excluded `route_id`.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// What the Payee must receive, in an asset other than `btc`, before rounding to each
    /// endpoint's smallest unit.
    pub amount: PaymentAmount,
    /// All of the Payee's current Payment Endpoints, less any whose payload the host's rail
    /// can't parse. Keep an endpoint the wallet has no direct rail for: a service leg may pay it.
    pub endpoints: Vec<Endpoint>,
    /// The smallest unit of the requested asset at each Payment Endpoint Identifier the Payee
    /// publishes that the normative identifier facts table does not list (capabilities-and-routing
    /// Gate 7). An endpoint whose identifier has a unit in neither is paid by no candidate; the
    /// table's unit is used for an identifier it lists, whatever is here.
    pub units: Vec<EndpointUnit>,
    /// The wallet's balances that pay token rails directly.
    pub balances: Vec<DirectBalance>,
    /// Service legs, each already quoted.
    pub service_legs: Vec<ServiceLeg>,
    /// The host's reference rates (router-modes Section 2.1), which price spends in other assets.
    pub rates: Vec<Rate>,
    /// When the payment must have settled, in milliseconds since the Unix epoch; `None` when it
    /// has no deadline.
    pub deadline_ms: Option<u64>,
    /// The `route_id`s of routes whose attempts already failed for this payment.
    pub excluded_routes: Vec<String>,
    /// Gate 3's atomicity floors and the `trust` and `via` labels the wallet accepts
    /// (router-modes Section 3.1): a candidate it doesn't admit is left out.
    pub trust: TrustPolicy,
}

/// The route the router picked. Its `Debug` leaves out the destination's digest in `route_id`.
#[derive(Clone, PartialEq, Eq)]
pub enum Route {
    /// The wallet pays this endpoint from its balance on `rail`.
    Direct {
        /// The endpoint.
        endpoint: Endpoint,
        /// The rail of the balance that pays it.
        rail: String,
        /// What the Payee receives: the request's amount rounded up once to the endpoint's
        /// smallest unit.
        amount: PaymentAmount,
        /// The route's `route_id`, for [`Request::excluded_routes`] if its attempt fails.
        route_id: String,
    },
    /// A service the wallet holds a balance on delivers to the Payee.
    Service {
        /// The leg.
        leg: ServiceLeg,
        /// The route's `route_id`, for [`Request::excluded_routes`] if its attempt fails.
        route_id: String,
    },
    /// Nothing can pay this Payee. `reason` is English detail for logs; the app shows its own
    /// text.
    None {
        /// Why.
        reason: String,
    },
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let excluded: Vec<_> = self
            .excluded_routes
            .iter()
            .map(|id| LoggedRouteId(id))
            .collect();
        f.debug_struct("Request")
            .field("amount", &self.amount)
            .field("endpoints", &self.endpoints)
            .field("balances", &self.balances)
            .field("service_legs", &self.service_legs)
            .field("rates", &self.rates)
            .field("units", &self.units)
            .field("deadline_ms", &self.deadline_ms)
            .field("excluded_routes", &excluded)
            .field("trust", &self.trust)
            .finish()
    }
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Route::Direct {
                endpoint,
                rail,
                amount,
                route_id,
            } => f
                .debug_struct("Direct")
                .field("endpoint", endpoint)
                .field("rail", rail)
                .field("amount", amount)
                .field("route_id", &LoggedRouteId(route_id))
                .finish(),
            Route::Service { leg, route_id } => f
                .debug_struct("Service")
                .field("leg", leg)
                .field("route_id", &LoggedRouteId(route_id))
                .finish(),
            Route::None { reason } => f.debug_struct("None").field("reason", reason).finish(),
        }
    }
}

/// The asset, rail and format segments of an endpoint's identifier in the recommended form
/// `<asset>-<rail>-<format>` (Paykit wire 1.4), when it has a payload to pay to.
fn segments(endpoint: &Endpoint) -> Option<(&str, &str, &str)> {
    if endpoint.payload.as_str().trim().is_empty() || !endpoint.identifier.is_recommended_form() {
        return None;
    }
    let mut parts = endpoint.identifier.as_str().split('-');
    Some((parts.next()?, parts.next()?, parts.next()?))
}

/// The rail and format of a token endpoint that pays `asset`: the identifier's asset, from
/// `table` where it lists the identifier and from its asset segment otherwise, is `asset`, its
/// rail is not Lightning, and it has a payload.
fn pays<'a>(
    table: &IdentifierTable,
    endpoint: &'a Endpoint,
    asset: &str,
) -> Option<(&'a str, &'a str)> {
    let (named, rail, format) = segments(endpoint)?;
    let paid = table
        .lookup(&endpoint.identifier)
        .map_or(named, |facts| facts.asset);
    (paid == asset && rail != "lightning").then_some((rail, format))
}

/// The request's amount rounded up once to `endpoint`'s smallest unit (Paykit spec 7.2 step 1):
/// the one `table` gives its identifier, or for an identifier it doesn't list the one in
/// `request.units`. `None` with no unit for the identifier, past 18 digits or on overflow.
fn rounded(
    table: &IdentifierTable,
    request: &Request,
    endpoint: &Endpoint,
) -> Option<PaymentAmount> {
    let fraction_digits = match table.lookup(&endpoint.identifier) {
        Some(facts) => facts.unit,
        None => {
            request
                .units
                .iter()
                .find(|unit| unit.identifier == endpoint.identifier)?
                .fraction_digits
        }
    };
    match amount_for_endpoint(&request.amount, None, &endpoint.identifier, fraction_digits) {
        Ok(EndpointAmount::RequestedAsset(paid)) => Some(paid),
        _ => None,
    }
}

/// Whether a leg's debit funds its delivery: every part above zero, and the parts in the
/// delivered asset, if any, at least the delivered amount.
fn debit_covers(leg: &ServiceLeg) -> bool {
    if leg.debit.is_empty() || leg.debit.iter().any(|part| part.value.is_zero()) {
        return false;
    }
    let same: Option<u128> = leg
        .debit
        .iter()
        .filter(|part| part.asset == leg.delivered.asset)
        .try_fold(0u128, |total, part| total.checked_add(part.value.scaled()));
    match same {
        Some(0) => true,
        Some(total) => total >= leg.delivered.value.scaled(),
        None => false,
    }
}

/// `parts` as a spend of one amount per asset, in first-seen order, with zero parts left out
/// (a zero fee in an unpriced asset must not leave a route unpriced), or `None` on overflow.
fn merged<'a>(parts: impl Iterator<Item = &'a PaymentAmount>) -> Option<Vec<PaymentAmount>> {
    let mut spend: Vec<PaymentAmount> = vec![];
    for part in parts.filter(|part| !part.value.is_zero()) {
        match spend.iter_mut().find(|held| held.asset == part.asset) {
            Some(held) => held.value = held.value.checked_add(&part.value)?,
            None => spend.push(part.clone()),
        }
    }
    Some(spend)
}

/// Whether each fee of `balance` in an asset other than `asset` fits the wallet's balance of that
/// asset (capabilities-and-routing Gate 8).
fn fees_covered(balance: &DirectBalance, asset: &str) -> bool {
    let total = |parts: &[PaymentAmount], of: &paykit_lib::Asset| {
        parts
            .iter()
            .filter(|part| part.asset == *of)
            .try_fold(0u128, |total, part| total.checked_add(part.value.scaled()))
    };
    balance
        .fees
        .iter()
        .filter(|fee| fee.asset.as_str() != asset && !fee.value.is_zero())
        .all(|fee| {
            total(&balance.fees, &fee.asset)
                .zip(total(&balance.fee_balances, &fee.asset))
                .is_some_and(|(owed, held)| held >= owed)
        })
}

/// The candidates for paying `request` in `mode`, each with the route it stands for: for each
/// balance of the requested asset that covers the amount and its fees, a direct candidate to its
/// cheapest published endpoint of that asset on its rail, then, in `MostPrivate` where it is
/// dearer, one to its cheapest single-use one, and a routed one per service leg that delivers
/// exactly the amount, rounded up to the endpoint's smallest unit (see [`Request::units`]), to a
/// published endpoint of that asset, with a quote that holds at least 5 s past `now_ms`, in
/// milliseconds since the Unix epoch. A candidate that misses `request.deadline_ms`, is in
/// `request.excluded_routes` or is not admitted by `request.trust` is left out. A zero or `btc`
/// amount has none.
pub fn candidates(request: &Request, mode: Mode, now_ms: u64) -> Vec<(Candidate, Route)> {
    candidates_in(&IdentifierTable::current(), request, mode, now_ms)
}

/// [`candidates`], with identifier facts from `table`.
fn candidates_in(
    table: &IdentifierTable,
    request: &Request,
    mode: Mode,
    now_ms: u64,
) -> Vec<(Candidate, Route)> {
    let amount = &request.amount;
    let asset = amount.asset.as_str();
    let mut out = vec![];
    if amount.value.is_zero() || asset == "btc" {
        return out;
    }
    for (i, balance) in request.balances.iter().enumerate() {
        let repeated = request.balances[..i]
            .iter()
            .any(|b| b.rail == balance.rail && b.spendable.asset == amount.asset);
        if repeated || balance.spendable.asset != amount.asset || !fees_covered(balance, asset) {
            continue;
        }
        // The endpoint on the balance's rail that it pays for least at the endpoint's smallest
        // unit, as units differ per identifier, single-use first where costs tie, and in
        // `MostPrivate`, which puts single-use ahead of cost (capabilities-and-routing 3.3), the
        // cheapest single-use one if that is dearer. One whose route already failed is left out.
        let mut on_rail: Vec<&Endpoint> = request
            .endpoints
            .iter()
            .filter(|e| {
                pays(table, e, asset).is_some_and(|(rail, format)| {
                    rail == balance.rail && balance.formats.iter().any(|f| f == format)
                })
            })
            .collect();
        on_rail.sort_by_key(|e| e.reusable);
        let payable: Vec<_> = on_rail
            .into_iter()
            .filter_map(|e| {
                let id = route_id("direct", &balance.rail, "", "", &e.app_id, &destination(e));
                if request.excluded_routes.contains(&id) {
                    return None;
                }
                let paid = rounded(table, request, e)
                    .filter(|paid| balance.spendable.value >= paid.value)?;
                let spend = merged(std::iter::once(&paid).chain(&balance.fees))?;
                Some((e, id, paid, spend))
            })
            .collect();
        // `min_by_key` keeps the first of equal keys, so single-use wins a tie.
        let cheapest = payable
            .iter()
            .min_by_key(|(_, _, paid, _)| paid.value.scaled());
        let single_use = payable
            .iter()
            .filter(|(e, ..)| !e.reusable)
            .min_by_key(|(_, _, paid, _)| paid.value.scaled());
        let mut picked: Vec<_> = cheapest.into_iter().collect();
        // Only in `MostPrivate`: in another mode, with unpriced fees the two would tie on cost
        // and the dearer single-use one would win.
        if let Some(single) = single_use.filter(|_| mode == Mode::MostPrivate) {
            if picked.iter().all(|(_, id, ..)| *id != single.1) {
                picked.push(single);
            }
        }
        for (endpoint, id, paid, spend) in picked {
            let candidate = Candidate {
                route_id: id.clone(),
                group: Group::Direct,
                spend: spend.clone(),
                eta_s: balance.eta_s,
                atomicity: Atomicity::Direct,
                custodial: false,
                new_party: false,
                onchain_txs: 1,
                reusable_endpoint: endpoint.reusable,
                trust_labels: vec![],
                via: vec![],
            };
            let route = Route::Direct {
                endpoint: (*endpoint).clone(),
                rail: balance.rail.clone(),
                amount: paid.clone(),
                route_id: id.clone(),
            };
            out.push((candidate, route));
        }
    }
    for leg in &request.service_legs {
        let live = leg.valid_until_unix.is_none_or(|until| {
            until
                .checked_mul(1_000)
                .zip(now_ms.checked_add(QUOTE_FRESHNESS_S * 1_000))
                .is_some_and(|(until_ms, needed_ms)| until_ms >= needed_ms)
        });
        if !request.endpoints.contains(&leg.endpoint)
            || pays(table, &leg.endpoint, asset).is_none()
            || rounded(table, request, &leg.endpoint).as_ref() != Some(&leg.delivered)
            || !debit_covers(leg)
            || !live
        {
            continue;
        }
        let Some(spend) = merged(leg.debit.iter().chain(&leg.fees)) else {
            continue;
        };
        let candidate = Candidate {
            route_id: route_id(
                "service",
                &leg.service,
                &leg.service,
                &leg.offer,
                &leg.endpoint.app_id,
                &destination(&leg.endpoint),
            ),
            group: Group::Routed,
            spend,
            eta_s: leg.eta_s,
            atomicity: leg.atomicity,
            custodial: leg.custodial,
            new_party: leg.new_party,
            onchain_txs: 1,
            reusable_endpoint: leg.endpoint.reusable,
            trust_labels: leg.trust_labels.clone(),
            via: leg.via.clone(),
        };
        let route = Route::Service {
            leg: leg.clone(),
            route_id: candidate.route_id.clone(),
        };
        out.push((candidate, route));
    }
    out.retain(|(c, _)| {
        fits_deadline(now_ms, c.eta_s, request.deadline_ms)
            && !request.excluded_routes.contains(&c.route_id)
            && request.trust.admits(c, amount)
    });
    out
}

/// The route for paying `request.amount` in `mode` at `now_ms`: the first of [`candidates`] for
/// `mode` as
/// [`rank`] orders them with the request's reference rates, or [`Route::None`].
///
/// # Errors
///
/// [`RouterError::ZeroAmount`] for a zero amount, [`RouterError::BitcoinAmount`] for a `btc`
/// amount, which [`crate::bitcoin::route_payment`] routes, and [`RouterError::DuplicateRouteId`]
/// when two service legs share a service, offer and endpoint.
pub fn route_payment(
    request: &Request,
    mode: Mode,
    policy: &Policy,
    now_ms: u64,
) -> Result<Route, RouterError> {
    if request.amount.value.is_zero() {
        return Err(RouterError::ZeroAmount);
    }
    if request.amount.asset.as_str() == "btc" {
        return Err(RouterError::BitcoinAmount);
    }
    let mut found = candidates(request, mode, now_ms);
    if found.is_empty() {
        return Ok(Route::None {
            reason: "No balance can reach an endpoint this Payee accepts.".into(),
        });
    }
    let ranked = rank(
        mode,
        &request.amount,
        &request.rates,
        policy,
        found.iter().map(|(c, _)| c.clone()).collect(),
    )?;
    let first = &ranked[0].route_id;
    let index = found
        .iter()
        .position(|(c, _)| c.route_id == *first)
        .unwrap_or_default();
    Ok(found.swap_remove(index).1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use paykit_lib::{Asset, Decimal, PaymentEndpointIdentifier, PaymentEndpointPayload};

    const NOW: u64 = 1_000;
    const NOW_MS: u64 = NOW * 1_000;

    fn amount(value: &str, asset: &str) -> PaymentAmount {
        PaymentAmount {
            value: Decimal::new(value).unwrap(),
            asset: Asset::new(asset).unwrap(),
        }
    }

    fn endpoint(identifier: &str, payload: &str) -> Endpoint {
        Endpoint {
            identifier: PaymentEndpointIdentifier::new(identifier).unwrap(),
            payload: PaymentEndpointPayload::new(payload).unwrap(),
            reusable: true,
            app_id: "paykit".into(),
        }
    }

    fn arbitrum() -> Endpoint {
        endpoint(
            "usdt-arbitrum-address",
            "0x1111111111111111111111111111111111111111",
        )
    }

    fn balance(spendable: &str) -> DirectBalance {
        DirectBalance {
            rail: "arbitrum".into(),
            formats: vec!["address".into()],
            spendable: amount(spendable, "usdt"),
            fees: vec![],
            fee_balances: vec![],
            eta_s: Some(10),
        }
    }

    fn leg(offer: &str, delivered: &str, debit: PaymentAmount, until: Option<u64>) -> ServiceLeg {
        ServiceLeg {
            service: "spark".into(),
            offer: offer.into(),
            endpoint: arbitrum(),
            delivered: amount(delivered, "usdt"),
            debit: vec![debit],
            fees: vec![],
            atomicity: Atomicity::Operator,
            custodial: true,
            valid_until_unix: until,
            eta_s: None,
            new_party: false,
            trust_labels: vec![],
            via: vec![],
        }
    }

    fn request(balances: Vec<DirectBalance>, legs: Vec<ServiceLeg>) -> Request {
        Request {
            amount: amount("5", "usdt"),
            endpoints: vec![arbitrum()],
            units: ["usdt-arbitrum-address", "usdt-ethereum-address"]
                .map(|id| EndpointUnit {
                    identifier: PaymentEndpointIdentifier::new(id).unwrap(),
                    fraction_digits: 6,
                })
                .to_vec(),
            balances,
            service_legs: legs,
            rates: vec![],
            deadline_ms: None,
            excluded_routes: vec![],
            trust: TrustPolicy::default(),
        }
    }

    fn route(request: &Request) -> Route {
        route_payment(request, Mode::Cheapest, &Policy::default(), NOW_MS).unwrap()
    }

    /// The route with [`Policy::direct_first`] set.
    fn direct_first(request: &Request) -> Route {
        let policy = Policy {
            direct_first: true,
            ..Policy::default()
        };
        route_payment(request, Mode::Cheapest, &policy, NOW_MS).unwrap()
    }

    fn service_offer(route: Route) -> String {
        let Route::Service { leg, .. } = route else {
            panic!("expected a service route, got {route:?}");
        };
        leg.offer
    }

    #[test]
    fn test_token_pays_directly_from_a_balance_on_the_endpoint_rail() {
        let legs = vec![leg("cheap", "5", amount("0.00001", "btc"), None)];
        let paid = request(vec![balance("5")], legs.clone());
        let Route::Direct { endpoint, rail, .. } = route(&paid) else {
            panic!("expected a direct route");
        };
        assert_eq!((endpoint, rail.as_str()), (arbitrum(), "arbitrum"));
        // Short of the amount, or on another rail, the leg pays.
        let short = request(vec![balance("4.999999")], legs.clone());
        assert_eq!(service_offer(route(&short)), "cheap");
        let mut other_rail = balance("5");
        other_rail.rail = "ethereum".into();
        assert_eq!(
            service_offer(route(&request(vec![other_rail], legs))),
            "cheap"
        );
    }

    #[test]
    fn test_token_ranks_sats_debits_by_the_reference_rate() {
        let legs = vec![
            leg("a-dear", "5", amount("0.00009", "btc"), None),
            leg("b-cheap", "5", amount("0.00006", "btc"), None),
        ];
        let mut priced = request(vec![], legs);
        // Both legs spend only btc, so they compare in btc without a rate.
        assert_eq!(service_offer(route(&priced)), "b-cheap");
        // Beside a leg debiting 7 usdt, the sats legs need a rate: without one they are
        // unpriced, and the usdt leg wins.
        priced
            .service_legs
            .push(leg("c-usdt", "5", amount("7", "usdt"), None));
        assert_eq!(service_offer(route(&priced)), "c-usdt");
        // 0.00001 btc per usdt: 6 usdt and 9 against 7.
        priced.rates =
            vec![Rate::new(Asset::new("btc").unwrap(), Decimal::new("0.00001").unwrap()).unwrap()];
        assert_eq!(service_offer(route(&priced)), "b-cheap");
    }

    #[test]
    fn test_token_leaves_out_legs_and_endpoints_it_cannot_pay() {
        let sats = || amount("0.00006", "btc");
        let unpublished = ServiceLeg {
            endpoint: endpoint(
                "usdt-arbitrum-address",
                "0x2222222222222222222222222222222222222222",
            ),
            ..leg("unpublished", "5", sats(), None)
        };
        let lightning = endpoint("usdt-lightning-invoice", "lnbc1");
        let to_lightning = ServiceLeg {
            endpoint: lightning.clone(),
            ..leg("lightning", "5", sats(), None)
        };
        let legs = vec![
            unpublished,
            to_lightning,
            leg("short", "4.99", sats(), None),
            leg("expiring", "5", sats(), Some(NOW + 4)),
            ServiceLeg {
                debit: vec![],
                ..leg("free", "5", sats(), None)
            },
        ];
        let mut nothing = request(vec![], legs);
        nothing.endpoints.push(lightning);
        assert!(matches!(route(&nothing), Route::None { .. }));
        nothing
            .service_legs
            .push(leg("fresh", "5", sats(), Some(NOW + 5)));
        assert_eq!(service_offer(route(&nothing)), "fresh");
        // A bitcoin amount is the bitcoin adapter's, and a zero amount is refused.
        let mut btc = request(vec![], vec![]);
        btc.amount = amount("0.0001", "btc");
        let refused = |r: &Request| route_payment(r, Mode::Cheapest, &Policy::default(), NOW_MS);
        assert_eq!(refused(&btc), Err(RouterError::BitcoinAmount));
        btc.amount = amount("0", "usdt");
        assert_eq!(refused(&btc), Err(RouterError::ZeroAmount));
    }

    #[test]
    fn test_token_leaves_out_failed_routes_and_ones_past_the_deadline() {
        let legs = vec![leg("leg", "5", amount("0.00006", "btc"), None)];
        let mut both = request(vec![balance("5")], legs);
        let Route::Direct { route_id, .. } = route(&both) else {
            panic!("expected a direct route");
        };
        both.excluded_routes = vec![route_id];
        assert_eq!(service_offer(route(&both)), "leg");
        both.excluded_routes.clear();
        both.deadline_ms = Some(NOW_MS + 9_999);
        // The balance settles in 10 s and the leg's time is unknown: neither fits.
        assert!(matches!(route(&both), Route::None { .. }));
    }

    #[test]
    fn test_token_most_private_takes_a_dearer_non_custodial_leg() {
        let custodial = leg("a-custodial", "5", amount("5.1", "usdt"), None);
        let hash = ServiceLeg {
            atomicity: Atomicity::Hash,
            custodial: false,
            ..leg("b-hash", "5", amount("5.3", "usdt"), None)
        };
        let both = request(vec![], vec![custodial, hash]);
        assert_eq!(service_offer(route(&both)), "a-custodial");
        let private = route_payment(&both, Mode::MostPrivate, &Policy::default(), NOW_MS).unwrap();
        assert_eq!(service_offer(private), "b-hash");
    }

    fn usdt_rate_btc() -> Rate {
        Rate::new(Asset::new("btc").unwrap(), Decimal::new("0.00001").unwrap()).unwrap()
    }

    #[test]
    fn test_token_direct_checks_asset_format_payload_and_rail_order() {
        let direct = |r: &Request| match route(r) {
            Route::Direct { endpoint, .. } => Some(endpoint),
            _ => None,
        };
        // A balance of another asset, an unpaid format, a blank payload or an identifier outside
        // the recommended form pays nothing directly.
        let mut wrong_asset = balance("5");
        wrong_asset.spendable = amount("5", "usdc");
        assert_eq!(direct(&request(vec![wrong_asset], vec![])), None);
        let mut no_format = balance("5");
        no_format.formats = vec!["invoice".into()];
        assert_eq!(direct(&request(vec![no_format], vec![])), None);
        let mut odd = request(vec![balance("5")], vec![]);
        odd.endpoints = vec![
            endpoint("usdt-arbitrum-address", " "),
            endpoint("USDT-arbitrum-address", "0x3"),
            endpoint("usdt_arbitrum_address", "0x4"),
        ];
        assert_eq!(direct(&odd), None);
        // A single-use endpoint goes first, and a failed route falls back to the next one.
        let mut single = endpoint("usdt-arbitrum-address", "0x5");
        single.reusable = false;
        let mut both = request(vec![balance("5")], vec![]);
        both.endpoints.push(single.clone());
        assert_eq!(direct(&both), Some(single.clone()));
        let Route::Direct { route_id, .. } = route(&both) else {
            unreachable!()
        };
        both.excluded_routes = vec![route_id];
        assert_eq!(direct(&both), Some(arbitrum()));
        // A second balance on the same rail is ignored, not a duplicate route.
        both.balances.push(balance("9"));
        assert_eq!(direct(&both), Some(arbitrum()));
    }

    #[test]
    fn test_token_prices_direct_fees_and_refuses_debits_below_the_delivery() {
        // Gas in eth is priced only with an eth rate: without one the direct route is unpriced
        // and the priced leg wins, unless the wallet pays directly first.
        let mut gas = balance("5");
        gas.fees = vec![amount("0.0001", "eth")];
        gas.fee_balances = vec![amount("0.0001", "eth")];
        let mut paid = request(
            vec![gas],
            vec![leg("leg", "5", amount("5.1", "usdt"), None)],
        );
        assert_eq!(service_offer(route(&paid)), "leg");
        assert!(matches!(direct_first(&paid), Route::Direct { .. }));
        paid.rates =
            vec![Rate::new(Asset::new("eth").unwrap(), Decimal::new("0.001").unwrap()).unwrap()];
        // 0.0001 eth at 0.001 eth per usdt is 0.1 usdt: 5.1 against the leg's 5.1, a tie the
        // direct route wins on atomicity.
        assert!(matches!(route(&paid), Route::Direct { .. }));
        let candidates = candidates(&paid, Mode::Cheapest, NOW_MS);
        assert_eq!(candidates[0].0.spend.len(), 2);
        // A zero debit, or one in the delivered asset below the delivery, is no quote.
        let legs = vec![
            leg("zero", "5", amount("0", "btc"), None),
            leg("under", "5", amount("4.99", "usdt"), None),
        ];
        assert!(matches!(route(&request(vec![], legs)), Route::None { .. }));
        let mut priced = request(
            vec![],
            vec![leg("sats", "5", amount("0.00006", "btc"), None)],
        );
        priced.rates = vec![usdt_rate_btc()];
        assert_eq!(service_offer(route(&priced)), "sats");
        // Two legs with one service, offer and endpoint can't be ranked.
        priced.service_legs.push(priced.service_legs[0].clone());
        assert!(matches!(
            route_payment(&priced, Mode::Cheapest, &Policy::default(), NOW_MS),
            Err(RouterError::DuplicateRouteId(_))
        ));
        // A zero or bitcoin amount has no candidates.
        priced.service_legs.pop();
        priced.amount = amount("0", "usdt");
        assert!(super::candidates(&priced, Mode::Cheapest, NOW_MS).is_empty());
    }

    #[test]
    fn test_token_rounds_the_amount_to_each_endpoint_unit() {
        let mut paid = request(
            vec![],
            vec![leg("six", "5.000001", amount("0.00006", "btc"), None)],
        );
        paid.amount = amount("5.0000001", "usdt");
        // At 6 digits the Payee receives 5.000001: a leg quoting that is exact.
        assert_eq!(service_offer(route(&paid)), "six");
        paid.service_legs = vec![leg("raw", "5.0000001", amount("0.00006", "btc"), None)];
        assert!(matches!(route(&paid), Route::None { .. }));
        // A direct balance pays and spends the rounded amount, and must cover it.
        paid.service_legs.clear();
        paid.balances = vec![balance("5.0000009")];
        assert!(matches!(route(&paid), Route::None { .. }));
        paid.balances = vec![balance("5.000001")];
        let found = candidates(&paid, Mode::Cheapest, NOW_MS);
        assert_eq!(found[0].0.spend, vec![amount("5.000001", "usdt")]);
        let Route::Direct { amount: pays, .. } = route(&paid) else {
            panic!("expected a direct route");
        };
        assert_eq!(pays, amount("5.000001", "usdt"));
        // An identifier of 18 digits pays the amount as it is, and one with no unit pays nothing.
        paid.units[0].fraction_digits = 18;
        let found = candidates(&paid, Mode::Cheapest, NOW_MS);
        assert_eq!(found[0].0.spend, vec![amount("5.0000001", "usdt")]);
        paid.units.remove(0);
        assert!(matches!(route(&paid), Route::None { .. }));
        // Each identifier has its own unit: a whole-unit invoice on the rail doesn't change the
        // address's.
        let mut both = request(
            vec![],
            vec![
                leg("whole", "6", amount("0.00006", "btc"), None),
                leg("six", "5.000001", amount("0.00007", "btc"), None),
            ],
        );
        both.amount = amount("5.0000001", "usdt");
        let invoice = PaymentEndpointIdentifier::new("usdt-arbitrum-invoice").unwrap();
        both.units.insert(
            0,
            EndpointUnit {
                identifier: invoice.clone(),
                fraction_digits: 0,
            },
        );
        assert_eq!(service_offer(route(&both)), "six");
        // A direct balance passes over an endpoint with no unit to the next one on its rail, and
        // pays each at its own unit.
        let mut single = endpoint("usdt-arbitrum-sepa", "0x7");
        single.reusable = false;
        let mut direct = request(vec![balance("6")], vec![]);
        direct.amount = amount("5.0000001", "usdt");
        direct.balances[0].formats = vec!["address".into(), "sepa".into(), "invoice".into()];
        direct.endpoints.insert(0, single);
        let Route::Direct {
            endpoint: to,
            amount: pays,
            ..
        } = route(&direct)
        else {
            panic!("expected a direct route");
        };
        assert_eq!((to, pays), (arbitrum(), amount("5.000001", "usdt")));
        let mut whole = endpoint("usdt-arbitrum-invoice", "inv1");
        whole.reusable = false;
        direct.endpoints.push(whole.clone());
        direct.units.insert(
            0,
            EndpointUnit {
                identifier: invoice,
                fraction_digits: 0,
            },
        );
        // Cheapest takes the address, which costs less than the single-use invoice.
        let Route::Direct {
            endpoint: to,
            amount: pays,
            ..
        } = route(&direct)
        else {
            panic!("expected a direct route");
        };
        assert_eq!((to, pays), (arbitrum(), amount("5.000001", "usdt")));
        assert_eq!(candidates(&direct, Mode::Cheapest, NOW_MS).len(), 1);
        assert_eq!(candidates(&direct, Mode::Fastest, NOW_MS).len(), 1);
        assert_eq!(candidates(&direct, Mode::MostPrivate, NOW_MS).len(), 2);
        // With an unpriced fee, Cheapest and Fastest still take the address and MostPrivate the
        // single-use invoice.
        let mut unpriced = direct.clone();
        unpriced.balances[0].fees = vec![amount("0.0001", "eth")];
        unpriced.balances[0].fee_balances = vec![amount("1", "eth")];
        for (mode, expected) in [
            (Mode::Cheapest, arbitrum()),
            (Mode::Fastest, arbitrum()),
            (Mode::MostPrivate, whole.clone()),
        ] {
            let picked = route_payment(&unpriced, mode, &Policy::default(), NOW_MS);
            assert!(matches!(picked, Ok(Route::Direct { endpoint, .. }) if endpoint == expected));
        }
        // MostPrivate still takes the single-use invoice.
        let private = route_payment(&direct, Mode::MostPrivate, &Policy::default(), NOW_MS);
        let Ok(Route::Direct { endpoint: to, .. }) = private else {
            panic!("expected a direct route");
        };
        assert_eq!(to, whole);
        // Where the costs tie, the single-use endpoint goes first, in every mode.
        direct.amount = amount("6", "usdt");
        for mode in [Mode::Cheapest, Mode::Fastest, Mode::MostPrivate] {
            let picked = route_payment(&direct, mode, &Policy::default(), NOW_MS).unwrap();
            let Route::Direct { endpoint: to, .. } = picked else {
                panic!("expected a direct route");
            };
            assert_eq!(to, whole);
        }
    }

    #[test]
    fn test_token_takes_unit_and_asset_from_the_table_where_it_lists_the_identifier() {
        use crate::identifiers::IdentifierFacts;
        // A later table version lists the endpoint's identifier at two fraction digits; the
        // host says six.
        const fn listed(asset: &'static str) -> IdentifierFacts {
            IdentifierFacts {
                identifier: "usdt-arbitrum-address",
                added_in: 2,
                asset,
                unit: 2,
                network: Some("arbitrum"),
                direct_proofs: &[],
                route_proofs: &[],
            }
        }
        const LATER: &[IdentifierFacts] = &[listed("usdt")];
        const OTHER_ASSET: &[IdentifierFacts] = &[listed("usdc")];
        let later = IdentifierTable::with_entries(2, LATER);
        let mut paid = request(vec![balance("6")], vec![]);
        paid.amount = amount("5.001", "usdt");
        let direct = |table: &IdentifierTable, request: &Request| match candidates_in(
            table,
            request,
            Mode::Cheapest,
            NOW_MS,
        )
        .as_slice()
        {
            [(_, Route::Direct { amount, .. })] => Some(amount.clone()),
            _ => None,
        };
        // A reader of that version rounds to the table's unit, whatever the host's is.
        assert_eq!(direct(&later, &paid), Some(amount("5.01", "usdt")));
        // A reader that does not see the entry, as with table version 1, rounds to the host's.
        let older = IdentifierTable::with_entries(1, LATER);
        for table in [older, IdentifierTable::current()] {
            assert_eq!(direct(&table, &paid), Some(amount("5.001", "usdt")));
        }
        // The table, not the identifier's spelling, says which asset a listed identifier pays.
        let other_asset = IdentifierTable::with_entries(2, OTHER_ASSET);
        assert_eq!(direct(&other_asset, &paid), None);
        // With no unit from the host, only an identifier the table lists is paid.
        paid.units.clear();
        assert_eq!(direct(&later, &paid), Some(amount("5.01", "usdt")));
        assert_eq!(direct(&IdentifierTable::current(), &paid), None);
    }

    #[test]
    fn test_token_direct_needs_each_fee_asset_covered() {
        let mut gas = balance("5");
        gas.fees = vec![amount("0.0002", "eth")];
        gas.fee_balances = vec![amount("0.0001", "eth")];
        let legs = vec![leg("leg", "5", amount("5.1", "usdt"), None)];
        let mut paid = request(vec![gas], legs);
        assert_eq!(service_offer(direct_first(&paid)), "leg");
        paid.balances[0].fee_balances = vec![amount("0.0002", "eth")];
        assert!(matches!(direct_first(&paid), Route::Direct { .. }));
        // Two fees in one asset are owed together.
        paid.balances[0].fees.push(amount("0.0001", "eth"));
        assert_eq!(service_offer(direct_first(&paid)), "leg");
    }

    #[test]
    fn test_token_a_balance_of_another_asset_hides_no_balance_on_its_rail() {
        let mut eth = balance("9");
        eth.spendable = amount("9", "eth");
        let paid = request(vec![eth, balance("5")], vec![]);
        assert!(matches!(route(&paid), Route::Direct { .. }));
    }

    #[test]
    fn test_token_a_zero_fee_leaves_a_direct_route_priced() {
        let second = endpoint(
            "usdt-ethereum-address",
            "0x6666666666666666666666666666666666666666",
        );
        let mut cheap = balance("5");
        cheap.fees = vec![amount("0.01", "usdt"), amount("0", "eth")];
        let mut dear = balance("5");
        dear.rail = "ethereum".into();
        dear.fees = vec![amount("0.1", "usdt")];
        let mut paid = request(vec![dear, cheap], vec![]);
        paid.endpoints.push(second);
        let Route::Direct { rail, .. } = route(&paid) else {
            panic!("expected a direct route");
        };
        assert_eq!(rail, "arbitrum");
        // A non-zero fee in an unpriced asset still leaves the route unpriced.
        paid.balances[1].fees[1] = amount("0.0001", "eth");
        paid.balances[1].fee_balances = vec![amount("1", "eth")];
        let Route::Direct { rail, .. } = route(&paid) else {
            panic!("expected a direct route");
        };
        assert_eq!(rail, "ethereum");
    }

    #[test]
    fn test_token_a_fee_in_the_delivered_asset_keeps_a_cross_asset_quote() {
        let mut fee = leg("fee", "5", amount("0.00006", "btc"), None);
        fee.fees.push(amount("0.1", "usdt"));
        let found = candidates(&request(vec![], vec![fee.clone()]), Mode::Cheapest, NOW_MS);
        assert_eq!(found[0].0.spend.len(), 2);
        assert_eq!(service_offer(route(&request(vec![], vec![fee]))), "fee");
        // A fee in another asset funds nothing: a debit in the delivered asset must still cover
        // the delivery.
        let mut mixed = leg("mixed", "5", amount("4.99", "usdt"), None);
        mixed.debit.push(amount("0.00001", "btc"));
        assert!(matches!(
            route(&request(vec![], vec![mixed])),
            Route::None { .. }
        ));
        // A zero fee leaves the spend as it is, and a fee in the debit's asset joins it.
        let mut zero = leg("zero", "5", amount("5.1", "usdt"), None);
        zero.fees = vec![amount("0", "eth"), amount("0.1", "usdt")];
        let found = candidates(&request(vec![], vec![zero]), Mode::Cheapest, NOW_MS);
        assert_eq!(found[0].0.spend, vec![amount("5.2", "usdt")]);
        let mut short = leg("short", "5", amount("4.99", "usdt"), None);
        short.fees.push(amount("0.0001", "eth"));
        assert!(matches!(
            route(&request(vec![], vec![short])),
            Route::None { .. }
        ));
    }

    #[test]
    fn test_token_a_change_of_hex_case_keeps_the_route_id() {
        let upper = endpoint(
            "usdt-arbitrum-address",
            "0xABCDEF1111111111111111111111111111111111",
        );
        let lower = endpoint(
            "usdt-arbitrum-address",
            "0xabcdef1111111111111111111111111111111111",
        );
        let mut paid = request(vec![balance("5")], vec![]);
        let prefix = endpoint(
            "usdt-arbitrum-address",
            "0XABCDEF1111111111111111111111111111111111",
        );
        assert_eq!(destination(&prefix), destination(&lower));
        let linea = |payload: &str| destination(&endpoint("eth-linea-address", payload));
        assert_eq!(
            linea("0xABCDEF1111111111111111111111111111111111"),
            linea("0xabcdef1111111111111111111111111111111111")
        );
        paid.endpoints = vec![upper, lower];
        let Route::Direct { route_id, .. } = route(&paid) else {
            panic!("expected a direct route");
        };
        paid.excluded_routes = vec![route_id];
        assert!(matches!(route(&paid), Route::None { .. }));
        // A hex address on any rail folds its case; another format, or a hex string that is no
        // such address, keeps it.
        let custom = |payload: &str| destination(&endpoint("usdt-custom-address", payload));
        assert_eq!(
            custom("0xABCDEF1111111111111111111111111111111111"),
            custom("0xabcdef1111111111111111111111111111111111")
        );
        let reference = |payload: &str| destination(&endpoint("usdt-custom-reference", payload));
        assert_ne!(
            reference("0xABCDEF1111111111111111111111111111111111"),
            reference("0xabcdef1111111111111111111111111111111111")
        );
        let short = |payload: &str| destination(&endpoint("usdt-arbitrum-address", payload));
        assert_ne!(short("0xABCD"), short("0xabcd"));
        // Base58, such as a Tron address, keeps its case.
        let tron = |payload: &str| destination(&endpoint("usdt-tron-address", payload));
        assert_ne!(tron("TAbc"), tron("Tabc"));
    }

    #[test]
    fn test_token_leaves_out_legs_with_unlisted_trust_labels() {
        let mut assumed = leg("assumed", "5", amount("5.1", "usdt"), None);
        assumed.trust_labels = vec!["custom-assumption".into()];
        let mut paid = request(vec![], vec![assumed]);
        assert!(matches!(route(&paid), Route::None { .. }));
        paid.trust.allowed_trust = vec!["custom-assumption".into()];
        assert_eq!(service_offer(route(&paid)), "assumed");
        // A via label needs its own allowlist, and the leg's new_party reaches its candidate.
        paid.service_legs[0].via = vec!["some-bridge".into()];
        paid.service_legs[0].new_party = true;
        assert!(matches!(route(&paid), Route::None { .. }));
        paid.trust.allowed_via = vec!["some-bridge".into()];
        let found = candidates(&paid, Mode::Cheapest, NOW_MS);
        assert!(found[0].0.new_party);
        // An operator leg is below a floor of hash above 1 usdt, and admitted at or below it.
        paid.trust.atomicity_floors = vec![crate::AtomicityFloor {
            above: amount("1", "usdt"),
            atomicity_min: Atomicity::Hash,
        }];
        assert!(matches!(route(&paid), Route::None { .. }));
        paid.trust.atomicity_floors[0].above = amount("5", "usdt");
        assert_eq!(service_offer(route(&paid)), "assumed");
        // A leg that claims direct atomicity is left out.
        paid.service_legs[0].atomicity = Atomicity::Direct;
        assert!(matches!(route(&paid), Route::None { .. }));
        // The default floor leaves out a fiat_attested leg.
        paid.service_legs[0].atomicity = Atomicity::FiatAttested;
        assert!(matches!(route(&paid), Route::None { .. }));
    }

    #[test]
    fn test_token_a_logged_route_never_prints_the_destination() {
        let paid = request(vec![balance("5")], vec![]);
        let picked = route(&paid);
        let Route::Direct { route_id, .. } = &picked else {
            panic!("expected a direct route");
        };
        let digest = route_id.rsplit_once('/').unwrap().1.to_owned();
        let failed = Request {
            excluded_routes: vec![route_id.clone()],
            ..paid
        };
        for logged in [format!("{picked:?}"), format!("{failed:?}")] {
            assert!(!logged.contains(&digest));
            assert!(!logged.contains("0x1111"));
        }
    }
}
