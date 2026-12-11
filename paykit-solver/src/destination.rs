//! The `<destination>` part of a `route_id` (solver-modes Section 2), for every rail.

use ::bitcoin::hashes::{sha256, Hash as _};

use crate::bitcoin::Endpoint;

/// Identifier endings whose payloads are bech32 strings, whose case carries nothing: BOLT11
/// invoices, BOLT12 offers, LNURLs and segwit addresses.
const BECH32: [&str; 5] = [
    "lightning-bolt11",
    "lightning-bolt12",
    "lightning-lnurl",
    "-p2wpkh",
    "-p2tr",
];

/// The endpoint's identifier and the SHA-256 of its payload in lowercase hex, so a replacement
/// invoice or address gets its own ID. A payload whose case carries nothing is lowercased first,
/// so a change of case keeps the ID: a bech32 payload, and an `address` payload of `0x` and 40 hex
/// digits on any rail, whose case is at most a checksum (EIP-55 on EVM chains). Other payloads
/// keep their case. A BOLT12 offer split by `+` is joined first, so each spelling keeps one ID.
pub(crate) fn destination(endpoint: &Endpoint) -> String {
    let identifier = endpoint.identifier.as_str();
    let joined = identifier
        .ends_with("lightning-bolt12")
        .then(|| crate::bitcoin::bolt12_joined(endpoint.payload.as_str()))
        .flatten();
    let payload = joined
        .as_deref()
        .unwrap_or(endpoint.payload.as_str().trim());
    let bech32 = BECH32.iter().any(|kind| identifier.ends_with(kind));
    let payload = if bech32 || hex_address(identifier, payload) {
        payload.to_lowercase()
    } else {
        payload.to_owned()
    };
    let digest = sha256::Hash::hash(payload.as_bytes());
    format!("{identifier}/{digest}")
}

/// Whether `payload` is a `0x` and 40 hex digit address at an identifier whose format segment is
/// `address`.
fn hex_address(identifier: &str, payload: &str) -> bool {
    let mut segments = identifier.split('-');
    let address = segments.nth(2) == Some("address") && segments.next().is_none();
    address
        && payload
            .strip_prefix("0x")
            .or_else(|| payload.strip_prefix("0X"))
            .is_some_and(|hex| hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}
