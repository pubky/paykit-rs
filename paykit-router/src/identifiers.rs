//! Normative Payment Endpoint Identifier facts table (`specs/payment-endpoint-identifier.md`
//! Section 7).
//!
//! For automatic routing and amount rounding to agree across wallets, payer and payee share
//! versioned normative facts for each listed identifier: its canonical asset, smallest unit
//! (`Rail::fraction_digits` / `paykit_lib::amount_for_endpoint`), and network where the identifier
//! names one, along with informative settling proof-profile names (pending proof-profile
//! specifications under `specs/v0.2/`).
//!
//! An identifier that is missing from the table, or whose entry was introduced in a table version
//! newer than the reader supports, is ineligible for automatic routing; user-initiated
//! manual payments and Paykit spec 8.3 Allowances still work for any identifier the host's
//! payment method supports.

use paykit_lib::PaymentEndpointIdentifier;

/// Current version of the normative identifier facts table
/// (`specs/payment-endpoint-identifier.md` Section 7.3).
pub const IDENTIFIER_TABLE_VERSION: u32 = 1;

/// Settling proof profile for BOLT11 Lightning payments (and LNURL-pay resolved to BOLT11).
pub const PROOF_BITCOIN_BOLT11_PREIMAGE: &str = "bitcoin-bolt11-preimage";

/// Settling proof profile for BOLT12 Lightning payments.
pub const PROOF_BITCOIN_BOLT12_PREIMAGE: &str = "bitcoin-bolt12-preimage";

/// Settling proof profile for on-chain Bitcoin payments, which names the output script of the
/// address paid (`specs/bitcoin-payment-proofs.md`).
pub const PROOF_BITCOIN_ONCHAIN_SCRIPT: &str = "bitcoin-onchain-script";

/// Route proof profile carrying the delivered rail leg's settlement ID; accepted only when the
/// payee advertises it in `paykit-features/1` (`specs/payment-endpoint-identifier.md` Section 7.4).
pub const PROOF_ROUTED_FILL_V1: &str = "routed-fill-v1";

const DIRECT_BOLT11: &[&str] = &[PROOF_BITCOIN_BOLT11_PREIMAGE];
const DIRECT_BOLT12: &[&str] = &[PROOF_BITCOIN_BOLT12_PREIMAGE];
const DIRECT_ONCHAIN: &[&str] = &[PROOF_BITCOIN_ONCHAIN_SCRIPT];
const ROUTE_PROOFS_V1: &[&str] = &[PROOF_ROUTED_FILL_V1];

/// Normative facts for one Payment Endpoint Identifier (`specs/payment-endpoint-identifier.md`
/// Section 7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct IdentifierFacts {
    /// Exact Payment Endpoint Identifier string (compared byte-for-byte).
    pub identifier: &'static str,
    /// Table version (`>= 1`) in which this entry became normative.
    pub added_in: u32,
    /// Canonical lowercase asset code matching Paykit wire 1.2 (for example `"btc"`).
    pub asset: &'static str,
    /// Decimal fraction digits of the smallest unit (`0..=18`, matching
    /// `Rail::fraction_digits` and `paykit_lib::amount_for_endpoint`): `8` for satoshis,
    /// `11` for millisatoshis.
    pub unit: u32,
    /// Normative settlement network named by the identifier (`"bitcoin"`, `"testnet"`,
    /// `"signet"`, `"regtest"`), or `None` when the payload or rail fixes the network.
    pub network: Option<&'static str>,
    /// Informative direct rail proof profile names associated with this identifier
    /// (`specs/payment-endpoint-identifier.md` Section 7.2).
    pub direct_proofs: &'static [&'static str],
    /// Informative route proof profile names associated with this identifier, accepted only
    /// when advertised by the payee in `paykit-features/1`
    /// (`specs/payment-endpoint-identifier.md` Section 7.4).
    pub route_proofs: &'static [&'static str],
}

impl IdentifierFacts {
    /// The rail segment of the identifier, such as `lightning` or `bitcoin`
    /// (`specs/payment-endpoint-identifier.md` Section 5.2).
    pub(crate) fn rail(&self) -> &'static str {
        self.identifier.split('-').nth(1).unwrap_or_default()
    }

    /// The endpoint format segment of the identifier, such as `bolt11` or `p2tr`
    /// (`specs/payment-endpoint-identifier.md` Section 5.3).
    pub(crate) fn format(&self) -> &'static str {
        self.identifier.split('-').nth(2).unwrap_or_default()
    }

    /// Whether `proof_profile` settles a payment to this identifier given the payee's
    /// advertised route proof profiles from `paykit-features/1`
    /// (`specs/payment-endpoint-identifier.md` Section 7.4).
    pub fn accepts_proof(&self, proof_profile: &str, advertised_route_proofs: &[&str]) -> bool {
        if self.direct_proofs.contains(&proof_profile) {
            return true;
        }
        self.route_proofs.contains(&proof_profile)
            && advertised_route_proofs.contains(&proof_profile)
    }
}

