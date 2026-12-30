//! A payee learns which counterparties need a new set of endpoints, since a list with a
//! single-use endpoint is signed once (Paykit spec 8.4, "Reusable and single-use endpoints").

use crate::common::{btc, draft, request_from, store, World, HOUR_MS};
use crate::list_renewals::{follow, moved};
use crate::publishing::{
    contacts_shop, give_up_withdrawal, offered, pays, proof_naming, proof_naming_at, proof_on,
    published, request_list, reusable, sent_by_wallet, unknown_list, unpaid_proof_naming, version,
    HALF_LIFETIME_MS,
};
use crate::single_use_lists::{reserved, reserved_with_shared, single_use};
use paykit_lib::bodies::{
    PaymentProof, PrivatePaymentListRequest, RequestDestination, PRIVATE_LIST_MAX_AGE_MS,
};
use paykit_sdk::{
    AppScopes, AttemptId, ListCall, ListWaitReason, PayOptions, PayOutcome, Paykit, PaykitConfig,
    PaykitError, Refusal, UnrequestedPayment,
};
use pubky_dispatch_client::clock::Clock;
use pubky_dispatch_client::store::{Fault as StoreFault, FaultStore, StateStore};
use pubky_dispatch_client::testing::{Fault, ScriptedDispatch, Seeds, TestIdentity};
use pubky_dispatch_core::http::ErrorCode;
use std::sync::Arc;

/// The counterparties waiting for endpoints. Asking makes no request.
async fn waiting(w: &World, shop: &Paykit) -> Vec<([u8; 32], ListWaitReason)> {
    let requests = w.router.log().len();
    let answer = shop.lists_waiting_for_endpoints().await.unwrap();
    assert_eq!(w.router.log().len(), requests);
    answer
        .into_iter()
        .map(|list| (list.recipient, list.reason))
        .collect()
}

/// Bob's shop, which shared the single-use payload `lno1first` with alice's wallet.
async fn shared(w: &World) -> (Paykit, Paykit) {
    shared_on(w, store()).await
}

