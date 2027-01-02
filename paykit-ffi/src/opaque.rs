//! Opaque JSON of messages as the bindings give it to the host and take a payment proof from it
//! (Paykit wire 1.1, 4.10).
//!
//! What the host gives to be signed before anything is sent, metadata and extension bodies, is
//! checked by [`paykit_lib::opaque`].

use paykit_sdk::ShownProof;
use serde_json::{Map, Value};

/// The proof of a payment as the payment method reports it, the JSON text of an object.
///
/// It is only decoded. The method reports it once the money has moved, so refusing it
/// would leave a paid payment open with no proof for good: a later lookup would give the
/// same proof and meet the same refusal (Paykit spec 7.2). A method that needs a number
/// carried exactly writes it as a string.
pub(crate) fn read_proof(json: &[u8]) -> Option<Map<String, Value>> {
    serde_json::from_slice(json).ok()
}

/// The JSON text of an object read from a message, for the host.
pub(crate) fn text(object: Map<String, Value>) -> Vec<u8> {
    Value::Object(object).to_string().into_bytes()
}

/// The JSON text of a payment's proof.
pub(crate) fn proof(proof: ShownProof) -> Vec<u8> {
    text(proof.into_members())
}
