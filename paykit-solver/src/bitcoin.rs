//! Bitcoin rail checks and candidates, moved from bitkit-core's `paykit_route` module.
//!
//! [`candidates`] turns what a wallet can spend into ranked-ready [`Candidate`]s for paying a
//! Payee's Bitcoin endpoints: one per direct balance (Lightning, on chain) that can pay a
//! payable endpoint, and one per service leg that delivers the amount, rounded up to a whole
//! satoshi, to a published on-chain endpoint, such as a withdrawal from a balance the wallet holds
//! with a service.
//! [`route_payment`] ranks them and returns the route the review screen shows.
//!
//! Which identifiers are Bitcoin's, the network each names and the smallest unit each is paid in
//! come from the normative identifier facts table ([`crate::identifiers`]): an endpoint whose
//! identifier it doesn't list is never paid. An on-chain identifier names the network the apps
//! publish for (`bitcoin`, `testnet`, `signet`, `regtest`), so an endpoint for another network is
//! never paid. Testnet4 has neither a rail nor a BOLT11 currency, so a Testnet4 wallet routes
//! nothing.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use lightning_invoice::{Bolt11Invoice, Currency};
use paykit_lib::{
    Asset, Decimal, PaymentAmount, PaymentEndpointIdentifier, PaymentEndpointPayload,
};

use crate::destination::destination;
use crate::identifiers::{IdentifierFacts, IdentifierTable};
use crate::rank::{
    fits_deadline, rank, route_id, Atomicity, Candidate, Group, LoggedRouteId, Mode, Policy,
    SolverError, TrustPolicy,
};

pub use ::bitcoin::Network;

/// Seconds this adapter counts for one Bitcoin confirmation in an expected time: the expected
/// block interval.
pub const BITCOIN_CONFIRMATION_S: u64 = 600;

/// Lightning endpoint formats in the order a wallet pays them when several can: an invoice for
/// the exact amount first, then an offer, then an LNURL.
const LIGHTNING_PREFERENCE: [&str; 3] = ["bolt11", "bolt12", "lnurl"];

/// On-chain address types in the order a wallet pays them when several are published.
const ONCHAIN_PREFERENCE: [&str; 4] = ["p2tr", "p2wpkh", "p2sh", "p2pkh"];

/// A Payment Endpoint the Payee published: its Payment Endpoint Identifier, such as
/// `btc-lightning-bolt11` or `btc-bitcoin-p2tr`, and the payload a payer pays to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// The Payment Endpoint Identifier.
    pub identifier: PaymentEndpointIdentifier,
    /// The Payment Endpoint Payload: an invoice, an LNURL or an address. Its `Debug` shows only
    /// its size, so a logged route never prints the destination.
    pub payload: PaymentEndpointPayload,
    /// `false` when the Payee gave the endpoint for one payment: a Private Payment List entry
    /// with `single_use: true`, a one-time Payment Request's endpoint, or a recurring Request's
    /// per-period endpoint (`per_period_endpoints: true`). `true` otherwise, including a reusable
    /// Private Payment List entry and a recurring Request's `payment_endpoints` without
    /// `per_period_endpoints`, which serve every period.
    pub reusable: bool,
    /// The App ID of the Payee's app that published it.
    pub app_id: String,
}

/// A balance the wallet pays a rail from directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectBalance {
    /// What the wallet can pay, net of the fees a payment of the amount costs, in millisatoshis.
    pub spendable_msat: u64,
    /// The fees a payment of the amount costs from this balance, in millisatoshis.
    pub fee_msat: u64,
    /// Expected seconds to the Payee's settlement evidence: a few seconds over Lightning,
    /// [`BITCOIN_CONFIRMATION_S`] per awaited confirmation on chain.
    pub eta_s: Option<u64>,
}

/// A one-leg route through a service the wallet holds a balance on, such as a withdrawal to the
/// Payee's on-chain address. The wallet quotes it with that service's engine and runs it, and
/// quotes it only when the first candidate without it does not end discovery (see
/// [`Request::service_legs`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceLeg {
    /// The service, such as `spark`.
    pub service: String,
    /// The service's name for the quoted offer, such as a withdrawal speed tier, so two quotes
    /// from one service to one endpoint get their own `route_id`s.
    pub offer: String,
    /// The Payee endpoint the service delivers to. It must be one the Payee published.
    pub endpoint: Endpoint,
    /// What the Payee receives.
    pub delivered_sat: u64,
    /// What the wallet's balance on the service is debited.
    pub debit_sat: u64,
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
    /// wallet already holds a balance with (solver-modes Section 2).
    pub new_party: bool,
    /// The leg's named trust assumptions beyond its atomicity class; each must be in
    /// [`TrustPolicy::allowed_trust`].
    pub trust_labels: Vec<String>,
    /// The external networks the service uses inside the leg; each must be in
    /// [`TrustPolicy::allowed_via`].
    pub via: Vec<String>,
}

/// What the wallet knows when it pays a Payee's Bitcoin endpoints. Its `Debug` leaves out the
/// destination's digest in each excluded `route_id`.
#[derive(Clone, PartialEq, Eq)]
pub struct Request {
    /// What the Payee must receive, in millisatoshis. Lightning pays it to the millisatoshi; on
    /// chain and through a service leg it is rounded up once to a whole satoshi (Paykit spec 7.2,
    /// solver-modes Section 2), so 50,000.1 sats is paid as 50,001.
    pub amount_msat: u64,
    /// All of the Payee's current Payment Endpoints. Pass the full list: the solver picks the
    /// endpoint, checking BOLT11 invoices and BOLT12 offers for network, expiry and amount.
    pub endpoints: Vec<Endpoint>,
    /// The wallet's Lightning balance, its balances that pay Lightning directly included.
    pub lightning: Option<DirectBalance>,
    /// The wallet's on-chain balance.
    pub onchain: Option<DirectBalance>,
    /// Service legs, each already quoted. Quote them only when the first of [`candidates`] for
    /// the request without them, as [`crate::rank`] orders them, does not end discovery in the
    /// mode ([`crate::ends_discovery`]): a quote that carries the Payee's address and amount is a
    /// request for quote, which solver-modes Section 3 item 2 sends only then, so quoting early
    /// tells the service about a payment Lightning or on chain would have made directly.
    pub service_legs: Vec<ServiceLeg>,
    /// When the payment must have settled, in milliseconds since the Unix epoch; `None` when
    /// it has no deadline.
    pub deadline_ms: Option<u64>,
    /// The `route_id`s of routes whose attempts already failed for this payment.
    pub excluded_routes: Vec<String>,
    /// Gate 3's atomicity floors and the `trust` and `via` labels the wallet accepts
    /// (solver-modes Section 3.1): a candidate it doesn't admit is left out.
    pub trust: TrustPolicy,
}

/// The route the solver picked. Its `Debug` leaves out the destination's digest in `route_id`.
#[derive(Clone, PartialEq, Eq)]
pub enum Route {
    /// The wallet pays this endpoint from its own balance.
    Direct {
        /// The endpoint.
        endpoint: Endpoint,
        /// What the payment transfers to the endpoint, in millisatoshis: the request's amount,
        /// rounded up to a whole satoshi on chain.
        amount_msat: u64,
        /// The fees the payment costs, in millisatoshis.
        fee_msat: u64,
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
            .field("amount_msat", &self.amount_msat)
            .field("endpoints", &self.endpoints)
            .field("lightning", &self.lightning)
            .field("onchain", &self.onchain)
            .field("service_legs", &self.service_legs)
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
                amount_msat,
                fee_msat,
                route_id,
            } => f
                .debug_struct("Direct")
                .field("endpoint", endpoint)
                .field("amount_msat", amount_msat)
                .field("fee_msat", fee_msat)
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

/// The rail segment of an on-chain Payment Endpoint Identifier for `network`, as the apps publish
/// it; `None` for Testnet4, which has no rail.
pub fn network_label(network: Network) -> Option<&'static str> {
    match network {
        Network::Bitcoin => Some("bitcoin"),
        Network::Regtest => Some("regtest"),
        Network::Signet => Some("signet"),
        Network::Testnet => Some("testnet"),
        _ => None,
    }
}