/// As [`shared`], the shop on `kept`.
async fn shared_on(w: &World, kept: Arc<dyn StateStore>) -> (Paykit, Paykit) {
    let mut buyer = w.wallet("wallet").await;
    let scopes = AppScopes::new().request().build().unwrap();
    let mut shop = w
        .join_with(&w.bob, "shop", scopes, PaykitConfig::default(), kept)
        .await;
    shop.app_mut().invite(&buyer.identity()).await.unwrap();
    shop.publish_list_to(buyer.identity(), reserved("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    (shop, buyer)
}

#[tokio::test]
async fn test_lists_waiting_names_a_paid_list_until_the_host_sets_the_next_one() {
    // Also where the payment method can't state who paid, and no record is opened.
    for no_payer in [false, true] {
        let w = World::new();
        w.rail.declare_no_payer(no_payer);
        let (mut shop, mut buyer) = shared(&w).await;
        let payer = buyer.identity();
        assert_eq!(waiting(&w, &shop).await, []);
        for next in ["lno1second", "lno1third"] {
            assert!(pays(&w, &mut buyer).await, "{next}");
            shop.receive(None).await.unwrap();
            // Asking changes nothing, and neither does another receive.
            for _ in 0..2 {
                let used = [(payer, ListWaitReason::Used)];
                assert_eq!(waiting(&w, &shop).await, used, "{no_payer} {next}");
                shop.receive(None).await.unwrap();
            }
            shop.publish_list_to(payer, reserved(next)).await.unwrap();
            assert_eq!(waiting(&w, &shop).await, [], "{no_payer} {next}");
            buyer.receive(None).await.unwrap();
            shop.receive(None).await.unwrap();
            assert_eq!(waiting(&w, &shop).await, [], "{no_payer} {next}");
        }
        assert!(pays(&w, &mut buyer).await);
    }
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_that_paid_a_request() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let mut any = draft("1", w.clock.now_ms());
    any.destination = RequestDestination::Any;
    let request = request_from(&mut shop, buyer.identity(), any).await;
    buyer.receive(None).await.unwrap();
    let paid = buyer.pay_request(&request, PayOptions::default()).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_whose_proof_was_stored_and_placed_later() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let mut any = draft("1", w.clock.now_ms());
    any.destination = RequestDestination::Any;
    let request = request_from(&mut shop, buyer.identity(), any).await;
    buyer.receive(None).await.unwrap();
    let paid = buyer.pay_request(&request, PayOptions::default()).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    // The writes of the reply steps are refused, and the app's first writes of them too.
    crate::common::refuse_writes(&w.bob, 4);
    shop.receive(None).await.unwrap();
    assert!(!shop.app_mut().parked_entries().await.unwrap().is_empty());
    shop.receive(None).await.unwrap();
    assert!(shop.app_mut().parked_entries().await.unwrap().is_empty());
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_list_paid_at_a_reusable_endpoint() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    shop.app_mut().invite(&buyer.identity()).await.unwrap();
    // The proof names the Lightning endpoint, here the reusable one.
    let mut set = offered("lno1shared");
    set.insert(
        crate::common::endpoint("btc-onchain"),
        single_use("bc1first"),
    );
    shop.publish_list_to(buyer.identity(), set).await.unwrap();
    proof_naming(&w, shop.app_id(), Some(version(1)), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_proof_of_an_earlier_list() {
    let w = World::new();
    let (mut shop, buyer) = shared(&w).await;
    shop.publish_list_to(buyer.identity(), reserved("lno1second"))
        .await
        .unwrap();
    // By now a request naming the first list would get the second one again.
    w.clock.advance_ms(2 * HOUR_MS);
    proof_naming(&w, shop.app_id(), Some(version(1)), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    // It is no request either, so the newest list isn't sent again for it.
    assert_eq!(published(&shop, &buyer).await[1].repeats, 0);
    proof_naming(&w, shop.app_id(), Some(version(2)), "t2");
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_the_counterparty_asks_to_replace() {
    for (held, reason) in [
        (Some(version(1)), ListWaitReason::Used),
        (None, ListWaitReason::Requested),
    ] {
        let w = World::new();
        let (mut shop, mut buyer) = shared(&w).await;
        let (payer, publisher) = (buyer.identity(), shop.app_id());
        request_list(&mut buyer, &mut shop, publisher, held).await;
        assert_eq!(waiting(&w, &shop).await, [(payer, reason)]);
        // The next list answers it from the moment it is signed, delivered or not.
        w.alice.dispatch().fail_next(Fault::Unanswered {
            path: "/inbox".into(),
            after: 0,
        });
        shop.publish_list_to(payer, reserved("lno1second"))
            .await
            .unwrap();
        assert_eq!(waiting(&w, &shop).await, []);
        shop.flush().await.unwrap();
        assert_eq!(waiting(&w, &shop).await, []);
        // A request that the current list answers, sent again, needs no new one.
        w.clock.advance_ms(2 * HOUR_MS);
        request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        assert_eq!(waiting(&w, &shop).await, []);
    }
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_list_on_its_way_when_asked_for_one() {
    // The counterparty asks while the list signed last is still on its way. The host is asked
    // for the next set only once that list arrived, so no payload is spent before.
    for (held, reason) in [
        (None, ListWaitReason::Requested),
        (Some(version(1)), ListWaitReason::Used),
    ] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        shop.app_mut().hold_queued(&payer).await.unwrap();
        shop.publish_list_to(payer, reserved("lno1first"))
            .await
            .unwrap();
        // It names no app, so naming the version doesn't show that the list arrived.
        request_list(&mut buyer, &mut shop, None, held).await;
        assert_eq!(waiting(&w, &shop).await, [], "{held:?}");
        shop.app_mut().release_queued(&payer).await.unwrap();
        shop.flush().await.unwrap();
        // The next receive sees that it arrived.
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, [(payer, reason)], "{held:?}");
    }
}

#[tokio::test]
async fn test_lists_waiting_names_an_expiring_list_from_the_moment_others_are_renewed() {
    let w = World::new();
    let (mut shop, buyer) = shared(&w).await;
    let payer = buyer.identity();
    shop.app_mut().invite(&w.carol_id()).await.unwrap();
    // A set of reusable endpoints never waits: the SDK renews it.
    shop.publish_list_to(w.carol_id(), offered("lno1carol"))
        .await
        .unwrap();
    w.clock.advance_ms(HALF_LIFETIME_MS - HOUR_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    for elapsed in [HOUR_MS + 1, PRIVATE_LIST_MAX_AGE_MS] {
        w.clock.advance_ms(elapsed);
        shop.receive(None).await.unwrap();
        assert_eq!(
            waiting(&w, &shop).await,
            [(payer, ListWaitReason::Expiring)]
        );
    }
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_that_did_not_arrive_or_may_not_have() {
    for unknown in [true, false] {
        let w = World::new();
        let buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        shop.app_mut().invite(&payer).await.unwrap();
        if unknown {
            unknown_list(&w, &mut shop, payer, async |shop| {
                shop.publish_list_to(payer, reserved("lno1first"))
                    .await
                    .unwrap();
            })
            .await;
        } else {
            // Given up before it was ever sent.
            shop.app_mut().hold_queued(&payer).await.unwrap();
            shop.publish_list_to(payer, reserved("lno1first"))
                .await
                .unwrap();
            assert_eq!(waiting(&w, &shop).await, []);
            let queued = shop.app().queued_messages("paykit").await.unwrap();
            let [list] = queued.as_slice() else {
                panic!("one queued list: {}", queued.len())
            };
            let id = list.msg_id.clone();
            assert!(shop
                .app_mut()
                .withdraw_message("paykit", &id)
                .await
                .unwrap());
            shop.app_mut().release_queued(&payer).await.unwrap();
            // Nobody paid from a list that never left: a proof naming it is a guess.
            shop.receive(None).await.unwrap();
            proof_naming(&w, shop.app_id(), Some(version(1)), "guess");
        }
        shop.receive(None).await.unwrap();
        assert_eq!(
            waiting(&w, &shop).await,
            [(payer, ListWaitReason::NotDelivered)],
            "{unknown}"
        );
        if unknown {
            // A proof naming a reusable or an unknown endpoint of it still shows it arrived.
            let mut proven = reserved_with_shared("lno1second");
            proven.insert(
                crate::common::endpoint("btc-lightning-bolt12"),
                reusable("lno1shared2"),
            );
            proven.insert(
                crate::common::endpoint("btc-onchain"),
                single_use("bc1second"),
            );
            unknown_list(&w, &mut shop, payer, async |shop| {
                shop.publish_list_to(payer, proven).await.unwrap();
            })
            .await;
            shop.receive(None).await.unwrap();
            // The second in a row that may not have arrived isn't named as such.
            assert_eq!(waiting(&w, &shop).await, []);
            proof_naming(&w, shop.app_id(), Some(version(2)), "t1");
            shop.receive(None).await.unwrap();
            // It arrived, so the next that may not have is named again.
            unknown_list(&w, &mut shop, payer, async |shop| {
                shop.publish_list_to(payer, reserved("lno1third"))
                    .await
                    .unwrap();
            })
            .await;
            shop.receive(None).await.unwrap();
            assert_eq!(waiting(&w, &shop).await.len(), 1);
            proof_naming(&w, shop.app_id(), Some(version(3)), "t2");
            shop.receive(None).await.unwrap();
            assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
            continue;
        } else {
            shop.publish_list_to(payer, reserved("lno1second"))
                .await
                .unwrap();
        }
        assert_eq!(waiting(&w, &shop).await, [], "{unknown}");
    }
}

/// The shop first learns that its list arrived when it makes the next one, which doesn't arrive.
/// The host is told that this one didn't, as it is while the list before is known to have.
#[tokio::test]
async fn test_lists_waiting_names_a_list_not_delivered_after_one_seen_to_arrive_with_it() {
    let w = World::new();
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = w.shop().await;
    shop.app_mut().invite(&payer).await.unwrap();
    let share = |payload| ListCall::Publish {
        recipient: payer,
        endpoints: reserved(payload),
    };
    shop.queue_list(share("lno1first")).await.unwrap();
    shop.flush().await.unwrap();
    unknown_list(&w, &mut shop, payer, async |shop| {
        shop.queue_list(share("lno1second")).await.unwrap();
        shop.flush().await.unwrap();
    })
    .await;
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(payer, ListWaitReason::NotDelivered)]
    );
}

#[tokio::test]
async fn test_lists_waiting_names_a_counterparty_that_refused_two_lists_once_it_asks_or_they_age() {
    for asks in [true, false] {
        let w = World::new();
        let mut buyer = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        shop.app_mut().invite(&buyer.identity()).await.unwrap();
        let (payer, publisher) = (buyer.identity(), shop.app_id());
        let refuse = || {
            w.alice.dispatch().fail_next(Fault::Error {
                path: "/inbox".into(),
                code: ErrorCode::BadRequest,
                current: serde_json::Value::Null,
            })
        };
        let not_delivered = [(payer, ListWaitReason::NotDelivered)];
        for (payload, named) in [("lno1one", &not_delivered[..]), ("lno1two", &[])] {
            refuse();
            shop.publish_list_to(payer, reserved(payload))
                .await
                .unwrap();
            shop.receive(None).await.unwrap();
            assert_eq!(waiting(&w, &shop).await, named, "{payload}");
        }
        let reason = if asks {
            w.clock.advance_ms(24 * HOUR_MS);
            request_list(&mut buyer, &mut shop, publisher, None).await;
            ListWaitReason::Requested
        } else {
            w.clock.advance_ms(HALF_LIFETIME_MS);
            shop.receive(None).await.unwrap();
            assert_eq!(waiting(&w, &shop).await, []);
            w.clock.advance_ms(1);
            shop.receive(None).await.unwrap();
            ListWaitReason::Expiring
        };
        assert_eq!(waiting(&w, &shop).await, [(payer, reason)]);
        // A list that arrives ends it: the next refusal is named at once again.
        shop.publish_list_to(payer, reserved("lno1arrives"))
            .await
            .unwrap();
        assert_eq!(waiting(&w, &shop).await, []);
        refuse();
        shop.publish_list_to(payer, reserved("lno1refused"))
            .await
            .unwrap();
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, not_delivered);
    }
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_contact_without_an_identity_until_its_list_expires() {
    let w = World::new();
    let mut shop = w.shop().await;
    let contact = TestIdentity::new(&Seeds::default(), "dave").public();
    shop.publish_list_to(contact, reserved("lno1first"))
        .await
        .unwrap();
    // The list stays queued, so it waits for no other.
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, []);
        w.clock.advance_ms(HALF_LIFETIME_MS / 2);
    }
    w.clock.advance_ms(1);
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(contact, ListWaitReason::Expiring)]
    );
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_withdrawn_list() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await.len(), 1);
    // Also while the withdrawal itself didn't arrive.
    give_up_withdrawal(&mut shop, buyer.identity()).await;
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    w.clock.advance_ms(PRIVATE_LIST_MAX_AGE_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_blocked_counterparty_until_the_unblock() {
    let w = World::new();
    let mut buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = contacts_shop(&w, store()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    let used = [(payer, ListWaitReason::Used)];
    assert_eq!(waiting(&w, &shop).await, used);
    shop.block(&payer).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    shop.unblock(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, used);
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_list_another_installation_ended() {
    // The other installation publishes in the shop's generation, or after a move.
    for after_a_move in [false, true] {
        let w = World::new();
        let (mut shop, mut buyer) = shared(&w).await;
        let payer = buyer.identity();
        let backup = shop.backup().await.unwrap();
        assert!(pays(&w, &mut buyer).await);
        shop.receive(None).await.unwrap();
        let used = [(payer, ListWaitReason::Used)];
        assert_eq!(waiting(&w, &shop).await, used, "{after_a_move}");
        if after_a_move {
            moved(&w, w.bob.dispatch(), 2);
            follow(&mut shop).await;
        }
        // The move alone changes nothing.
        assert_eq!(waiting(&w, &shop).await, used, "{after_a_move}");
        let mut other = Paykit::restore(
            w.env(&w.bob, store()),
            PaykitConfig::default(),
            &backup,
            w.rail.clone(),
            w.timer(),
        )
        .await
        .unwrap();
        // It owes the withdrawal of a restore, and waits for no endpoints until its host
        // sets a list.
        for _ in 0..2 {
            other.receive(None).await.unwrap();
        }
        crate::common::share_keys(&mut shop, &other).await;
        assert_eq!(waiting(&w, &other).await, [], "{after_a_move}");
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, [], "{after_a_move}");
        // The restored one is asked for the list it set.
        other
            .publish_list_to(payer, reserved("lno1other"))
            .await
            .unwrap();
        buyer.receive(None).await.unwrap();
        assert!(pays(&w, &mut buyer).await);
        // Installations of one app share their place in the feed: the first to read takes it.
        for shop in [&mut other, &mut shop] {
            shop.receive(None).await.unwrap();
        }
        assert_eq!(waiting(&w, &shop).await, [], "{after_a_move}");
        assert_eq!(waiting(&w, &other).await, used, "{after_a_move}");
    }
}

#[tokio::test]
async fn test_lists_waiting_leaves_out_a_set_stored_and_not_sent_yet() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let payer = buyer.identity();
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    // A refused set isn't stored, so the list still waits.
    let refused = shop
        .publish_list_to(payer, reserved_with_shared("lno1first"))
        .await
        .unwrap_err();
    assert!(matches!(
        refused.refusal(),
        Some(Refusal::EndpointReused { .. })
    ));
    assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
    w.bob.dispatch().fail_next(Fault::Unanswered {
        path: "/ops".into(),
        after: 0,
    });
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap_err();
    assert_eq!(waiting(&w, &shop).await, []);
}

/// What the payment method was asked to check since, by the attempt each proof reports.
fn asked_since(w: &World, checks: &mut usize) -> Vec<AttemptId> {
    let all = w.rail.proof_checks();
    let since = all[*checks..].iter().map(|check| check.attempt_id);
    let since = since.collect();
    *checks = all.len();
    since
}

/// Bob's shop, whose payment method can't state who paid. Its second list went on the word of
/// alice's wallet, whose proof of the first one isn't confirmed. Returns that proof too.
async fn second_on_its_word(w: &World) -> (Paykit, Paykit, PaymentProof) {
    w.rail.declare_no_payer(true);
    let (mut shop, mut buyer) = shared(w).await;
    let payer = buyer.identity();
    let first = unpaid_proof_naming(w, shop.app_id(), version(1), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(w, &shop).await, [(payer, ListWaitReason::Used)]);
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    (shop, buyer, first)
}

#[tokio::test]
async fn test_lists_waiting_names_one_list_on_the_counterpartys_word() {
    // The first proof brings the second list, though no payment shows. The next one waits
    // until a payment from either of the two shows, whichever it is, before or after its
    // proof (Paykit spec 8.4, "Answering a list request").
    let used = |payer| [(payer, ListWaitReason::Used)];
    for (paid_from_first, proof_first) in
        [(true, true), (true, false), (false, true), (false, false)]
    {
        let w = World::new();
        let (mut shop, buyer, first) = second_on_its_word(&w).await;
        let payer = buyer.identity();
        let second = unpaid_proof_naming(&w, shop.app_id(), version(2), "t2");
        for _ in 0..3 {
            w.clock.advance_ms(24 * HOUR_MS);
            shop.receive(None).await.unwrap();
            assert_eq!(waiting(&w, &shop).await, []);
        }
        if proof_first {
            w.confirm_proof(if paid_from_first { &first } else { &second });
        } else {
            // Another payment, confirmed before its proof arrives.
            let paid_from = if paid_from_first { 1 } else { 2 };
            proof_naming(&w, shop.app_id(), Some(version(paid_from)), "t4");
        }
        shop.receive(None).await.unwrap();
        let case = format!("{paid_from_first} {proof_first}");
        assert_eq!(waiting(&w, &shop).await, used(payer), "{case}");
        shop.publish_list_to(payer, reserved("lno1third"))
            .await
            .unwrap();
        shop.receive(None).await.unwrap();
        // The third went for a payment from the second, or on the counterparty's word again.
        unpaid_proof_naming(&w, shop.app_id(), version(3), "t3");
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await.is_empty(), paid_from_first);
    }
}

#[tokio::test]
async fn test_lists_waiting_names_the_next_list_for_a_payment_to_what_was_offered_only() {
    // A payment the method shows of another payload than the list offered brings nothing.
    let w = World::new();
    let (mut shop, buyer, _) = second_on_its_word(&w).await;
    let proof = unpaid_proof_naming(&w, shop.app_id(), version(2), "t2");
    let amount = proof.amount.clone().unwrap();
    let confirm = |payload| {
        w.rail.confirm_payment(
            &proof.attempt_id,
            Some(payload),
            amount.clone(),
            proof.proof.clone(),
        );
    };
    confirm("lno1first");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    confirm("lno1second");
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_asks_the_method_only_while_a_request_waits() {
    // The method is asked about the latest proof for the one endpoint of each of the two lists,
    // at each receive while a request is held, and not at all while none is.
    let w = World::new();
    let (mut shop, _buyer, first) = second_on_its_word(&w).await;
    let mut checks = w.rail.proof_checks().len();
    for _ in 0..2 {
        shop.receive(None).await.unwrap();
        assert_eq!(asked_since(&w, &mut checks), []);
    }
    unpaid_proof_naming(&w, shop.app_id(), version(2), "t2");
    let later = unpaid_proof_naming(&w, shop.app_id(), version(2), "t3");
    let both = [first.attempt_id, later.attempt_id];
    for _ in 0..2 {
        let requests = w.router.log().len();
        shop.receive(None).await.unwrap();
        assert_eq!(asked_since(&w, &mut checks), both);
        // The receive's own read of the feed, and nothing for the lists.
        let log = w.router.log();
        let since: Vec<_> = log[requests..]
            .iter()
            .filter(|l| !l.contains("/feed"))
            .collect();
        assert!(since.is_empty(), "{since:?}");
    }
    // Once a payment shows, nothing is left to ask.
    w.confirm_proof(&later);
    shop.receive(None).await.unwrap();
    assert_eq!(asked_since(&w, &mut checks), both);
    shop.receive(None).await.unwrap();
    assert_eq!(asked_since(&w, &mut checks), []);
}

#[tokio::test]
async fn test_lists_waiting_asks_nothing_once_the_newest_list_expired() {
    // The next list goes then whatever shows, as a renewal does.
    let w = World::new();
    let (mut shop, buyer, _) = second_on_its_word(&w).await;
    unpaid_proof_naming(&w, shop.app_id(), version(2), "t2");
    shop.receive(None).await.unwrap();
    let mut checks = w.rail.proof_checks().len();
    w.clock.advance_ms(2 * HALF_LIFETIME_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(asked_since(&w, &mut checks), []);
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_keeps_a_proof_through_a_block_and_asks_nothing_meanwhile() {
    let w = World::new();
    w.rail.declare_no_payer(true);
    let buyer = w.wallet("wallet").await;
    let payer = buyer.identity();
    let mut shop = contacts_shop(&w, store()).await;
    shop.app_mut().invite(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    for (offer, tx) in [("lno1first", "t1"), ("lno1second", "t2")] {
        shop.publish_list_to(payer, reserved(offer)).await.unwrap();
        shop.receive(None).await.unwrap();
        if tx == "t1" {
            unpaid_proof_naming(&w, shop.app_id(), version(1), tx);
            shop.receive(None).await.unwrap();
        }
    }
    let proof = unpaid_proof_naming(&w, shop.app_id(), version(2), "t2");
    shop.receive(None).await.unwrap();
    shop.block(&payer).await.unwrap();
    w.confirm_proof(&proof);
    let mut checks = w.rail.proof_checks().len();
    shop.receive(None).await.unwrap();
    assert_eq!(asked_since(&w, &mut checks), []);
    shop.unblock(&payer).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(asked_since(&w, &mut checks).contains(&proof.attempt_id));
    assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_that_paid_a_request_once_its_payment_shows() {
    // The proof names a request, whose own amount the method checks.
    let w = World::new();
    let (mut shop, mut buyer, _) = second_on_its_word(&w).await;
    let mut any = draft("1", w.clock.now_ms());
    any.destination = RequestDestination::Any;
    let request = request_from(&mut shop, buyer.identity(), any).await;
    buyer.receive(None).await.unwrap();
    let paid = buyer.pay_request(&request, PayOptions::default()).await;
    assert!(matches!(paid.outcome, Ok(PayOutcome::Paid { .. })));
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_names_one_list_to_a_counterparty_that_holds_none() {
    // The counterparty asks and holds no list. One new list answers it. Asked again, the shop
    // sends that same list again, at most once an hour, and the request waits for the renewal
    // (Paykit spec 8.4, "Answering a list request").
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let (payer, publisher) = (buyer.identity(), shop.app_id());
    request_list(&mut buyer, &mut shop, publisher, None).await;
    assert_eq!(
        waiting(&w, &shop).await,
        [(payer, ListWaitReason::Requested)]
    );
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    for (minutes, repeats) in [(1, 1), (30, 1), (30, 2)] {
        w.clock.advance_ms(minutes * HOUR_MS / 60);
        request_list(&mut buyer, &mut shop, publisher, None).await;
        assert_eq!(waiting(&w, &shop).await, []);
        let lists = published(&shop, &buyer).await;
        assert_eq!((lists.len(), lists[1].repeats), (2, repeats), "{minutes}");
    }
    // One request brings one re-send, however long it waits.
    w.clock.advance_ms(24 * HOUR_MS);
    crate::common::receive_and_send(&mut shop).await;
    assert_eq!(published(&shop, &buyer).await[1].repeats, 2);
    assert_eq!(waiting(&w, &shop).await, []);
    w.clock.advance_ms(HALF_LIFETIME_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(payer, ListWaitReason::Expiring)]
    );
    // That one goes as a renewal does, so the counterparty's word brings one more.
    shop.publish_list_to(payer, reserved("lno1third"))
        .await
        .unwrap();
    request_list(&mut buyer, &mut shop, publisher, Some(version(3))).await;
    assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
}

#[tokio::test]
async fn test_lists_waiting_names_a_paid_list_after_a_restore_that_missed_earlier_ones() {
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let payer = buyer.identity();
    let backup = shop.backup().await.unwrap();
    // The backup knows nothing of this list, which may have answered a request.
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    drop(shop);
    let mut shop = Paykit::restore(
        w.env(&w.bob, store()),
        PaykitConfig::default(),
        &backup,
        w.rail.clone(),
        w.timer(),
    )
    .await
    .unwrap();
    shop.receive(None).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1third"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    assert!(pays(&w, &mut buyer).await);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
}

#[tokio::test]
async fn test_lists_waiting_names_the_next_list_for_each_of_twelve_payments_in_a_day() {
    // A contact pays every two hours, each payment from the last list it got. Each confirmed
    // one brings the next list at the next receive, whether or not the method states who
    // paid. A host whose own wallet sees the money first sets the next list from that.
    for (proof_first, no_payer) in [(true, false), (true, true), (false, false)] {
        let w = World::new();
        w.rail.declare_no_payer(no_payer);
        let (mut shop, mut buyer) = shared(&w).await;
        let payer = buyer.identity();
        let mut offered = "lno1first".to_owned();
        for payment in 1..=12 {
            let to_shop = UnrequestedPayment::new(w.bob_id(), btc("0.001"));
            let paid = buyer.pay_without_request(to_shop).await.outcome.unwrap();
            let case = format!("{proof_first} {no_payer} {payment}: {paid:?}");
            assert!(matches!(paid, PayOutcome::Paid { .. }), "{case}");
            assert_eq!(
                w.rail.paid_payload(&paid.attempt_id()).as_ref(),
                Some(&offered),
                "{case}"
            );
            if proof_first {
                shop.receive(None).await.unwrap();
                let used = [(payer, ListWaitReason::Used)];
                assert_eq!(waiting(&w, &shop).await, used, "{case}");
            }
            offered = format!("lno1after{payment}");
            shop.publish_list_to(payer, reserved(&offered))
                .await
                .unwrap();
            buyer.receive(None).await.unwrap();
            w.clock.advance_ms(2 * HOUR_MS);
        }
    }
}

/// Bob's service is lost, and `shop` follows him to the next one, whose feed starts again.
async fn after_a_loss(w: &World, shop: &mut Paykit) -> Arc<ScriptedDispatch> {
    const NEXT: &str = "https://recovered-merchant.example";
    let next =
        ScriptedDispatch::recovering(w.bob.identity().key(), [93; 32], w.clock.clone(), 2, 1)
            .unwrap();
    let doc = w
        .bob
        .sign_next(|body| {
            body.generation = 2;
            body.inbox = pubky_dispatch_core::records::Inbox::new(NEXT, next.service_key());
            body.recovery_from = Some(1);
        })
        .unwrap();
    next.deliver_identity(&doc).unwrap();
    w.router.remove(crate::common::BOB_ORIGIN);
    w.router.add_dispatch(NEXT, &next);
    follow(shop).await;
    for _ in 0..4 {
        shop.receive(None).await.unwrap();
    }
    next
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_used_or_asked_for_after_a_provider_loss() {
    for (by_proof, held, reason) in [
        (true, Some(version(2)), ListWaitReason::Used),
        (false, Some(version(2)), ListWaitReason::Used),
        (false, None, ListWaitReason::Requested),
    ] {
        let w = World::new();
        let (mut shop, buyer) = shared(&w).await;
        let (payer, publisher) = (buyer.identity(), shop.app_id());
        // The list answers proofs far along the feed that is lost.
        for n in 1..=20 {
            proof_naming(&w, publisher, Some(version(1)), &format!("t{n}"));
        }
        shop.receive(None).await.unwrap();
        shop.publish_list_to(payer, reserved("lno1second"))
            .await
            .unwrap();
        let next = after_a_loss(&w, &mut shop).await;
        assert_eq!(waiting(&w, &shop).await, [], "{by_proof} {reason:?}");
        if by_proof {
            proof_naming_at(&w, &next, publisher, held, "after");
        } else {
            let request = PrivatePaymentListRequest {
                app_id: Some(publisher),
                held_version: held,
            };
            let kind = paykit_lib::Kind::PrivatePaymentListRequest.as_str();
            sent_by_wallet(
                &w,
                &next,
                publisher,
                kind,
                Vec::new(),
                request.to_body().unwrap(),
            );
        }
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, [(payer, reason)], "{by_proof}");
    }
}

#[tokio::test]
async fn test_lists_waiting_counts_a_list_on_its_word_across_a_provider_loss() {
    let w = World::new();
    let (mut shop, buyer, first) = second_on_its_word(&w).await;
    let next = after_a_loss(&w, &mut shop).await;
    let request = PrivatePaymentListRequest {
        app_id: Some(shop.app_id()),
        held_version: Some(version(2)),
    };
    let kind = paykit_lib::Kind::PrivatePaymentListRequest.as_str();
    let body = request.to_body().unwrap();
    sent_by_wallet(&w, &next, shop.app_id(), kind, Vec::new(), body);
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, []);
    w.confirm_proof(&first);
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::Used)]
    );
}

#[tokio::test]
async fn test_lists_waiting_names_none_without_the_plain_request_scope() {
    let w = World::new();
    let (mut shop, buyer) = shared(&w).await;
    let (payer, publisher) = (buyer.identity(), shop.app_id());
    proof_naming(&w, publisher, Some(version(1)), "t1");
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
    let label = paykit_lib::Label::parse("shop1").unwrap();
    let labelled = paykit_sdk::AppScopes::new()
        .request_label(&label)
        .build()
        .unwrap();
    let old = shop.app().cert().clone();
    let limited = crate::certificate::renew_for(&w, &w.bob, "shop", publisher, &labelled, HOUR_MS);
    crate::certificate::list_for(&w.bob, publisher, &old, &limited);
    w.clock.advance_ms(paykit_sdk::LISTS_REFRESH_MS);
    shop.receive(None).await.unwrap();
    assert_eq!(shop.app().cert().hash(), limited.hash());
    assert_eq!(waiting(&w, &shop).await, []);
    // Nor does a proof, now only of a labelled request, change what is kept of the
    // counterparty.
    let mut any = draft("1", w.clock.now_ms());
    any.destination = RequestDestination::Any;
    let request = request_from(&mut shop, payer, any).await;
    let kept = format!("lrec/{}", pubky_dispatch_core::enc::b64(&payer));
    let before = shop.app().protocol_get("paykit", kept.as_bytes()).await;
    let before = before.unwrap().unwrap();
    let proof = PaymentProof {
        attempt_id: paykit_lib::AttemptId::generate().unwrap(),
        billing_period: None,
        payment_endpoint_identifier: crate::common::endpoint("btc-lightning-bolt12"),
        payment_app_id: publisher,
        list_version: Some(version(1)),
        amount: None,
        allowance_id: None,
        label: Some(label),
        payment_reference: None,
        proof: serde_json::Map::from_iter([("rail".into(), "fake".into())]),
    };
    let id = sent_by_wallet(
        &w,
        w.bob.dispatch(),
        publisher,
        paykit_lib::Kind::PaymentProof.as_str(),
        vec![request.request_hash],
        proof.to_body(1).unwrap(),
    );
    assert!(shop.receive(None).await.unwrap().applied.contains(&id));
    let after = shop.app().protocol_get("paykit", kept.as_bytes()).await;
    assert_eq!(after.unwrap().unwrap(), before);
}

#[tokio::test]
async fn test_lists_waiting_names_a_list_not_delivered_long_after_the_last_one_arrived() {
    // The list before it arrived, and expired more than 30 days ago.
    let w = World::new();
    let (mut shop, buyer) = shared(&w).await;
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(2 * PRIVATE_LIST_MAX_AGE_MS + HOUR_MS);
    shop.receive(None).await.unwrap();
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    });
    shop.publish_list_to(buyer.identity(), reserved("lno1second"))
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting(&w, &shop).await,
        [(buyer.identity(), ListWaitReason::NotDelivered)]
    );
}

