//! Paykit's side of approval (Paykit spec 3.1, 3.2): the scopes an app asks for, and the
//! Dispatch permissions `paykit-lib` derives for them, which the signer signs.
//!
//! A certificate lists every scope explicitly, including those another requires: asking for
//! `paykit_pay` also asks for `paykit_contacts`, `paykit_allowance_execute` for `paykit_allowance`,
//! `paykit_pay` and `paykit_contacts`, and `paykit_manage_contacts` for `paykit_contacts`. A
//! certificate holds `paykit_request` or labelled selling scopes, never both.

use paykit_lib::scopes::{check_requested_scopes, paykit_scopes, permissions_for, ExtensionPrefix};
use paykit_lib::Label;
use pubky_dispatch_core::records::app_record_path;
use pubky_dispatch_core::scopes::Permission;

use crate::error::Result;

/// The Paykit scopes an app asks for, built up and checked (Paykit spec 3.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppScopes {
    scopes: Vec<String>,
}

/// The scopes an app's request names, with the Dispatch permissions they need (Paykit spec
/// 3.2), in the order a certificate lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestedScopes {
    /// The scopes, required ones included.
    pub scopes: Vec<String>,
    /// The Dispatch permissions the scopes need, each once, in the certificate's order.
    pub permissions: Vec<Permission>,
}

impl RequestedScopes {
    /// `scopes` and their `permissions` as given, unchecked, such as for scopes of another
    /// protocol on the Dispatch. [`AppScopes::build`] builds and checks Paykit's.
    pub fn new(scopes: Vec<String>, permissions: Vec<Permission>) -> Self {
        Self {
            scopes,
            permissions,
        }
    }

    /// The Homeserver capabilities the app `app_id` asks for with these scopes: its app
    /// record, then the folder of each scope that has one
    /// ([`paykit_lib::PaykitScope::homeserver_folder`]), each `path:rw`, joined by `,` (Paykit
    /// spec 3.4, Dispatch wire 3.9 step 3). Both the sign-in link and the app request carry
    /// them. An app that needs further paths adds them after these.
    pub fn capabilities(&self, app_id: &[u8; 16]) -> String {
        let folders = paykit_scopes(&self.scopes)
            .into_iter()
            .filter_map(|scope| scope.homeserver_folder());
        std::iter::once(app_record_path(app_id))
            .chain(folders)
            .map(|path| format!("{path}:rw"))
            .collect::<Vec<_>>()
            .join(",")
    }
}

impl AppScopes {
    /// No scopes yet.
    pub fn new() -> Self {
        Self::default()
    }

    fn with(mut self, scope: &str) -> Self {
        if !self.scopes.iter().any(|s| s == scope) {
            self.scopes.push(scope.to_owned());
        }
        self
    }

    /// `paykit_pay`, with the `paykit_contacts` it requires: every paying app reads the deny list
    /// (Paykit spec 3.1).
    #[must_use]
    pub fn pay(self) -> Self {
        self.with("paykit_pay").with("paykit_contacts")
    }

    /// `paykit_request`, with the `paykit_settlements` and `paykit_contacts` it requires: act as
    /// payee, for every label, marking every settlement credited and holding the lists (Paykit
    /// spec 3.1).
    #[must_use]
    pub fn request(self) -> Self {
        self.with("paykit_request")
            .with("paykit_settlements")
            .with("paykit_contacts")
    }

    /// `paykit_request:<label>`, with the `paykit_settlements` and `paykit_contacts` it
    /// requires: act as payee under one label only (Paykit spec 3.1).
    #[must_use]
    pub fn request_label(self, label: &Label) -> Self {
        self.with(&label.scope())
            .with("paykit_settlements")
            .with("paykit_contacts")
    }

    /// `paykit_allowance`: Allowances.
    #[must_use]
    pub fn allowance(self) -> Self {
        self.with("paykit_allowance")
    }

    /// `paykit_allowance_execute`, with the `paykit_allowance`, `paykit_pay` and `paykit_contacts`
    /// it requires: every executor reads the deny list (Paykit spec 3.1).
    #[must_use]
    pub fn allowance_execute(self) -> Self {
        self.with("paykit_allowance")
            .with("paykit_pay")
            .with("paykit_contacts")
            .with("paykit_allowance_execute")
    }

    /// `paykit_contacts`: read the contacts.
    #[must_use]
    pub fn contacts(self) -> Self {
        self.with("paykit_contacts")
    }

    /// Read and publish recovery reports with their own scope key.
    #[must_use]
    pub fn recovery(self) -> Self {
        self.with(paykit_lib::scopes::RECOVERY)
    }

    /// `paykit_manage_contacts`, with the `paykit_contacts` it requires.
    #[must_use]
    pub fn manage_contacts(self) -> Self {
        self.with("paykit_contacts").with("paykit_manage_contacts")
    }

    /// `paykit_ext:<prefix>`: an extension's kinds.
    #[must_use]
    pub fn extension(self, prefix: &ExtensionPrefix) -> Self {
        self.with(&prefix.scope())
    }

