//! The Homeserver folders of an app's roles (Paykit spec 3.4).
//!
//! What an identity keeps for its payments beyond the Dispatch lies in one folder per role: the
//! payer's, the payee's, one per label, and one for the settlement marks. An app asks for the
//! folder of each scope it asks for, `path:rw`, with the approval request (Dispatch spec 3.4),
//! so the user approves it with the app and is asked nothing later.
//!
//! The paths are fixed: another path would need a new approval of every app.
//!
//! - They are private, and outside the Dispatch's own folders, as a protocol's files must be
//!   (Dispatch wire 3.9 step 3).
//! - Each role has its own, so an app can't touch what a role it doesn't have keeps.
//! - The labels' folders lie in the payee's. Plain `paykit_request` acts under every label, so
//!   its one folder holds them all, also a label's whose app is gone, while an app of a label
//!   reaches its own alone. No request asks for both, since no app holds both (Paykit spec
//!   3.1), so no path asked for covers another.
//! - `labels/` stands before a label, which can be any word: no label can name what the payee's
//!   folder holds beside them.

use crate::scopes::PaykitScope;

/// Where every folder of [`PaykitScope::homeserver_folder`] lies.
const ROOT: &str = "/priv/paykit/v1/";

impl PaykitScope {
    /// The folder of the user's Homeserver that an app holding this scope reads and writes, if
    /// the scope has one (Paykit spec 3.4). It ends in `/`.
    pub fn homeserver_folder(&self) -> Option<String> {
        Some(match self {
            Self::Pay => format!("{ROOT}payer/"),
            Self::Request => format!("{ROOT}payee/"),
            Self::RequestLabel(label) => format!("{ROOT}payee/labels/{}/", label.as_str()),
            // Every payee app marks the settlements it credits, whatever its labels. This
            // version writes nothing here.
            Self::Settlements => format!("{ROOT}settlements/"),
            Self::Recovery
            | Self::Allowance
            | Self::AllowanceExecute
            | Self::Contacts
            | Self::ManageContacts
            | Self::Extension(_) => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::scopes::{paykit_scopes, PAYKIT_SCOPE_NAMES};

    fn folders(scopes: &[&str]) -> Vec<String> {
        let scopes: Vec<String> = scopes.iter().map(|s| (*s).to_owned()).collect();
        paykit_scopes(&scopes)
            .iter()
            .filter_map(|scope| scope.homeserver_folder())
            .collect()
    }

    #[test]
    fn test_folders_are_those_of_the_roles() {
        assert_eq!(
            folders(&PAYKIT_SCOPE_NAMES),
            [
                "/priv/paykit/v1/payer/",
                "/priv/paykit/v1/payee/",
                "/priv/paykit/v1/settlements/",
            ]
        );
        assert_eq!(
            folders(&["paykit_request:shop1", "paykit_request:labels"]),
            [
                "/priv/paykit/v1/payee/labels/shop1/",
                "/priv/paykit/v1/payee/labels/labels/",
            ]
        );
        assert!(folders(&["paykit_ext:paykit-cap", "paykit_future", "chat"]).is_empty());
    }

    /// The payee's folder covers every label's, and nothing covers another role's: a payer
    /// app, a payee app and the app of each label reach what is theirs.
    #[test]
    fn test_folders_cover_no_other_role() {
        let of = |scope| folders(&[scope]).remove(0);
        let label = of("paykit_request:shop1");
        assert!(label.starts_with(&of("paykit_request")));
        let apart = [
            of("paykit_pay"),
            label,
            of("paykit_request:shop10"),
            of("paykit_settlements"),
        ];
        for (n, one) in apart.iter().enumerate() {
            for other in &apart[n + 1..] {
                assert!(!one.starts_with(other.as_str()) && !other.starts_with(one.as_str()));
            }
        }
        for other in ["paykit_pay", "paykit_settlements"] {
            assert!(!of(other).starts_with(&of("paykit_request")));
        }
    }
}
