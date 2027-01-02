//! What the tests of several modules here share.

use serde_json::Value;

/// `given` with `member` set to `value`.
pub(super) fn with(given: &Value, member: &str, value: Value) -> Value {
    let mut given = given.clone();
    given[member] = value;
    given
}

/// `given` with no `member`.
pub(super) fn without(given: &Value, member: &str) -> Value {
    let mut given = given.clone();
    given.as_object_mut().unwrap().remove(member).unwrap();
    given
}