/// Bob's shop, on a store the test makes fail, which shared the single-use payload `lno1first`
/// with alice's wallet and holds the records of two payments of hers without a request that
/// name no list: `t1` at the endpoint of that payload, and `t2` at another.
async fn shared_beside_two_payments(w: &World) -> (Paykit, [u8; 32], Arc<FaultStore>) {
    let fault = Arc::new(FaultStore::new(store(), StoreFault::None));
    let kept = Arc::clone(&fault) as Arc<dyn StateStore>;
    let mut buyer = w.wallet("wallet").await;
    let scopes = AppScopes::new().request().build().unwrap();
    let mut shop = w
        .join_with(&w.bob, "shop", scopes, PaykitConfig::default(), kept)
        .await;
    let payer = buyer.identity();
    shop.app_mut().invite(&payer).await.unwrap();
    proof_naming(w, shop.app_id(), None, "t1");
    proof_on(
        w,
        w.bob.dispatch(),
        shop.app_id(),
        OTHER_ENDPOINT,
        None,
        "t2",
    );
    shop.receive(None).await.unwrap();
    shop.publish_list_to(payer, reserved("lno1first"))
        .await
        .unwrap();
    buyer.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(waiting(w, &shop).await, []);
    (shop, payer, fault)
}

const OTHER_ENDPOINT: &str = "btc-lightning-bolt11";

