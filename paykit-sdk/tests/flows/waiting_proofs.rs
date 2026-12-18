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

/// `signer`'s wallet sends bob's shop a copy of the proof of `attempt` under `msg_id`.
async fn copy_with_msg_id(
    w: &World,
    shop: &Paykit,
    attempt: paykit_lib::AttemptId,
    signer: &pubky_dispatch_client::testing::TestSigner,
    msg_id: &str,
) {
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
    let keys = signer.identity().app_keys("wallet");
    let mut message = pubky_dispatch_core::message::Message::new(
        "paykit.payment_proof",
        pubky_dispatch_core::message::Sender::of_app(signer.identity().public(), &keys),
        w.bob.identity().public(),
        pubky_dispatch_client::clock::Clock::now_ms(&*w.clock),
        Vec::new(),
        body,
    )
    .unwrap();
    message.msg_id = msg_id.into();
    let plaintext = message.sign(&keys).unwrap();
    w.deliver(signer, "wallet", &w.bob, &[shop.app_id()], &plaintext);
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
    shop.pick_payer(
        &record,
        &waiting[0].sender,
        &waiting[0].msg_id,
        UserConfirmed::new(),
    )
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
    // The notice goes with the write that opens the record, and the payer gets the receipt.
    assert!(!shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerToPick));
    shop.receive(None).await.unwrap();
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
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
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
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    // While the method states alice paid, a pick of carol is refused.
    assert_eq!(
        shop.pick_payer(
            &carol.record,
            &carol.sender,
            &carol.msg_id,
            UserConfirmed::new()
        )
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

#[tokio::test]
async fn test_waiting_proofs_pick_names_the_sender_as_well_as_the_msg_id() {
    // Carol's copy comes first under the very `msg_id` alice later uses: picking alice's
    // proof picks alice, never carol, whose proof carries the same `msg_id`.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let msg_id = "123e4567-e89b-42d3-a456-426614174000";
    copy_with_msg_id(&w, &shop, attempt, &w.carol, msg_id).await;
    copy_with_msg_id(&w, &shop, attempt, &w.alice, msg_id).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting
        .iter()
        .find(|p| p.sender == w.alice_id() && p.msg_id == msg_id)
        .unwrap();
    shop.pick_payer(&alice.record, &alice.sender, msg_id, UserConfirmed::new())
        .await
        .unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let picked: Vec<_> = waiting
        .iter()
        .filter(|p| p.wait == ProofWait::Opens { picked: true })
        .collect();
    assert_eq!(picked.len(), 1, "{waiting:?}");
    assert_eq!(picked[0].sender, w.alice_id());
    assert_eq!(picked[0].msg_id, msg_id);
}

/// Refuse bob's next `n` writes for the storage quota: the client keeps each batch.
fn over_quota(w: &World, n: usize) {
    for _ in 0..n {
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::QuotaExceeded,
                current: serde_json::Value::Null,
            });
    }
}

/// Alice pays, the method names no payer, and the user picks alice: the shop's record and
/// alice's waiting proof.
async fn picked_alice(w: &World, wallet: &mut Paykit, shop: &mut Paykit) -> WaitingProofOf {
    let attempt = paid(w, wallet, shop).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting
        .iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap()
        .clone();
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    (attempt, alice)
}

type WaitingProofOf = (paykit_lib::AttemptId, paykit_sdk::WaitingProof);

#[tokio::test]
async fn test_waiting_proofs_kept_receipt_batch_marks_the_proof_it_opens_with() {
    // The credit that opens the record is kept for the quota, delivering its receipt or
    // not. The kept batch is marked with the exact proof it opens the record with, which the
    // give-up at the proof's 30 days reads (`held_give_up`), as for a kept write of the proof
    // itself: the proof shows the opening pending.
    for store_only in [false, true] {
        let w = World::new();
        w.rail.state_no_payer(true);
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
        over_quota(&w, 1);
        let details = if store_only {
            paykit_sdk::ReceiptDetails::new().store_only()
        } else {
            paykit_sdk::ReceiptDetails::new()
        };
        assert!(shop
            .confirm_payment_with(&alice.record, details)
            .await
            .is_err());
        let marker = if store_only { "hw/" } else { "ob/" };
        assert_eq!(
            crate::stored::kept(&shop, marker).await.len(),
            1,
            "{store_only}"
        );
        let waiting = shop.waiting_proofs().await.unwrap();
        assert!(
            waiting
                .iter()
                .any(|p| p.msg_id == alice.msg_id && p.wait == ProofWait::OpeningPending),
            "{store_only}: {waiting:?}"
        );
    }
}

