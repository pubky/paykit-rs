//! Taking together what several copies of one activity record hold (Paykit spec 6.1, "Joining").

use paykit_lib::records::{ActivityRecord, StoredMessage};

use crate::activity::{self, Role};
use crate::divergent::adds_stop;

/// Take into `record` what `other`, another copy of the same record, holds and it lacks (Paykit
/// spec 6.1, "Joining"), and whether there was any. Of two different messages of one role
/// `record` keeps its own.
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
    took | join_allowance(record, other)
}

/// Take into `record` the Allowance that `other` names, together with its moves to others, where the
/// readers of `record` take both whole: it names the same one or none, the list begins with its own,
/// each move it lacks starts after every Billing Period it lists as attempted, and there are at most
/// 16. Else it keeps its own of both, or none: with the first alone, periods would be paid under an
/// Allowance the user moved them from (Paykit spec 6.1, "Joining"; Paykit wire 5.3, "Seen
/// Allowance").
fn join_allowance(record: &mut ActivityRecord, other: &ActivityRecord) -> bool {
    if other.allowance_id.is_none()
        || record.allowance_id == other.allowance_id
            && record.reassociations == other.reassociations
    {
        return false;
    }
    let joined = ActivityRecord {
        allowance_id: other.allowance_id.clone(),
        reassociations: other.reassociations.clone(),
        ..record.clone()
    };
    let taken = record.check_later_write_built_on(&joined).is_ok();
    if taken {
        *record = joined;
    }
    taken
}

/// [`join`], for a stop alone: a rejection, a cancellation or `manual_only` (Paykit spec 6,
/// "Divergent records").
pub(super) fn join_stops(record: &mut ActivityRecord, other: &ActivityRecord) -> bool {
    let stops = ActivityRecord {
        response: other.response.clone().filter(adds_stop),
        cancellation: other.cancellation.clone(),
        manual_only: other.manual_only,
        ..record.clone()
    };
    join(record, &stops)
}

#[cfg(test)]
mod tests {
    use paykit_lib::bodies::{PaymentProof, PaymentReceipt};
    use paykit_lib::identifiers::{AllowanceId, SettlementId};
    use paykit_lib::records::{ActivitySide, Reassociation, RecordedSettlement};
    use paykit_lib::{AttemptId, PaymentEndpointIdentifier};
    use serde_json::json;

    use super::*;
    use crate::testkit::{object, Party};

    /// 1 January 2026, in Unix seconds.
    const FIRST_DAY: u64 = 1_767_225_600;

    /// Alice pays bob's request.
    struct Sale {
        alice: Party,
        bob: Party,
        request: StoredMessage,
    }

    impl Sale {
        fn new() -> Self {
            Self::of(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "order-1",
                "proposal_expires_at": null
            }))
        }

        /// Of a subscription due every day from [`FIRST_DAY`] on.
        fn daily() -> Self {
            let from = "2026-01-01T00:00:00.000Z";
            Self::of(json!({
                "amount": { "asset": "btc", "value": "1" },
                "payment_reference": "plan-1",
                "proposal_expires_at": null,
                "recurrence": {
                    "every": 1, "unit": "day", "anchor": from, "starts_at": from, "ends_at": null
                }
            }))
        }

        fn of(terms: serde_json::Value) -> Self {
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

    /// Whatever is taken of the Allowance and its moves, all else that the file holds is.
    #[test]
    fn test_history_join_takes_the_allowance_with_all_its_moves_or_neither() {
        let sale = Sale::daily();
        let allowance = |id| AllowanceId::parse(id).unwrap();
        let first = &allowance("d0efffb7-191b-4709-b6c7-e343af5500b4");
        let other = &allowance("55de1f16-1a9e-4504-bc9c-57efc3a2b38c");
        let day = |day: u64| FIRST_DAY + day * 86_400;
        let to = |allowance: &AllowanceId, from| Reassociation {
            allowance_id: allowance.clone(),
            from_period: day(from),
        };
        // The user moves the request on day 1 and every day after, from one to the other.
        let moves = |until: u64| -> Vec<_> {
            let on = |day| to(if day % 2 == 1 { other } else { first }, day);
            (1..=until).map(on).collect()
        };
        let under =
            |allowance: Option<&AllowanceId>, moves, attempted: Option<u64>| ActivityRecord {
                allowance_id: allowance.cloned(),
                reassociations: moves,
                attempted_periods: attempted.map(day).into_iter().collect(),
                ..sale.record(ActivitySide::Payer)
            };
        let filed = |until| ActivityRecord {
            manual_only: true,
            ..under(Some(first), moves(until), None)
        };
        for (held, filed, taken) in [
            (under(None, vec![], None), filed(2), true),
            (under(Some(first), vec![], None), filed(2), true),
            (under(Some(first), moves(2), None), filed(1), false),
            (under(Some(first), moves(15), None), filed(16), true),
            (under(Some(first), moves(15), None), filed(17), false),
            (under(None, vec![], None), filed(17), false),
            // The last period attempted is before the first move it lacks, at it, or after it.
            (under(Some(first), moves(1), Some(1)), filed(2), true),
            (under(Some(first), moves(1), Some(2)), filed(2), false),
            (under(Some(first), moves(1), Some(3)), filed(2), false),
            (under(None, vec![], Some(0)), filed(2), true),
            (under(None, vec![], Some(1)), filed(2), false),
            // Another Allowance, and another list.
            (under(Some(other), vec![], None), filed(2), false),
            (
                under(Some(first), vec![to(other, 2)], None),
                filed(2),
                false,
            ),
        ] {
            let mut record = held.clone();
            assert_eq!(join_allowance(&mut record, &filed), taken);
            assert!(join(&mut record, &filed) && record.manual_only);
            let expected = if taken { &filed } else { &held };
            assert!(record.allowance_id == expected.allowance_id);
            assert!(record.reassociations == expected.reassociations);
            assert!(record.attempted_periods == held.attempted_periods);
            assert!(record.to_json().is_ok());
            assert!(!join(&mut record, &filed));
        }
    }
}
