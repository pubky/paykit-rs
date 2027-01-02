//! Reading an object a page passes, in one strict way.

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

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
