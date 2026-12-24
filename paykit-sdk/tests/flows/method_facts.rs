//! What both sides' payment methods are told of a payment: who pays whom and, for the
//! payee's, what the payment is for (Paykit spec 7.2, "Installed wallet bindings").

use std::sync::Arc;

use paykit_lib::AttemptId;
use paykit_sdk::rail::Behaviour;
use paykit_sdk::{AppScopes, PaidFor, PayOptions, PayOutcome, UnrequestedPayment};
use pubky_dispatch_client::clock::Clock;

use crate::common::{btc, day_window, draft, endpoint, list_version, request_from, store, World};

/// The payer and the payee of each proof check so far, in the order of the calls.
fn checked(w: &World) -> Vec<([u8; 32], [u8; 32])> {
    w.rail
        .proof_checks()
        .into_iter()
        .map(|check| (check.payer, check.payee))
        .collect()
}

/// Alice paid bob, in the one call of the payer's method, and in every check of the payee's,
/// each of which says that the payment is for `paid_for`.
fn assert_alice_paid_bob(w: &World, paid_for: PaidFor) {
    let parties = (w.alice_id(), w.bob_id());
    assert_eq!(w.rail.pay_call_identities(), [parties]);
    let checked = checked(w);
    assert!(!checked.is_empty());
    assert!(checked.iter().all(|one| *one == parties), "{checked:?}");
    for check in w.rail.proof_checks() {
        assert_eq!(check.paid_for, paid_for);
    }
}

/// A proof object that states carol paid and carol was paid.
fn stating_carol(w: &World) -> serde_json::Map<String, serde_json::Value> {
    let carol = pubky_dispatch_core::enc::b64(&w.carol_id());
    serde_json::json!({ "rail": "fake", "tx": "one", "payer": carol, "payee": carol })
        .as_object()
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn test_method_facts_one_time_request() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    // What the proof object states changes neither side's identities.
    w.rail.set_next_proof(stating_carol(&w));
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    shop.receive(None).await.unwrap();
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.verify_payment(&record).await.unwrap().is_some());
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    assert_alice_paid_bob(&w, PaidFor::Request);
}

#[tokio::test]
async fn test_method_facts_billing_period() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let monthly = crate::periods::monthly(w.clock.now_ms(), None);
    let request = request_from(&mut shop, w.alice_id(), monthly).await;
    wallet.receive(None).await.unwrap();
    wallet.accept_subscription(&request).await.unwrap();
    let outcome =
        Box::pin(wallet.pay_period(&request, &crate::periods::january(), PayOptions::default()))
            .await
            .outcome
            .unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    shop.receive(None).await.unwrap();
    let period = shop.payee_activity().await.unwrap()[0].periods[0].record;
    assert!(shop.confirm_payment(&period).await.unwrap().is_some());
    assert_alice_paid_bob(&w, PaidFor::BillingPeriod);
}