/// The normative facts of a `btc` endpoint's identifier
/// (`specs/payment-endpoint-identifier.md` Section 7); `None` for an identifier the table does not
/// list, which no candidate pays.
fn facts(endpoint: &Endpoint) -> Option<&'static IdentifierFacts> {
    IdentifierTable::current()
        .lookup(&endpoint.identifier)
        .filter(|facts| facts.asset == "btc")
}

/// The facts of a Lightning endpoint's identifier: one that names no network, on the `lightning`
/// rail.
fn lightning_facts(endpoint: &Endpoint) -> Option<&'static IdentifierFacts> {
    facts(endpoint).filter(|facts| facts.network.is_none() && facts.rail() == "lightning")
}

/// The facts of an on-chain endpoint's identifier for `network`: one that names that network.
fn onchain_facts(endpoint: &Endpoint, network: Network) -> Option<&'static IdentifierFacts> {
    let named = network_label(network)?;
    facts(endpoint).filter(|facts| facts.network == Some(named))
}

/// `amount_msat` rounded up once to the smallest unit of the identifier (Paykit spec 7.2 step 1),
/// in millisatoshis: unchanged over Lightning, a whole satoshi on chain. `None` for a unit finer
/// than a millisatoshi.
fn paid_msat(amount_msat: u64, facts: &IdentifierFacts) -> Option<u128> {
    let step = 10u128.checked_pow(11u32.checked_sub(facts.unit)?)?;
    u128::from(amount_msat).div_ceil(step).checked_mul(step)
}

/// The invoice currency of `network`, spelled out: `Currency::from` has no Testnet4 arm, so it
/// panics in debug builds and reads Testnet4 as Regtest in release.
fn invoice_currency(network: Network) -> Option<Currency> {
    match network {
        Network::Bitcoin => Some(Currency::Bitcoin),
        Network::Testnet => Some(Currency::BitcoinTestnet),
        Network::Signet => Some(Currency::Signet),
        Network::Regtest => Some(Currency::Regtest),
        _ => None,
    }
}

/// Whether a Lightning endpoint can be paid `amount_msat` at `now_ms`, in milliseconds since the
/// Unix epoch. A BOLT11 invoice or a BOLT12 offer must be for the wallet's network, unexpired,
/// and amountless or for exactly the amount; an offer priced in a currency is not paid, as its
/// amount can't be checked here. An LNURL is only checked for a payload, since checking it needs a
/// network call.
pub fn lightning_payable(
    endpoint: &Endpoint,
    amount_msat: u64,
    network: Network,
    now_ms: u64,
) -> bool {
    let Some(currency) = invoice_currency(network) else {
        return false;
    };
    match lightning_facts(endpoint).map(IdentifierFacts::format) {
        Some("lnurl") => !endpoint.payload.as_str().trim().is_empty(),
        Some("bolt12") => bolt12_payable(endpoint.payload.as_str(), amount_msat, network, now_ms),
        Some("bolt11") => {
            let Ok(invoice) = Bolt11Invoice::from_str(endpoint.payload.as_str().trim()) else {
                return false;
            };
            invoice.currency() == currency
                && !invoice.would_expire(Duration::from_millis(now_ms))
                && invoice
                    .amount_milli_satoshis()
                    .is_none_or(|msat| msat == amount_msat)
        }
        _ => false,
    }
}

/// The even offer record types this module reads or knows (BOLT 12, offers): an even type not
/// listed is a field the payer must understand, so an offer with one is not paid.
const BOLT12_EVEN: [u64; 11] = [2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22];

/// Whether a BOLT12 offer can be paid `amount_msat` on `network` at `now_ms` (BOLT 12, offers,
/// reader requirements): it decodes, has only offer record types and no unknown even one, sets no
/// even feature bit, names an issuer key or a blinded path, lists the network's chain (Bitcoin
/// when it lists none) and has not passed its absolute expiry. It names no amount and no
/// maximum quantity, or exactly `amount_msat` with a description and no currency. This only
/// decides whether the offer may be ranked: the wallet's Lightning node checks the rest when it
/// pays, and an offer it refuses fails that attempt, whose route then goes in `excluded_routes`.
fn bolt12_payable(payload: &str, amount_msat: u64, network: Network, now_ms: u64) -> bool {
    let Some(records) = bolt12_records(payload) else {
        return false;
    };
    let known = records.iter().all(|(kind, _)| {
        let offer_type = *kind <= 79 || (1_000_000_000..=1_999_999_999).contains(kind);
        offer_type && (kind % 2 == 1 || BOLT12_EVEN.contains(kind))
    });
    let field = |kind: u64| records.iter().find(|(k, _)| *k == kind).map(|(_, v)| v);
    let features = field(12).is_none_or(|bits| bits.iter().all(|b| b & 0x55 == 0));
    let issuer = match field(22) {
        Some(key) => key.len() == 33 && ::bitcoin::secp256k1::PublicKey::from_slice(key).is_ok(),
        None => field(16).is_some_and(|paths| !paths.is_empty()),
    };
    let quantity = field(20).is_none_or(|max| truncated_u64(max).is_some());
    let chain = ::bitcoin::constants::ChainHash::using_genesis_block_const(network);
    let on_chain = match field(2) {
        Some(chains) => {
            chains.len() % 32 == 0 && chains.chunks(32).any(|c| c == chain.as_bytes().as_slice())
        }
        None => network == Network::Bitcoin,
    };
    let unexpired = match field(14) {
        Some(expiry) => truncated_u64(expiry).is_some_and(|secs| now_ms / 1_000 < secs),
        None => true,
    };
    let amount = match (field(6), field(8)) {
        (Some(_), _) => false,
        (None, Some(offered)) => {
            field(10).is_some() && truncated_u64(offered) == Some(amount_msat) && amount_msat > 0
        }
        (None, None) => field(20).is_none(),
    };
    known && features && issuer && quantity && on_chain && unexpired && amount
}

/// A BOLT12 string with its parts joined, or `None` when a `+` is misplaced: each `+` follows a
/// part directly and is followed by optional whitespace and the next part (BOLT 12, encoding).
/// Whitespace is ASCII only: tab, line feed, vertical tab, form feed, carriage return and space.
pub(crate) fn bolt12_joined(payload: &str) -> Option<String> {
    let space = |c: char| matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ');
    let mut parts = payload.trim_matches(space).split('+');
    let mut text = parts.next()?.to_owned();
    for part in parts {
        let part = part.trim_start_matches(space);
        if part.is_empty() || text.is_empty() || text.ends_with(space) {
            return None;
        }
        text.push_str(part);
    }
    Some(text)
}

/// The TLV records of a BOLT12 offer, in order, or `None` when it is not one: `lno1` and bech32
/// data without a checksum, all in one case, whose parts may be joined by `+` and whitespace,
/// whose padding bits are zero, and whose records have strictly increasing types and minimal
/// encodings.
fn bolt12_records(payload: &str) -> Option<Vec<(u64, Vec<u8>)>> {
    const CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    let text = bolt12_joined(payload)?;
    let mixed = text.bytes().any(|b| b.is_ascii_lowercase())
        && text.bytes().any(|b| b.is_ascii_uppercase());
    let text = text.to_ascii_lowercase();
    let data = text
        .strip_prefix("lno1")
        .filter(|data| !mixed && !data.is_empty())?;
    let mut bytes = vec![];
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in data.bytes() {
        let value = CHARSET.iter().position(|&x| x == c)?;
        acc = (acc << 5 | value as u32) & 0xfff;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
        }
    }
    if bytes.is_empty() || bits >= 5 || acc & ((1 << bits) - 1) != 0 {
        return None;
    }
    let mut records = vec![];
    let mut rest = bytes.as_slice();
    let mut last = None;
    while !rest.is_empty() {
        let (kind, after) = big_size(rest)?;
        let (len, after) = big_size(after)?;
        let len = usize::try_from(len)
            .ok()
            .filter(|len| *len <= after.len())?;
        if last.is_some_and(|last| kind <= last) {
            return None;
        }
        last = Some(kind);
        records.push((kind, after[..len].to_vec()));
        rest = &after[len..];
    }
    Some(records)
}

