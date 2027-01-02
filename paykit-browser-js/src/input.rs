//! How a page writes the values it passes, and how they are written back to it.
//!
//! - A Pubky ID is its z-base-32 text.
//! - Any other byte ID, hash, key or byte string, an App ID included, is base64url without
//!   padding.
//! - An amount is the SDK's decimal text in whole units of its asset, such as `0.001`, never a
//!   JavaScript number.
//! - A time in Unix milliseconds, a count or any other whole number is a JavaScript number, never
//!   rounded. One above [`MAX_SAFE_INTEGER`] is refused in what a page passes, and comes as its
//!   decimal text in what a page gets ([`WholeNumber`]).
//!
//! Each byte string has one text, and every other text is refused. An object is refused for a name
//! it can't have, so that no misspelled member is ignored, and its `null` is as good as a member
//! left out. Only an outcome to acknowledge is taken exactly as the page got it. An error names the
//! field and never repeats its contents.
//!
//! The two times of a request the user sends are the exception to `null`, which is refused there:
//! JSON writes it for `NaN` and for an invalid `Date`, and the request would go out with no time limit
//! where its sender meant one.

use paykit_sdk::{Asset, Decimal, PaymentAmount};
use pubky_dispatch_client::app::EventId;
use pubky_dispatch_core::enc;
use serde::{Serialize, Serializer};

use crate::error::WalletError;

mod object;
mod payee;
mod payment;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod samples;
mod scopes;
#[cfg(test)]
mod testing;

pub use payee::{private_list, receipt_options, request_draft};
pub use payment::{
    attempt_id, held_request, payment_options, payment_outcome, preview_options, request_id,
};
pub use scopes::scopes;

pub use enc::{b64 as bytes_text, pubky_id as pubky_id_text};

/// JavaScript's `Number.MAX_SAFE_INTEGER`, 2^53 - 1: up to it every whole number has a double of
/// its own.
pub const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// The key a Pubky ID names.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `field`, for any text but the one z-base-32 encoding of
/// 32 bytes.
pub fn pubky_id(text: &str, field: &'static str) -> Result<[u8; 32], WalletError> {
    enc::pubky_key(text).map_err(|_| WalletError::InvalidInput { field })
}

/// The `N` bytes of an ID, a hash or a key other than a Pubky ID.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `field`, for any text but the one unpadded base64url
/// encoding of `N` bytes.
pub fn fixed_bytes<const N: usize>(
    text: &str,
    field: &'static str,
) -> Result<[u8; N], WalletError> {
    enc::unb64_array(text).map_err(|_| WalletError::InvalidInput { field })
}

/// A byte string of any length.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `field`, for a text that isn't unpadded base64url.
pub fn bytes(text: &str, field: &'static str) -> Result<Vec<u8>, WalletError> {
    enc::unb64(text).map_err(|_| WalletError::InvalidInput { field })
}

/// An amount of `asset` (Paykit wire 1.2, 4.4).
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `field`, for an asset or a decimal text the SDK refuses.
pub fn amount(asset: &str, value: &str, field: &'static str) -> Result<PaymentAmount, WalletError> {
    let invalid = |_| WalletError::InvalidInput { field };
    Ok(PaymentAmount {
        value: Decimal::new(value).map_err(invalid)?,
        asset: Asset::new(asset).map_err(invalid)?,
    })
}

/// A time in Unix milliseconds, a count or another whole number from a JavaScript number.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `field`, for a number that is negative, has a fraction,
/// isn't finite or is above [`MAX_SAFE_INTEGER`].
pub fn whole_number(number: f64, field: &'static str) -> Result<u64, WalletError> {
    // Exact: 2^53 - 1 has a double of its own. A number that isn't finite is in no such range.
    let safe = 0.0..=MAX_SAFE_INTEGER as f64;
    if safe.contains(&number) && number.fract() == 0.0 {
        Ok(number as u64)
    } else {
        Err(WalletError::InvalidInput { field })
    }
}

/// A TCP port from a JavaScript number.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `field`, for a number that is no whole number from 1 to
/// 65,535.
pub fn port(number: f64, field: &'static str) -> Result<u16, WalletError> {
    u16::try_from(whole_number(number, field)?)
        .ok()
        .filter(|port| *port != 0)
        .ok_or(WalletError::InvalidInput { field })
}

/// The ID of a duty event, as [`event_id_text`] writes it.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `field`, for any other text.
pub fn event_id(text: &str, field: &'static str) -> Result<EventId, WalletError> {
    EventId::from_bytes(&bytes(text, field)?).map_err(|_| WalletError::InvalidInput { field })
}

/// The text of a duty event's ID: the base64url of its bytes.
pub fn event_id_text(id: EventId) -> String {
    bytes_text(&id.to_bytes())
}

/// A whole number a page gets. It is written as a number up to [`MAX_SAFE_INTEGER`]. Above that a
/// double could stand for another number, so it is written as its decimal text: an error instead
/// would withhold everything else the value came with, such as the ID of an event to acknowledge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WholeNumber(pub u64);

impl From<u64> for WholeNumber {
    fn from(number: u64) -> Self {
        Self(number)
    }
}

impl From<usize> for WholeNumber {
    fn from(count: usize) -> Self {
        // Lossless: no target has a `usize` over 64 bits.
        Self(count as u64)
    }
}

