//! Taking together what several copies of one activity record hold (Paykit spec 6.1, "Joining").

use paykit_lib::records::{ActivityRecord, StoredMessage};

use crate::activity::{self, Role};

/// Take into `record` what `other`, another copy of the same record, holds and it lacks (Paykit
/// spec 6.1, "Joining"), and whether there was any. Of two different messages of one role, or two
/// Allowances, `record` keeps its own. Neither is the request's record of a recurring request,
/// which never moves.
pub(super) fn join(record: &mut ActivityRecord, other: &ActivityRecord) -> bool {
    let mut took = false;
    for (_, message) in other.stored() {
        let Some(role) = Role::of(message.body()) else {
            continue;
        };
        let lacks = match role {
            Role::Request => record.request.is_none(),
            Role::Response => record.response.is_none(),
            Role::Cancellation => record.cancellation.is_none(),
            Role::Proof => record.proof.is_none(),
            // Only beside the proof it confirms, which was taken before it (Paykit wire 4.11).
            Role::Receipt => {
                let proof = |of: &ActivityRecord| of.proof.as_ref().map(StoredMessage::hash);
                record.receipt.is_none() && proof(record) == proof(other)
            }
            Role::PeriodDetails => true,
        };
        if !lacks || !activity::place(record, role, message.clone()) {
            continue;
        }
        took = true;
        if role == Role::Receipt && record.settlement.is_none() {
            record.settlement.clone_from(&other.settlement);
        }
    }
    if other.manual_only && !record.manual_only {
        record.manual_only = true;
        took = true;
    }
    if record.allowance_id.is_none() && other.allowance_id.is_some() {
        record.allowance_id.clone_from(&other.allowance_id);
        took = true;
    }
    took
}

#[cfg(test)]
mod tests {
    use paykit_lib::bodies::{PaymentProof, PaymentReceipt};
    use paykit_lib::identifiers::{AllowanceId, SettlementId};
    use paykit_lib::records::{ActivitySide, RecordedSettlement};
    use paykit_lib::{AttemptId, PaymentEndpointIdentifier};
    use serde_json::json;

    use super::*;
    use crate::testkit::{object, Party};

    /// Alice pays bob's request.
    struct Sale {
        alice: Party,
        bob: Party,
        request: StoredMessage,
    }

    impl Sale {
        fn new() -> Self {
            let terms = json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order-1",
                "proposal_expires_at": null
            });
            let [alice, bob] = [("alice", "paykit_pay"), ("bob", "paykit_request")]
                .map(|(name, scope)| Party::new(name, "app", &[scope, "paykit_contacts"]));
            let request = bob.message(&alice, "paykit.payment_request", vec![], object(terms));
            Self {
                alice,
                bob,
                request,
            }
        }

        /// Alice's record of it, or bob's.
        fn record(&self, side: ActivitySide) -> ActivityRecord {
            let of = match side {
                ActivitySide::Payer => &self.bob,
                ActivitySide::Payee => &self.alice,
            };
            let mut record = activity::empty(side, of.id());
            activity::place(&mut record, Role::Request, self.request.clone());
            record
        }

        fn proof(&self, attempt: u8) -> StoredMessage {
            let body = PaymentProof {
                attempt_id: AttemptId::from_bytes([attempt; 16]),
                billing_period: None,
                payment_endpoint_identifier: PaymentEndpointIdentifier::new("btc-lightning-bolt11")
                    .unwrap(),
                payment_app_id: self.bob.app_id(),
                list_version: None,
                amount: None,
                allowance_id: None,
                label: None,
                payment_reference: None,
                proof: object(json!({ "preimage": "00" })),
            };
            let (refs, body) = (vec![self.request.hash()], body.to_body(1).unwrap());
            self.alice
                .message(&self.bob, "paykit.payment_proof", refs, body)
        }

        fn receipt(&self, proof: &StoredMessage, attempt: u8) -> StoredMessage {
            let body = PaymentReceipt {
                attempt_id: AttemptId::from_bytes([attempt; 16]),
                billing_period: None,
                metadata: None,
                payment_reference: None,
            };
            let refs = vec![proof.hash(), self.request.hash()];
            let body = body.to_body(2).unwrap();
            self.bob
                .message(&self.alice, "paykit.payment_receipt", refs, body)
        }

        /// Bob's record with the payment of `attempt` credited.
        fn credited(&self, attempt: u8) -> ActivityRecord {
            let mut record = self.record(ActivitySide::Payee);
            let proof = self.proof(attempt);
            let receipt = self.receipt(&proof, attempt);
            activity::place(&mut record, Role::Proof, proof);
            activity::place(&mut record, Role::Receipt, receipt);
            let id = SettlementId::new(vec![attempt]).unwrap();
            record.settlement = Some(RecordedSettlement::Named(id));
            record
        }
    }

    #[test]
    fn test_history_join_takes_a_receipt_with_its_proof_and_settlement() {
        let sale = Sale::new();
        let mut record = sale.record(ActivitySide::Payee);
        assert!(join(&mut record, &sale.credited(1)));
        assert!(record.settlement == sale.credited(1).settlement);
        assert!(record.proof.is_some() && record.receipt.is_some());
        assert!(record.to_json().is_ok());
        assert!(!join(&mut record, &sale.credited(1)));
    }

    #[test]
    fn test_history_join_keeps_its_own_proof_without_the_receipt_of_another() {
        let sale = Sale::new();
        let mut record = sale.record(ActivitySide::Payee);
        let own = sale.proof(2);
        activity::place(&mut record, Role::Proof, own.clone());
        assert!(!join(&mut record, &sale.credited(1)));
        assert_eq!(record.proof.unwrap().hash(), own.hash());
        assert!(record.receipt.is_none() && record.settlement.is_none());
    }

    #[test]
    fn test_history_join_takes_manual_only_and_never_drops_it() {
        let sale = Sale::new();
        let mut record = sale.record(ActivitySide::Payer);
        let by_hand = ActivityRecord {
            manual_only: true,
            ..record.clone()
        };
        assert!(join(&mut record, &by_hand) && record.manual_only);
        assert!(!join(&mut record, &sale.record(ActivitySide::Payer)) && record.manual_only);
    }

    #[test]
    fn test_history_join_takes_the_allowance_where_it_names_none() {
        let sale = Sale::new();
        let under = |id: Option<&str>| ActivityRecord {
            allowance_id: id.map(|id| AllowanceId::parse(id).unwrap()),
            ..sale.record(ActivitySide::Payer)
        };
        let first = under(Some("d0efffb7-191b-4709-b6c7-e343af5500b4"));
        let other = under(Some("55de1f16-1a9e-4504-bc9c-57efc3a2b38c"));
        let mut record = under(None);
        assert!(join(&mut record, &first));
        assert!(record.allowance_id == first.allowance_id);
        assert!(!join(&mut record, &other) && !join(&mut record, &under(None)));
        assert!(record.allowance_id == first.allowance_id);
        assert!(record.to_json().is_ok());
    }
}