/// A BigSize integer and the bytes after it (BOLT 1), or `None` when it is cut short or not in
/// its shortest form.
fn big_size(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (&first, rest) = bytes.split_first()?;
    let (width, min) = match first {
        0xfd => (2, 0xfd),
        0xfe => (4, 0x1_0000),
        0xff => (8, 0x1_0000_0000),
        _ => return Some((u64::from(first), rest)),
    };
    let value = rest
        .get(..width)?
        .iter()
        .fold(0u64, |v, b| v << 8 | u64::from(*b));
    (value >= min).then(|| (value, &rest[width..]))
}

/// A truncated big-endian `u64` (BOLT 1 `tu64`): at most 8 bytes, with no leading zero byte.
fn truncated_u64(bytes: &[u8]) -> Option<u64> {
    (bytes.len() <= 8 && bytes.first() != Some(&0))
        .then(|| bytes.iter().fold(0u64, |v, b| v << 8 | u64::from(*b)))
}

/// The endpoints among `endpoints` whose identifier's facts `rail` finds, with a format in
/// `preference`, that `payable` accepts, best first: single-use before reusable, since both cost
/// the same from one balance, then in the order of `preference`.
fn ordered<'a>(
    endpoints: &'a [Endpoint],
    rail: impl Fn(&Endpoint) -> Option<&'static IdentifierFacts>,
    preference: &[&str],
    payable: impl Fn(&Endpoint) -> bool,
) -> Vec<&'a Endpoint> {
    let mut found: Vec<(bool, usize, &Endpoint)> = endpoints
        .iter()
        .filter_map(|e| {
            let format = rail(e)?.format();
            let rank = preference.iter().position(|kind| *kind == format)?;
            payable(e).then_some((e.reusable, rank, e))
        })
        .collect();
    found.sort_by_key(|(reusable, rank, _)| (*reusable, *rank));
    found.into_iter().map(|(_, _, e)| e).collect()
}

fn lightning_endpoints(
    endpoints: &[Endpoint],
    amount_msat: u64,
    network: Network,
    now_ms: u64,
) -> Vec<&Endpoint> {
    ordered(endpoints, lightning_facts, &LIGHTNING_PREFERENCE, |e| {
        lightning_payable(e, amount_msat, network, now_ms)
    })
}

fn onchain_endpoints(endpoints: &[Endpoint], network: Network) -> Vec<&Endpoint> {
    ordered(
        endpoints,
        |e| onchain_facts(e, network),
        &ONCHAIN_PREFERENCE,
        |e| onchain_payable(e, network),
    )
}

/// Whether an on-chain endpoint can be paid on `network`: the identifier facts table lists its
/// identifier for `network`, and its payload parses as an address for `network` of the type the
/// identifier names. A Taproot address must also carry a valid x-only output key.
pub fn onchain_payable(endpoint: &Endpoint, network: Network) -> bool {
    use ::bitcoin::{Address, AddressType};
    let expected = match onchain_facts(endpoint, network).map(IdentifierFacts::format) {
        Some("p2tr") => AddressType::P2tr,
        Some("p2wpkh") => AddressType::P2wpkh,
        Some("p2sh") => AddressType::P2sh,
        Some("p2pkh") => AddressType::P2pkh,
        _ => return false,
    };
    Address::from_str(endpoint.payload.as_str().trim())
        .ok()
        .and_then(|address| address.require_network(network).ok())
        .is_some_and(|address| {
            address.address_type() == Some(expected)
                && (expected != AddressType::P2tr || taproot_key_valid(&address))
        })
}

/// Whether a Taproot address's output key is a valid x-only public key: the address type only
/// checks the witness version and length, and funds sent to an invalid key are unspendable.
fn taproot_key_valid(address: &::bitcoin::Address) -> bool {
    address.witness_program().is_some_and(|program| {
        ::bitcoin::secp256k1::XOnlyPublicKey::from_slice(program.program().as_bytes()).is_ok()
    })
}

/// The Lightning endpoint the wallet pays: single-use before reusable, then BOLT11, BOLT12 and
/// LNURL in that order.
pub fn lightning_endpoint(
    endpoints: &[Endpoint],
    amount_msat: u64,
    network: Network,
    now_ms: u64,
) -> Option<&Endpoint> {
    lightning_endpoints(endpoints, amount_msat, network, now_ms)
        .into_iter()
        .next()
}

/// The on-chain endpoint for `network` the wallet pays: single-use before reusable, then in its
/// preferred address type order. Only an address [`onchain_payable`] accepts is paid.
pub fn onchain_endpoint(endpoints: &[Endpoint], network: Network) -> Option<&Endpoint> {
    onchain_endpoints(endpoints, network).into_iter().next()
}

/// `msat` millisatoshis as a BTC amount, scaled by 10^18. It fits: `u64::MAX` satoshis twice over
/// in millisatoshis is below 2^76, and 10^7 is below 2^24.
fn msats(msat: u128) -> PaymentAmount {
    PaymentAmount {
        value: Decimal::from_scaled(msat * 10_000_000),
        asset: btc(),
    }
}

fn btc() -> Asset {
    // A constant spelling that `Asset::new` accepts.
    #[allow(clippy::expect_used)]
    Asset::new("btc").expect("btc is a valid asset")
}

/// How long a quote must still hold to be used (capabilities-and-routing Gate 8).
pub(crate) const QUOTE_FRESHNESS_S: u64 = 5;

