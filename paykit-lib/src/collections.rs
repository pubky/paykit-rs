//! Paykit's collections and their fixed policies (Paykit spec 6, Paykit wire 5.1).
//!
//! Each collection's records use one fixed policy; a `payee_activity` record of a request
//! sent under a label uses that label's policy instead. Apps ignore any record in these
//! collections whose policy differs, so no app can plant a record readable under another
//! scope or another label. Record keys derive from the collection, the blinded natural key
//! and the policy hash (Dispatch wire 1.5), so a labelled request's record sits at another key
//! than an unlabelled one's.

use pubky_dispatch_core::ident::{collection_id, NamingKey, Policy};

use crate::error::Result;
use crate::scopes::{Label, PaykitScope, ScopeName};

/// One of Paykit's collections (Paykit spec 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Collection {
    /// `payer_activity`: one record per request received, Billing Period, or payment made
    /// without a request.
    PayerActivity,
    /// `payee_activity`: the same, from the payee's side.
    PayeeActivity,
    /// `payment_lists`: one record per payee and publishing app.
    PaymentLists,
    /// `allowance_proposals`: one ordinary record per pending proposal.
    AllowanceProposals,
    /// `allowances`: one record per Allowance, on either side.
    Allowances,
    /// `allowance_ledgers`: one ledger per Allowance.
    AllowanceLedgers,
    /// `block_floor`: one permanent record, the identity's block floor, never deleted
    /// (Paykit wire 5.6).
    BlockFloor,
    /// `settlements`: at most 1,024 bucket records, the marks of the settlements any own
    /// payee app has credited (Paykit wire 5.7).
    Settlements,
    /// One recovery upload report per original app and opening identity document.
    RecoveryUploads,
    /// `payer_history`: one permanent record, which names the index of the payer's records
    /// moved to the Homeserver (Paykit spec 6.1).
    PayerHistory,
    /// `payee_history`: the same for the payee's records, one record for the unlabelled ones
    /// and one per label.
    PayeeHistory,
}

impl Collection {
    /// Every collection.
    pub const ALL: [Collection; 11] = [
        Self::PayerActivity,
        Self::PayeeActivity,
        Self::PaymentLists,
        Self::AllowanceProposals,
        Self::Allowances,
        Self::AllowanceLedgers,
        Self::BlockFloor,
        Self::Settlements,
        Self::RecoveryUploads,
        Self::PayerHistory,
        Self::PayeeHistory,
    ];

    /// Canonical collection name for per-recipient Private Payment List publication
    /// counters (Paykit spec 6, Paykit wire 1.5, Dispatch spec 1).
    pub const PRIVATE_LIST_PUBLICATIONS: &'static str = "paykit.private_list_publications";