/// `shop` reads the `proofs` waiting for it. The service refuses the write of each, so the
/// client stores its entry, and the receive ends before it places one.
async fn stores_proofs(w: &World, shop: &mut Paykit, fault: &FaultStore, proofs: usize) {
    crate::common::refuse_writes(&w.bob, proofs);
    fault.fail_scan(b"p/paykit/se/", 0);
    shop.receive(None).await.unwrap_err();
    assert_eq!(crate::stored::kept(shop, "se/").await.len(), proofs);
    assert_eq!(waiting(w, shop).await, []);
}

/// What the shop's method says of a proof whose entry the client stored, when it is placed.
#[derive(Clone, Copy, Debug)]
enum Later {
    NamesNoSettlementNow,
    StatesNoPayer,
    StatesSenderDidNotPay,
}

#[tokio::test]
async fn test_lists_waiting_names_a_paid_list_by_a_stored_proof_that_opens_no_record() {
    // By the receive that places it the method no longer lets the proof into a record. It says
    // that the list was used all the same, as a proof read then would.
    for later in [
        Later::StatesSenderDidNotPay,
        Later::StatesNoPayer,
        Later::NamesNoSettlementNow,
    ] {
        let w = World::new();
        let (mut shop, payer, fault) = shared_beside_two_payments(&w).await;
        proof_naming(&w, shop.app_id(), Some(version(1)), "t1");
        stores_proofs(&w, &mut shop, &fault, 1).await;
        match later {
            Later::NamesNoSettlementNow => w.rail.settlement_not_now(true),
            Later::StatesNoPayer => w.rail.declare_no_payer(true),
            Later::StatesSenderDidNotPay => w.rail.state_no_payer(true),
        }
        shop.receive(None).await.unwrap();
        assert_eq!(
            waiting(&w, &shop).await,
            [(payer, ListWaitReason::Used)],
            "{later:?}"
        );
    }
}

