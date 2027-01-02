//! The metadata a page gives a message, which the SDK signs for the host (Paykit wire 1.1).
//!
//! The SDK holds it decoded and writes it again when it signs. A number that can't be held exactly,
//! such as an integer above 2^64, would be signed with other digits than the host wrote, so it is
//! refused.

use paykit_lib::kinds::OPAQUE_MEMBERS;
use pubky_dispatch_core::json::{check_json_as, Doc};
use serde_json::{Map, Value};

use super::object::invalid;
use crate::error::WalletError;

/// The metadata that `json`, the text of a JSON object, writes.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `metadataJson`, for a text that is no object, one the wire
/// refuses, such as one that names a member twice, and one with a number that would be written with
/// other digits.
pub(super) fn metadata(json: &str) -> Result<Map<String, Value>, WalletError> {
    read(json).ok_or(invalid("metadataJson"))
}

fn read(json: &str) -> Option<Map<String, Value>> {
    // At its place in a message, and before it is decoded, which drops a repeated member.
    let message = format!(r#"{{"body":{{"metadata":{json}}}}}"#);
    check_json_as(message.as_bytes(), Doc::Message(OPAQUE_MEMBERS)).ok()?;
    let metadata = serde_json::from_str(json).ok()?;
    exact_numbers(json).then_some(metadata)
}

/// Whether every number in `json`, which is valid JSON, is written again with the same digits.
fn exact_numbers(json: &str) -> bool {
    let (mut in_string, mut escaped) = (false, false);
    // Without its strings, whose digits are text.
    let outside = json.chars().filter(|c| {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => in_string = !in_string,
            _ => {}
        }
        !in_string
    });
    let outside: String = outside.collect();
    outside
        .split(|c: char| !matches!(c, '0'..='9' | '-' | '+' | '.' | 'e' | 'E'))
        // The others are the `e` of `true` and `false`.
        .filter(|token| token.starts_with(|c: char| c == '-' || c.is_ascii_digit()))
        .all(|number| {
            let written = serde_json::from_str::<Value>(number).map(|value| value.to_string());
            written.is_ok_and(|written| written == number)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metadata_keeps_every_number_as_written() {
        let json = r#"{"count":7,"debt":-3,"big":18446744073709551615,"rate":1.25,"small":1e-7,"large":1e+21,
            "note":"1e2 \"1.50\" 18446744073709551617","1e2":true,"path":"\\","list":[0,{"n":12}]}"#;
        let kept = metadata(json).unwrap();
        assert_eq!(kept["big"], 18_446_744_073_709_551_615_u64);
        assert_eq!(kept["note"], "1e2 \"1.50\" 18446744073709551617");
        assert_eq!(kept.len(), 10);
    }

    #[test]
    fn test_metadata_refuses_what_would_be_signed_otherwise() {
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
            // The first would be dropped.
            r#"{"order":"a","order":"b"}"#,
        ] {
            let refused = metadata(json);
            let named = matches!(
                refused,
                Err(WalletError::InvalidInput {
                    field: "metadataJson"
                })
            );
            assert!(named, "{json}");
        }
    }

    #[test]
    fn test_metadata_is_one_object() {
        assert!(metadata("{}").unwrap().is_empty());
        for json in ["", "null", "7", "[]", "{", r#""{}""#, r#"{},"more":{}"#] {
            assert!(metadata(json).is_err(), "{json}");
        }
    }

    #[test]
    fn test_metadata_is_as_deep_as_a_message_can_hold_it() {
        let nested = |n: usize| format!("{}1{}", r#"{"a":"#.repeat(n), "}".repeat(n));
        assert!(metadata(&nested(125)).is_ok());
        assert!(metadata(&nested(126)).is_err());
    }
}