/// Normative entries of table version 1 (`specs/payment-endpoint-identifier.md` Section 7.3).
/// USDT entries intentionally wait for Paykit v0.2's USDT proof profile.
const TABLE_V1: &[IdentifierFacts] = &[
    IdentifierFacts {
        identifier: "btc-lightning-bolt11",
        added_in: 1,
        asset: "btc",
        unit: 11,
        network: None,
        direct_proofs: DIRECT_BOLT11,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-lightning-bolt12",
        added_in: 1,
        asset: "btc",
        unit: 11,
        network: None,
        direct_proofs: DIRECT_BOLT12,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-lightning-lnurl",
        added_in: 1,
        asset: "btc",
        unit: 11,
        network: None,
        direct_proofs: DIRECT_BOLT11,
        route_proofs: ROUTE_PROOFS_V1,
    },
    // Bitcoin mainnet (`bitcoin`)
    IdentifierFacts {
        identifier: "btc-bitcoin-p2tr",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("bitcoin"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-bitcoin-p2wpkh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("bitcoin"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-bitcoin-p2sh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("bitcoin"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-bitcoin-p2pkh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("bitcoin"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    // Bitcoin testnet (`testnet`)
    IdentifierFacts {
        identifier: "btc-testnet-p2tr",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("testnet"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-testnet-p2wpkh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("testnet"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-testnet-p2sh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("testnet"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-testnet-p2pkh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("testnet"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    // Bitcoin signet (`signet`)
    IdentifierFacts {
        identifier: "btc-signet-p2tr",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("signet"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-signet-p2wpkh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("signet"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-signet-p2sh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("signet"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-signet-p2pkh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("signet"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    // Bitcoin regtest (`regtest`)
    IdentifierFacts {
        identifier: "btc-regtest-p2tr",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("regtest"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-regtest-p2wpkh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("regtest"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-regtest-p2sh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("regtest"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
    IdentifierFacts {
        identifier: "btc-regtest-p2pkh",
        added_in: 1,
        asset: "btc",
        unit: 8,
        network: Some("regtest"),
        direct_proofs: DIRECT_ONCHAIN,
        route_proofs: ROUTE_PROOFS_V1,
    },
];

/// Versioned view of the normative Payment Endpoint Identifier facts table
/// (`specs/payment-endpoint-identifier.md` Section 7).
///
/// Only entries with `added_in <= reader_version` are visible for automatic routing; missing
/// or newer entries return `None` from [`IdentifierTable::lookup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentifierTable {
    reader_version: u32,
    entries: &'static [IdentifierFacts],
}

impl Default for IdentifierTable {
    fn default() -> Self {
        Self::current()
    }
}

impl IdentifierTable {
    /// The current built-in normative table (version [`IDENTIFIER_TABLE_VERSION`]).
    pub const fn current() -> Self {
        Self {
            reader_version: IDENTIFIER_TABLE_VERSION,
            entries: TABLE_V1,
        }
    }

    /// A reader pinned to `reader_version`: entries whose `added_in > reader_version` are
    /// hidden and therefore ineligible for automatic routing
    /// (`specs/payment-endpoint-identifier.md` Section 7.1).
    pub const fn at_version(reader_version: u32) -> Self {
        Self {
            reader_version,
            entries: TABLE_V1,
        }
    }

    /// Build a table from custom static entries pinned to `reader_version` (useful for
    /// testing version-gating or future table revisions).
    pub const fn with_entries(reader_version: u32, entries: &'static [IdentifierFacts]) -> Self {
        Self {
            reader_version,
            entries,
        }
    }

    /// The table version this reader supports.
    pub const fn reader_version(&self) -> u32 {
        self.reader_version
    }

    /// Look up normative facts for `identifier` by exact byte-for-byte match.
    ///
    /// Returns `None` when `identifier` is absent from the table or was introduced in a
    /// table version newer than [`IdentifierTable::reader_version`].
    pub fn lookup(
        &self,
        identifier: &PaymentEndpointIdentifier,
    ) -> Option<&'static IdentifierFacts> {
        self.lookup_str(identifier.as_str())
    }

    /// Look up normative facts for `identifier` text by exact byte-for-byte match.
    pub fn lookup_str(&self, identifier: &str) -> Option<&'static IdentifierFacts> {
        self.entries
            .iter()
            .find(|entry| entry.identifier == identifier && entry.added_in <= self.reader_version)
    }

    /// Whether `identifier` is eligible for automatic routing under this reader's version.
    pub fn is_auto_routable(&self, identifier: &PaymentEndpointIdentifier) -> bool {
        self.lookup(identifier).is_some()
    }

    /// Whether `proof_profile` settles a payment to `identifier` given the payee's
    /// advertised route proof profiles in `paykit-features/1`.
    pub fn accepts_proof(
        &self,
        identifier: &PaymentEndpointIdentifier,
        proof_profile: &str,
        advertised_route_proofs: &[&str],
    ) -> bool {
        self.lookup(identifier)
            .is_some_and(|facts| facts.accepts_proof(proof_profile, advertised_route_proofs))
    }

    /// Every entry eligible under this reader's version (`added_in <= reader_version`).
    pub fn entries(&self) -> impl Iterator<Item = &'static IdentifierFacts> {
        let max_v = self.reader_version;
        self.entries
            .iter()
            .filter(move |entry| entry.added_in <= max_v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(text: &str) -> PaymentEndpointIdentifier {
        PaymentEndpointIdentifier::new(text).unwrap()
    }

    #[test]
    fn test_identifier_table_v1_contains_all_bitcoin_and_lightning_entries() {
        let table = IdentifierTable::current();
        assert_eq!(table.reader_version(), 1);
        assert_eq!(table.entries().count(), 19);

        for ln in [
            "btc-lightning-bolt11",
            "btc-lightning-bolt12",
            "btc-lightning-lnurl",
        ] {
            let facts = table.lookup(&id(ln)).expect(ln);
            assert_eq!(facts.asset, "btc");
            assert_eq!(facts.unit, 11);
            assert_eq!(facts.network, None);
            assert_eq!(facts.added_in, 1);
        }

        for net in ["bitcoin", "testnet", "signet", "regtest"] {
            for fmt in ["p2tr", "p2wpkh", "p2sh", "p2pkh"] {
                let text = format!("btc-{net}-{fmt}");
                let facts = table.lookup(&id(&text)).expect(&text);
                assert_eq!(facts.asset, "btc");
                assert_eq!(facts.unit, 8);
                assert_eq!(facts.network, Some(net));
                assert_eq!(facts.direct_proofs, ["bitcoin-onchain-script"]);
            }
        }
    }

    #[test]
    fn test_identifier_facts_segments_match_the_identifier() {
        for facts in IdentifierTable::current().entries() {
            assert!(id(facts.identifier).is_recommended_form());
            assert_eq!(
                format!("{}-{}-{}", facts.asset, facts.rail(), facts.format()),
                facts.identifier
            );
            // An identifier that names a network names it as its rail.
            assert!(facts.network.is_none_or(|network| network == facts.rail()));
        }
        let bolt11 = IdentifierTable::current()
            .lookup(&id("btc-lightning-bolt11"))
            .unwrap();
        assert_eq!((bolt11.rail(), bolt11.format()), ("lightning", "bolt11"));
    }

    #[test]
    fn test_identifier_table_excludes_deferred_usdt_and_unknown_identifiers() {
        let table = IdentifierTable::current();
        assert!(!table.is_auto_routable(&id("usdt-arbitrum-address")));
        assert!(!table.is_auto_routable(&id("usdt-ethereum-address")));
        assert!(!table.is_auto_routable(&id("btc-testnet4-p2tr")));
        assert!(!table.is_auto_routable(&id("BTC-bitcoin-p2tr")));
    }

    #[test]
    fn test_identifier_table_hides_entries_newer_than_reader_version() {
        const FUTURE: &[IdentifierFacts] = &[
            IdentifierFacts {
                identifier: "btc-bitcoin-p2tr",
                added_in: 1,
                asset: "btc",
                unit: 8,
                network: Some("bitcoin"),
                direct_proofs: DIRECT_ONCHAIN,
                route_proofs: ROUTE_PROOFS_V1,
            },
            IdentifierFacts {
                identifier: "usdt-arbitrum-address",
                added_in: 2,
                asset: "usdt",
                unit: 6,
                network: Some("arbitrum"),
                direct_proofs: &["usdt-v2-proof"],
                route_proofs: ROUTE_PROOFS_V1,
            },
        ];

        let v1_reader = IdentifierTable::with_entries(1, FUTURE);
        assert!(v1_reader.is_auto_routable(&id("btc-bitcoin-p2tr")));
        assert!(!v1_reader.is_auto_routable(&id("usdt-arbitrum-address")));

        let v2_reader = IdentifierTable::with_entries(2, FUTURE);
        assert!(v2_reader.is_auto_routable(&id("usdt-arbitrum-address")));

        // Reader pinned to version 0 admits nothing for automatic routing.
        let v0_reader = IdentifierTable::at_version(0);
        assert_eq!(v0_reader.entries().count(), 0);
        assert!(!v0_reader.is_auto_routable(&id("btc-lightning-bolt11")));
    }

    #[test]
    fn test_route_proof_requires_payee_feature_advertisement() {
        let table = IdentifierTable::current();
        let bolt11 = id("btc-lightning-bolt11");
        let p2tr = id("btc-bitcoin-p2tr");

        // Direct rail proofs are always accepted without advertisement.
        assert!(table.accepts_proof(&bolt11, PROOF_BITCOIN_BOLT11_PREIMAGE, &[]));
        assert!(table.accepts_proof(&p2tr, PROOF_BITCOIN_ONCHAIN_SCRIPT, &[]));
        assert!(!table.accepts_proof(&p2tr, PROOF_BITCOIN_BOLT11_PREIMAGE, &[]));

        // Route proofs require explicit payee advertisement in paykit-features/1.
        assert!(!table.accepts_proof(&p2tr, PROOF_ROUTED_FILL_V1, &[]));
        assert!(table.accepts_proof(&p2tr, PROOF_ROUTED_FILL_V1, &[PROOF_ROUTED_FILL_V1]));
    }
}