#[tokio::test]
async fn test_method_facts_payment_without_a_request() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    w.rail.set_next_proof(stating_carol(&w));
    let payment = UnrequestedPayment::new(w.bob_id(), btc("0.0015"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")));
    let outcome = wallet.pay_without_request(payment).await.outcome.unwrap();
    assert!(matches!(outcome, PayOutcome::Paid { .. }), "{outcome:?}");
    // The check of the kept proof, which opens the record, then the one that credits it.
    shop.receive(None).await.unwrap();
    let opening = checked(&w).len();
    assert!(opening > 0);
    let record = shop.payee_activity().await.unwrap()[0].record;
    assert!(shop.confirm_payment(&record).await.unwrap().is_some());
    assert!(checked(&w).len() > opening);
    assert_alice_paid_bob(&w, PaidFor::Unrequested);
}

#[tokio::test]
async fn test_method_facts_offline_payment() {
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let mut shop = crate::offline_public::shop_with_endpoint(&w).await;
    wallet.receive(None).await.unwrap();
    w.router.remove(w.alice.origin());
    let outcome = wallet
        .pay_without_request(crate::offline_public::payment(&w))
        .await
        .outcome
        .unwrap();
    assert!(
        matches!(outcome, PayOutcome::PaidOutcomeUnwritten { .. }),
        "{outcome:?}"
    );
    assert_eq!(w.rail.pay_call_identities(), [(w.alice_id(), w.bob_id())]);
    w.router.add_dispatch(w.alice.origin(), w.alice.dispatch());
    wallet.resume_payments().await.unwrap();
    wallet.resume_payments().await.unwrap();
    wallet.flush().await.unwrap();
    shop.receive(None).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_alice_paid_bob(&w, PaidFor::Unrequested);
}

#[tokio::test]
async fn test_method_facts_resumed_attempt() {
    // The method's history is empty, so the resume of a wallet opened again hands the same
    // attempt off a second time. Its payee comes from the payment journal.
    let w = World::new();
    let base = store();
    let mut wallet = w
        .wallet_with("wallet", Arc::clone(&base), day_window())
        .await;
    let app_id = wallet.app_id();
    let mut shop = w.shop().await;
    let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
    wallet.receive(None).await.unwrap();
    w.rail.next(Behaviour::Hang);
    let outcome = wallet
        .pay_request(&request, PayOptions::default())
        .await
        .outcome
        .unwrap();
    let PayOutcome::Pending { attempt_id, .. } = outcome else {
        panic!("{outcome:?}");
    };
    drop(wallet);
    w.rail.set_declaration(
        paykit_sdk::RailDeclaration::new(
            paykit_sdk::rail::FAKE_LONGEST_COMPLETION_MS,
            paykit_sdk::rail::FAKE_PAYMENT_TIME_TOLERANCE_MS,
        )
        .with_idempotent(true),
    );
    let mut wallet = w
        .load_on_clock(&w.alice, base, app_id, Arc::clone(&w.clock))
        .await;
    wallet.resume_payments().await.unwrap();
    assert_eq!(w.rail.pay_calls(&attempt_id), 2);
    assert_eq!(
        w.rail.pay_call_identities(),
        [(w.alice_id(), w.bob_id()); 2]
    );
}

#[tokio::test]
async fn test_method_facts_name_the_sender_of_a_copied_proof() {
    // Carol sends alice's proof object, for a request of her own and without one. The
    // payee's method is told that carol sent it, so it can refuse her claim.
    for requested in [true, false] {
        let w = World::new();
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let mut carol = w
            .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
            .await;
        carol.app_mut().invite(&w.bob_id()).await.unwrap();
        let request = request_from(&mut shop, w.alice_id(), draft("1", w.clock.now_ms())).await;
        let of_carol = request_from(&mut shop, w.carol_id(), draft("1", w.clock.now_ms())).await;
        wallet.receive(None).await.unwrap();
        let alice = pubky_dispatch_core::enc::b64(&w.alice_id());
        let proof = serde_json::json!({ "rail": "fake", "tx": "one", "payer": alice });
        let proof = proof.as_object().cloned().unwrap();
        w.rail.set_next_proof(proof.clone());
        let outcome = wallet
            .pay_request(&request, PayOptions::default())
            .await
            .outcome
            .unwrap();
        let attempt_id: AttemptId = outcome.attempt_id();
        let body = paykit_lib::bodies::PaymentProof {
            attempt_id,
            billing_period: None,
            payment_endpoint_identifier: endpoint("btc-lightning-bolt11"),
            payment_app_id: shop.app_id(),
            list_version: None,
            amount: (!requested).then(|| btc("1")),
            allowance_id: None,
            label: None,
            payment_reference: None,
            proof,
        };
        let refs = if requested {
            vec![of_carol.request_hash]
        } else {
            Vec::new()
        };
        w.inject(
            &w.carol,
            "wallet",
            &w.bob,
            &[shop.app_id()],
            "paykit.payment_proof",
            refs.clone(),
            body.to_body(refs.len()).unwrap(),
        );
        shop.receive(None).await.unwrap();
        for sale in shop.payee_activity().await.unwrap() {
            if sale.payer == w.carol_id() {
                let _ = shop.verify_payment(&sale.record).await;
            }
        }
        let checked = checked(&w);
        assert!(!checked.is_empty(), "requested: {requested}");
        assert!(
            checked.iter().all(|one| *one == (w.carol_id(), w.bob_id())),
            "requested: {requested}: {checked:?}"
        );
    }
}