#[tokio::test]
async fn test_waiting_proofs_kept_opening_of_a_later_proof_holds_the_earlier() {
    // Alice's proof comes first, carol's copy second; the user picks carol, whose opening
    // write is kept for the quota. The method then states alice paid: nothing is judged
    // over carol's kept batch, the pick doesn't end, and no other pick is taken.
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
    let carol = waiting
        .iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap()
        .clone();
    let alice = waiting
        .iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap()
        .clone();
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    over_quota(&w, 1);
    shop.receive(None).await.unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    over_quota(&w, 20);
    shop.receive(None).await.unwrap();
    assert!(!shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerPickEnded));
    assert!(shop
        .waiting_proofs()
        .await
        .unwrap()
        .iter()
        .all(|p| p.wait == ProofWait::OpeningPending));
    let refused = shop
        .pick_payer(
            &alice.record,
            &alice.sender,
            &alice.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NotNow(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_kept_opening_exempts_only_its_own_proof_from_the_bounds() {
    // While a receipt batch that opens the record with alice's proof is kept, carol's
    // copies of the same proof count under the bounds: past her 64, the earliest goes.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    over_quota(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    for _ in 0..=paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        copied_by_carol(&w, &shop, attempt).await;
    }
    over_quota(&w, 20);
    shop.receive(None).await.unwrap();
    let kept = crate::stored::kept(&shop, "pr/").await;
    // Alice's proof, outside the bounds, and carol's 64.
    assert_eq!(kept.len(), paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER + 1);
}

#[tokio::test]
async fn test_waiting_proofs_unconfirmed_other_proof_states_no_payer() {
    // Carol claims the settlement with a proof the method doesn't confirm (another
    // amount): asked of nothing, it doesn't keep the user from picking alice.
    let w = World::new();
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    // The method names no payer for alice's payment, but would for any other attempt.
    w.rail.state_payer(&attempt, [9; 32]);
    let Some(paykit_sdk::rail::RailOutcome::Paid(paid_now)) =
        paykit_sdk::rail::Rail::payment(&*w.rail, attempt)
            .await
            .unwrap()
    else {
        panic!("not paid")
    };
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
        proof: paid_now.proof,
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
    );
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting.iter().find(|p| p.sender == w.alice_id()).unwrap();
    assert!(
        matches!(alice.wait, ProofWait::PayerToPick { .. }),
        "{waiting:?}"
    );
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_waiting_proofs_credit_overruling_a_pick_tells_the_host() {
    // The user picks carol; the method then states alice paid, and the host credits the
    // record at once: it opens for alice, and the host is told carol's pick ended.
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
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    assert!(shop.confirm_payment(&carol.record).await.unwrap().is_some());
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales[0].payer, w.alice_id());
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerPickEnded));
}

#[tokio::test]
async fn test_waiting_proofs_pick_shown_over_an_earlier_held_proof() {
    // Alice's proof comes first while alice is flagged; carol's copy, confirmed with no
    // payer stated, waits for a pick: the credit says so, not that nothing opens.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let lists = std::sync::Arc::new(crate::common::ListsStore::default());
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
            paykit_sdk::PaykitConfig::default(),
            std::sync::Arc::clone(&lists)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copied_by_carol(&w, &shop, attempt).await;
    shop.receive(None).await.unwrap();
    lists.flag(&w.alice_id());
    shop.receive(None).await.unwrap();
    let record = shop.waiting_proofs().await.unwrap()[0].record;
    let refused = shop.confirm_payment(&record).await.unwrap_err();
    assert_eq!(
        refused.refusal(),
        Some(&Refusal::HeldForUser(
            paykit_sdk::HeldForUserReason::PayerToPick
        ))
    );
}

