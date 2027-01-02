//! The Paykit scopes a page asks the signer for (Paykit spec 3.1).

use paykit_lib::{scopes::ExtensionPrefix, Label};
use paykit_sdk::AppScopes;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::error::WalletError;

/// The scopes by the names of the Swift and Kotlin bindings (`paykit-ffi`), in lowerCamelCase. One
/// left out isn't asked for.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct WalletScopes {
    pay: bool,
    request: bool,
    request_labels: Vec<String>,
    allowance: bool,
    allowance_execute: bool,
    contacts: bool,
    manage_contacts: bool,
    recovery: bool,
    extensions: Vec<String>,
}

/// The scopes an object names, given as its JSON text, each with the scopes it requires:
///
/// - `pay`, `request`, `allowance`, `allowanceExecute`, `contacts`, `manageContacts` and
///   `recovery`, true or false;
/// - `requestLabels` and `extensions`, lists of labels and of extension prefixes.
///
/// A name it doesn't know is refused, so that no misspelled scope is left out of a request.
///
/// # Errors
///
/// [`WalletError::InvalidInput`] naming `requestLabels` or `extensions` for an entry the SDK
/// refuses, and `scopes` for anything else of another form.
pub fn scopes(json: &str) -> Result<AppScopes, WalletError> {
    let invalid = |field| WalletError::InvalidInput { field };
    // As a map first: the struct alone would take a list of its values too.
    let given: WalletScopes = serde_json::from_str::<Map<String, Value>>(json)
        .and_then(|given| serde_json::from_value(given.into()))
        .map_err(|_| invalid("scopes"))?;
    let mut scopes = AppScopes::new();
    for (asked, with) in [
        (given.pay, AppScopes::pay as fn(AppScopes) -> AppScopes),
        (given.request, AppScopes::request),
        (given.allowance, AppScopes::allowance),
        (given.allowance_execute, AppScopes::allowance_execute),
        (given.contacts, AppScopes::contacts),
        (given.manage_contacts, AppScopes::manage_contacts),
        (given.recovery, AppScopes::recovery),
    ] {
        if asked {
            scopes = with(scopes);
        }
    }
    for label in &given.request_labels {
        let label = Label::new(label).map_err(|_| invalid("requestLabels"))?;
        scopes = scopes.request_label(&label);
    }
    for prefix in &given.extensions {
        let prefix = ExtensionPrefix::new(prefix).map_err(|_| invalid("extensions"))?;
        scopes = scopes.extension(&prefix);
    }
    Ok(scopes)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn asked(json: &str) -> Vec<String> {
        scopes(json).unwrap().build().unwrap().scopes
    }

    #[test]
    fn test_scopes_by_name_are_those_of_the_sdk() {
        let sdk = AppScopes::new;
        let label = Label::new("shop1").unwrap();
        let prefix = ExtensionPrefix::new("paykit-cap").unwrap();
        for (json, expected) in [
            (r#"{"pay":true}"#, sdk().pay()),
            (r#"{"request":true}"#, sdk().request()),
            (r#"{"allowance":true}"#, sdk().allowance()),
            (r#"{"allowanceExecute":true}"#, sdk().allowance_execute()),
            (r#"{"contacts":true}"#, sdk().contacts()),
            (r#"{"manageContacts":true}"#, sdk().manage_contacts()),
            (r#"{"recovery":true}"#, sdk().recovery()),
            (
                r#"{"requestLabels":["shop1"]}"#,
                sdk().request_label(&label),
            ),
            (r#"{"extensions":["paykit-cap"]}"#, sdk().extension(&prefix)),
            (
                r#"{"pay":true,"contacts":false,"recovery":true}"#,
                sdk().pay().recovery(),
            ),
        ] {
            assert_eq!(asked(json), expected.build().unwrap().scopes, "{json}");
        }
        assert_eq!(scopes("{}").unwrap(), sdk());
    }

    #[test]
    fn test_scopes_refuse_other_names_and_forms() {
        for (json, refused) in [
            (r#"{"pays":true}"#, "scopes"),
            (r#"{"pay":true,"swap":true}"#, "scopes"),
            (r#"{"manage_contacts":true}"#, "scopes"),
            (r#"{"pay":1}"#, "scopes"),
            (r#"{"pay":null}"#, "scopes"),
            (r#"{"requestLabels":"shop1"}"#, "scopes"),
            ("[true]", "scopes"),
            (r#""pay""#, "scopes"),
            ("null", "scopes"),
            ("", "scopes"),
            (r#"{"requestLabels":["Not a label"]}"#, "requestLabels"),
            (r#"{"extensions":["cap"]}"#, "extensions"),
        ] {
            let error = scopes(json).unwrap_err();
            assert!(
                matches!(error, WalletError::InvalidInput { field } if field == refused),
                "{json}: {error:?}"
            );
        }
    }
}