    /// The collection's canonical name, prefixed with Paykit's protocol root as for its
    /// kinds (Paykit spec 6, Paykit wire 1.5, Dispatch spec 1).
    pub fn name(self) -> &'static str {
        match self {
            Self::PayerActivity => "paykit.payer_activity",
            Self::PayeeActivity => "paykit.payee_activity",
            Self::PaymentLists => "paykit.payment_lists",
            Self::AllowanceProposals => "paykit.allowance_proposals",
            Self::Allowances => "paykit.allowances",
            Self::AllowanceLedgers => "paykit.allowance_ledgers",
            Self::BlockFloor => "paykit.block_floor",
            Self::Settlements => "paykit.settlements",
            Self::RecoveryUploads => "paykit.recovery_uploads",
            Self::PayerHistory => "paykit.payer_history",
            Self::PayeeHistory => "paykit.payee_history",
        }
    }

    /// The collection of the history record that says, under the same label's policy, whether
    /// records of this one's side were moved to the Homeserver, so that one that isn't at the
    /// Dispatch may have been too (Paykit spec 6.1, "Not here"); `None` for a collection whose
    /// absent records say nothing of a payment.
    pub fn history(self) -> Option<Self> {
        match self {
            Self::PayerActivity | Self::PaymentLists => Some(Self::PayerHistory),
            Self::PayeeActivity => Some(Self::PayeeHistory),
            _ => None,
        }
    }

    /// The collection of a name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }

    /// The collection's fixed policy (Paykit wire 5.1).
    pub fn fixed_policy(self) -> Policy {
        match self {
            Self::PayerActivity | Self::PaymentLists => Policy::new("paykit_pay", &["paykit_pay"]),
            // Permanent in every generation: the service refuses a delete (Paykit wire 5.1, 5.6).
            Self::BlockFloor | Self::PayerHistory => {
                Policy::new("paykit_pay", &["paykit_pay"]).permanent(None)
            }
            Self::PayeeActivity => Policy::new("paykit_request", &["paykit_request"]),
            Self::PayeeHistory => {
                Policy::new("paykit_request", &["paykit_request"]).permanent(None)
            }
            Self::Allowances => {
                Policy::new("paykit_allowance", &["paykit_allowance"]).permanent(None)
            }
            Self::AllowanceProposals => Policy::new("paykit_allowance", &["paykit_allowance"]),
            Self::AllowanceLedgers => {
                Policy::new("paykit_allowance", &["paykit_allowance_execute"]).permanent(None)
            }
            Self::Settlements => {
                Policy::new("paykit_settlements", &["paykit_settlements"]).permanent(None)
            }
            Self::RecoveryUploads => {
                Policy::new(crate::scopes::RECOVERY, &[crate::scopes::RECOVERY])
            }
        }
    }

    /// The policy of a record about a request sent under `label` (Paykit spec 6): a
    /// `payee_activity` record of a labelled request has its label's policy, `read_scope =
    /// paykit_request:<label>` and `write_scopes = ["paykit_request:<label>"]`, and the label's
    /// `payee_history` record the same scopes, permanent; every other record keeps its
    /// collection's fixed policy, a `payer_activity` record whatever the request's label, and a
    /// `settlements` bucket one policy for every label.
    pub fn policy(self, label: Option<&Label>) -> Policy {
        match (self, label) {
            (Self::PayeeActivity, Some(label)) => {
                let scope = label.scope();
                Policy::new(&scope, &[scope.as_str()])
            }
            (Self::PayeeHistory, Some(label)) => {
                let scope = label.scope();
                Policy::new(&scope, &[scope.as_str()]).permanent(None)
            }
            _ => self.fixed_policy(),
        }
    }

    /// Which policy a record's policy is, if it is one this collection allows (Paykit wire
    /// 5.1): `Some(None)` for the fixed policy, `Some(Some(label))` for a labelled policy of
    /// `payee_activity` or `payee_history`, and `None` for any other, which apps ignore.
    pub fn policy_label(self, policy: &Policy) -> Option<Option<Label>> {
        if *policy == self.fixed_policy() {
            return Some(None);
        }
        if !matches!(self, Self::PayeeActivity | Self::PayeeHistory) {
            return None;
        }
        match PaykitScope::classify(&policy.read_scope) {
            ScopeName::Paykit(PaykitScope::RequestLabel(label))
                if *policy == self.policy(Some(&label)) =>
            {
                Some(Some(label))
            }
            _ => None,
        }
    }

    /// The opaque collection ID for `identity` under `naming_key` (Dispatch spec 13.3,
    /// Dispatch wire 1.5).
    pub fn id(self, identity: &[u8; 32], naming_key: &NamingKey) -> [u8; 32] {
        collection_id(identity, naming_key, self.name())
    }

    /// The record key of a natural key in this collection, under the policy for `label`
    /// ([`Collection::policy`]), derived for `identity` with the naming key of the identity
    /// whose Dispatch holds it (Dispatch spec 13.3, Dispatch wire 1.5).
    ///
    /// # Errors
    ///
    /// [`crate::Error::Dispatch`] if the policy hash can't be computed.
    pub fn record_key(
        self,
        identity: &[u8; 32],
        naming_key: &NamingKey,
        natural_key: &[u8],
        label: Option<&Label>,
    ) -> Result<[u8; 32]> {
        let policy = self.policy(label);
        let id = self.id(identity, naming_key);
        Ok(naming_key.record_key(&id, natural_key, &policy)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_collections_fixed_policies() {
        assert_eq!(
            Collection::PayerActivity.fixed_policy(),
            Policy::new("paykit_pay", &["paykit_pay"])
        );
        assert_eq!(
            Collection::PayeeActivity.fixed_policy(),
            Policy::new("paykit_request", &["paykit_request"])
        );
        assert_eq!(
            Collection::PaymentLists.fixed_policy(),
            Policy::new("paykit_pay", &["paykit_pay"])
        );
        assert_eq!(
            Collection::AllowanceProposals.fixed_policy(),
            Policy::new("paykit_allowance", &["paykit_allowance"])
        );
        assert_eq!(
            Collection::Allowances.fixed_policy(),
            Policy::new("paykit_allowance", &["paykit_allowance"]).permanent(None)
        );
        assert_eq!(
            Collection::AllowanceLedgers.fixed_policy(),
            Policy::new("paykit_allowance", &["paykit_allowance_execute"]).permanent(None)
        );
        assert_eq!(
            Collection::BlockFloor.fixed_policy(),
            Policy::new("paykit_pay", &["paykit_pay"]).permanent(None)
        );
        assert_eq!(
            Collection::Settlements.fixed_policy(),
            Policy::new("paykit_settlements", &["paykit_settlements"]).permanent(None)
        );
        for c in Collection::ALL {
            assert_eq!(Collection::from_name(c.name()), Some(c));
        }
        assert_eq!(Collection::from_name("other"), None);
    }

    /// Whoever may write a record may delete it, unless the policy is permanent: no policy of
    /// Paykit's names a scope of its own for deletes (Paykit wire 5.1, Dispatch spec 10.3).
    #[test]
    fn test_collections_policies_name_no_delete_scope() {
        let label = Label::parse("shop1").unwrap();
        for c in Collection::ALL {
            for label in [None, Some(&label)] {
                assert_eq!(c.policy(label).delete_scope, None, "{c:?} {label:?}");
            }
        }
    }

    #[test]
    fn test_collections_history_records_have_the_scopes_of_what_they_speak_for() {
        let label = Label::parse("shop1").unwrap();
        for collection in Collection::ALL {
            let Some(history) = collection.history() else {
                continue;
            };
            for label in [None, Some(&label)] {
                let (records, history) = (collection.policy(label), history.policy(label));
                assert_eq!(history.read_scope, records.read_scope, "{collection:?}");
                assert_eq!(history.write_scopes, records.write_scopes, "{collection:?}");
                // Never deleted, whoever writes it.
                let scope = records.read_scope.as_str();
                assert_eq!(history, Policy::new(scope, &[scope]).permanent(None));
            }
        }
        assert_eq!(
            Collection::ALL
                .map(|c| (c, c.history()))
                .into_iter()
                .filter(|(_, h)| h.is_some())
                .count(),
            3
        );
        for own in [Collection::PayerHistory, Collection::PayeeHistory] {
            assert_eq!(own.history(), None);
        }
    }

    #[test]
    fn test_collections_payee_history_takes_a_labels_permanent_policy_only() {
        let label = Label::parse("shop1").unwrap();
        let history = Collection::PayeeHistory;
        assert_eq!(history.policy_label(&history.fixed_policy()), Some(None));
        assert_eq!(
            history.policy_label(&history.policy(Some(&label))),
            Some(Some(label.clone()))
        );
        for other in [
            Policy::new("paykit_request:shop1", &["paykit_request:shop1"]),
            Policy::new("paykit_request:shop1", &["paykit_request"]).permanent(None),
            Policy::new("paykit_request:shop1", &["paykit_request:shop1"]).permanent(Some(1)),
            Policy::new("paykit_request", &["paykit_request"]),
            Policy::new("paykit_pay", &["paykit_pay"]).permanent(None),
        ] {
            assert_eq!(history.policy_label(&other), None, "{other:?}");
        }
        let payer = Collection::PayerHistory;
        assert_eq!(payer.policy(Some(&label)), payer.fixed_policy());
        assert_eq!(payer.policy_label(&history.policy(Some(&label))), None);
    }

    #[test]
    fn test_collections_labelled_policy_only_for_payee_activity() {
        let label = Label::parse("shop1").unwrap();
        let labelled = Collection::PayeeActivity.policy(Some(&label));
        assert_eq!(
            labelled,
            Policy::new("paykit_request:shop1", &["paykit_request:shop1"])
        );
        assert_eq!(
            Collection::PayeeActivity.policy_label(&labelled),
            Some(Some(label.clone()))
        );
        assert_eq!(
            Collection::PayerActivity.policy(Some(&label)),
            Collection::PayerActivity.fixed_policy()
        );
        assert_eq!(Collection::PayerActivity.policy_label(&labelled), None);
    }

    #[test]
    fn test_collections_refuse_other_policies() {
        let request = Policy::new("paykit_request", &["paykit_request"]);
        for policy in [
            Policy::new("paykit_request:shop1", &["paykit_request"]),
            Policy::new("paykit_request:Shop1", &["paykit_request:Shop1"]),
            Policy::new("paykit_pay", &["paykit_pay", "paykit_request"]),
            Policy::new("paykit_request", &["paykit_pay"]),
            request.clone().with_delete_scope("paykit_request"),
            request.permanent(None),
        ] {
            assert_eq!(
                Collection::PayeeActivity.policy_label(&policy),
                None,
                "{policy:?}"
            );
        }
        assert_eq!(
            Collection::PayerActivity
                .policy_label(&Policy::new("paykit_request", &["paykit_request"])),
            None
        );
    }

    #[test]
    fn test_collections_ledger_requires_the_permanent_executor_policy() {
        let ledger = Collection::AllowanceLedgers;
        assert_eq!(ledger.policy_label(&ledger.fixed_policy()), Some(None));
        for other in [
            Policy::new("paykit_allowance", &["paykit_allowance_execute"]),
            Policy::new("paykit_allowance", &["paykit_allowance"]).permanent(None),
            Policy::new("paykit_allowance", &["paykit_allowance_execute"]).permanent(Some(1)),
        ] {
            assert_eq!(ledger.policy_label(&other), None);
        }
    }

    #[test]
    fn test_collections_settlements_have_one_policy_for_every_label() {
        let label = Label::parse("shop1").unwrap();
        let fixed = Collection::Settlements.fixed_policy();
        assert_eq!(Collection::Settlements.policy(Some(&label)), fixed);
        assert_eq!(Collection::Settlements.policy_label(&fixed), Some(None));
        for other in [
            Policy::new("paykit_settlements", &["paykit_settlements"]),
            Policy::new("paykit_settlements", &["paykit_settlements"]).permanent(Some(1)),
            Policy::new("paykit_request", &["paykit_request"]),
            Policy::new("paykit_request:shop1", &["paykit_request:shop1"]),
            Policy::new(
                "paykit_settlements",
                &["paykit_settlements", "paykit_request"],
            ),
            Policy::new("paykit_settlements", &["paykit_request"]),
        ] {
            assert_eq!(
                Collection::Settlements.policy_label(&other),
                None,
                "{other:?}"
            );
        }
        let own = [2; 32];
        let nk = NamingKey::from_bytes([1; 32]);
        assert_eq!(
            Collection::Settlements
                .record_key(&own, &nk, b"k", Some(&label))
                .unwrap(),
            Collection::Settlements
                .record_key(&own, &nk, b"k", None)
                .unwrap()
        );
    }

    #[test]
    fn test_collections_record_key_depends_on_the_label() {
        let own = [2; 32];
        let nk = NamingKey::from_bytes([1; 32]);
        let label = Label::parse("shop1").unwrap();
        let fixed = Collection::PayeeActivity
            .record_key(&own, &nk, b"k", None)
            .unwrap();
        let labelled = Collection::PayeeActivity
            .record_key(&own, &nk, b"k", Some(&label))
            .unwrap();
        assert_ne!(fixed, labelled);
        let payer = Collection::PayerActivity
            .record_key(&own, &nk, b"k", Some(&label))
            .unwrap();
        assert_eq!(
            payer,
            Collection::PayerActivity
                .record_key(&own, &nk, b"k", None)
                .unwrap()
        );
        // Opaque collection IDs also bind the owner identity (Dispatch spec 13.3).
        assert_ne!(
            Collection::PayeeActivity.id(&own, &nk),
            Collection::PayeeActivity.id(&[3; 32], &nk)
        );
    }
}
