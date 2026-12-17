//! Proofs of payments without a request that wait for their record (Paykit spec 8.4,
//! "Opened once verified" and "Who paid"), as a host meets them: `waiting_proofs`, the
//! notices, `pick_payer`, then the credit.

use paykit_sdk::{
    AppScopes, NoticeKind, PayOptions, PayOutcome, PayeeStatus, Paykit, ProofWait, Refusal,
    SettlementSubject, UnrequestedPayment, UserConfirmed,
};

use crate::common::{btc, endpoint, list_version, World, HOUR_MS};

fn to_bob(w: &World) -> UnrequestedPayment {
    UnrequestedPayment::new(w.bob_id(), btc("0.0015"))
        .with_options(PayOptions::default().with_endpoint(endpoint("btc-lightning-bolt12")))
}

/// Alice's wallet pays bob's shop without a request: the payment's attempt and its proof.
async fn paid(w: &World, wallet: &mut Paykit, shop: &mut Paykit) -> paykit_lib::AttemptId {
    w.list_to_alice(shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    wallet.receive(None).await.unwrap();
    let outcome = wallet.pay_without_request(to_bob(w)).await.outcome.unwrap();
    let PayOutcome::Paid { attempt_id, .. } = outcome else {
        panic!("{outcome:?}")
    };
    attempt_id
}

/// Carol sends bob's shop a copy of the proof of `attempt`, claiming to have paid it.
async fn copied_by_carol(w: &World, shop: &Paykit, attempt: paykit_lib::AttemptId) -> String {
    let Some(paykit_sdk::rail::RailOutcome::Paid(paid)) =
        paykit_sdk::rail::Rail::payment(&*w.rail, attempt)
            .await
            .unwrap()
    else {
        panic!("not paid")
    };
    let body = paykit_lib::bodies::PaymentProof {
        attempt_id: attempt,
        billing_period: None,
        payment_endpoint_identifier: endpoint("btc-lightning-bolt12"),
        payment_app_id: shop.app_id(),
        list_version: None,
        amount: Some(btc("0.0015")),
        allowance_id: None,
        label: None,
        payment_reference: None,
        proof: paid.proof,
    }
    .to_body(0)
    .unwrap();
    w.inject(
        &w.carol,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_proof",
        Vec::new(),
        body,
    )
}

#[tokio::test]
async fn test_waiting_proofs_payer_picked_by_the_user_then_credited() {
    // A method that confirms the payment but doesn't say who paid: the host learns of it
    // from a notice, lists the proof, the user picks, and the credit opens the record.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let notices = shop.notices().await.unwrap();
    let notice = notices
        .iter()
        .find(|n| n.kind == NoticeKind::PayerToPick)
        .expect("told to pick");
    let Some(SettlementSubject::PickNeeded { record }) = notice.settlement else {
        panic!("{notice:?}")
    };
    assert_eq!(notice.counterparty, Some(w.alice_id()));
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].record, record);
    assert_eq!(waiting[0].sender, w.alice_id());
    assert_eq!(
        waiting[0].wait,
        ProofWait::PayerToPick {
            senders: vec![w.alice_id()]
        }
    );
    // Nothing is credited before the pick, even with one sender.
    let refused = shop.confirm_payment(&record).await.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::HeldForUser(
            paykit_sdk::HeldForUserReason::PayerToPick
        ))
    );
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    shop.pick_payer(&record, &waiting[0].msg_id, UserConfirmed::new())
        .await
        .unwrap();
    assert_eq!(
        shop.waiting_proofs().await.unwrap()[0].wait,
        ProofWait::Opens { picked: true }
    );
    let receipt = shop.confirm_payment(&record).await.unwrap();
    assert!(receipt.is_some());
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].record, record);
    assert_eq!(sales[0].payer, w.alice_id());
    assert_eq!(sales[0].status, PayeeStatus::Receipted);
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
    // The notice goes once the record opens, and the payer gets the receipt.
    shop.receive(None).await.unwrap();
    assert!(!shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerToPick));
    assert_eq!(wallet.receive(None).await.unwrap().applied.len(), 1);
}

#[tokio::test]
async fn test_waiting_proofs_copied_proof_credits_only_the_picked_sender() {
    // Carol copies alice's proof. The method names no payer, so both claim it: the user picks
    // alice, and the record opens for her alone, credited once.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copied_by_carol(&w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 2);
    let mut senders = vec![w.alice_id(), w.carol_id()];
    senders.sort_unstable();
    for one in &waiting {
        assert_eq!(
            one.wait,
            ProofWait::PayerToPick {
                senders: senders.clone()
            }
        );
    }
    let alice = waiting.iter().find(|p| p.sender == w.alice_id()).unwrap();
    shop.pick_payer(&alice.record, &alice.msg_id, UserConfirmed::new())
        .await
        .unwrap();
    // The next receive opens the record with the picked proof alone.
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].payer, w.alice_id());
    assert_eq!(sales[0].status, PayeeStatus::ProofReceived);
    assert!(shop
        .confirm_payment(&sales[0].record)
        .await
        .unwrap()
        .is_some());
    shop.receive(None).await.unwrap();
    assert_eq!(shop.payee_activity().await.unwrap().len(), 1);
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_waiting_proofs_method_stating_another_payer_ends_the_pick() {
    // The user picks carol; the method then states alice paid. The pick ends, the host is
    // told, and the record opens for alice.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copied_by_carol(&w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let carol = waiting.iter().find(|p| p.sender == w.carol_id()).unwrap();
    shop.pick_payer(&carol.record, &carol.msg_id, UserConfirmed::new())
        .await
        .unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    // While the method states alice paid, a pick of carol is refused.
    assert_eq!(
        shop.pick_payer(&carol.record, &carol.msg_id, UserConfirmed::new())
            .await
            .unwrap_err()
            .refusal(),
        Some(&Refusal::Rejected)
    );
    shop.receive(None).await.unwrap();
    let notices = shop.notices().await.unwrap();
    assert!(notices.iter().any(|n| n.kind == NoticeKind::PayerPickEnded
        && matches!(n.settlement,
            Some(SettlementSubject::PickEnded { record, .. }) if record == carol.record)));
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1);
    assert_eq!(sales[0].payer, w.alice_id());
}

#[tokio::test]
async fn test_waiting_proofs_unconfirmed_proof_given_up_after_30_days() {
    // A proof the method never confirms opens nothing, waits listed, and is given up at its
    // 30 days with the host told.
    let w = World::new();
    let _wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let body = paykit_lib::bodies::PaymentProof {
        attempt_id: paykit_lib::AttemptId::generate().unwrap(),
        billing_period: None,
        payment_endpoint_identifier: endpoint("btc-lightning-bolt12"),
        payment_app_id: shop.app_id(),
        list_version: None,
        amount: Some(btc("0.0015")),
        allowance_id: None,
        label: None,
        payment_reference: None,
        proof: serde_json::json!({ "rail": "fake", "tx": "made-up" })
            .as_object()
            .cloned()
            .unwrap(),
    }
    .to_body(0)
    .unwrap();
    w.inject(
        &w.alice,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_proof",
        Vec::new(),
        body,
    );
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].wait, ProofWait::NotConfirmed);
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    shop.receive(None).await.unwrap();
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::MessageGivenUp));
}