#[tokio::test]
async fn test_waiting_proofs_own_unblock_not_yet_shown_holds_the_opening() {
    // The shop blocks alice, then unblocks her while its Dispatch doesn't answer: the
    // unblock is kept, and the lists don't show it yet. As for the spam rule, alice's proof
    // stays held until they do.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w
        .join(
            &w.bob,
            "shop",
            AppScopes::new()
                .request()
                .manage_contacts()
                .build()
                .unwrap(),
        )
        .await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    assert!(matches!(
        shop.waiting_proofs().await.unwrap()[0].wait,
        ProofWait::PayerToPick { .. }
    ));
    shop.block(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert_eq!(
        shop.waiting_proofs().await.unwrap()[0].wait,
        ProofWait::SenderHeld
    );
    for _ in 0..3 {
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Unreachable {
                path: "/ops".into(),
                after: 0,
            });
    }
    shop.unblock(&w.alice_id()).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "bk/").await.len(), 1);
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
}

/// `signer`'s wallet sends bob's shop a copy of the proof of `attempt` naming the endpoint
/// `on`: a proof of the same settlement, kept for another record.
async fn copy_on_endpoint(
    w: &World,
    shop: &Paykit,
    attempt: paykit_lib::AttemptId,
    signer: &pubky_dispatch_client::testing::TestSigner,
    on: &str,
) {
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
        payment_endpoint_identifier: endpoint(on),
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
        signer,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_proof",
        Vec::new(),
        body,
    );
}

#[tokio::test]
async fn test_waiting_proofs_settlement_opened_on_another_endpoint_ends_the_pick() {
    // Alice's proof names one endpoint, carol's copy another: two records of one settlement.
    // The user picks carol; the method then states alice paid, and alice's record opens with
    // her proof alone. The pick is of the settlement, so it ends, the host told, and carol's
    // record neither opens nor is credited while alice's stands open, nor can carol be
    // picked again.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting
        .iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap()
        .clone();
    let carol = waiting
        .iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap()
        .clone();
    assert_ne!(alice.record, carol.record);
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    assert!(shop.verify_payment(&alice.record).await.unwrap().is_some());
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerPickEnded));
    assert!(shop.confirm_payment(&carol.record).await.unwrap().is_none());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].wait, ProofWait::PaidByOther);
    let refused = shop
        .pick_payer(
            &carol.record,
            &carol.sender,
            &carol.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.refusal(), Some(&Refusal::Rejected));
    // The credit goes to alice, on her record.
    assert!(shop.confirm_payment(&alice.record).await.unwrap().is_some());
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
}

