//! The opaque JSON a host has signed: the metadata of a message, and the body of an extension
//! message (Paykit wire 1.1, 4.3).
//!
//! A host gives it as text, and it is decoded and written again to be signed. Two things would then
//! make the message say something else than the host wrote, so both are refused:
//!
//! - a repeated member, of which decoding keeps one. The text is checked at its place in a message,
//!   as the recipient checks it, before it is decoded;
//! - a number that decoding can't hold exactly, or that is written again with other digits, such as
//!   an integer above 2^64, `1e2` or `1.50`.
//!
//! A payment proof isn't for these checks: the money has moved by then, and a refusal would leave the
//! payment without a proof.

use pubky_dispatch_core::json::{check_json_as, Doc};
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::kinds::{ExtensionKind, OPAQUE_MEMBERS};

/// The `metadata` of a body that `json`, the text of an object, writes (Paykit wire 1.1).
///
/// # Errors
///
/// [`Error::Validation`] for a text that is no object, and for one with a number that would be signed
/// with other digits. [`Error::Dispatch`] for what no message can carry, such as a repeated member.
pub fn metadata(json: &[u8]) -> Result<Map<String, Value>> {
    let message = [br#"{"body":{"metadata":"#, json, b"}}"].concat();
    signed_as_given(&message, json)
}

/// The whole body of an extension message of `kind` that `json`, the text of an object, writes
/// (Paykit wire 4.3).
///
/// # Errors
///
/// As [`metadata`]. Outside the body's own `metadata`, a message carries no number but the whole ones
/// the Dispatch allows (Dispatch wire 1.1).
pub fn extension_body(kind: &ExtensionKind, json: &[u8]) -> Result<Map<String, Value>> {
    let start = format!(r#"{{"kind":"{}","body":"#, kind.as_string());
    signed_as_given(&[start.as_bytes(), json, b"}"].concat(), json)
}

/// The object `json`, which has its place in the text `message`.
fn signed_as_given(message: &[u8], json: &[u8]) -> Result<Map<String, Value>> {
    check_json_as(message, Doc::Message(OPAQUE_MEMBERS))?;
    let object = serde_json::from_slice(json)
        .map_err(|_| Error::Validation("Paykit wire 1.1: opaque JSON is one object".into()))?;
    if !exact_numbers(json) {
        let why = "Paykit wire 1.1: a number of opaque JSON would be signed with other digits";
        return Err(Error::Validation(why.into()));
    }
    Ok(object)
}

/// Whether every number in `json`, which is valid JSON, is written again with the same digits.
fn exact_numbers(json: &[u8]) -> bool {
    let (mut in_string, mut escaped) = (false, false);
    // Without its strings, whose digits are text.
    let outside = json.iter().copied().filter(|byte| {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => in_string = !in_string,
            _ => {}
        }
        !in_string
    });
    let outside: Vec<u8> = outside.collect();
    outside
        .split(|byte| !matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
        // The others are the `e` of `true` and `false`.
        .filter(|token| matches!(token.first(), Some(b'-' | b'0'..=b'9')))
        .all(|number| {
            let written = serde_json::from_slice::<Value>(number).map(|value| value.to_string());
            written.is_ok_and(|written| written.as_bytes() == number)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind() -> ExtensionKind {
        ExtensionKind::new("paykit-cap.offer").unwrap()
    }

    /// `json` read as a body's metadata, and as the metadata in the body of an extension message.
    fn read(json: &str) -> [Result<Map<String, Value>>; 2] {
        let body = format!(r#"{{"metadata":{json}}}"#);
        [
            metadata(json.as_bytes()),
            extension_body(&kind(), body.as_bytes()),
        ]
    }

    #[test]
    fn test_opaque_json_keeps_every_number_as_written() {
        let json = r#"{"count":7,"debt":-3,"big":18446744073709551615,"rate":1.25,"small":1e-7,"large":1e+21,
            "note":"1e2 \"1.50\" 18446744073709551617","1e2":true,"path":"\\","list":[0,{"n":12}]}"#;
        let [kept, body] = read(json).map(Result::unwrap);
        assert_eq!(kept["big"], 18_446_744_073_709_551_615_u64);
        assert_eq!(kept["note"], "1e2 \"1.50\" 18446744073709551617");
        assert_eq!(kept.len(), 10);
        assert_eq!(body["metadata"], Value::Object(kept));
    }

    #[test]
    fn test_opaque_json_refuses_numbers_that_would_change() {
        for json in [
            r#"{"n":18446744073709551617}"#,
            r#"{"n":-9223372036854775809}"#,
            r#"{"n":1e2}"#,
            r#"{"n":1E2}"#,
            r#"{"n":18446744073709552000}"#,
            r#"{"n":1.50}"#,
            r#"{"n":-0}"#,
            r#"{"path":"\\","n":1.50}"#,
            r#"{"quote":"\"","n":1.50}"#,
            r#"{"deep":[1,{"n":1E400}]}"#,
        ] {
            assert!(read(json).iter().all(Result::is_err), "{json}");
        }
        let changed = metadata(br#"{"n":1.50}"#);
        assert!(matches!(changed, Err(Error::Validation(_))));
    }

    #[test]
    fn test_opaque_json_refuses_a_repeated_member() {
        // Decoding would drop the first.
        let repeated = r#"{"order":"a","order":"b"}"#;
        assert!(read(repeated).iter().all(Result::is_err));
        assert!(extension_body(&kind(), repeated.as_bytes()).is_err());
        assert!(read(r#"{"order":"b"}"#).iter().all(Result::is_ok));
    }

    #[test]
    fn test_opaque_json_is_one_object() {
        assert!(metadata(b"{}").unwrap().is_empty());
        assert!(extension_body(&kind(), b"{}").unwrap().is_empty());
        for json in ["", "null", "7", "[]", "{", r#""{}""#, r#"{},"more":{}"#] {
            assert!(metadata(json.as_bytes()).is_err(), "{json}");
            assert!(extension_body(&kind(), json.as_bytes()).is_err(), "{json}");
        }
        assert!(metadata(b"{\"a\":\"\xff\"}").is_err());
    }

    #[test]
    fn test_opaque_json_of_an_extension_has_other_numbers_only_in_its_metadata() {
        assert!(extension_body(&kind(), br#"{"price":2}"#).is_ok());
        assert!(extension_body(&kind(), br#"{"price":2.5}"#).is_err());
        assert!(extension_body(&kind(), br#"{"metadata":{"price":2.5}}"#).is_ok());
    }

    #[test]
    fn test_opaque_json_is_as_deep_as_a_message_can_hold_it() {
        let nested = |n: usize| format!("{}1{}", r#"{"a":"#.repeat(n), "}".repeat(n)).into_bytes();
        // Metadata is two levels down in its message, and a body one. Each alone could be decoded
        // one level deeper.
        assert!(metadata(&nested(125)).is_ok());
        assert!(metadata(&nested(126)).is_err());
        assert!(extension_body(&kind(), &nested(126)).is_ok());
        assert!(extension_body(&kind(), &nested(127)).is_err());
        assert!(serde_json::from_slice::<Value>(&nested(127)).is_ok());
    }
}
