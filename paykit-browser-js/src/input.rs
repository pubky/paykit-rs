//! How a page writes the values it passes, and how they are written back to it.
//!
//! - A Pubky ID is its z-base-32 text.
//! - Any other byte ID, hash, key or byte string, an App ID included, is base64url without
//!   padding.
//! - An amount is the SDK's decimal text in whole units of its asset, such as `0.001`, never a
//!   JavaScript number.
//! - A time in Unix milliseconds, a count or any other whole number is a JavaScript number. One
//!   above [`MAX_SAFE_INTEGER`] is refused, never rounded.
//!
//! Each byte string has one text, and every other text is refused. An error names the field and
//! never repeats its contents.

use paykit_sdk::{Asset, Decimal, PaymentAmount};
use pubky_dispatch_core::enc;

use crate::error::WalletError;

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

/// `value` as a JavaScript number, or `None` above [`MAX_SAFE_INTEGER`], where a double could
/// stand for another number.
pub fn number(value: u64) -> Option<f64> {
    (value <= MAX_SAFE_INTEGER).then_some(value as f64)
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
    fn test_input_number_is_exact_or_none() {
        assert_eq!(number(0), Some(0.0));
        assert_eq!(number(MAX_SAFE_INTEGER), Some(9_007_199_254_740_991.0));
        assert_eq!(number(MAX_SAFE_INTEGER + 1), None);
        assert_eq!(number(u64::MAX), None);
    }
}