#[tokio::test]
async fn test_waiting_proofs_kept_opening_holds_the_settlement_on_every_endpoint() {
    // Alice's credit, opening her record, is kept for the quota; carol's copy names another
    // endpoint. Carol's proof waits for that batch too, and no pick of her is taken.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let (attempt, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    over_quota(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    over_quota(&w, 20);
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let carol = waiting
        .iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap()
        .clone();
    assert_ne!(carol.record, alice.record);
    assert_eq!(carol.wait, ProofWait::OpeningPending, "{waiting:?}");
    let refused = shop
        .pick_payer(
            &carol.record,
            &carol.sender,
            &carol.msg_id,
            UserConfirmed::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused.refusal(), Some(Refusal::NotNow(_))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_pick_replaces_a_pick_on_another_endpoint() {
    // A pick is of the settlement: picking alice on her record drops the pick of carol on
    // carol's, and alice's record opens for her.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    copy_on_endpoint(&w, &shop, attempt, &w.carol, "btc-onchain").await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    for sender in [w.carol_id(), w.alice_id()] {
        let one = waiting.iter().find(|p| p.sender == sender).unwrap();
        shop.pick_payer(&one.record, &one.sender, &one.msg_id, UserConfirmed::new())
            .await
            .unwrap();
    }
    let picked: Vec<_> = shop
        .waiting_proofs()
        .await
        .unwrap()
        .into_iter()
        .filter(|p| p.wait == ProofWait::Opens { picked: true })
        .collect();
    assert_eq!(picked.len(), 1, "{picked:?}");
    assert_eq!(picked[0].sender, w.alice_id());
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
}

#[tokio::test]
async fn test_waiting_proofs_opening_credit_after_a_size_refusal_is_made_by_hand() {
    // The credit that opens the record, its receipt sent or only stored, is refused for its
    // size; the user confirms a credit without a mark, and the receipt-only batch applies:
    // the refused batch's ID, kept at the receipt's delivery marker or the proof's
    // later-write marker, goes first, and with it the marker of the proof it opened the
    // record with (Paykit wire 5.7).
    for store_only in [true, false] {
        let w = World::new();
        w.rail.state_no_payer(true);
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
        w.bob
            .dispatch()
            .fail_next(pubky_dispatch_client::testing::Fault::Error {
                path: "/ops".into(),
                code: pubky_dispatch_core::http::ErrorCode::TooLarge,
                current: serde_json::Value::Null,
            });
        let details = if store_only {
            paykit_sdk::ReceiptDetails::new().store_only()
        } else {
            paykit_sdk::ReceiptDetails::new()
        }
        .with_unmarked_credit_confirmed(UserConfirmed::new());
        let credited = shop
            .confirm_payment_with(&alice.record, details)
            .await
            .unwrap();
        assert!(credited.is_some(), "{store_only}");
        let sales = shop.payee_activity().await.unwrap();
        assert_eq!(sales[0].payer, w.alice_id(), "{store_only}");
        for marker in ["hw/", "ob/"] {
            assert!(
                crate::stored::kept(&shop, marker).await.is_empty(),
                "{store_only}: {marker}"
            );
        }
    }
}

#[tokio::test]
async fn test_waiting_proofs_opening_marker_kept_after_an_uncertain_store_error() {
    // The client's commit that keeps the credit's batch applies, but its answer is lost, and
    // so is the read that would tell the batch kept: the error names no kept batch. The batch
    // is kept, so the marker of the proof it opens the record with stays, and the proof
    // shows the opening pending.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let store = std::sync::Arc::new(crate::common::FailNextKeep::default());
    let mut shop = w
        .join_with(
            &w.bob,
            "shop",
            AppScopes::new().request().build().unwrap(),
            paykit_sdk::PaykitConfig::default(),
            std::sync::Arc::clone(&store)
                as std::sync::Arc<dyn pubky_dispatch_client::store::StateStore>,
        )
        .await;
    let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    store.lose_keep_answer();
    store.fail_next_pending_read();
    let error = shop.confirm_payment(&alice.record).await.unwrap_err();
    assert!(error.kept_batch().is_none(), "{error:?}");
    assert_eq!(crate::stored::kept(&shop, "ob/").await.len(), 1);
    let waiting = shop.waiting_proofs().await.unwrap();
    assert!(
        waiting
            .iter()
            .any(|p| p.msg_id == alice.msg_id && p.wait == ProofWait::OpeningPending),
        "{waiting:?}"
    );
}

#[tokio::test]
async fn test_waiting_proofs_picked_proof_past_30_days_is_given_up() {
    // The user picks alice only after her proof's 30 days: the next receive gives the proof
    // up, the host told, and opens nothing.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    paid(&w, &mut wallet, &mut shop).await;
    shop.receive(None).await.unwrap();
    w.clock.advance_ms(31 * 24 * HOUR_MS);
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = &waiting[0];
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    assert!(shop.waiting_proofs().await.unwrap().is_empty());
    assert!(shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::MessageGivenUp));
    // The pick of a proof given up goes at the next pass, with the notice that asked for it.
    shop.receive(None).await.unwrap();
    assert!(crate::stored::kept(&shop, "wp/").await.is_empty());
    assert!(!shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerToPick));
}

#[tokio::test]
async fn test_waiting_proofs_pick_ends_quietly_when_its_sender_paid() {
    // Alice sent her proof twice; the user picks her second copy, and the method then states
    // alice paid, so her first copy opens the record. The picked sender paid: the pick ends
    // with no notice.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let second = "123e4567-e89b-42d3-a456-426614174001";
    copy_with_msg_id(&w, &shop, attempt, &w.alice, second).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting.len(), 2, "{waiting:?}");
    let picked = waiting.iter().find(|p| p.msg_id == second).unwrap();
    shop.pick_payer(&picked.record, &picked.sender, second, UserConfirmed::new())
        .await
        .unwrap();
    w.rail.state_payer(&attempt, w.alice_id());
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
    assert!(!shop
        .notices()
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == NoticeKind::PayerPickEnded));
}