#[tokio::test]
async fn test_lists_waiting_names_a_paid_list_by_a_stored_proof_ended_beside_another() {
    // Two proofs are stored. The method can't state who paid the later one, which names the
    // list: placing the earlier one ends it, and the list counts as used all the same.
    let w = World::new();
    let (mut shop, payer, fault) = shared_beside_two_payments(&w).await;
    let publisher = shop.app_id();
    proof_on(&w, w.bob.dispatch(), publisher, OTHER_ENDPOINT, None, "t2");
    w.clock.advance_ms(1);
    proof_naming(&w, publisher, Some(version(1)), "t1");
    stores_proofs(&w, &mut shop, &fault, 2).await;
    w.rail.declare_no_payer_on("btc-lightning-bolt12");
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "se/").await.is_empty());
    assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
}

#[tokio::test]
async fn test_lists_waiting_names_a_paid_list_by_a_stored_proof_ended_between_receives() {
    // Before the next receive the host lists the waiting proofs, or checks or credits a record
    // it doesn't hold. Each ends the stored proof, as the method can't state who paid, and the
    // list counts as used all the same.
    for call in ["waiting_proofs", "verify_payment", "confirm_payment"] {
        let w = World::new();
        let (mut shop, payer, fault) = shared_beside_two_payments(&w).await;
        proof_naming(&w, shop.app_id(), Some(version(1)), "t1");
        stores_proofs(&w, &mut shop, &fault, 1).await;
        w.rail.declare_no_payer(true);
        let not_held = [9; 32];
        match call {
            "waiting_proofs" => assert!(shop.waiting_proofs().await.unwrap().is_empty()),
            "verify_payment" => {
                let checked = shop.verify_payment(&not_held).await;
                assert!(matches!(
                    checked,
                    Err(PaykitError::Refused(Refusal::NotFound))
                ));
            }
            _ => {
                let credited = shop.confirm_payment(&not_held).await;
                assert!(matches!(
                    credited,
                    Err(PaykitError::Refused(Refusal::NotFound))
                ));
            }
        }
        assert!(crate::stored::kept(&shop, "se/").await.is_empty(), "{call}");
        let used = [(payer, ListWaitReason::Used)];
        assert_eq!(waiting(&w, &shop).await, used, "{call}");
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, used, "{call}");
    }
}