impl Serialize for WholeNumber {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0 <= MAX_SAFE_INTEGER {
            serializer.serialize_u64(self.0)
        } else {
            serializer.collect_str(&self.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The field an input error names.
    fn refused<T>(result: Result<T, WalletError>) -> &'static str {
        match result {
            Err(WalletError::InvalidInput { field }) => field,
            Err(other) => panic!("not an input error: {other:?}"),
            Ok(_) => panic!("accepted"),
        }
    }

    #[test]
    fn test_input_pubky_id_round_trips() {
        let key = [7; 32];
        let text = pubky_id_text(&key);
        assert_eq!(text.len(), 52);
        assert_eq!(pubky_id(&text, "payee").unwrap(), key);
    }

    #[test]
    fn test_input_pubky_id_refuses_other_texts() {
        let text = pubky_id_text(&[7; 32]);
        for other in [
            String::new(),
            text.to_uppercase(),
            format!("pubky{text}"),
            text[1..].to_owned(),
            // Another byte ID's encoding of the same key.
            bytes_text(&[7; 32]),
        ] {
            assert_eq!(refused(pubky_id(&other, "payee")), "payee");
        }
    }

    #[test]
    fn test_input_bytes_round_trip_as_base64url() {
        // Bytes whose text needs both characters base64url has of its own.
        let id = [0xfb, 0xff, 0xfe, 1];
        let text = bytes_text(&id);
        assert_eq!(text, "-__-AQ");
        assert_eq!(fixed_bytes::<4>(&text, "app_id").unwrap(), id);
        assert_eq!(bytes(&text, "claim").unwrap(), id);
        assert_eq!(bytes("", "claim").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn test_input_bytes_refuse_padding_other_alphabets_and_lengths() {
        for text in ["-__-AQ==", "+//+AQ", "-__-AR", "-__-A", " -__-AQ"] {
            assert_eq!(refused(fixed_bytes::<4>(text, "app_id")), "app_id");
            assert_eq!(refused(bytes(text, "claim")), "claim");
        }
        let text = bytes_text(&[1; 4]);
        assert_eq!(refused(fixed_bytes::<3>(&text, "app_id")), "app_id");
        assert_eq!(refused(fixed_bytes::<5>(&text, "app_id")), "app_id");
    }

    #[test]
    fn test_input_amount_keeps_the_decimal_text() {
        let amount = amount("btc", "0.00000001", "amount").unwrap();
        assert_eq!(amount.value.as_str(), "0.00000001");
        assert_eq!(amount.asset, Asset::new("btc").unwrap());
    }

    #[test]
    fn test_input_amount_refuses_what_the_sdk_refuses() {
        for value in ["", "-1", "1e3", "1,5", "0x1", " 1", "NaN"] {
            assert_eq!(refused(amount("btc", value, "amount")), "amount");
        }
        assert_eq!(refused(amount("", "1", "amount")), "amount");
    }

    #[test]
    fn test_input_whole_number_takes_up_to_the_safe_maximum() {
        for (given, taken) in [
            (0.0, 0),
            (-0.0, 0),
            (1_767_225_600_000.0, 1_767_225_600_000),
            (9_007_199_254_740_991.0, MAX_SAFE_INTEGER),
        ] {
            assert_eq!(whole_number(given, "created_at").unwrap(), taken);
        }
    }

    #[test]
    fn test_input_whole_number_refuses_and_never_rounds() {
        for given in [
            -1.0,
            0.5,
            1.000_000_1,
            9_007_199_254_740_992.0,
            1e300,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert_eq!(refused(whole_number(given, "created_at")), "created_at");
        }
    }

    #[test]
    fn test_input_port_is_a_whole_number_of_sixteen_bits_above_zero() {
        assert_eq!(port(1.0, "extraPorts").unwrap(), 1);
        assert_eq!(port(8443.0, "extraPorts").unwrap(), 8443);
        assert_eq!(port(65_535.0, "extraPorts").unwrap(), u16::MAX);
        for given in [0.0, -0.0, 65_536.0, -1.0, 443.5, f64::NAN] {
            assert_eq!(refused(port(given, "extraPorts")), "extraPorts");
        }
    }

    #[test]
    fn test_input_whole_number_is_written_exactly() {
        for (number, json) in [
            (0, "0"),
            (MAX_SAFE_INTEGER, "9007199254740991"),
            (MAX_SAFE_INTEGER + 1, r#""9007199254740992""#),
            (u64::MAX, r#""18446744073709551615""#),
        ] {
            let written = serde_json::to_string(&WholeNumber::from(number)).unwrap();
            assert_eq!(written, json);
        }
    }

    #[test]
    fn test_input_event_id_round_trips() {
        let mut given = [0xfb; 24];
        given[23] = 7;
        let id = EventId::from_bytes(&given).unwrap();
        let text = event_id_text(id);
        assert_eq!(text, bytes_text(&given));
        assert_eq!(event_id(&text, "through").unwrap(), id);
    }

    #[test]
    fn test_input_event_id_refuses_other_texts() {
        let other_forms = ["", "7", "-__-AQ==", "1b"].map(str::to_owned);
        let other_lengths = [23, 25].map(|length| bytes_text(&vec![1; length]));
        for text in other_forms.iter().chain(&other_lengths) {
            assert_eq!(refused(event_id(text, "through")), "through");
        }
    }
}
