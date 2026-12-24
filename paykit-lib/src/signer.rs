//! Paykit as the signer knows it (Paykit spec 3.1, 3.2, 3.4, 3.5; Dispatch spec 1, 3.2).
//!
//! A signer issues an app's certificate only for scopes a protocol it registered owns, with
//! the Dispatch permissions that protocol's table gives them, and keys for the scopes the
//! protocol says have them. [`PaykitProtocol`] is Paykit's answer to each of those, from the
//! same table an app checks its own certificate by ([`crate::scopes`]), so the app takes what
//! the signer issues for Paykit's scopes. A host registers it once, in the signer's
//! `Protocols` set:
//!
//! ```
//! use std::sync::Arc;
//! use paykit_lib::signer::PaykitProtocol;
//! use pubky_dispatch_signer::Protocols;
//!
//! let protocols = Protocols::new(vec![Arc::new(PaykitProtocol)]).unwrap();
//! let terms = protocols.terms(&["paykit_pay".into(), "paykit_contacts".into()]).unwrap();
//! assert_eq!(
//!     terms.permission_names(),
//!     ["claims.read", "claims.write", "lists.read", "reply.add"]
//! );
//! ```
//!
//! Security: these answers decide which permissions and keys a certificate carries. They are
//! pure and deterministic, as the signer requires: a signer that receives the identity in a
//! hand-over judges the same certificates the same way.

use pubky_dispatch_core::scopes::Permission;
use pubky_dispatch_signer::{GrantPath, Protocol, ScopeDef};

use crate::scopes::{
    check_requested_scopes, paykit_scopes, permissions_for, PaykitScope, ScopeName, PAYKIT_PREFIX,
    PAYKIT_SCOPE_NAMES,
};

/// Paykit's protocol on the Dispatch, for the signer's `Protocols` set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaykitProtocol;

/// The one of Paykit's scope names without keys (Paykit spec 3.5): `paykit_ext`, whose
/// extension scopes `paykit_ext:<prefix>` have none.
const UNKEYED_ROOT: &str = crate::scopes::EXTENSION;

fn owned(scopes: &[&str]) -> Vec<String> {
    scopes.iter().map(|s| (*s).to_owned()).collect()
}

impl Protocol for PaykitProtocol {
    /// `paykit`, Paykit's protocol name: the signer takes it to own the roots `paykit` and
    /// `paykit` followed by `_` or `-` and more characters (Dispatch wire 3.1 "Scope roots").
    fn name(&self) -> &str {
        PAYKIT_PREFIX
    }

    /// Paykit's scope names (Paykit spec 3.1, 3.2), each a root of Paykit's.
    /// Every one but `paykit_ext` has keys, and so do its sub-scopes, the labels of
    /// `paykit_request` (Paykit spec 3.5). The signer then owns every sub-scope of a root for
    /// Paykit, also one Paykit gives no meaning, such as `paykit_pay:x`, which
    /// [`Protocol::check_scopes`] refuses.
    fn scopes(&self) -> Vec<ScopeDef> {
        PAYKIT_SCOPE_NAMES
            .iter()
            .map(|name| {
                if *name == UNKEYED_ROOT {
                    ScopeDef::unkeyed(name)
                } else {
                    ScopeDef::keyed(name)
                }
            })
            .collect()
    }

    /// Paykit's rules on an app request (Paykit spec 3.1): no malformed extension or labelled
    /// selling scope, at most 8 of each, every scope with the scopes it requires, and no name
    /// Paykit gives no meaning, such as `paykit_pay:x` or a plain `paykit_ext`. The Dispatch's scope
    /// rule, which refuses `paykit_request` beside a label, has already held for the whole
    /// request.
    ///
    /// # Errors
    ///
    /// The rule the request breaks; it never repeats a scope.
    fn check_scopes(&self, scopes: &[&str]) -> Result<(), String> {
        check_requested_scopes(&owned(scopes)).map_err(|error| error.to_string())
    }

    /// The Dispatch permissions Paykit's table gives `scopes` (Paykit spec 3.2), the ones
    /// an app requires in its own certificate.
    fn permissions(&self, scopes: &[&str]) -> Vec<Permission> {
        permissions_for(&owned(scopes))
    }