/// Bob's shop with the contacts scope, which blocks and unblocks.
async fn contacts_shop(w: &World) -> Paykit {
    w.join(
        &w.bob,
        "shop",
        AppScopes::new()
            .request()
            .manage_contacts()
            .build()
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn test_waiting_proofs_picked_sender_blocked_opens_once_unblocked() {
    // The user picks alice, then blocks her: her proof opens nothing while she is shown
    // blocked, the pick kept. Once unblocked and shown so, the record opens for her.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = contacts_shop(&w).await;
    let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    shop.block(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    assert!(shop.payee_activity().await.unwrap().is_empty());
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(waiting[0].wait, ProofWait::SenderHeld, "{waiting:?}");
    assert_eq!(crate::stored::kept(&shop, "wp/").await.len(), 1);
    shop.unblock(&w.alice_id()).await.unwrap();
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, alice.sender);
}

#[tokio::test]
async fn test_waiting_proofs_dropped_opening_batch_leaves_the_pick_to_open_again() {
    // The credit that opens the record is kept for the quota, then refused for good: the
    // client drops it. Its marker goes, the proof is judged again on the pick it kept, and
    // the next receive opens the record for alice.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    over_quota(&w, 1);
    assert!(shop.confirm_payment(&alice.record).await.is_err());
    w.bob
        .dispatch()
        .fail_next(pubky_dispatch_client::testing::Fault::Error {
            path: "/ops".into(),
            code: pubky_dispatch_core::http::ErrorCode::PermissionMissing,
            current: serde_json::Value::Null,
        });
    shop.flush().await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    assert_eq!(
        waiting[0].wait,
        ProofWait::Opens { picked: true },
        "{waiting:?}"
    );
    assert!(crate::stored::kept(&shop, "ob/").await.is_empty());
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert_eq!(sales.len(), 1, "{sales:?}");
    assert_eq!(sales[0].payer, w.alice_id());
}

/// `signer`'s wallet sends bob's shop a proof of a payment without a request the method
/// doesn't confirm, of its own settlement `tag`.
fn unconfirmed_proof(
    w: &World,
    shop: &Paykit,
    signer: &pubky_dispatch_client::testing::TestSigner,
    tag: &str,
) {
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
        proof: serde_json::json!({ "rail": "fake", "tx": tag })
            .as_object()
            .cloned()
            .unwrap(),
    }
    .to_body(0)
    .unwrap();
    w.inject(
        signer,
        "wallet",
        &w.bob,
        &[shop.app_id()],
        "paykit.payment_proof",
        Vec::new(),
        body,
    );
}

/// The proofs `sender` keeps waiting at the shop.
async fn waiting_from(shop: &mut Paykit, sender: [u8; 32]) -> usize {
    shop.waiting_proofs()
        .await
        .unwrap()
        .iter()
        .filter(|p| p.sender == sender)
        .count()
}

#[tokio::test]
async fn test_waiting_proofs_picked_proof_outside_the_bounds_before_it_opens() {
    // The user picks alice's proof; 64 later proofs of hers the method doesn't confirm come
    // in one receive before the pass that opens the record. The picked proof is the one that
    // opens the record, so it counts no more in the bounds: it isn't dropped, and the record
    // opens for her.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let (_, alice) = picked_alice(&w, &mut wallet, &mut shop).await;
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
    }
    shop.receive(None).await.unwrap();
    let sales = shop.payee_activity().await.unwrap();
    assert!(sales.iter().any(|s| s.record == alice.record), "{sales:?}");
    assert_eq!(
        waiting_from(&mut shop, w.alice_id()).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
}

#[tokio::test]
async fn test_waiting_proofs_kept_update_of_an_open_record_counts_in_the_bounds() {
    // Alice sent her proof twice. The first opens the record; the second's later write to it
    // is kept for the quota. That write updates an open record, so the second proof counts
    // in the bounds: with 64 more of alice's, no more than 64 of hers are kept.
    let w = World::new();
    w.rail.state_no_payer(true);
    let mut wallet = w.wallet("wallet").await;
    let mut shop = w.shop().await;
    let attempt = paid(&w, &mut wallet, &mut shop).await;
    let second = "123e4567-e89b-42d3-a456-426614174002";
    copy_with_msg_id(&w, &shop, attempt, &w.alice, second).await;
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let first = waiting.iter().find(|p| p.msg_id != second).unwrap().clone();
    shop.pick_payer(
        &first.record,
        &first.sender,
        &first.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    assert!(shop.verify_payment(&first.record).await.unwrap().is_some());
    over_quota(&w, 1);
    shop.receive(None).await.unwrap();
    assert_eq!(crate::stored::kept(&shop, "hw/").await.len(), 1);
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
    }
    over_quota(&w, 20);
    shop.receive(None).await.unwrap();
    assert!(
        crate::stored::kept(&shop, "pr/").await.len() <= paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
}

#[tokio::test]
async fn test_waiting_proofs_pool_back_within_its_bounds_once_a_pick_moves() {
    // Alice's picked proof is outside the bounds while 64 more of hers wait. The user then
    // picks carol's copy instead: alice's proof counts again, 65 of hers. Her next proof
    // brings her back to 64, two of hers going.
    let w = World::new();
    w.rail.state_no_payer(true);
    let wallet = w.wallet("wallet").await;
    let _carol = w
        .join(&w.carol, "wallet", AppScopes::new().pay().build().unwrap())
        .await;
    let mut shop = w.shop().await;
    w.list_to_alice(&mut shop, &[wallet.app_id()], list_version(1, 1))
        .await;
    let attempt = paykit_lib::AttemptId::generate().unwrap();
    let proof = serde_json::json!({ "rail": "fake", "tx": "picked" })
        .as_object()
        .cloned()
        .unwrap();
    w.rail.confirm_payment(
        &attempt,
        &endpoint("btc-lightning-bolt12"),
        btc("0.0015"),
        proof.clone(),
    );
    for signer in [&w.alice, &w.carol] {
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
            proof: proof.clone(),
        }
        .to_body(0)
        .unwrap();
        w.inject(
            signer,
            "wallet",
            &w.bob,
            &[shop.app_id()],
            "paykit.payment_proof",
            Vec::new(),
            body,
        );
    }
    shop.receive(None).await.unwrap();
    let waiting = shop.waiting_proofs().await.unwrap();
    let alice = waiting
        .iter()
        .find(|p| p.sender == w.alice_id())
        .unwrap()
        .clone();
    let carol = waiting
        .iter()
        .find(|p| p.sender == w.carol_id())
        .unwrap()
        .clone();
    shop.pick_payer(
        &alice.record,
        &alice.sender,
        &alice.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    // The method no longer confirms the payment: nothing opens, the pick stays.
    w.rail.confirm_payment(
        &attempt,
        &endpoint("btc-lightning-bolt12"),
        btc("0.0015"),
        serde_json::json!({ "rail": "fake", "tx": "other" })
            .as_object()
            .cloned()
            .unwrap(),
    );
    for n in 0..paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER {
        unconfirmed_proof(&w, &shop, &w.alice, &format!("later-{n}"));
    }
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting_from(&mut shop, w.alice_id()).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER + 1
    );
    shop.pick_payer(
        &carol.record,
        &carol.sender,
        &carol.msg_id,
        UserConfirmed::new(),
    )
    .await
    .unwrap();
    unconfirmed_proof(&w, &shop, &w.alice, "one-more");
    shop.receive(None).await.unwrap();
    assert_eq!(
        waiting_from(&mut shop, w.alice_id()).await,
        paykit_sdk::MAX_KEPT_REPLIES_PER_SENDER
    );
}

#[tokio::test]
async fn test_waiting_proofs_pick_notice_goes_with_every_opening() {
    // The record waits for a pick, the host told. Whichever way it then opens, by a receive,
    // `verify_payment` or `confirm_payment`, the notice goes with the write that opens it.
    for path in ["receive", "verify", "confirm"] {
        let w = World::new();
        w.rail.state_no_payer(true);
        let mut wallet = w.wallet("wallet").await;
        let mut shop = w.shop().await;
        paid(&w, &mut wallet, &mut shop).await;
        shop.receive(None).await.unwrap();
        assert!(shop
            .notices()
            .await
            .unwrap()
            .iter()
            .any(|n| n.kind == NoticeKind::PayerToPick));
        let one = shop.waiting_proofs().await.unwrap()[0].clone();
        shop.pick_payer(&one.record, &one.sender, &one.msg_id, UserConfirmed::new())
            .await
            .unwrap();
        match path {
            "receive" => {
                shop.receive(None).await.unwrap();
            }
            "verify" => {
                assert!(shop.verify_payment(&one.record).await.unwrap().is_some());
            }
            _ => {
                assert!(shop.confirm_payment(&one.record).await.unwrap().is_some());
            }
        }
        assert_eq!(shop.payee_activity().await.unwrap().len(), 1, "{path}");
        assert!(
            !shop
                .notices()
                .await
                .unwrap()
                .iter()
                .any(|n| n.kind == NoticeKind::PayerToPick),
            "{path}"
        );
    }
}