#[tokio::test]
async fn test_lists_waiting_bounds_the_asks_of_a_counterparty_that_refuses_every_list() {
    // Each ask would use up an address, and nothing arrives: a list given up counts as one
    // that went on its word (Paykit spec 8.4, "Answering a list request").
    let w = World::new();
    let (mut shop, mut buyer) = shared(&w).await;
    let publisher = shop.app_id();
    let mut published = 0;
    for ask in 0..23 {
        w.clock.advance_ms(HOUR_MS);
        request_list(&mut buyer, &mut shop, publisher, None).await;
        if waiting(&w, &shop).await.is_empty() {
            continue;
        }
        published += 1;
        w.alice.dispatch().fail_next(Fault::Error {
            path: "/inbox".into(),
            code: ErrorCode::BadRequest,
            current: serde_json::Value::Null,
        });
        shop.publish_list_to(buyer.identity(), reserved(&format!("lno1next{ask}")))
            .await
            .unwrap();
        shop.receive(None).await.unwrap();
    }
    // The one on its word, and the one in place of it as the first that didn't arrive.
    assert_eq!(published, 2);
}

#[tokio::test]
async fn test_lists_waiting_counts_a_payment_once_however_often_it_is_proven() {
    // The counterparty pays its first list and refuses every later one, and proves that one
    // payment and names that list again and again. The payment brings one list and its word
    // one more (Paykit spec 8.4, "Answering a list request").
    for no_payer in [false, true] {
        let w = World::new();
        w.rail.declare_no_payer(no_payer);
        let (mut shop, mut buyer) = shared(&w).await;
        let (payer, publisher) = (buyer.identity(), shop.app_id());
        let mut brought = Vec::new();
        for ask in 0..8 {
            w.clock.advance_ms(HOUR_MS);
            proof_naming(&w, publisher, Some(version(1)), "t1");
            request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
            let [(_, reason)] = waiting(&w, &shop).await[..] else {
                continue;
            };
            brought.push(reason);
            refuse_the_next_list(&w);
            shop.publish_list_to(payer, reserved(&format!("lno1next{ask}")))
                .await
                .unwrap();
            shop.receive(None).await.unwrap();
        }
        assert_eq!(
            brought,
            [ListWaitReason::Used, ListWaitReason::Requested],
            "{no_payer}"
        );
        // The next one goes as a renewal does.
        w.clock.advance_ms(HALF_LIFETIME_MS);
        shop.receive(None).await.unwrap();
        assert_eq!(
            waiting(&w, &shop).await,
            [(payer, ListWaitReason::Expiring)]
        );
    }
}