    /// The scopes and their permissions, checked as the signer checks an app request (Paykit
    /// wire 3.1): no unknown or malformed name, `paykit_request` and labels never together, at most
    /// 8 labels and 8 extension scopes.
    ///
    /// # Errors
    ///
    /// [`crate::PaykitError::Lib`] naming the rule.
    pub fn build(self) -> Result<RequestedScopes> {
        check_requested_scopes(&self.scopes)?;
        Ok(RequestedScopes {
            permissions: permissions_for(&self.scopes),
            scopes: self.scopes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_approval_wallet_scopes_and_permissions() {
        let wallet = AppScopes::new().pay().request().build().unwrap();
        assert_eq!(
            wallet.scopes,
            vec![
                "paykit_pay",
                "paykit_contacts",
                "paykit_request",
                "paykit_settlements"
            ]
        );
        assert_eq!(
            wallet.permissions,
            vec![
                Permission::ClaimsRead,
                Permission::ClaimsWrite,
                Permission::ListsRead,
                Permission::ReplyAdd
            ]
        );
    }

    #[test]
    fn test_approval_capabilities_are_the_record_and_the_folders_of_the_scopes() {
        let app_id = [7; 16];
        let record = app_record_path(&app_id);
        let shop1 = Label::parse("shop1").unwrap();
        for (scopes, folders) in [
            (AppScopes::new().contacts(), &[][..]),
            (AppScopes::new().pay(), &["/priv/paykit/v1/payer/"]),
            (
                AppScopes::new().pay().request(),
                &[
                    "/priv/paykit/v1/payer/",
                    "/priv/paykit/v1/payee/",
                    "/priv/paykit/v1/settlements/",
                ],
            ),
            (
                AppScopes::new().request_label(&shop1),
                &[
                    "/priv/paykit/v1/payee/labels/shop1/",
                    "/priv/paykit/v1/settlements/",
                ],
            ),
        ] {
            let caps = scopes.build().unwrap().capabilities(&app_id);
            let mut expected = format!("{record}:rw");
            for folder in folders {
                expected.push_str(&format!(",{folder}:rw"));
            }
            assert_eq!(caps, expected);
            let further = pubky_dispatch_core::records::check_caps(&caps, &app_id).unwrap();
            assert_eq!(further.len(), folders.len());
        }
    }

    #[test]
    fn test_approval_pay_asks_for_contacts() {
        // A paying app reads the deny list, so `paykit_pay` brings the `paykit_contacts` it
        // requires and its `lists.read` (Paykit spec 3.1, 3.2).
        let payer = AppScopes::new().pay().build().unwrap();
        assert_eq!(payer.scopes, vec!["paykit_pay", "paykit_contacts"]);
        assert!(payer.permissions.contains(&Permission::ListsRead));
        // Asked for again, or after `paykit_contacts`, each scope is listed once.
        let again = AppScopes::new().contacts().pay().pay().build().unwrap();
        assert_eq!(again.scopes, vec!["paykit_contacts", "paykit_pay"]);
        let phone = AppScopes::new().pay().allowance().build().unwrap();
        assert_eq!(
            phone.scopes,
            vec!["paykit_pay", "paykit_contacts", "paykit_allowance"]
        );
    }

    #[test]
    fn test_approval_adds_required_scopes() {
        let executor = AppScopes::new().allowance_execute().build().unwrap();
        assert!(executor.scopes.contains(&"paykit_pay".to_owned()));
        assert!(executor.scopes.contains(&"paykit_allowance".to_owned()));
        assert!(executor.scopes.contains(&"paykit_contacts".to_owned()));
        assert!(executor.permissions.contains(&Permission::ListsRead));
        let contacts = AppScopes::new().manage_contacts().build().unwrap();
        assert_eq!(
            contacts.scopes,
            vec!["paykit_contacts", "paykit_manage_contacts"]
        );
    }

    #[test]
    fn test_approval_labelled_seller_gets_request_permissions() {
        let label = Label::parse("shop1").unwrap();
        let shop = AppScopes::new().request_label(&label).build().unwrap();
        assert_eq!(
            shop.scopes,
            vec![
                "paykit_request:shop1",
                "paykit_settlements",
                "paykit_contacts"
            ]
        );
        assert_eq!(
            shop.permissions,
            vec![Permission::ListsRead, Permission::ReplyAdd]
        );
        // Plain `paykit_request` asks for the same scopes it requires.
        let payee = AppScopes::new().request().build().unwrap();
        assert_eq!(
            payee.scopes,
            vec!["paykit_request", "paykit_settlements", "paykit_contacts"]
        );
    }

    #[test]
    fn test_approval_refuses_request_beside_a_label() {
        let label = Label::parse("shop1").unwrap();
        assert!(AppScopes::new()
            .request()
            .request_label(&label)
            .build()
            .is_err());
    }

    #[test]
    fn test_approval_refuses_nine_labels() {
        let mut scopes = AppScopes::new();
        for i in 0..9 {
            scopes = scopes.request_label(&Label::parse(&format!("shop{i}")).unwrap());
        }
        assert!(scopes.build().is_err());
    }
}
