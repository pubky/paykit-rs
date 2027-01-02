//! The one place that makes a JavaScript value of a shape. `wasm32-unknown-unknown` only.

use js_sys::{Error, JSON};
use serde::Serialize;
use wasm_bindgen::JsValue;

/// `view` as a plain JavaScript value, which `postMessage` can copy.
///
/// # Errors
///
/// A JavaScript `Error` with fixed text, for a view that isn't JSON. None of this crate's is.
pub fn js_value(view: &impl Serialize) -> Result<JsValue, JsValue> {
    serde_json::to_string(view)
        .ok()
        .and_then(|json| JSON::parse(&json).ok())
        .ok_or_else(|| Error::new("the value couldn't be written").into())
}

#[cfg(test)]
mod tests {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;
    use crate::input::{WholeNumber, MAX_SAFE_INTEGER};

    #[wasm_bindgen_test]
    fn test_views_numbers_stay_exact_in_javascript() {
        let safe = js_value(&WholeNumber(MAX_SAFE_INTEGER)).unwrap();
        assert_eq!(safe.as_f64(), Some(9_007_199_254_740_991.0));
        let above = js_value(&WholeNumber(MAX_SAFE_INTEGER + 1)).unwrap();
        assert_eq!(above.as_string().as_deref(), Some("9007199254740992"));
    }

    #[wasm_bindgen_test]
    fn test_views_refuse_what_is_not_json() {
        // JSON has no object whose member names are lists.
        let view = std::collections::BTreeMap::from([(vec![1], 1)]);
        assert!(js_value(&view).unwrap_err().is_instance_of::<Error>());
    }
}