#[tokio::test]
async fn test_lists_waiting_names_the_next_list_for_a_new_payment_after_lists_given_up() {
    // The payment to the first list brought the second, whose delivery is unknown as the
    // third's is. A payment to either of them brings the next one at once.
    for (paid, reason) in [(2, ListWaitReason::Requested), (3, ListWaitReason::Used)] {
        let w = World::new();
        let (mut shop, mut buyer) = shared(&w).await;
        let (payer, publisher) = (buyer.identity(), shop.app_id());
        proof_naming(&w, publisher, Some(version(1)), "t1");
        shop.receive(None).await.unwrap();
        for next in ["lno1second", "lno1third"] {
            assert_eq!(waiting(&w, &shop).await.len(), 1, "{next}");
            unknown_list(&w, &mut shop, payer, async |shop| {
                shop.publish_list_to(payer, reserved(next)).await.unwrap();
            })
            .await;
            shop.receive(None).await.unwrap();
            request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        }
        assert_eq!(waiting(&w, &shop).await, []);
        proof_naming(&w, publisher, Some(version(paid)), "t2");
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, [(payer, reason)]);
        shop.publish_list_to(payer, reserved("lno1fourth"))
            .await
            .unwrap();
        buyer.receive(None).await.unwrap();
        assert!(pays(&w, &mut buyer).await);
        shop.receive(None).await.unwrap();
        assert_eq!(waiting(&w, &shop).await, [(payer, ListWaitReason::Used)]);
    }
}