    /// The Homeserver folder of each of `scopes` that has one
    /// ([`PaykitScope::homeserver_folder`]), with what it is for (Paykit spec 3.4). The user may
    /// decline any of them: an app does without what it keeps there.
    fn grant_paths(&self, _: &[u8; 16], scopes: &[&str]) -> Vec<GrantPath> {
        paykit_scopes(&owned(scopes))
            .iter()
            .filter_map(|scope| {
                Some(GrantPath {
                    path: scope.homeserver_folder()?,
                    purpose: match scope {
                        PaykitScope::Pay => "Keep the history of payments you made",
                        PaykitScope::RequestLabel(_) => {
                            "Keep the history of payments received through this app"
                        }
                        PaykitScope::Settlements => "Keep track of which payments were credited",
                        _ => "Keep the history of payments you received",
                    }
                    .to_owned(),
                })
            })
            .collect()
    }

    /// A labelled selling scope `paykit_request:<label>` belongs to one current app at a time,
    /// so that no two selling apps read and answer each other's sales (Paykit spec 3.1). Every
    /// other scope, plain `paykit_request` included, may be held by several.
    fn one_app(&self, scope: &str) -> bool {
        matches!(
            PaykitScope::classify(scope),
            ScopeName::Paykit(PaykitScope::RequestLabel(_))
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pubky_dispatch_core::keys::{AppKeys, IdentityKey};
    use pubky_dispatch_core::records::{AppCert, AppCertBody};
    use pubky_dispatch_signer::{Protocols, Refusal, ScopeTerms, SignerError};

    use super::*;
    use crate::scopes::{check_own_certificate, keyed_scopes};

    /// Another protocol, beside Paykit, as a wallet that also chats registers it.
    struct Chat;

    impl Protocol for Chat {
        fn name(&self) -> &str {
            "chat"
        }
        fn scopes(&self) -> Vec<ScopeDef> {
            vec![ScopeDef::keyed("chat")]
        }
        fn check_scopes(&self, _: &[&str]) -> Result<(), String> {
            Ok(())
        }
        fn permissions(&self, _: &[&str]) -> Vec<Permission> {
            vec![Permission::ReplyAdd, Permission::ListsRead]
        }
        fn grant_paths(&self, _: &[u8; 16], _: &[&str]) -> Vec<GrantPath> {
            vec![GrantPath {
                path: "/pub/chat/status".into(),
                purpose: "Publish chat status".into(),
            }]
        }
    }

    fn paykit() -> Protocols {
        Protocols::new(vec![Arc::new(PaykitProtocol)]).unwrap()
    }

    fn names(scopes: &[&str]) -> Vec<String> {
        owned(scopes)
    }

    fn terms(protocols: &Protocols, scopes: &[&str]) -> ScopeTerms {
        protocols.terms(&names(scopes)).unwrap()
    }

    fn refusal(protocols: &Protocols, scopes: &[&str]) -> Refusal {
        match protocols.terms(&names(scopes)) {
            Err(SignerError::Refused(refusal)) => refusal,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// A certificate carrying what the signer's terms give `scopes`, as its app reads it.
    fn certificate(scopes: &[&str], terms: &ScopeTerms) -> AppCert {
        let identity = IdentityKey::from_secret([6; 32]);
        let app = AppKeys::from_secrets([4; 32], [5; 32]);
        AppCert::issue(
            &identity,
            AppCertBody::new(
                identity.public(),
                app.signing_public(),
                app.bundle_public(),
                names(scopes),
                &terms.permissions,
                1_767_225_600_000,
                1_767_225_600_000 + 86_400_000,
            ),
        )
        .unwrap()
    }

    #[test]
    fn test_signer_protocol_registers_under_the_reserved_name() {
        let protocols = paykit();
        assert_eq!(protocols.names(), ["paykit"]);
        for scope in [
            "paykit_pay",
            "paykit_request",
            "paykit_request:shop1",
            "paykit_settlements",
            "paykit_recovery",
            "paykit_allowance",
            "paykit_allowance_execute",
            "paykit_contacts",
            "paykit_manage_contacts",
            "paykit_ext:paykit-cap",
        ] {
            assert!(protocols.knows_scope(scope), "{scope}");
        }
        assert!(!protocols.knows_scope("chat"));
    }

    #[test]
    fn test_signer_protocol_keys_follow_paykit_spec_3_5() {
        let protocols = paykit();
        for scope in [
            "paykit_pay",
            "paykit_request",
            "paykit_request:shop1",
            "paykit_settlements",
            "paykit_recovery",
            "paykit_allowance",
            "paykit_allowance_execute",
            "paykit_contacts",
            "paykit_manage_contacts",
        ] {
            assert!(protocols.has_keys(scope), "{scope}");
        }
        assert!(!protocols.has_keys("paykit_ext:paykit-cap"));
        let scopes = [
            "paykit_pay",
            "paykit_request",
            "paykit_settlements",
            "paykit_contacts",
            "paykit_ext:paykit-cap",
        ];
        assert_eq!(
            terms(&protocols, &scopes).keyed,
            keyed_scopes(&names(&scopes))
        );
    }

    #[test]
    fn test_signer_protocol_gives_a_selling_label_to_one_app() {
        let protocols = paykit();
        for scope in ["paykit_request:shop1", "paykit_request:paykit"] {
            assert!(protocols.one_app(scope), "{scope}");
        }
        let labels = ["paykit_request:", "paykit_request:Shop"];
        let others = ["paykit_ext:paykit-cap", "paykit_pay:x", "request:shop1"];
        for scope in PAYKIT_SCOPE_NAMES.into_iter().chain(labels).chain(others) {
            assert!(!protocols.one_app(scope), "{scope}");
        }
    }

    #[test]
    fn test_signer_protocol_certificates_pass_the_own_app_check() {
        let protocols = paykit();
        for scopes in [
            &[
                "paykit_pay",
                "paykit_request",
                "paykit_settlements",
                "paykit_contacts",
                "paykit_manage_contacts",
            ][..],
            &[
                "paykit_pay",
                "paykit_allowance",
                "paykit_allowance_execute",
                "paykit_contacts",
            ],
            &["paykit_pay", "paykit_allowance", "paykit_contacts"],
            &["paykit_pay", "paykit_contacts"],
            &[
                "paykit_request:shop1",
                "paykit_request:shop2",
                "paykit_settlements",
                "paykit_contacts",
            ],
            &["paykit_contacts"],
            &["paykit_settlements"],
            &[
                "paykit_ext:paykit-cap",
                "paykit_request",
                "paykit_settlements",
                "paykit_contacts",
            ],
        ] {
            let terms = terms(&protocols, scopes);
            assert_eq!(
                terms.permissions,
                permissions_for(&names(scopes)),
                "{scopes:?}"
            );
            check_own_certificate(&certificate(scopes, &terms)).unwrap();
        }
    }

    #[test]
    fn test_signer_protocol_beside_another_protocol_passes_the_own_app_check() {
        let protocols = Protocols::new(vec![Arc::new(PaykitProtocol), Arc::new(Chat)]).unwrap();
        let scopes = ["paykit_contacts", "chat"];
        let terms = terms(&protocols, &scopes);
        assert_eq!(terms.permission_names(), ["lists.read", "reply.add"]);
        assert_eq!(terms.keyed, names(&scopes));
        check_own_certificate(&certificate(&scopes, &terms)).unwrap();
    }

    #[test]
    fn test_signer_protocol_refuses_requests_paykits_rules_refuse() {
        let protocols = paykit();
        let nine = |root: &str| -> Vec<String> { (1..=9).map(|n| format!("{root}{n}")).collect() };
        let extensions = nine("paykit_ext:paykit-x");
        let labels = nine("paykit_request:shop");
        for scopes in [
            names(&["paykit_allowance_execute", "paykit_allowance"]),
            names(&["paykit_allowance_execute", "paykit_pay"]),
            names(&["paykit_allowance_execute", "paykit_allowance", "paykit_pay"]),
            names(&["paykit_pay"]),
            names(&["paykit_pay", "paykit_allowance"]),
            names(&["paykit_manage_contacts"]),
            names(&["paykit_ext:cap"]),
            names(&["paykit_ext:paykit"]),
            names(&["paykit_pay:x"]),
            names(&["paykit_pay", "paykit_contacts", "paykit_ext"]),
            names(&["paykit_request"]),
            names(&["paykit_request:shop1"]),
            names(&["paykit_request", "paykit_settlements"]),
            names(&["paykit_request:shop1", "paykit_settlements"]),
            extensions,
            labels,
        ] {
            match protocols.terms(&scopes) {
                Err(SignerError::Refused(Refusal::ProtocolRule { protocol, reason })) => {
                    assert_eq!(protocol, "paykit");
                    // The reason names the rule, never the request's own text.
                    assert!(
                        !reason.contains("shop") && !reason.contains("paykit-x"),
                        "{reason}"
                    );
                }
                other => panic!("{scopes:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_signer_protocol_request_beside_a_label_refused_by_the_scope_rule() {
        assert!(matches!(
            refusal(&paykit(), &["paykit_request", "paykit_request:shop1"]),
            Refusal::Scopes(_)
        ));
    }

    #[test]
    fn test_signer_protocol_another_protocols_scope_unknown_without_it() {
        assert!(matches!(
            refusal(&paykit(), &["paykit_pay", "paykit_contacts", "chat"]),
            Refusal::UnknownScopes { scopes } if scopes == ["chat"]
        ));
    }

    #[test]
    fn test_signer_protocol_adds_the_folder_of_each_role() {
        let protocols = paykit();
        let paths = |scopes: &[&str]| -> Vec<String> {
            let scopes = names(scopes);
            protocols.terms(&scopes).unwrap();
            let added = protocols.grant_paths(&[3; 16], &scopes).unwrap();
            assert!(added.iter().all(|added| !added.purpose.is_empty()));
            added.into_iter().map(|added| added.path).collect()
        };
        assert_eq!(paths(&EXECUTOR), ["/priv/paykit/v1/payer/"]);
        assert_eq!(
            paths(&["paykit_request", "paykit_settlements", "paykit_contacts"]),
            ["/priv/paykit/v1/payee/", "/priv/paykit/v1/settlements/"]
        );
        assert!(paths(&["paykit_allowance", "paykit_contacts"]).is_empty());
        // The most a request asks for: a payer's app selling under 8 labels of the longest
        // name. The Dispatch takes each path, and all of them beside the app's record and
        // backup (Dispatch wire 3.9 step 3).
        let labels: Vec<String> = (1..=8)
            .map(|i| format!("paykit_request:{i}{}", "a".repeat(31)))
            .collect();
        let mut most = vec!["paykit_pay", "paykit_settlements", "paykit_contacts"];
        most.extend(labels.iter().map(String::as_str));
        let most = paths(&most);
        assert_eq!(most.len(), 10);
        let app_id = [3; 16];
        let mut caps = vec![
            pubky_dispatch_core::records::app_record_path(&app_id),
            pubky_dispatch_core::records::app_backup_path(&app_id),
        ];
        caps.extend(most.iter().cloned());
        let caps: Vec<String> = caps.iter().map(|path| format!("{path}:rw")).collect();
        let further = pubky_dispatch_core::records::check_caps(&caps.join(","), &app_id)
            .unwrap()
            .len();
        assert_eq!(further, most.len());
    }

    /// The user may decline any folder (Paykit spec 3.4).
    #[test]
    fn test_signer_protocol_takes_any_set_of_its_folders() {
        let protocols = paykit();
        let scopes = names(&[
            "paykit_pay",
            "paykit_request",
            "paykit_settlements",
            "paykit_contacts",
        ]);
        let added = protocols.grant_paths(&[3; 16], &scopes).unwrap();
        let paths: Vec<&str> = added.iter().map(|added| added.path.as_str()).collect();
        for allowed in [&paths[..], &paths[..1], &paths[1..], &[]] {
            protocols
                .check_grant_paths(&[3; 16], &scopes, allowed)
                .unwrap();
        }
    }

    #[test]
    fn test_signer_protocol_accepts_the_apps_record_and_backup_and_protects_the_signers_paths() {
        use pubky_dispatch_core::records::{
            app_backup_path, app_record_path, check_caps, IDENTITY_PATH, SIGNER_BACKUP_PATH,
        };

        let app_id = [7; 16];
        let record = format!("{}:rw", app_record_path(&app_id));
        assert!(check_caps(&record, &app_id).unwrap().is_empty());
        let backup = app_backup_path(&app_id);
        let caps = format!("{record},{backup}:rw");
        assert!(check_caps(&caps, &app_id).unwrap().is_empty());
        for path in [IDENTITY_PATH, SIGNER_BACKUP_PATH, "/pub/"] {
            assert!(check_caps(&format!("{record},{path}:rw"), &app_id).is_err());
        }
    }

    #[test]
    fn test_signer_protocol_preserves_another_protocols_grant_path() {
        let protocols = Protocols::new(vec![Arc::new(PaykitProtocol), Arc::new(Chat)]).unwrap();
        let scopes = names(&["paykit_pay", "paykit_contacts", "chat"]);
        protocols.terms(&scopes).unwrap();
        let paths = protocols.grant_paths(&[3; 16], &scopes).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0].path, "/priv/paykit/v1/payer/");
        assert_eq!(paths[1].path, "/pub/chat/status");
        assert_eq!(paths[1].purpose, "Publish chat status");
    }

    #[test]
    fn test_signer_protocol_pay_request_without_contacts_refused() {
        let protocols = paykit();
        for scopes in [
            &["paykit_pay"][..],
            &["paykit_pay", "paykit_allowance"],
            &["paykit_pay", "paykit_request"],
        ] {
            match refusal(&protocols, scopes) {
                Refusal::ProtocolRule { protocol, reason } => {
                    assert_eq!(protocol, "paykit");
                    assert!(
                        reason.contains("paykit_pay requires paykit_contacts"),
                        "{reason}"
                    );
                }
                other => panic!("{scopes:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_signer_protocol_pay_request_with_contacts_reads_the_lists() {
        let protocols = paykit();
        for scopes in [
            &["paykit_pay", "paykit_contacts"][..],
            &["paykit_pay", "paykit_allowance", "paykit_contacts"],
        ] {
            let terms = terms(&protocols, scopes);
            assert!(
                terms.permissions.contains(&Permission::ListsRead),
                "{scopes:?}"
            );
            check_own_certificate(&certificate(scopes, &terms)).unwrap();
        }
    }

    /// An Allowance executor's scopes (Paykit spec 3.1).
    const EXECUTOR: [&str; 4] = [
        "paykit_pay",
        "paykit_allowance",
        "paykit_allowance_execute",
        "paykit_contacts",
    ];

    #[test]
    fn test_signer_protocol_executor_renewal_keeps_its_terms() {
        // An automatic renewal keeps the certificate's scopes, and the signer renews it only
        // while the terms those scopes get now are the ones it holds (Dispatch spec 3.2):
        // an executor's are, so it is renewed with `paykit_allowance_execute` and every scope it
        // requires.
        let protocols = paykit();
        let held = certificate(&EXECUTOR, &terms(&protocols, &EXECUTOR));
        let now = protocols.terms(held.scopes()).unwrap();
        assert_eq!(now.permissions, held.permissions());
        assert_eq!(held.scopes(), names(&EXECUTOR).as_slice());
        let scopes: Vec<&str> = held.scopes().iter().map(String::as_str).collect();
        check_own_certificate(&certificate(&scopes, &now)).unwrap();
    }

    #[test]
    fn test_signer_protocol_executor_with_other_terms_isnt_renewed_as_it_is() {
        // An executor's certificate holding other permissions than Paykit's table gives its
        // scopes now: the signer leaves its renewal to the user (Dispatch spec 3.2).
        let protocols = paykit();
        let mut fewer = terms(&protocols, &EXECUTOR);
        fewer.permissions.retain(|p| *p != Permission::ClaimsWrite);
        let held = certificate(&EXECUTOR, &fewer);
        let now = protocols.terms(held.scopes()).unwrap();
        assert_ne!(now.permissions, held.permissions());
    }

    #[test]
    fn test_signer_protocol_dropping_allowance_execute_rotates_the_epoch() {
        // A reduction that removes a scope with keys rotates the data epoch (Paykit spec 3.2,
        // 3.5): `paykit_allowance_execute` has keys, and the scopes left still pass Paykit's rules.
        let protocols = paykit();
        assert!(protocols.has_keys("paykit_allowance_execute"));
        let reduced = ["paykit_pay", "paykit_allowance", "paykit_contacts"];
        check_own_certificate(&certificate(&reduced, &terms(&protocols, &reduced))).unwrap();
    }

    #[test]
    fn test_signer_protocol_executor_without_a_scope_it_requires_refused() {
        // A reduction that drops a scope `paykit_allowance_execute` requires, but keeps it, is
        // refused (Paykit spec 3.1).
        let protocols = paykit();
        for scopes in [
            &[
                "paykit_allowance",
                "paykit_allowance_execute",
                "paykit_contacts",
            ][..],
            &["paykit_pay", "paykit_allowance_execute", "paykit_contacts"],
        ] {
            assert!(
                matches!(refusal(&protocols, scopes), Refusal::ProtocolRule { .. }),
                "{scopes:?}"
            );
        }
    }
}