/// The candidates for paying `request`, each with the route it stands for: a direct candidate per
/// balance that covers the amount and reaches a payable endpoint, and a routed one per service leg
/// that delivers exactly the amount, rounded up to a whole satoshi, to an on-chain endpoint for
/// `network` the Payee published, with a quote that holds at least 5 s past `now_ms`, in
/// milliseconds since the Unix epoch. A candidate that misses `request.deadline_ms`, is in
/// `request.excluded_routes` or is not admitted by `request.trust` is left out.
pub fn candidates(request: &Request, network: Network, now_ms: u64) -> Vec<(Candidate, Route)> {
    let amount = request.amount_msat;
    let endpoints = &request.endpoints;
    let mut out = vec![];
    let direct = [
        (
            "lightning",
            lightning_endpoints(endpoints, amount, network, now_ms),
            &request.lightning,
            0,
        ),
        (
            "onchain",
            onchain_endpoints(endpoints, network),
            &request.onchain,
            1,
        ),
    ];
    for (rail, payable, balance, onchain_txs) in direct {
        let Some(balance) = balance else {
            continue;
        };
        // The best endpoint on the rail whose route has not already failed.
        let Some((endpoint, id)) = payable
            .into_iter()
            .map(|e| {
                let id = route_id("direct", rail, "", "", &e.app_id, &destination(e));
                (e, id)
            })
            .find(|(_, id)| !request.excluded_routes.contains(id))
        else {
            continue;
        };
        // What the endpoint is paid: the amount rounded up once to its identifier's smallest
        // unit, a millisatoshi over Lightning and a whole satoshi on chain.
        let Some(paid_msat) = facts(endpoint).and_then(|facts| paid_msat(amount, facts)) else {
            continue;
        };
        if u128::from(balance.spendable_msat) < paid_msat {
            continue;
        }
        let Ok(amount_msat) = u64::try_from(paid_msat) else {
            continue;
        };
        let gross_msat = paid_msat + u128::from(balance.fee_msat);
        let candidate = Candidate {
            route_id: id.clone(),
            group: Group::Direct,
            spend: vec![msats(gross_msat)],
            eta_s: balance.eta_s,
            atomicity: Atomicity::Direct,
            custodial: false,
            new_party: false,
            onchain_txs,
            reusable_endpoint: endpoint.reusable,
            trust_labels: vec![],
            via: vec![],
        };
        let route = Route::Direct {
            endpoint: endpoint.clone(),
            amount_msat,
            fee_msat: balance.fee_msat,
            route_id: id,
        };
        out.push((candidate, route));
    }
    for leg in &request.service_legs {
        let live = leg.valid_until_unix.is_none_or(|until| {
            until
                .checked_mul(1_000)
                .zip(now_ms.checked_add(QUOTE_FRESHNESS_S * 1_000))
                .is_some_and(|(until_ms, needed_ms)| until_ms >= needed_ms)
        });
        // What a leg delivers: the amount rounded up once to its endpoint's smallest unit, a
        // whole satoshi on chain.
        let owed_msat =
            onchain_facts(&leg.endpoint, network).and_then(|facts| paid_msat(amount, facts));
        if !endpoints.contains(&leg.endpoint)
            || !onchain_payable(&leg.endpoint, network)
            || owed_msat != Some(u128::from(leg.delivered_sat) * 1_000)
            || leg.debit_sat < leg.delivered_sat
            || !live
        {
            continue;
        }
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
            spend: vec![msats(u128::from(leg.debit_sat) * 1_000)],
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
    let requested = msats(u128::from(amount));
    out.retain(|(c, _)| {
        fits_deadline(now_ms, c.eta_s, request.deadline_ms)
            && !request.excluded_routes.contains(&c.route_id)
            && request.trust.admits(c, &requested)
    });
    out
}

/// The route for paying `request.amount_msat` in `mode` at `now_ms`: the first of
/// [`candidates`] as [`rank`] orders them, or [`Route::None`].
///
/// # Errors
///
/// [`SolverError::ZeroAmount`] for a zero amount, and [`SolverError::DuplicateRouteId`] when two
/// service legs share a service, offer and endpoint.
pub fn route_payment(
    request: &Request,
    mode: Mode,
    policy: &Policy,
    network: Network,
    now_ms: u64,
) -> Result<Route, SolverError> {
    if request.amount_msat == 0 {
        return Err(SolverError::ZeroAmount);
    }
    let mut found = candidates(request, network, now_ms);
    if found.is_empty() {
        return Ok(Route::None {
            reason: "No balance can reach an endpoint this Payee accepts.".into(),
        });
    }
    let ranked = rank(
        mode,
        &msats(u128::from(request.amount_msat)),
        &[],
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
    use ::bitcoin::hashes::{sha256, Hash as _};
    use ::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{InvoiceBuilder, PaymentSecret};

    const NOW: u64 = 1_000;
    const NOW_MS: u64 = NOW * 1_000;

    /// A signed invoice created at `NOW - 10` that expires `expiry_secs` later.
    fn bolt11(currency: Currency, amount_msat: Option<u64>, expiry_secs: u64) -> String {
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0xab; 32]).unwrap();
        let mut builder = InvoiceBuilder::new(currency)
            .payment_hash(sha256::Hash::from_byte_array([1u8; 32]))
            .payment_secret(PaymentSecret([2u8; 32]))
            .duration_since_epoch(Duration::from_secs(NOW - 10))
            .expiry_time(Duration::from_secs(expiry_secs))
            .min_final_cltv_expiry_delta(144)
            .description("paykit".into());
        if let Some(msat) = amount_msat {
            builder = builder.amount_milli_satoshis(msat);
        }
        builder
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
            .to_string()
    }

    /// An address of the network and type `identifier` names, from a key derived from `seed`.
    fn address(identifier: &str, seed: u8) -> String {
        use ::bitcoin::{Address, CompressedPublicKey};
        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[seed; 32])
            .unwrap()
            .public_key(&secp);
        let compressed = CompressedPublicKey(key);
        let mut parts = identifier.split('-').skip(1);
        let network = match parts.next().unwrap() {
            "bitcoin" => Network::Bitcoin,
            "testnet" => Network::Testnet,
            "signet" => Network::Signet,
            _ => Network::Regtest,
        };
        match parts.next().unwrap() {
            "p2tr" => Address::p2tr(&secp, key.x_only_public_key().0, None, network),
            "p2wpkh" => Address::p2wpkh(&compressed, network),
            "p2sh" => Address::p2shwpkh(&compressed, network),
            _ => Address::p2pkh(compressed, network),
        }
        .to_string()
    }

    fn regtest_chain() -> Vec<u8> {
        ::bitcoin::constants::ChainHash::using_genesis_block_const(Network::Regtest)
            .as_bytes()
            .to_vec()
    }

    /// A BOLT12 offer of `records`, each with a one-byte type and length, then an issuer key.
    fn offer(records: &[(u8, Vec<u8>)]) -> String {
        bare_offer(&[records, &[(22, issuer_key())]].concat())
    }

    /// A valid compressed public key, for `offer_issuer_id`.
    fn issuer_key() -> Vec<u8> {
        let secp = ::bitcoin::secp256k1::Secp256k1::new();
        let key = ::bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap();
        key.public_key(&secp).serialize().to_vec()
    }

    /// A BOLT12 offer of exactly `records`.
    fn bare_offer(records: &[(u8, Vec<u8>)]) -> String {
        let bytes: Vec<u8> = records
            .iter()
            .flat_map(|(kind, value)| {
                let mut record = vec![*kind, value.len() as u8];
                record.extend(value);
                record
            })
            .collect();
        raw_offer(&bytes)
    }

    /// A BOLT12 offer of `bytes`, encoded as they are.
    fn raw_offer(bytes: &[u8]) -> String {
        const CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
        let (mut acc, mut bits, mut out) = (0u32, 0u32, String::from("lno1"));
        for &byte in bytes {
            acc = acc << 8 | u32::from(byte);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                out.push(CHARSET[((acc >> bits) & 31) as usize] as char);
            }
        }
        if bits > 0 {
            out.push(CHARSET[((acc << (5 - bits)) & 31) as usize] as char);
        }
        out
    }

    fn id(identifier: &str) -> PaymentEndpointIdentifier {
        PaymentEndpointIdentifier::new(identifier).unwrap()
    }

    fn pl(payload: &str) -> PaymentEndpointPayload {
        PaymentEndpointPayload::new(payload).unwrap()
    }

    fn endpoint(identifier: &str) -> Endpoint {
        let payload = match identifier {
            "btc-lightning-bolt11" => bolt11(Currency::Regtest, Some(20_000_000), 3_600),
            "btc-lightning-lnurl" => "lnurl1dp68gurn8ghj7".into(),
            "btc-lightning-bolt12" => offer(&[(2, regtest_chain())]),
            _ => address(identifier, 0xcd),
        };
        Endpoint {
            identifier: id(identifier),
            payload: pl(&payload),
            reusable: true,
            app_id: "paykit".into(),
        }
    }

    fn balance(spendable_sat: u64, fee_sat: u64) -> Option<DirectBalance> {
        Some(DirectBalance {
            spendable_msat: spendable_sat.saturating_mul(1_000),
            fee_msat: fee_sat * 1_000,
            eta_s: None,
        })
    }

    fn leg(identifier: &str, delivered: u64, debit: u64, until: u64) -> ServiceLeg {
        ServiceLeg {
            service: "spark".into(),
            offer: format!("{debit}-{until}"),
            endpoint: endpoint(identifier),
            delivered_sat: delivered,
            debit_sat: debit,
            atomicity: Atomicity::Operator,
            custodial: true,
            valid_until_unix: (until > 0).then_some(until),
            eta_s: None,
            new_party: false,
            trust_labels: vec![],
            via: vec![],
        }
    }

    /// Lightning costs 10 sats and on chain 500, as in today's wallets, where Lightning is
    /// cheaper whenever both can pay.
    fn request(endpoints: &[&str], lightning: u64, onchain: u64, legs: Vec<ServiceLeg>) -> Request {
        Request {
            amount_msat: 20_000_000,
            endpoints: endpoints.iter().map(|id| endpoint(id)).collect(),
            lightning: balance(lightning, 10),
            onchain: balance(onchain, 500),
            service_legs: legs,
            deadline_ms: None,
            excluded_routes: vec![],
            trust: TrustPolicy::default(),
        }
    }

    fn route(request: Request) -> Route {
        route_payment(
            &request,
            Mode::Cheapest,
            &Policy::default(),
            Network::Regtest,
            NOW_MS,
        )
        .unwrap()
    }

    fn direct(identifier: &str, fee_sat: u64) -> Route {
        let endpoint = endpoint(identifier);
        let rail = if identifier.starts_with("btc-lightning") {
            "lightning"
        } else {
            "onchain"
        };
        Route::Direct {
            route_id: route_id("direct", rail, "", "", "paykit", &destination(&endpoint)),
            endpoint,
            amount_msat: 20_000_000,
            fee_msat: fee_sat * 1_000,
        }
    }

    #[test]
    fn test_route_lightning_first_then_the_preferred_onchain_endpoint() {
        let all = [
            "btc-regtest-p2pkh",
            "btc-bitcoin-p2tr",
            "btc-regtest-p2wpkh",
            "btc-lightning-lnurl",
            "btc-lightning-bolt11",
        ];
        assert_eq!(
            route(request(&all, 20_000, 20_000, vec![])),
            direct("btc-lightning-bolt11", 10)
        );
        assert_eq!(
            route(request(&all[..4], 20_000, 0, vec![])),
            direct("btc-lightning-lnurl", 10)
        );
        assert_eq!(
            route(request(&all, 19_999, 20_000, vec![])),
            direct("btc-regtest-p2wpkh", 500)
        );
    }

    #[test]
    fn test_route_pays_a_bolt12_offer_between_an_invoice_and_an_lnurl() {
        let all = [
            "btc-lightning-lnurl",
            "btc-lightning-bolt12",
            "btc-lightning-bolt11",
        ];
        assert_eq!(
            route(request(&all, 20_000, 0, vec![])),
            direct("btc-lightning-bolt11", 10)
        );
        assert_eq!(
            route(request(&all[..2], 20_000, 0, vec![])),
            direct("btc-lightning-bolt12", 10)
        );
        let at = |payload: String, network| {
            let endpoint = Endpoint {
                identifier: id("btc-lightning-bolt12"),
                payload: pl(&payload),
                reusable: true,
                app_id: "paykit".into(),
            };
            lightning_payable(&endpoint, 20_000_000, network, NOW_MS)
        };
        let regtest = || (2u8, regtest_chain());
        // Its case is one, either one, and a change of it keeps the route ID; parts may be
        // joined by `+`.
        let plain = offer(&[regtest()]);
        assert!(at(plain.to_uppercase(), Network::Regtest));
        let upper = Endpoint {
            identifier: id("btc-lightning-bolt12"),
            payload: pl(&plain.to_uppercase()),
            reusable: true,
            app_id: "paykit".into(),
        };
        assert_eq!(
            destination(&upper),
            destination(&endpoint("btc-lightning-bolt12"))
        );
        let (head, tail) = plain.split_at(20);
        assert!(at(format!("{head}+\n {tail}"), Network::Regtest));
        assert_eq!(
            destination(&Endpoint {
                identifier: id("btc-lightning-bolt12"),
                payload: pl(&format!("{head}+\n {tail}")),
                reusable: true,
                app_id: "paykit".into(),
            }),
            destination(&endpoint("btc-lightning-bolt12"))
        );
        for misplaced in [
            format!("{head} + {tail}"),
            format!("{head}++{tail}"),
            format!("{head}{tail}+"),
            format!("+{head}{tail}"),
            // Only ASCII whitespace may follow a `+`: not a no-break space.
            format!("{head}+\u{a0}{tail}"),
        ] {
            assert!(!at(misplaced, Network::Regtest));
        }
        let mixed = format!("{}{}", head.to_uppercase(), tail);
        assert!(!at(mixed, Network::Regtest));
        // Another network's chain, or none on regtest, is not paid; none means Bitcoin.
        assert!(!at(plain.clone(), Network::Signet));
        let described = || offer(&[(10, b"coffee".to_vec())]);
        assert!(!at(described(), Network::Regtest));
        assert!(at(described(), Network::Bitcoin));
        // The exact amount, in msat, with a description, or none; a currency price is never paid.
        let tu64 = |v: u64| {
            let bytes = v.to_be_bytes();
            bytes[v.leading_zeros() as usize / 8..].to_vec()
        };
        let amount = |msat: u64| (8u8, tu64(msat));
        let coffee = || (10u8, b"coffee".to_vec());
        let priced = |msat: u64| offer(&[regtest(), amount(msat), coffee()]);
        assert!(at(priced(20_000_000), Network::Regtest));
        assert!(!at(priced(19_000_000), Network::Regtest));
        assert!(!at(
            offer(&[regtest(), amount(20_000_000)]),
            Network::Regtest
        ));
        // A maximum quantity needs an amount, and its shortest form.
        assert!(!at(
            offer(&[regtest(), amount(20_000_000), coffee(), (20, vec![0, 2])]),
            Network::Regtest
        ));
        assert!(!at(offer(&[regtest(), (20, vec![2])]), Network::Regtest));
        assert!(at(
            offer(&[regtest(), amount(20_000_000), coffee(), (20, vec![2])]),
            Network::Regtest
        ));
        let usd = (6u8, b"USD".to_vec());
        assert!(!at(
            offer(&[regtest(), usd, amount(20_000_000), coffee()]),
            Network::Regtest
        ));
        // It names its issuer by a valid key or a blinded path.
        assert!(!at(bare_offer(&[regtest()]), Network::Regtest));
        assert!(!at(
            bare_offer(&[regtest(), (22, vec![4; 33])]),
            Network::Regtest
        ));
        assert!(at(
            bare_offer(&[regtest(), (16, vec![1; 40])]),
            Network::Regtest
        ));
        // A malformed key is refused even beside a path, and so is an uncompressed one.
        assert!(!at(
            bare_offer(&[regtest(), (16, vec![1; 40]), (22, vec![4; 33])]),
            Network::Regtest
        ));
        let secp = ::bitcoin::secp256k1::Secp256k1::new();
        let uncompressed = ::bitcoin::secp256k1::SecretKey::from_slice(&[7; 32])
            .unwrap()
            .public_key(&secp)
            .serialize_uncompressed()
            .to_vec();
        assert!(!at(
            bare_offer(&[regtest(), (22, uncompressed)]),
            Network::Regtest
        ));
        // An unknown even record or even feature bit is a field the payer must understand.
        assert!(!at(offer(&[(0, vec![]), regtest()]), Network::Regtest));
        assert!(at(
            bare_offer(&[regtest(), (22, issuer_key()), (23, vec![1])]),
            Network::Regtest
        ));
        assert!(!at(
            bare_offer(&[regtest(), (22, issuer_key()), (24, vec![1])]),
            Network::Regtest
        ));
        assert!(!at(
            bare_offer(&[regtest(), (22, issuer_key()), (80, vec![1])]),
            Network::Regtest
        ));
        assert!(at(offer(&[regtest(), (12, vec![0x02])]), Network::Regtest));
        assert!(!at(offer(&[regtest(), (12, vec![0x01])]), Network::Regtest));
        // An absolute expiry in seconds, which must be after now.
        let expiry = |secs: u64| (14u8, tu64(secs));
        assert!(at(offer(&[regtest(), expiry(NOW + 1)]), Network::Regtest));
        assert!(!at(offer(&[regtest(), expiry(NOW)]), Network::Regtest));
        // An invoice, a bare prefix, a cut record, records out of order and non-bech32 text are
        // no offers.
        let mut cut = offer(&[regtest()]);
        cut.truncate(cut.len() - 8);
        let unordered = offer(&[amount(20_000_000), regtest()]);
        // A leading zero byte in an amount, or a BigSize longer than it needs, is no offer.
        let padded = offer(&[regtest(), (8, vec![0, 1]), coffee()]);
        // Type 2 written as 0xfd 0x00 0x02, which BigSize forbids.
        let long_type = raw_offer(
            &[
                [0xfd, 0x00, 0x02, 32].as_slice(),
                &regtest_chain(),
                &[22, 33],
                &issuer_key(),
            ]
            .concat(),
        );
        // Leftover padding: one more character after a whole offer.
        let extra = format!("{}q", offer(&[regtest()]));
        for bad in [
            "lnbc1".into(),
            "lno1".into(),
            " ".into(),
            cut,
            unordered,
            padded,
            long_type,
            extra,
            "lno1q".into(),
            "lno1bio".into(),
        ] {
            assert!(!at(bad, Network::Regtest));
        }
        // Testnet4 pays no Lightning endpoint.
        assert!(!at(plain, Network::Testnet4));
    }

    #[test]
    fn test_route_leaves_out_legs_with_unlisted_labels_or_below_a_floor() {
        let mut bridged = leg("btc-regtest-p2wpkh", 20_000, 20_001, 0);
        bridged.via = vec!["unknown-bridge".into()];
        let mut paid = request(&["btc-regtest-p2wpkh"], 0, 0, vec![bridged]);
        assert!(matches!(route(paid.clone()), Route::None { .. }));
        paid.trust.allowed_via = vec!["unknown-bridge".into()];
        assert!(matches!(route(paid.clone()), Route::Service { .. }));
        // So with an unlisted trust label, until the wallet lists it.
        paid.service_legs[0].trust_labels = vec!["operator-kyc".into()];
        assert!(matches!(route(paid.clone()), Route::None { .. }));
        paid.trust.allowed_trust = vec!["operator-kyc".into()];
        assert!(matches!(route(paid.clone()), Route::Service { .. }));
        // A leg that claims direct atomicity is left out.
        paid.service_legs[0].atomicity = Atomicity::Direct;
        assert!(matches!(route(paid.clone()), Route::None { .. }));
        paid.service_legs[0].atomicity = Atomicity::Operator;
        // An operator leg is below a floor of hash above 10,000 sats.
        paid.trust.atomicity_floors = vec![crate::AtomicityFloor {
            above: msats(10_000_000),
            atomicity_min: Atomicity::Hash,
        }];
        assert!(matches!(route(paid), Route::None { .. }));
    }

    #[test]
    fn test_route_carries_a_service_leg_new_party() {
        let mut public = leg("btc-regtest-p2wpkh", 20_000, 20_001, 0);
        public.new_party = true;
        let found = candidates(
            &request(&["btc-regtest-p2wpkh"], 0, 0, vec![public]),
            Network::Regtest,
            NOW_MS,
        );
        assert!(found[0].0.new_party);
    }

    #[test]
    fn test_route_cheaper_service_leg_wins_unless_direct_first() {
        let legs = vec![leg("btc-regtest-p2tr", 20_000, 20_001, 0)];
        let both = request(&["btc-regtest-p2tr"], 0, 20_000, legs);
        assert!(matches!(route(both.clone()), Route::Service { .. }));
        let direct_first = Policy {
            direct_first: true,
            ..Policy::default()
        };
        let picked = route_payment(
            &both,
            Mode::Cheapest,
            &direct_first,
            Network::Regtest,
            NOW_MS,
        );
        assert_eq!(picked, Ok(direct("btc-regtest-p2tr", 500)));
    }

    #[test]
    fn test_route_cheapest_live_leg_to_a_published_endpoint() {
        let legs = vec![
            leg("btc-regtest-p2wpkh", 20_000, 20_900, 0),
            leg("btc-regtest-p2wpkh", 20_000, 20_400, NOW + 5),
            leg("btc-regtest-p2tr", 20_000, 20_001, 0),
            leg("btc-regtest-p2wpkh", 20_000, 20_100, NOW + 4),
            leg("btc-regtest-p2wpkh", 19_000, 19_100, 0),
            leg("btc-regtest-p2wpkh", 20_000, 19_999, 0),
        ];
        let Route::Service { leg, .. } = route(request(&["btc-regtest-p2wpkh"], 0, 0, legs)) else {
            panic!("expected a service route");
        };
        assert_eq!(leg.debit_sat, 20_400);
    }

    #[test]
    fn test_route_ignores_legs_off_this_network_or_off_chain() {
        let legs = vec![
            leg("btc-bitcoin-p2tr", 20_000, 20_001, 0),
            leg("btc-lightning-bolt11", 20_000, 20_001, 0),
        ];
        let published = ["btc-bitcoin-p2tr", "btc-lightning-bolt11"];
        assert!(matches!(
            route(request(&published, 0, 0, legs)),
            Route::None { .. }
        ));
    }

    #[test]
    fn test_route_skips_bolt11_invoices_it_cannot_pay_now() {
        let unpayable = [
            bolt11(Currency::Bitcoin, Some(20_000_000), 3_600),
            bolt11(Currency::Regtest, Some(20_000_000), 5),
            bolt11(Currency::Regtest, Some(19_000_000), 3_600),
            "not an invoice".into(),
        ];
        for payload in unpayable {
            let mut request = request(&["btc-regtest-p2wpkh"], 20_000, 20_000, vec![]);
            request.endpoints.push(Endpoint {
                identifier: id("btc-lightning-bolt11"),
                payload: pl(&payload),
                reusable: true,
                app_id: "paykit".into(),
            });
            assert_eq!(route(request), direct("btc-regtest-p2wpkh", 500));
        }
        let mut amountless = request(&[], 20_000, 0, vec![]);
        amountless.endpoints.push(Endpoint {
            identifier: id("btc-lightning-bolt11"),
            payload: pl(&bolt11(Currency::Regtest, None, 3_600)),
            reusable: true,
            app_id: "paykit".into(),
        });
        assert!(matches!(route(amountless), Route::Direct { .. }));
        let mut empty_lnurl = request(&[], 20_000, 0, vec![]);
        empty_lnurl.endpoints.push(Endpoint {
            identifier: id("btc-lightning-lnurl"),
            payload: pl(" "),
            reusable: true,
            app_id: "paykit".into(),
        });
        assert!(matches!(route(empty_lnurl), Route::None { .. }));
    }

    #[test]
    fn test_route_ignores_legs_to_an_address_the_payee_did_not_publish() {
        let mut other = leg("btc-regtest-p2wpkh", 20_000, 20_001, 0);
        other.endpoint.payload = pl(&address("btc-regtest-p2wpkh", 0xef));
        assert!(matches!(
            route(request(&["btc-regtest-p2wpkh"], 0, 0, vec![other])),
            Route::None { .. }
        ));
    }

    #[test]
    fn test_route_onchain_endpoints_of_each_network_rail() {
        let rails = [
            (Network::Bitcoin, "btc-bitcoin-p2tr"),
            (Network::Testnet, "btc-testnet-p2tr"),
            (Network::Signet, "btc-signet-p2tr"),
            (Network::Regtest, "btc-regtest-p2tr"),
        ];
        let published: Vec<&str> = rails.iter().map(|(_, id)| *id).collect();
        for (network, id) in rails {
            let request = request(&published, 0, 20_000, vec![]);
            let picked = route_payment(
                &request,
                Mode::Cheapest,
                &Policy::default(),
                network,
                NOW_MS,
            )
            .unwrap();
            assert_eq!(picked, direct(id, 500));
        }
        // Testnet4 has no rail: no on-chain endpoint, leg or invoice of any other network is paid.
        let legs = vec![leg("btc-testnet-p2tr", 20_000, 20_001, 0)];
        let mut published = published;
        published.push("btc-lightning-lnurl");
        let mut request = request(&published, 20_000, 20_000, legs);
        for currency in [Currency::Regtest, Currency::BitcoinTestnet] {
            request.endpoints.push(Endpoint {
                identifier: id("btc-lightning-bolt11"),
                payload: pl(&bolt11(currency, None, 3_600)),
                reusable: true,
                app_id: "paykit".into(),
            });
        }
        let picked = route_payment(
            &request,
            Mode::Cheapest,
            &Policy::default(),
            Network::Testnet4,
            NOW_MS,
        )
        .unwrap();
        assert!(matches!(picked, Route::None { .. }));
    }

    #[test]
    fn test_route_explains_when_nothing_reaches_the_payee() {
        assert_eq!(
            route(request(&["btc-lightning-bolt11"], 19_999, 0, vec![])),
            Route::None {
                reason: "No balance can reach an endpoint this Payee accepts.".into()
            }
        );
        let zero = Request {
            amount_msat: 0,
            ..request(&["btc-regtest-p2wpkh"], 0, 20_000, vec![])
        };
        assert_eq!(
            route_payment(
                &zero,
                Mode::Cheapest,
                &Policy::default(),
                Network::Regtest,
                NOW_MS,
            ),
            Err(SolverError::ZeroAmount)
        );
    }

    #[test]
    fn test_route_fastest_and_most_private_pick_lightning_over_onchain() {
        let mut both = request(
            &["btc-lightning-bolt11", "btc-regtest-p2wpkh"],
            20_000,
            20_000,
            vec![],
        );
        both.lightning.as_mut().unwrap().eta_s = Some(5);
        both.onchain.as_mut().unwrap().eta_s = Some(600);
        for mode in [Mode::Fastest, Mode::MostPrivate] {
            let picked =
                route_payment(&both, mode, &Policy::default(), Network::Regtest, NOW_MS).unwrap();
            assert_eq!(picked, direct("btc-lightning-bolt11", 10), "{mode:?}");
        }
    }

    #[test]
    fn test_route_leaves_out_failed_routes_and_ones_past_the_deadline() {
        let mut both = request(
            &["btc-lightning-bolt11", "btc-regtest-p2wpkh"],
            20_000,
            20_000,
            vec![],
        );
        both.lightning.as_mut().unwrap().eta_s = Some(5);
        both.onchain.as_mut().unwrap().eta_s = Some(600);
        let failed = both.endpoints[0].clone();
        let lightning = route_id(
            "direct",
            "lightning",
            "",
            "",
            "paykit",
            &destination(&failed),
        );
        both.excluded_routes = vec![lightning];
        assert_eq!(route(both.clone()), direct("btc-regtest-p2wpkh", 500));
        // A replacement invoice is a new route.
        both.endpoints[0].payload = pl(&bolt11(Currency::Regtest, Some(20_000_000), 1_800));
        let Route::Direct { endpoint, .. } = route(both.clone()) else {
            panic!("expected the replacement invoice");
        };
        assert_eq!(endpoint.identifier.as_str(), "btc-lightning-bolt11");
        // The failed invoice in uppercase is still the failed route.
        both.endpoints[0].payload = pl(&failed.payload.as_str().to_uppercase());
        both.excluded_routes = vec![route_id(
            "direct",
            "lightning",
            "",
            "",
            "paykit",
            &destination(&failed),
        )];
        assert_eq!(route(both.clone()), direct("btc-regtest-p2wpkh", 500));
        both.endpoints[0] = failed;

        both.excluded_routes.clear();
        both.lightning = None;
        both.deadline_ms = Some(NOW_MS + 600_000);
        assert_eq!(route(both.clone()), direct("btc-regtest-p2wpkh", 500));
        both.deadline_ms = Some(NOW_MS + 599_999);
        assert!(matches!(route(both.clone()), Route::None { .. }));
        both.onchain.as_mut().unwrap().eta_s = None;
        both.deadline_ms = Some(u64::MAX);
        assert!(matches!(route(both), Route::None { .. }));
    }

    #[test]
    fn test_route_falls_back_to_the_next_endpoint_on_a_rail() {
        let mut request = request(
            &[
                "btc-lightning-bolt11",
                "btc-lightning-lnurl",
                "btc-regtest-p2tr",
            ],
            20_000,
            20_000,
            vec![],
        );
        let Route::Direct { route_id, .. } = route(request.clone()) else {
            panic!("expected a direct route");
        };
        request.excluded_routes = vec![route_id];
        assert_eq!(route(request.clone()), direct("btc-lightning-lnurl", 10));
        let blank = Endpoint {
            identifier: id("btc-regtest-p2wpkh"),
            payload: pl(" "),
            reusable: true,
            app_id: "paykit".into(),
        };
        request.lightning = None;
        request.endpoints.insert(0, blank);
        assert_eq!(route(request), direct("btc-regtest-p2tr", 500));
    }

    #[test]
    fn test_route_prefers_a_single_use_endpoint_on_a_rail() {
        let mut request = request(
            &["btc-regtest-p2tr", "btc-regtest-p2wpkh"],
            0,
            20_000,
            vec![],
        );
        request.endpoints[1].reusable = false;
        let Route::Direct { endpoint, .. } = route(request) else {
            panic!("expected a direct route");
        };
        assert_eq!(endpoint.identifier.as_str(), "btc-regtest-p2wpkh");
    }

    #[test]
    fn test_route_keeps_two_offers_of_one_service_apart() {
        let legs = vec![
            leg("btc-regtest-p2wpkh", 20_000, 20_400, 0),
            leg("btc-regtest-p2wpkh", 20_000, 20_100, 0),
        ];
        let Route::Service { leg, .. } = route(request(&["btc-regtest-p2wpkh"], 0, 0, legs)) else {
            panic!("expected a service route");
        };
        assert_eq!(leg.debit_sat, 20_100);
    }

    #[test]
    fn test_route_pays_a_millisat_amount_rounded_up_on_chain() {
        let mut request = request(&["btc-regtest-p2wpkh"], 20_001, 20_001, vec![]);
        request.amount_msat = 20_000_100;
        let mut exact = endpoint("btc-lightning-bolt11");
        exact.payload = pl(&bolt11(Currency::Regtest, Some(20_000_100), 3_600));
        assert!(lightning_payable(
            &exact,
            20_000_100,
            Network::Regtest,
            NOW_MS
        ));
        // The whole-sat invoice from `endpoint` is for 20,000 sats, not 20,000.1.
        let whole = endpoint("btc-lightning-bolt11");
        assert!(!lightning_payable(
            &whole,
            20_000_100,
            Network::Regtest,
            NOW_MS
        ));
        request.endpoints.push(whole);
        request.endpoints.push(exact.clone());
        let Route::Direct { endpoint: paid, .. } = route(request.clone()) else {
            panic!("expected the exact invoice");
        };
        assert_eq!(paid, exact);
        // A Lightning balance just short of 20,000.1 sats falls back to on chain, which pays the
        // amount rounded up to 20,001 sats.
        request.lightning.as_mut().unwrap().spendable_msat = 20_000_099;
        let Route::Direct {
            endpoint: paid,
            amount_msat,
            ..
        } = route(request.clone())
        else {
            panic!("expected on chain");
        };
        assert_eq!(paid.identifier.as_str(), "btc-regtest-p2wpkh");
        assert_eq!(amount_msat, 20_001_000);
        // Exactly 20,000.1 sats pays the invoice.
        request.lightning.as_mut().unwrap().spendable_msat = 20_000_100;
        assert!(matches!(
            route(request.clone()),
            Route::Direct {
                amount_msat: 20_000_100,
                ..
            }
        ));
        // On chain needs the rounded-up amount, and a service leg must deliver it.
        request.lightning = None;
        request.onchain.as_mut().unwrap().spendable_msat = 20_000_100;
        assert!(matches!(route(request.clone()), Route::None { .. }));
        request.service_legs = vec![
            leg("btc-regtest-p2wpkh", 20_000, 20_001, 0),
            leg("btc-regtest-p2wpkh", 20_001, 20_002, 0),
        ];
        let Route::Service { leg, .. } = route(request) else {
            panic!("expected the leg that delivers 20,001 sats");
        };
        assert_eq!(leg.delivered_sat, 20_001);
        assert!(!lightning_payable(
            &endpoint("btc-regtest-p2tr"),
            20_000_000,
            Network::Regtest,
            NOW_MS,
        ));
    }

    #[test]
    fn test_route_prices_the_largest_amounts_without_overflow() {
        let mut request = request(&["btc-regtest-p2wpkh"], 0, u64::MAX, vec![]);
        request.amount_msat = u64::MAX / 1_000 * 1_000;
        request.onchain.as_mut().unwrap().fee_msat = u64::MAX;
        assert!(matches!(route(request), Route::Direct { .. }));
    }

    #[test]
    fn test_route_pays_each_identifier_the_table_lists_at_its_unit() {
        // 20,000.1 sats, to an endpoint that names no amount.
        let pay = |endpoint: Endpoint, network| {
            let mut paid = request(&[], 30_000, 30_000, vec![]);
            paid.amount_msat = 20_000_100;
            paid.endpoints = vec![endpoint];
            route_payment(&paid, Mode::Cheapest, &Policy::default(), network, NOW_MS).unwrap()
        };
        let table = IdentifierTable::current();
        for facts in table.entries().filter(|facts| facts.asset == "btc") {
            let network = match facts.network {
                Some("bitcoin") => Network::Bitcoin,
                Some("testnet") => Network::Testnet,
                Some("signet") => Network::Signet,
                _ => Network::Regtest,
            };
            let mut endpoint = endpoint(facts.identifier);
            if facts.format() == "bolt11" {
                endpoint.payload = pl(&bolt11(Currency::Regtest, None, 3_600));
            }
            let Route::Direct { amount_msat, .. } = pay(endpoint, network) else {
                panic!("{} is not paid", facts.identifier);
            };
            // To the millisatoshi at unit 11, rounded up to a whole satoshi at unit 8.
            let expected = if facts.unit == 11 {
                20_000_100
            } else {
                20_001_000
            };
            assert_eq!(amount_msat, expected, "{}", facts.identifier);
        }
        // An identifier the table does not list is not paid, whatever its payload.
        for unlisted in ["btc-testnet4-p2tr", "btc-lightning-keysend"] {
            assert!(matches!(
                pay(endpoint(unlisted), Network::Regtest),
                Route::None { .. }
            ));
        }
    }

    #[test]
    fn test_route_pays_only_addresses_of_the_network_and_type_named() {
        let mut request = request(&["btc-regtest-p2wpkh"], 0, 20_000, vec![]);
        let bad = [
            "not an address".to_string(),
            address("btc-bitcoin-p2tr", 0xcd),
            address("btc-regtest-p2wpkh", 0xab),
            // A Taproot address whose output key is past the field size, so no key matches it.
            ::bitcoin::Address::from_witness_program(
                ::bitcoin::WitnessProgram::new(::bitcoin::WitnessVersion::V1, &[0xff; 32]).unwrap(),
                ::bitcoin::KnownHrp::Regtest,
            )
            .to_string(),
        ];
        for payload in bad {
            let mut malformed = endpoint("btc-regtest-p2tr");
            malformed.payload = pl(&payload);
            assert!(!onchain_payable(&malformed, Network::Regtest));
            request.endpoints.insert(0, malformed);
        }
        assert_eq!(route(request.clone()), direct("btc-regtest-p2wpkh", 500));
        // A service leg to a published but malformed address is not paid either.
        let legs = vec![ServiceLeg {
            endpoint: request.endpoints[0].clone(),
            ..leg("btc-regtest-p2tr", 20_000, 20_001, 0)
        }];
        let only_bad = Request {
            onchain: None,
            service_legs: legs,
            ..request
        };
        assert!(matches!(route(only_bad), Route::None { .. }));
    }

    #[test]
    fn test_route_counts_the_milliseconds_of_now() {
        let mut onchain = request(&["btc-regtest-p2wpkh"], 0, 20_000, vec![]);
        onchain.onchain.as_mut().unwrap().eta_s = Some(600);
        onchain.deadline_ms = Some(NOW_MS + 600_000);
        let at = |request: &Request, now_ms: u64| {
            route_payment(
                request,
                Mode::Cheapest,
                &Policy::default(),
                Network::Regtest,
                now_ms,
            )
            .unwrap()
        };
        assert!(matches!(at(&onchain, NOW_MS), Route::Direct { .. }));
        assert!(matches!(at(&onchain, NOW_MS + 1), Route::None { .. }));
        // A quote must hold 5 s past now, to the millisecond.
        let legs = vec![leg("btc-regtest-p2wpkh", 20_000, 20_001, NOW + 5)];
        let service = request(&["btc-regtest-p2wpkh"], 0, 0, legs);
        assert!(matches!(at(&service, NOW_MS), Route::Service { .. }));
        assert!(matches!(at(&service, NOW_MS + 1), Route::None { .. }));
        // `Some(0)` is a quote that expired at the epoch; only `None` never expires.
        let mut expired = service.clone();
        expired.service_legs[0].valid_until_unix = Some(0);
        assert!(matches!(at(&expired, NOW_MS), Route::None { .. }));
        expired.service_legs[0].valid_until_unix = None;
        assert!(matches!(at(&expired, NOW_MS), Route::Service { .. }));
        // An invoice that expires 5 s after now is payable until then, to the millisecond.
        let mut invoice = endpoint("btc-lightning-bolt11");
        invoice.payload = pl(&bolt11(Currency::Regtest, Some(20_000_000), 15));
        assert!(lightning_payable(
            &invoice,
            20_000_000,
            Network::Regtest,
            NOW_MS + 4_999
        ));
        assert!(!lightning_payable(
            &invoice,
            20_000_000,
            Network::Regtest,
            NOW_MS + 5_001
        ));
    }

    #[test]
    fn test_a_logged_route_never_prints_the_destination() {
        let picked = route(request(&["btc-regtest-p2wpkh"], 0, 20_000, vec![]));
        assert!(matches!(picked, Route::Direct { .. }));
        let address = address("btc-regtest-p2wpkh", 0xcd);
        let Route::Direct { route_id, .. } = &picked else {
            unreachable!()
        };
        let digest = route_id.rsplit_once('/').unwrap().1.to_owned();
        let failed = Request {
            excluded_routes: vec![route_id.clone()],
            ..request(&["btc-regtest-p2wpkh"], 0, 20_000, vec![])
        };
        let found = candidates(
            &request(&["btc-regtest-p2wpkh"], 0, 20_000, vec![]),
            Network::Regtest,
            NOW_MS,
        );
        assert!(!found.is_empty());
        for logged in [
            format!("{picked:?}"),
            format!("{failed:?}"),
            format!("{found:?}"),
        ] {
            assert!(!logged.contains(&address));
            assert!(!logged.contains(&digest));
        }
        assert!(format!("{picked:?}").contains("btc-regtest-p2wpkh/..."));
        let legs = vec![leg("btc-regtest-p2wpkh", 20_000, 20_100, 0)];
        let routed = route(request(&["btc-regtest-p2wpkh"], 0, 0, legs));
        let Route::Service { route_id, .. } = &routed else {
            unreachable!()
        };
        let digest = route_id.rsplit_once('/').unwrap().1;
        assert!(!format!("{routed:?}").contains(&address));
        assert!(!format!("{routed:?}").contains(digest));
    }
}