#[tokio::test]
async fn test_lists_waiting_counts_a_payment_to_the_list_held_while_later_ones_do_not_arrive() {
    // The second list goes for another reason than the counterparty's word and doesn't arrive,
    // so the counterparty pays the first one, which it holds. It then asks naming that list,
    // and the third doesn't arrive either. Its payment still brings the next one.
    for (unknown, confirmed_first) in [(true, true), (true, false), (false, true), (false, false)] {
        let case = format!("{unknown} {confirmed_first}");
        let w = World::new();
        w.rail.declare_no_payer(true);
        let mut buyer = w.wallet("wallet").await;
        let payer = buyer.identity();
        let mut shop = w.shop().await;
        let publisher = shop.app_id();
        shop.app_mut().invite(&payer).await.unwrap();
        if unknown {
            // The first list arrives, but the shop can't tell.
            unknown_list(&w, &mut shop, payer, async |shop| {
                shop.publish_list_to(payer, reserved("lno1first"))
                    .await
                    .unwrap();
            })
            .await;
            shop.receive(None).await.unwrap();
            assert_eq!(
                waiting(&w, &shop).await,
                [(payer, ListWaitReason::NotDelivered)]
            );
        } else {
            shop.publish_list_to(payer, reserved("lno1first"))
                .await
                .unwrap();
            w.clock.advance_ms(HALF_LIFETIME_MS + 1);
            shop.receive(None).await.unwrap();
            assert_eq!(
                waiting(&w, &shop).await,
                [(payer, ListWaitReason::Expiring)]
            );
        }
        let publish = async |shop: &mut Paykit, payload: &str| {
            refuse_the_next_list(&w);
            shop.publish_list_to(payer, reserved(payload))
                .await
                .unwrap();
            shop.receive(None).await.unwrap();
        };
        publish(&mut shop, "lno1second").await;
        // The first list after one that arrived is named by itself.
        let not_delivered = [(payer, ListWaitReason::NotDelivered)];
        let named = if unknown { &[][..] } else { &not_delivered };
        assert_eq!(waiting(&w, &shop).await, named, "{case}");
        let unconfirmed = if confirmed_first {
            proof_naming(&w, publisher, Some(version(1)), "t1");
            None
        } else {
            Some(unpaid_proof_naming(&w, publisher, version(1), "t1"))
        };
        request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        let requested = [(payer, ListWaitReason::Requested)];
        assert_eq!(waiting(&w, &shop).await, requested, "{case}");
        publish(&mut shop, "lno1third").await;
        if let Some(proof) = unconfirmed {
            assert_eq!(waiting(&w, &shop).await, [], "{case}");
            w.confirm_proof(&proof);
            shop.receive(None).await.unwrap();
        }
        assert_eq!(waiting(&w, &shop).await, requested, "{case}");
        // The payment counts once: the next one goes on the counterparty's word.
        publish(&mut shop, "lno1fourth").await;
        proof_naming(&w, publisher, Some(version(1)), "t1");
        request_list(&mut buyer, &mut shop, publisher, Some(version(1))).await;
        assert_eq!(waiting(&w, &shop).await, [], "{case}");
    }
}

/// What `shop` keeps of the list it signed last for `payer`, as stored.
async fn signed_last(shop: &Paykit, payer: &[u8; 32]) -> serde_json::Value {
    let at = format!("lres/{}", pubky_dispatch_core::enc::b64(payer));
    let held = shop.app().protocol_get("paykit", at.as_bytes()).await;
    let held = serde_json::from_slice::<serde_json::Value>(&held.unwrap().unwrap()).unwrap();
    held["d"].clone()
}

/// `shop` loaded again from `kept`, reading what it keeps of its lists.
async fn reads_after_a_reload(w: &World, shop: Paykit, kept: Arc<dyn StateStore>) {
    let app_id = shop.app_id();
    drop(shop);
    let mut shop = w
        .load_on_clock(&w.bob, kept, app_id, Arc::clone(&w.clock))
        .await;
    waiting(w, &shop).await;
    shop.receive(None).await.unwrap();
}

/// The service refuses the next message to the wallet, so the list sent in it never arrives.
fn refuse_the_next_list(w: &World) {
    w.alice.dispatch().fail_next(Fault::Error {
        path: "/inbox".into(),
        code: ErrorCode::BadRequest,
        current: serde_json::Value::Null,
    });
}

#[tokio::test]
async fn test_lists_waiting_takes_no_unsigned_version_as_the_counterpartys_word() {
    // The second list never arrives, and the counterparty then asks naming a version that was
    // never signed. The next list goes on its word about the newest one.
    let w = World::new();
    let kept = store();
    let (mut shop, mut buyer) = shared_on(&w, Arc::clone(&kept)).await;
    let (payer, publisher) = (buyer.identity(), shop.app_id());
    shop.receive(None).await.unwrap();
    refuse_the_next_list(&w);
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    request_list(&mut buyer, &mut shop, publisher, Some(version(9))).await;
    shop.publish_list_to(payer, reserved("lno1third"))
        .await
        .unwrap();
    let word = signed_last(&shop, &payer).await["word"].clone();
    assert_eq!(word, serde_json::json!({"generation": 1, "counter": 2}));
    reads_after_a_reload(&w, shop, kept).await;
}

#[tokio::test]
async fn test_lists_waiting_keeps_no_word_on_a_withdrawal() {
    // The second list went on the counterparty's word and never arrives. The withdrawal in its
    // place waits on nothing.
    let w = World::new();
    w.rail.declare_no_payer(true);
    let kept = store();
    let (mut shop, buyer) = shared_on(&w, Arc::clone(&kept)).await;
    let payer = buyer.identity();
    unpaid_proof_naming(&w, shop.app_id(), version(1), "t1");
    shop.receive(None).await.unwrap();
    refuse_the_next_list(&w);
    shop.publish_list_to(payer, reserved("lno1second"))
        .await
        .unwrap();
    shop.receive(None).await.unwrap();
    let word = signed_last(&shop, &payer).await["word"].clone();
    assert_eq!(word, serde_json::json!({"generation": 1, "counter": 1}));
    shop.withdraw_list_from(payer).await.unwrap();
    let withdrawal = signed_last(&shop, &payer).await;
    assert!(withdrawal["revision"].is_null());
    assert!(withdrawal["word"].is_null());
    reads_after_a_reload(&w, shop, kept).await;
}
