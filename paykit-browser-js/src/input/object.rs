//! Reading an object a page passes, in one strict way.

use paykit_sdk::PaymentAmount;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::error::WalletError;
use crate::views::AmountView;

/// The `T` that the JSON text of an object writes. `None` for a text that is no object, and for
/// whatever `T` refuses.
///
/// `T` must refuse a name it doesn't know (`deny_unknown_fields`), or a misspelled member is
/// ignored. Its members are `Option`s, for which `null` and a missing member are the same.
pub(super) fn object<T: DeserializeOwned>(json: &str) -> Option<T> {
    members(serde_json::from_str(json).ok()?)
}

/// As [`object`], from the members of an object, such as one inside another.
pub(super) fn members<T: DeserializeOwned>(object: Map<String, Value>) -> Option<T> {
    // Not from any other JSON: a struct would take a list of its values too.
    serde_json::from_value(object.into()).ok()
}

/// The member `field` of an object, which has to be there.
pub(super) fn required<T>(given: Option<T>, field: &'static str) -> Result<T, WalletError> {
    given.ok_or(invalid(field))
}

/// The amount that the member `field` of an object writes, as `{ asset, value }`.
pub(super) fn amount(
    given: Map<String, Value>,
    field: &'static str,
) -> Result<PaymentAmount, WalletError> {
    let given: AmountView = members(given).ok_or(invalid(field))?;
    super::amount(&given.asset, &given.value, field)
}

pub(super) fn invalid(field: &'static str) -> WalletError {
    WalletError::InvalidInput { field }
}
